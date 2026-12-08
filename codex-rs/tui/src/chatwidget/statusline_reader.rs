//! Refresh the displayed thread’s statusline when its input changes or a timer comes due.

mod resource;

use self::resource::Failure;
use self::resource::ReadIssue;
use self::resource::decode_tree;
use super::ChatWidget;
use crate::app_event::AppEvent;
use crate::app_event_sender::AppEventSender;
use crate::app_server_session::AppServerSession;
use crate::backend_id::BackendId;
use crate::legacy_core::config::Config;
use crate::statusline_metrics::StatuslineMetrics;
use crate::statusline_provider::LOOKUP_TIMEOUT;
use crate::statusline_provider::ProviderId;
use crate::statusline_provider::ProviderLookupError;
use crate::statusline_provider::ProviderSelection;
use crate::statusline_provider::ResolvedStatuslineProvider;
use crate::statusline_provider::StatuslineProvider;
use crate::ui_tree::UiNode;
use crate::ui_tree::UiTree;
use codex_app_server_client::TypedRequestError;
use codex_config::types::StatusLineProviderId;
use codex_config::types::StatusLineSelection;
use codex_protocol::ThreadId;
use codex_utils_path_uri::PathUri;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::Instant;
use tokio::time::sleep_until;
use tokio::time::timeout_at;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const INPUT_DEBOUNCE: Duration = Duration::from_millis(/*millis*/ 300);
const REFRESH_INTERVAL: Duration = Duration::from_secs(/*secs*/ 1);
const READ_TIMEOUT: Duration = Duration::from_secs(/*secs*/ 5);
const RETRY_DELAYS: [Duration; 2] = [
    Duration::from_secs(/*secs*/ 1),
    Duration::from_secs(/*secs*/ 2),
];

#[derive(Clone)]
struct Snapshot {
    input: Arc<Value>,
    changed_at: Instant,
}

pub(super) struct ActiveStatuslineRead {
    token: Uuid,
    thread: Option<ThreadId>,
    selection: ProviderId,
    provider_from_picker: Option<StatuslineProvider>,
    host_cwd: PathUri,
    startup: watch::Sender<()>,
    snapshots: watch::Sender<Option<Snapshot>>,
    cancel: CancellationToken,
}

impl Drop for ActiveStatuslineRead {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

#[derive(Debug)]
pub(crate) struct StatuslineReadEvent {
    token: Uuid,
    step: ReadStep,
}

#[derive(derive_more::Debug)]
enum ReadStep {
    Start(watch::Receiver<()>),
    #[debug("Finished(..)")]
    Finished(BackendId, Result<UiTree, Failure>),
}

impl StatuslineReadEvent {
    fn send(sender: &AppEventSender, token: Uuid, step: ReadStep) {
        sender.send(AppEvent::StatuslineRead(Self { token, step }));
    }
}

impl ChatWidget {
    pub(crate) fn selected_statusline_provider(&self) -> Option<&StatusLineProviderId> {
        if !self.app_event_tx.view_focused()
            || self.statusline_disconnected
            || self.read_only_history
            || self
                .app_event_tx
                .voice_only
                .load(std::sync::atomic::Ordering::Relaxed)
            || !self.custom_statusline_enabled()
        {
            return None;
        }
        self.configured_statusline_provider()
    }

    pub(crate) fn configured_statusline_provider(&self) -> Option<&StatusLineProviderId> {
        match self.local_settings.tui.status_line_provider.as_deref()? {
            StatusLineSelection::Builtin(_) => None,
            StatusLineSelection::Mcp(id) => Some(id),
        }
    }

    pub(crate) fn reselect_statusline_provider(
        &mut self,
        provider_from_picker: Option<StatuslineProvider>,
    ) {
        self.statusline_read = None;
        if let Some(selection) = self.selected_statusline_provider() {
            self.initialize_statusline_reader(selection.into(), provider_from_picker);
        }
        self.refresh_status_line();
    }

    pub(super) fn refresh_provider_footer(&mut self) -> bool {
        let Some(selection) = self.selected_statusline_provider() else {
            self.statusline_read = None;
            // Captured panes keep the last custom footer without running its reader.
            return !self.app_event_tx.view_focused()
                && self.custom_statusline_enabled()
                && self.configured_statusline_provider().is_some();
        };
        if self
            .statusline_read
            .as_ref()
            .is_some_and(|read| read.is_current(self))
        {
            return true;
        }
        let selection = ProviderId::from(selection);
        // An explicit choice may precede the first thread ID for this widget.
        let provider_from_picker = self
            .statusline_read
            .as_mut()
            .filter(|read| read.thread.is_none() && read.selection == selection)
            .and_then(|read| read.provider_from_picker.take());
        self.initialize_statusline_reader(selection, provider_from_picker);
        true
    }

    fn initialize_statusline_reader(
        &mut self,
        selection: ProviderId,
        provider_from_picker: Option<StatuslineProvider>,
    ) {
        let token = Uuid::new_v4();
        let (startup, ready) = watch::channel(());
        let provider_from_picker = provider_from_picker.filter(|provider| provider.id == selection);
        self.statusline_read = Some(ActiveStatuslineRead {
            token,
            thread: self.thread_id,
            selection,
            provider_from_picker,
            host_cwd: self.session_cwd().clone(),
            startup,
            snapshots: watch::channel(None).0,
            cancel: CancellationToken::new(),
        });
        self.bottom_pane.set_status_line_enabled(/*enabled*/ true);
        self.set_status_line(Some(
            UiTree(Some(UiNode::String("Initializing status line…".into()))).into(),
        ));
        if self.thread_id.is_some() {
            StatuslineReadEvent::send(&self.app_event_tx, token, ReadStep::Start(ready));
        }
    }

    pub(crate) async fn recheck_statusline_input(&self, owner: &AppServerSession) {
        let Some(reader) = self.statusline_read.as_ref().filter(|reader| {
            reader.thread.is_some() && !reader.cancel.is_cancelled() && reader.is_current(self)
        }) else {
            return;
        };
        let input = self
            .provider_statusline_state(owner)
            .await
            .and_then(|state| serde_json::to_value(state).ok());
        reader.snapshots.send_if_modified(|snapshot| {
            if snapshot.as_ref().map(|snapshot| snapshot.input.as_ref()) == input.as_ref() {
                return false;
            }
            *snapshot = input.map(|input| Snapshot {
                input: Arc::new(input),
                changed_at: Instant::now(),
            });
            true
        });
    }

    pub(super) fn provider_needs_snapshot(&self) -> bool {
        if self
            .statusline_read
            .as_ref()
            .is_some_and(|read| read.cancel.is_cancelled() && read.is_current(self))
        {
            return false;
        }
        self.selected_statusline_provider().is_some()
    }

    pub(crate) async fn handle_statusline_read(
        &mut self,
        event: StatuslineReadEvent,
        owner: &AppServerSession,
        metrics: &StatuslineMetrics,
        config: &Config,
    ) {
        let Some(footer) = self
            .statusline_read
            .as_ref()
            .filter(|read| read.token == event.token)
        else {
            return;
        };
        if !footer.is_current(self) {
            self.refresh_status_line();
            return;
        }
        match event.step {
            ReadStep::Start(ready) => {
                self.recheck_statusline_input(owner).await;
                metrics.record(config, "codex.statusline.provider_started", &[]);
                footer.start(owner, &self.app_event_tx, ready);
            }
            ReadStep::Finished(backend, result) => {
                if backend != owner.backend_id() {
                    return;
                }
                let tree = match result {
                    Ok(tree) => tree,
                    Err(failure) => {
                        metrics.record(
                            config,
                            "codex.statusline.provider_failed",
                            &[("kind", failure.metric_kind())],
                        );
                        footer.cancel.cancel();
                        tracing::warn!(?failure, "Status line provider stopped");
                        let message = match failure {
                            Failure::LookupTimedOut | Failure::Read(ReadIssue::TimedOut) => {
                                "Status line timed out"
                            }
                            Failure::LookupUnavailable => "Status line unavailable",
                            Failure::Snapshot | Failure::Read(_) => "Status line failed",
                        };
                        UiTree(Some(UiNode::String(format!("{message} · /statusline"))))
                    }
                };
                self.set_status_line(Some(tree.into()));
            }
        }
    }
}

impl ActiveStatuslineRead {
    fn is_current(&self, chat: &ChatWidget) -> bool {
        self.thread == chat.thread_id
            && chat.selected_statusline_provider().is_some_and(|id| {
                self.selection.server.as_str() == id.server
                    && self.selection.tool.as_str() == id.tool
            })
            && &self.host_cwd == chat.session_cwd()
    }

    pub(super) fn server_ready(&self, server: &str) {
        if self.selection.server.as_str() == server {
            self.startup.send_replace(());
        }
    }

    fn start(
        &self,
        owner: &AppServerSession,
        events: &AppEventSender,
        mut ready: watch::Receiver<()>,
    ) {
        let Some(thread) = self.thread else { return };
        let id = self.selection.clone();
        let provider_from_picker = self.provider_from_picker.clone();
        let token = self.token;
        let events = events.clone();
        let client = owner.request_handle();
        let backend = owner.backend_id();
        let cwd = self.host_cwd.clone();
        let mut snapshots = self.snapshots.subscribe();
        let cancel = self.cancel.clone();
        tokio::spawn(async move {
            let result: Option<Result<(), Failure>> = cancel
                .run_until_cancelled(async {
                    let deadline = Instant::now() + LOOKUP_TIMEOUT;
                    let provider = loop {
                        let choice = provider_from_picker
                            .as_ref()
                            .map_or(ProviderSelection::Saved(&id), ProviderSelection::Discovered);
                        match ResolvedStatuslineProvider::lookup(
                            &client, thread, &cwd, choice, deadline,
                        )
                        .await
                        {
                            Ok(Some(provider)) => break provider,
                            Err(ProviderLookupError::TimedOut) => {
                                return Err(Failure::LookupTimedOut);
                            }
                            Ok(None) | Err(ProviderLookupError::Request(_)) => {}
                        }
                        // A cold catalog can arrive before this server finishes starting.
                        if !matches!(timeout_at(deadline, ready.changed()).await, Ok(Ok(())))
                            || Instant::now() >= deadline
                        {
                            return Err(Failure::LookupUnavailable);
                        }
                    };
                    let mut last_read: Option<(Arc<Value>, Instant)> = None;
                    loop {
                        let mut input = loop {
                            let latest = snapshots.borrow_and_update().clone().ok_or(Failure::Snapshot)?;
                            let Some((last_input, completed_at)) = &last_read else {
                                break latest.input;
                            };
                            let refresh_at = *completed_at + REFRESH_INTERVAL;
                            let due = if last_input == &latest.input {
                                refresh_at
                            } else {
                                // Continuous state changes must not postpone the periodic read.
                                refresh_at.min(latest.changed_at + INPUT_DEBOUNCE)
                            };
                            if Instant::now() >= due {
                                break latest.input;
                            }
                            tokio::select! {
                                () = sleep_until(due) => {}
                                result = snapshots.changed() => result.map_err(|_| Failure::Snapshot)?,
                            }
                        };
                        let mut retry_delays = RETRY_DELAYS.into_iter();
                        loop {
                            let started_at = Instant::now();
                            let deadline = started_at + READ_TIMEOUT;
                            let mut read = std::pin::pin!(provider.read((*input).clone()));
                            let result = timeout_at(deadline, read.as_mut()).await;
                            let read_pending = result.is_err();
                            // A ready reply can win the final poll of timeout_at after the deadline.
                            let response = match result {
                                Ok(response) if Instant::now() < deadline => {
                                    response.map_err(ReadIssue::from)
                                }
                                Ok(Err(TypedRequestError::Transport { .. })) => Err(ReadIssue::Transport),
                                Ok(_) | Err(_) => Err(ReadIssue::TimedOut),
                            };
                            match response.and_then(|response| {
                                decode_tree(&provider.provider().uri, &response.contents)
                            }) {
                                Ok(tree) => {
                                    last_read = Some((input, Instant::now()));
                                    StatuslineReadEvent::send(
                                        &events,
                                        token,
                                        ReadStep::Finished(backend, Ok(tree)),
                                    );
                                    break;
                                }
                                Err(issue @ (ReadIssue::TimedOut | ReadIssue::Rejected(_))) => {
                                    let retry_at = Instant::now() + retry_delays.next().ok_or(issue)?;
                                    // The TUI cannot cancel the server's read. Retry only once it
                                    // has returned, and discard any reply received after the deadline.
                                    if read_pending {
                                        match timeout_at(retry_at, read).await {
                                            Ok(Err(TypedRequestError::Transport { .. })) => {
                                                return Err(ReadIssue::Transport.into());
                                            }
                                            Ok(_) => {}
                                            Err(_) => return Err(ReadIssue::TimedOut.into()),
                                        }
                                    }
                                    sleep_until(retry_at).await;
                                    input = snapshots.borrow().as_ref().ok_or(Failure::Snapshot)?.input.clone();
                                }
                                Err(issue) => return Err(issue.into()),
                            }
                        }
                    }
                })
                .await;
            if let Some(Err(failure)) = result {
                StatuslineReadEvent::send(
                    &events,
                    token,
                    ReadStep::Finished(backend, Err(failure)),
                );
            }
        });
    }
}

#[cfg(test)]
#[path = "statusline_reader_tests.rs"]
mod tests;
