//! Owns backend sessions independently of the displayed conversation's UI state.
//! Polling is fair and cancellation-safe; closing one stream never closes another.

use super::reconnect::Reconnected;
use super::resume_preparation::BackendSettings;
use crate::AppServerTarget;
use crate::app_server_session::AppServerSession;
use crate::app_server_session::AppServerSessionEvent;
use crate::backend_id::BackendId;
use crate::legacy_core::config::Config;
use crate::reactive::Task;
use codex_app_server_client::AppServerClient;
use codex_app_server_client::AppServerEvent;
use codex_app_server_client::AppServerRequestHandle;
use codex_app_server_client::CloudRequestHandle;
use codex_app_server_protocol::ServerNotification;
use color_eyre::Result;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::future::Future;
use std::task::Poll;
use tokio_util::task::AbortOnDropHandle;

/// A successful lookup carries the same configuration used to check Cloud policy.
type DiscoveredCloud = Box<(AppServerClient, Config)>;
type CloudDiscovery = futures::future::BoxFuture<'static, Option<DiscoveredCloud>>;

/// Retain the candidate and its credential check across input events.
pub(super) async fn next_discovered_cloud(
    loading: &mut Option<Task<Option<DiscoveredCloud>>>,
    candidate: &mut Option<DiscoveredCloud>,
    login: &mut Option<Task<bool>>,
    check: fn(CloudRequestHandle) -> Task<bool>,
) -> Option<(DiscoveredCloud, bool)> {
    if candidate.is_none() {
        *candidate = Task::take(loading).await?;
    }
    let (client, _) = candidate.as_deref()?;
    let valid = if let AppServerRequestHandle::Cloud(handle) = client.request_handle() {
        confirm_cloud_login(login, || check(handle.clone())).await
            && handle.model_catalog_is_current()
    } else {
        false
    };
    Some((candidate.take()?, valid))
}

/// Only trust a successful check delivered while this select arm is active.
pub(super) async fn confirm_cloud_login(
    pending: &mut Option<Task<bool>>,
    start: impl FnOnce() -> Task<bool>,
) -> bool {
    use futures::FutureExt;
    // Keep in-flight reads across keys, but discard a success buffered during a modal.
    if let Some(Some(false)) = Task::take(pending).now_or_never() {
        return false;
    }
    if pending.is_none() {
        // Let queued input win before starting another credential read.
        tokio::task::yield_now().await;
        *pending = Some(start());
    }
    Task::take(pending).await == Some(true)
}

/// Initial sessions can be used immediately. Optional Cloud discovery is polled alongside input.
pub(crate) struct InitialBackendSessions {
    pub(super) initial: AppServerSession,
    pub(super) others: Vec<AppServerSession>,
    // Daemon recovery revokes the old Cloud permit, so discovery must be repeatable.
    pub(crate) discover_cloud: Option<Box<dyn FnMut() -> CloudDiscovery>>,
    pub(super) check_cloud_login: fn(CloudRequestHandle) -> Task<bool>,
}

impl InitialBackendSessions {
    pub(crate) fn singleton(initial: AppServerSession) -> Self {
        Self {
            initial,
            others: Vec::new(),
            discover_cloud: None,
            check_cloud_login: |handle| {
                Task::spawn(async move { handle.preview_login_is_current().await })
            },
        }
    }
}

struct SessionEntry {
    // Stable, nonsecret name supplied by the registrar for this logical app-server.
    preference_key: Option<String>,
    session: AppServerSession,
    listening: bool,
    pending_events: VecDeque<AppServerSessionEvent>,
    side_startup: Vec<AppServerSessionEvent>,
}

/// A session's stable position in an append-only backend collection.
#[derive(Clone, Copy)]
pub(super) struct SessionSlot(usize);

pub(super) enum BackendUpdate {
    Event(BackendId, Option<AppServerSessionEvent>),
    Reconnected(BackendId, Result<Box<Reconnected>>),
}

pub(super) struct BackendSessions {
    entries: Vec<SessionEntry>,
    pub(super) settings: HashMap<BackendId, BackendSettings>,
    pub(super) background_reconnects: HashMap<BackendId, AbortOnDropHandle<Result<Reconnected>>>,
    pub(super) rediscover_cloud: bool,
    next_source: usize,
}

impl BackendSessions {
    pub(super) fn from_initial(initial: AppServerSession, others: Vec<AppServerSession>) -> Self {
        let mut sessions = Self::new(initial);
        for session in others {
            sessions.insert(session);
        }
        sessions
    }

    pub(super) fn new(session: AppServerSession) -> Self {
        let mut sessions = Self {
            entries: Vec::new(),
            settings: HashMap::new(),
            background_reconnects: HashMap::new(),
            rediscover_cloud: true,
            next_source: 0,
        };
        sessions.insert(session);
        sessions
    }

    pub(super) fn insert(&mut self, session: AppServerSession) {
        assert!(self.session(session.backend_id()).is_none());
        self.entries.push(SessionEntry {
            preference_key: None,
            session,
            listening: true,
            pending_events: VecDeque::new(),
            side_startup: Vec::new(),
        });
    }

    pub(super) fn session(&self, owner: BackendId) -> Option<&AppServerSession> {
        self.slot(owner).map(|slot| self.session_at(slot))
    }

    pub(super) fn slot(&self, owner: BackendId) -> Option<SessionSlot> {
        self.entries
            .iter()
            .position(|entry| entry.session.backend_id() == owner)
            .map(SessionSlot)
    }

    pub(super) fn session_at(&self, slot: SessionSlot) -> &AppServerSession {
        &self.entries[slot.0].session
    }

    pub(super) fn registered_slot(&self, owner: BackendId) -> SessionSlot {
        let Some(slot) = self.slot(owner) else {
            unreachable!("the selected backend is registered");
        };
        slot
    }

    pub(super) fn picker_views(&self) -> Vec<AppServerSession> {
        self.entries
            .iter()
            .filter(|entry| entry.listening)
            .map(|entry| entry.session.request_view())
            .collect()
    }

    pub(super) fn displayed_name(
        &self,
        slot: SessionSlot,
        target: &AppServerTarget,
    ) -> Option<String> {
        let slot = slot.0;
        self.entries[slot].listening.then(|| match (target, slot) {
            (AppServerTarget::Cloud, _) => "Cloud".to_string(),
            (_, 0) => "Local".to_string(),
            (_, index) => format!("Connection {}", index + 1),
        })
    }

    pub(super) fn set_preference_key(&mut self, owner: BackendId, key: &str) {
        let slot = self.registered_slot(owner);
        assert!(
            !key.is_empty()
                && key
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
        );
        assert!(
            self.entries
                .iter()
                .all(|entry| entry.preference_key.as_deref() != Some(key))
        );
        assert!(self.preference_key(slot).is_none());
        self.entries[slot.0].preference_key = Some(key.to_owned());
    }

    pub(super) fn preference_key(&self, slot: SessionSlot) -> Option<&str> {
        self.entries[slot.0].preference_key.as_deref()
    }

    pub(super) fn preferred_listening_backend(
        &self,
        preference: Option<&str>,
    ) -> Option<BackendId> {
        let mut listening = self.entries.iter().filter(|entry| entry.listening);
        let preferred = preference.and_then(|key| {
            listening
                .clone()
                .find(|entry| entry.preference_key.as_deref() == Some(key))
        });
        preferred
            .or_else(|| listening.next())
            .map(|entry| entry.session.backend_id())
    }

    /// Cycle through listening connections in registration order, excluding the current one.
    pub(super) fn next_listening_backend(&self, current: BackendId) -> Option<BackendId> {
        let index = self.slot(current)?.0;
        self.entries[index + 1..]
            .iter()
            .chain(&self.entries[..index])
            .find(|entry| entry.listening)
            .map(|entry| entry.session.backend_id())
    }

    pub(super) fn session_at_mut(&mut self, slot: SessionSlot) -> &mut AppServerSession {
        &mut self.entries[slot.0].session
    }

    pub(super) fn local_slot(&self) -> Option<SessionSlot> {
        self.entries
            .iter()
            .position(|entry| entry.listening && !entry.session.uses_remote_workspace())
            .map(SessionSlot)
    }

    pub(super) fn listening_slot(&self, owner: BackendId) -> Option<SessionSlot> {
        self.slot(owner)
            .filter(|slot| self.entries[slot.0].listening)
    }

    pub(super) fn is_listening(&self, owner: BackendId) -> bool {
        self.listening_slot(owner).is_some()
    }

    pub(super) fn accepts_requests(&self, slot: SessionSlot) -> bool {
        let entry = &self.entries[slot.0];
        // Selection can arrive before the event loop polls the disconnect.
        entry.listening
            && !matches!(entry.session.request_handle(), AppServerRequestHandle::Remote(handle) if handle.is_closed())
    }

    pub(super) fn stop_events(&mut self, slot: SessionSlot) {
        self.entries[slot.0].listening = false;
    }

    pub(super) fn replay_ready_side_startup(&mut self, app: &super::App) {
        let owner = app.selected_backend_id();
        let slot = self.registered_slot(owner);
        let entry = &mut self.entries[slot.0];
        entry.pending_events.extend(
            entry
                .side_startup
                .extract_if(.., |event| !app.defer_side_startup_notification(event)),
        );
    }

    pub(super) fn defer_side_startup(&mut self, event: AppServerSessionEvent) {
        if let Some(slot) = self.slot(event.backend_id) {
            self.entries[slot.0].side_startup.push(event);
        }
    }

    pub(super) fn resume_events(&mut self, owner: BackendId) {
        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|entry| entry.session.backend_id() == owner)
        {
            // Both foreground and background daemon recovery revoke the old Cloud permit.
            self.rediscover_cloud |= entry.session.network_policy.is_some();
            entry.listening = true;
            entry.pending_events.clear();
            entry.side_startup.clear();
        }
    }

    pub(super) async fn next_event(
        &mut self,
        request_owner: BackendId,
        paused_backend: Option<BackendId>,
    ) -> (BackendId, Option<AppServerSessionEvent>) {
        std::future::poll_fn(|cx| {
            for offset in 0..self.entries.len() {
                let index = (self.next_source + offset) % self.entries.len();
                let entry = &mut self.entries[index];
                let owner = entry.session.backend_id();
                if !entry.listening || paused_backend == Some(owner) {
                    continue;
                }
                let event = if owner == request_owner
                    && let Some(event) = entry.pending_events.pop_front()
                {
                    Some(event)
                } else {
                    // Both transports have cancellation-safe event queues.
                    let Poll::Ready(event) = std::pin::pin!(entry.session.next_event()).poll(cx)
                    else {
                        continue;
                    };
                    event
                };
                let event = match event {
                    Some(event)
                        if owner != request_owner
                            && matches!(&event.event, AppServerEvent::ServerRequest(request) if !matches!(request.as_ref(), codex_app_server_protocol::ServerRequest::DynamicToolCall { .. })) =>
                    {
                        entry.pending_events.push_back(event);
                        cx.waker().wake_by_ref();
                        continue;
                    }
                    event => event,
                };
                if let Some(AppServerSessionEvent { event: AppServerEvent::ServerNotification(notification), .. }) = &event
                    && let ServerNotification::ServerRequestResolved(resolved) = notification.as_ref()
                {
                    entry.pending_events.retain(|pending| !matches!(
                        &pending.event, AppServerEvent::ServerRequest(request) if request.id() == &resolved.request_id
                    ));
                }
                if event
                    .as_ref()
                    .is_none_or(|event| matches!(event.event, AppServerEvent::Disconnected { .. }))
                {
                    entry.pending_events.clear();
                }
                entry.listening = event.is_some();
                self.next_source = (index + 1) % self.entries.len();
                return Poll::Ready((owner, event));
            }
            Poll::Pending
        })
        .await
    }

    pub(super) async fn next_update(
        &mut self,
        request_owner: BackendId,
        paused_backend: Option<BackendId>,
    ) -> BackendUpdate {
        // Attempts live in the backend collection, so losing a select race only drops this poll.
        std::future::poll_fn(|cx| {
            for (&owner, future) in &mut self.background_reconnects {
                if let Poll::Ready(result) = std::pin::Pin::new(future).poll(cx) {
                    let result = result.unwrap_or_else(|error| Err(error.into()));
                    self.background_reconnects.remove(&owner);
                    return Poll::Ready(BackendUpdate::Reconnected(owner, result.map(Box::new)));
                }
            }
            std::pin::pin!(self.next_event(request_owner, paused_backend))
                .poll(cx)
                .map(|(owner, event)| BackendUpdate::Event(owner, event))
        })
        .await
    }

    pub(super) async fn shutdown(self) -> std::io::Result<()> {
        let mut first_error = None;
        for entry in self.entries {
            if let Err(error) = entry.session.shutdown().await {
                first_error.get_or_insert(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }
}
