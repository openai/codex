//! Adapts native Cloud requests, the foreground reply stream and subscribed background threads.
//! A replacement becomes active only after its native attachment opens successfully.
//! Loaded-thread queries report reply attachments, not retained resume metadata.

mod account_plugins;
use account_plugins::AccountPluginCatalog;
mod auth;
mod cloud_project;
mod events;
mod idle;
mod model_defaults;
mod parked;
mod preview;
pub(crate) use preview::read_file;
pub(crate) use preview::read_preview;
pub(crate) use preview::read_reference_turns;
mod realtime;
mod realtime_closes;
mod requests;
pub(crate) use requests::list_turns;
pub(crate) use requests::selected_builtin_skills;
pub(crate) use requests::use_paginated_history;
mod thread_title;
mod visible;

use crate::AppServerClient;
use crate::AppServerEvent;
use crate::CLOUD_RECOVERY_NETWORK_BLOCKED;
use crate::CloudClient;
use crate::CloudOperation;
use crate::RequestResult;
use crate::cloud::CloudStreamLosses;
use codex_app_server_protocol as protocol;
use codex_cloud_client as cloud;
use color_eyre::eyre::Result;
use color_eyre::eyre::bail;

use color_eyre::eyre::eyre;
use futures::FutureExt;
use futures::StreamExt;
use futures::stream::BoxStream;
use serde_json::Value;
use std::io;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::time::timeout_at;

pub(crate) use auth::CloudPluginCatalog;
pub use auth::connect_cli;
pub use auth::validate_cli_config;
pub use cloud_project::project_from_local_cwd;
pub(super) use thread_title::CloudTitleClient;

type ReplyStream = BoxStream<'static, Result<cloud::Event, cloud::Error>>;
type OpenReplyStream = (ReplyStream, Option<cloud::Event>);

const REOPEN_CLOUD_THREAD: &str = "Cloud stream ended. Reopen the conversation to reconnect.";

/// Separate an immediate EOF from a quiet, successfully attached stream.
fn check_reply_stream(
    stream: &mut ReplyStream,
) -> Result<Option<cloud::Event>, Option<cloud::Error>> {
    match tokio::task::unconstrained(stream.next()).now_or_never() {
        Some(None) => Err(None),
        Some(Some(Err(error))) => Err(Some(error)),
        Some(Some(Ok(event))) => Ok(Some(event)),
        None => Ok(None),
    }
}

/// Rejected locally before an admission request can be sent.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct PreflightRejection(&'static str);

#[derive(Debug, thiserror::Error)]
#[error("Cloud stream is not connected. Reopen the conversation before sending.")]
struct MissingReplyAttachment;

/// Local rejection when a Cloud operation no longer belongs to the bound sign-in.
/// This carries no credentials and never enters the app-server wire envelope.
#[derive(Debug, thiserror::Error)]
#[error("{}", idle::SIGN_IN_AGAIN)]
pub struct CloudRecoverySignInChanged;

struct Attachment {
    turn: Option<RunningTurn>,
    settings_changed_at: Option<tokio::time::Instant>,
    identified: Vec<oneshot::Sender<String>>,
    thread_id: String,
    stream: ReplyStream,
}

/// A retained turn may have only an active-thread status until its first frame.
#[derive(Clone, PartialEq, Eq)]
struct RunningTurn {
    turn_id: Option<String>,
}

impl RunningTurn {
    fn matches(&self, id: &str) -> bool {
        self.turn_id.as_deref().is_none_or(|current| current == id)
    }
}

enum RestoredTurn {
    Running(String),
    Completed(String),
}

#[derive(Default)]
struct Replies {
    stopping: tokio::sync::watch::Sender<bool>,
    plugin_catalog: Option<Arc<CloudPluginCatalog>>,
    visible: tokio::sync::watch::Sender<std::collections::HashSet<String>>,
    settings_read_at: Option<tokio::time::Instant>,
    catching_up: bool,
    restored_turn: Option<RestoredTurn>,
    probe_suspended: bool,
    idle: Option<idle::Recovery>,
    active: Option<Attachment>,
    active_reservation: std::sync::Weak<()>,
    reserved_frames: Vec<cloud::Event>,
    // Dropping the attachment's refresh signal also cancels its metadata read.
    refresh: Option<(oneshot::Receiver<()>, oneshot::Sender<()>)>,
    // An activation snapshot cannot override a newer transcript event.
    turn_revision: u64,
    // Track terminal IDs only while an admission receipt is outstanding.
    admission_completions: Option<std::collections::HashSet<String>>,
    parked: std::collections::VecDeque<parked::Reply>,
    poll_parked_first: bool,
    attached: Arc<AtomicBool>,
    generation: u64,
    stream_losses: CloudStreamLosses,
    voice: Option<mpsc::UnboundedSender<realtime::Command>>,
    voice_closes: Arc<realtime_closes::Closes>,
    // Keep the last observed status through EOF until this conversation is unloaded.
    latest_status: Option<(String, cloud::ThreadStatus)>,
}

impl Replies {
    fn set_active(&mut self, active: Option<Attachment>) {
        self.refresh = None;
        self.restored_turn = None;
        self.probe_suspended = false;
        if active.is_some() {
            self.generation = self.generation.wrapping_add(1);
        }
        self.catching_up = false;
        self.turn_revision = 0;
        self.active_reservation = Default::default();
        self.reserved_frames.clear();
        self.active = active;
        self.attached
            .store(self.active.is_some(), Ordering::Relaxed);
    }

    async fn next_event(&mut self, output: &mpsc::UnboundedSender<AppServerEvent>) {
        if self.parked.is_empty() {
            return self.next_foreground_event(output).await;
        }
        // A selection can cancel this poll. All streams and pending opens remain in the worker.
        std::future::poll_fn(|cx| {
            if self.poll_parked_first && self.poll_parked(cx, output).is_ready() {
                self.poll_parked_first = false;
                return std::task::Poll::Ready(());
            }
            let foreground = std::pin::pin!(self.next_foreground_event(output)).poll(cx);
            if foreground.is_ready() {
                self.poll_parked_first = true;
                return foreground;
            }
            if !self.poll_parked_first {
                return self.poll_parked(cx, output);
            }
            std::task::Poll::Pending
        })
        .await
    }

    async fn next_foreground_event(&mut self, output: &mpsc::UnboundedSender<AppServerEvent>) {
        if let Some(recovery) = &mut self.idle
            && let Some((root, _, open)) = &mut recovery.held
        {
            let opened = open.await;
            let root = std::mem::take(root);
            recovery.held = None;
            if let Some(mut opened) = opened {
                if let Err(reason) = recovery.check_permit() {
                    let _ = opened.ack.send(Err(io::Error::other(reason)));
                    return;
                }
                if let Err(error) = check_prepared_stream(&mut opened.stream, opened.first.as_ref())
                {
                    let _ = opened
                        .ack
                        .send(Err(idle::reply_stream_error(error.as_ref())));
                    return;
                }
                // Commit through the acknowledgement. If the caller timed out
                // and closed it first, leave the stream held and drop it here.
                if opened.ack.send(Ok(())).is_err() {
                    return;
                }
                recovery.installed = Some(tokio::time::Instant::now());
                recovery.observed_idle = None;
                self.stream_losses.supersede(&root);
                self.install(
                    &root,
                    opened.stream,
                    opened.first,
                    opened.restored_turn_id,
                    output,
                );
                self.catching_up = self.active.is_some();
            }
        } else {
            self.forward_next(output).await;
        }
    }

    fn replay_reserved_frames(&mut self, output: &mpsc::UnboundedSender<AppServerEvent>) {
        for event in std::mem::take(&mut self.reserved_frames) {
            self.forward_active(event, output);
        }
    }

    async fn forward_next(&mut self, output: &mpsc::UnboundedSender<AppServerEvent>) {
        if self.active.is_none()
            && let Some(recovery) = &mut self.idle
            && let Some((root, open)) = &mut recovery.pending
        {
            let opened = open.await;
            let root = Arc::clone(root);
            recovery.pending = None;
            match opened.and_then(|attachment| {
                recovery.login.permit.check().map_err(|_| None)?;
                Ok(attachment)
            }) {
                Ok((stream, first)) => {
                    recovery.installed = Some(tokio::time::Instant::now());
                    // A same-thread Attach can stay quiet. Keep the last observation until an
                    // event or a dispatched mutation changes recovery eligibility.
                    self.install(&root, stream, first, /*restored_turn_id*/ None, output);
                    if let Some(recovery) = &self.idle
                        && recovery.observed_idle != Some(false)
                    {
                        recovery.notify_connected(&root, output);
                    }
                }
                Err(reason) => {
                    recovery
                        .state
                        .send_replace(crate::cloud::IdleReconnect::Inactive);
                    self.report_loss(&root, reason, output);
                }
            }
            return;
        }
        let reserved = self.active_reservation.strong_count() != 0;
        if !reserved {
            self.replay_reserved_frames(output);
        }
        let Some(active) = &mut self.active else {
            return std::future::pending().await;
        };
        // Inventory belongs to the whole account. Only hold view updates for replay.
        if reserved {
            let next = active.stream.next().await;
            match next {
                Some(Ok(event))
                    if event.thread_status_for(&active.thread_id).is_none()
                        && matches!(
                            event.inventory_change(),
                            Some(
                                cloud::InventoryChange::Archived(_)
                                    | cloud::InventoryChange::Unarchived(_)
                                    | cloud::InventoryChange::Refresh
                            )
                        ) =>
                {
                    self.forward_active(event, output)
                }
                Some(Ok(event)) => {
                    self.reserved_frames.push(event);
                    // Give a busy stream priority over a stalled speculative snapshot.
                    if self.reserved_frames.len() >= 256 {
                        self.active_reservation = Default::default();
                    }
                }
                ended => {
                    active.stream = futures::stream::iter(ended).boxed();
                    // A write polls one ready frame. Make that the known disconnect.
                    self.replay_reserved_frames(output);
                    self.active_reservation = Default::default();
                }
            }
            return;
        }
        // Release queued input only after every immediately available event on
        // the installed stream. Forward one per poll so navigation can cancel.
        let completed = match &self.restored_turn {
            Some(RestoredTurn::Completed(id)) => Some(id),
            Some(RestoredTurn::Running(_)) | None => None,
        };
        let next = if completed.is_some() && self.probe_suspended && active.turn.is_some() {
            // Navigation should park the newer reply. Reconcile the older turn on promotion.
            active.stream.next().await
        } else if self.catching_up || completed.is_some() {
            let Some(next) = tokio::task::unconstrained(active.stream.next()).now_or_never() else {
                if let Some(turn) = completed.cloned() {
                    self.refresh_history(Some(&turn), output);
                    return;
                }
                self.catching_up = false;
                if let Some(recovery) = &self.idle {
                    let id = &active.thread_id;
                    recovery
                        .state
                        .send_replace(crate::cloud::IdleReconnect::CaughtUp(id.as_str().into()));
                    let _ = output.send(AppServerEvent::ThreadStreamReconnected(id.clone()));
                }
                return;
            };
            next
        } else if let Some((refresh, _)) = &mut self.refresh {
            tokio::select! {
                biased;
                next = active.stream.next() => next,
                result = refresh => {
                    self.refresh = None;
                    if result.is_ok() {
                        // All forwarded events precede this loss. The caller
                        // reconciles them against history on a held replacement.
                        self.refresh_history(/*turn_id*/ None, output);
                    }
                    return;
                }
            }
        } else {
            active.stream.next().await
        };
        match next {
            Some(Ok(event)) => {
                self.forward_active(event, output);
            }
            ended => {
                let id = active.thread_id.clone();
                let error = ended.and_then(Result::err);
                self.unload_voice(&id);
                if let Some(recovery) = &mut self.idle {
                    recovery
                        .state
                        .send_replace(crate::cloud::IdleReconnect::Inactive);
                    let stable = recovery
                        .installed
                        .is_none_or(|start| start.elapsed() >= std::time::Duration::from_secs(15));
                    if stable {
                        recovery.attempts = 0;
                    }
                    if recovery.observed_idle == Some(true)
                        && completed.is_none()
                        && stable
                        && idle::transient(error.as_ref())
                    {
                        recovery.offer(&id);
                    }
                }
                let reason = error
                    .as_ref()
                    .and_then(idle::blocked_recovery)
                    .or((!idle::transient(error.as_ref())).then_some(REOPEN_CLOUD_THREAD));
                // A startup that observes a retired attachment must be able to
                // drain its loss before submitting the initial prompt.
                self.report_loss_for_turn(&id, completed.map(String::as_str), reason, output);
                self.set_active(/*active*/ None);
            }
        }
    }

    fn refresh_history(
        &mut self,
        turn_id: Option<&str>,
        output: &mpsc::UnboundedSender<AppServerEvent>,
    ) {
        let Some(active) = self.active.take() else {
            return;
        };
        if let Some(recovery) = &mut self.idle {
            recovery.reset();
        }
        self.unload_voice(&active.thread_id);
        self.report_loss_for_turn(&active.thread_id, turn_id, /*reason*/ None, output);
        self.set_active(/*active*/ None);
    }

    fn report_loss(
        &self,
        id: &str,
        reason: Option<&str>,
        output: &mpsc::UnboundedSender<AppServerEvent>,
    ) {
        self.report_loss_for_turn(id, /*turn_id*/ None, reason, output);
    }

    fn report_loss_for_turn(
        &self,
        id: &str,
        turn_id: Option<&str>,
        reason: Option<&str>,
        output: &mpsc::UnboundedSender<AppServerEvent>,
    ) {
        self.stream_losses.record(id);
        let unsupported_login = self
            .idle
            .as_ref()
            .is_some_and(|recovery| !recovery.login.supports_recovery());
        let reason = reason.or(unsupported_login.then_some(REOPEN_CLOUD_THREAD));
        let mut error = cloud_error(id, reason.unwrap_or(REOPEN_CLOUD_THREAD));
        error.will_retry = reason.is_none();
        if let Some(turn_id) = turn_id {
            turn_id.clone_into(&mut error.turn_id);
        }
        let _ = output.send(AppServerEvent::ThreadStreamDisconnected(Box::new(error)));
    }

    async fn while_listening<T>(
        &mut self,
        future: impl Future<Output = T>,
        output: &mpsc::UnboundedSender<AppServerEvent>,
    ) -> T {
        tokio::pin!(future);
        loop {
            tokio::select! {
                biased;
                result = &mut future => return result,
                () = self.next_event(output) => {}
            }
        }
    }

    async fn replace(
        &mut self,
        id: &str,
        open: impl Future<Output = Result<ReplyStream, cloud::Error>>,
        output: &mpsc::UnboundedSender<AppServerEvent>,
    ) -> Result<()> {
        if let Some(reply) = self
            .parked
            .iter_mut()
            .find(|reply| reply.attachment.thread_id == id)
        {
            reply.check_connected()?;
            self.promote_parked(id, output);
            return Ok(());
        }
        if let Some(opened) = self.open_attachment(id, open, output).await? {
            self.install_replacement(id, opened, output);
        }
        Ok(())
    }

    async fn open_attachment(
        &mut self,
        id: &str,
        open: impl Future<Output = Result<ReplyStream, cloud::Error>>,
        output: &mpsc::UnboundedSender<AppServerEvent>,
    ) -> Result<Option<OpenReplyStream>> {
        if self.admit_turn(id, output).is_ok() {
            return Ok(None);
        }
        let mut stream = self.while_listening(open, output).await?;
        let first = check_reply_stream(&mut stream).map_err(activation_stream_error)?;
        Ok(Some((stream, first)))
    }

    fn install_replacement(
        &mut self,
        id: &str,
        (stream, first): OpenReplyStream,
        output: &mpsc::UnboundedSender<AppServerEvent>,
    ) {
        self.prepare_replacement(id, output);
        self.install(id, stream, first, /*restored_turn_id*/ None, output);
    }

    fn prepare_replacement(&mut self, id: &str, output: &mpsc::UnboundedSender<AppServerEvent>) {
        let checking = self.poll_outgoing_turn(output);
        if let Some(idle) = &mut self.idle {
            idle.reset();
        }
        self.stream_losses.supersede(id);
        self.park_outgoing(checking);
        if let Some(idle) = self.active.take() {
            self.unload_voice(&idle.thread_id);
            if idle.thread_id != id {
                self.notify_released(idle.thread_id, output);
            }
        }
        self.latest_status = None;
    }

    fn install(
        &mut self,
        id: &str,
        stream: ReplyStream,
        first_event: Option<cloud::Event>,
        restored_turn_id: Option<String>,
        output: &mpsc::UnboundedSender<AppServerEvent>,
    ) {
        self.set_active(Some(Attachment {
            turn: restored_turn_id.as_ref().map(|id| RunningTurn {
                turn_id: Some(id.clone()),
            }),
            // A new stream may have missed updates between the settings read and Attach.
            // Require a settings read under observation before using its cached settings.
            settings_changed_at: Some(tokio::time::Instant::now()),
            identified: Vec::new(),
            thread_id: id.to_owned(),
            stream,
        }));
        // Attach is live-only. Close the previous native stream before forwarding
        // events from the replacement stream.
        self.voice_closes.native(
            output,
            id.into(),
            cloud::VoiceEvent::Closed {
                reason: Some("transport_closed".into()),
            },
        );
        self.restored_turn = restored_turn_id.map(RestoredTurn::Running);
        if let Some(event) = first_event {
            self.forward_active(event, output);
        }
    }

    fn thread_status(&self, id: &str) -> Option<&cloud::ThreadStatus> {
        self.latest_status
            .as_ref()
            .filter(|(thread_id, _)| thread_id == id)
            .map(|(_, status)| status)
    }

    fn unload_voice(&self, id: &str) {
        if let Some(voice) = &self.voice {
            let _ = voice.send(realtime::Command::Unload(id.to_owned()));
        }
    }

    fn detach(&mut self, id: &str) {
        self.unload_voice(id);
        if let Some(idle) = &mut self.idle
            && (idle.held.as_ref().is_some_and(|(root, _, _)| root == id)
                || idle
                    .pending
                    .as_ref()
                    .is_some_and(|(root, _)| root.as_ref() == id)
                || self
                    .active
                    .as_ref()
                    .is_some_and(|active| active.thread_id == id))
        {
            idle.reset();
        }
        if self.thread_status(id).is_some() {
            self.latest_status = None;
        }
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.thread_id == id)
        {
            self.set_active(/*active*/ None);
        }
        self.parked.retain(|reply| reply.attachment.thread_id != id);
    }

    fn admit_turn(
        &mut self,
        id: &str,
        output: &mpsc::UnboundedSender<AppServerEvent>,
    ) -> Result<(), MissingReplyAttachment> {
        // A real write takes precedence over speculative rehydration.
        if self.active.as_ref().is_some_and(|a| a.thread_id == id) {
            self.active_reservation = Default::default();
        }
        // Notice a ready disconnect before sending. A continuous stream of events
        // must still allow commands to make progress.
        let _ = tokio::task::unconstrained(self.forward_next(output)).now_or_never();
        if self
            .active
            .as_ref()
            .is_none_or(|active| active.thread_id != id)
        {
            return Err(MissingReplyAttachment);
        }
        Ok(())
    }
}

fn activation_stream_error(_: Option<cloud::Error>) -> color_eyre::Report {
    eyre!("Cloud conversation activated but its stream did not connect. Reopen it before sending.")
}

/// Opens an app-server client backed by the authenticated native Cloud client.
fn start_worker(
    client: cloud::Client,
    plugins: CloudPluginCatalog,
    account: protocol::GetAccountResponse,
    title_client: Option<CloudTitleClient>,
    user_config_files: Vec<std::path::PathBuf>,
) -> AppServerClient {
    let login = Arc::clone(&plugins.login);
    let viewer = account
        .user_id
        .as_ref()
        .filter(|user| !user.trim().is_empty())
        .map(|user| (user.clone(), login.account.clone()));
    let (app_client, commands, output) = CloudClient::channel_with_native(
        /*capacity*/ 32,
        Some(client.clone()),
        viewer,
        title_client,
        Some(plugins),
    );
    let client = Arc::new(client);
    let mut requests = requests::Requests {
        client: Arc::clone(&client),
        account,
        user_config_files,
        loaded: None,
        warned_partial_history: None,
    };
    let handle = app_client.request_handle();
    let mut replies = Replies {
        plugin_catalog: handle.plugin_catalog,
        attached: handle.attached,
        visible: handle.visible.unwrap_or_default(),
        idle: Some(idle::Recovery::new(handle.reconnect, client, login)),
        stream_losses: app_client.stream_losses.clone(),
        stopping: app_client.stopping.clone(),
        ..Default::default()
    };
    tokio::spawn(async move {
        run_worker(commands, &mut requests, &mut replies, &output).await;
    });
    AppServerClient::Cloud(app_client)
}

async fn run_worker(
    commands: mpsc::Receiver<crate::CloudCommand>,
    requests: &mut requests::Requests,
    replies: &mut Replies,
    output: &mpsc::UnboundedSender<AppServerEvent>,
) {
    run_worker_with_prepared(commands, requests, replies, output, /*prepared*/ None).await;
}

// Only work scoped to another task can pass an archive. Never let a later request
// for a queued task jump ahead of its own earlier command.
fn command_thread(operation: &CloudOperation) -> Option<String> {
    use protocol::ClientRequest as Request;
    match operation {
        CloudOperation::Request(request) => match request.as_ref() {
            Request::ThreadTurnsList { params, .. } => Some(params.thread_id.clone()),
            Request::ThreadItemsList { params, .. } => Some(params.thread_id.clone()),
            _ => match request.serialization_scope()? {
                protocol::ClientRequestSerializationScope::Thread { thread_id } => Some(thread_id),
                _ => None,
            },
        },
        CloudOperation::PrepareVisibleThread { params, .. }
        | CloudOperation::PrepareThreadResume { params, .. } => Some(params.thread_id.clone()),
        CloudOperation::SelectLoadedThread(id)
        | CloudOperation::ForkThread { thread_id: id, .. }
        | CloudOperation::ProbeRestoredTurn { thread_id: id, .. }
        | CloudOperation::ResumeDisconnectedThread { thread_id: id, .. }
        | CloudOperation::UnsubscribeIfIdle { thread_id: id, .. } => Some(id.clone()),
        CloudOperation::SubmitUserMessage(params) => Some(params.thread_id.clone()),
        CloudOperation::ThreadNameSaved(params) => Some(params.thread_id.clone()),
        _ => None,
    }
}

async fn run_worker_with_prepared(
    mut commands: mpsc::Receiver<crate::CloudCommand>,
    requests: &mut requests::Requests,
    replies: &mut Replies,
    output: &mpsc::UnboundedSender<AppServerEvent>,
    mut prepared: Option<PreparedResume>,
) {
    let (voice, voice_commands) = mpsc::unbounded_channel();
    let (stop_voice, stopping_voice) = oneshot::channel();
    replies.voice = Some(voice);
    let mut voice_worker = tokio::spawn(realtime::run(
        Arc::clone(&requests.client),
        replies.plugin_catalog.clone(),
        voice_commands,
        stopping_voice,
        output.clone(),
        Arc::clone(&replies.voice_closes),
    ));
    let mut shutdown = None;
    let mut stopping = replies.stopping.subscribe();
    let mut draining = false;
    let mut visibility = replies.visible.subscribe();
    let mut previous = std::collections::HashSet::new();
    visibility.mark_changed();
    let mut preloads = visible::Preloads::default();
    let catalog = replies.plugin_catalog.clone();
    let mut interrupted = None;
    let mut waiting = std::collections::VecDeque::<crate::CloudCommand>::new();
    'worker: loop {
        let mut command = tokio::select! {
            _ = visibility.changed() => {
                let visible = visibility.borrow_and_update();
                preloads.retain(&visible);
                // A manual resume can predate its Attach. Invalidate that view as
                // soon as it becomes visible so selection has fresh settings.
                for stream in replies.active.iter().chain(replies.parked.iter().map(|reply| &reply.attachment)) {
                    let id = &stream.thread_id;
                    if visible.contains(id) && !previous.contains(id) && stream.settings_changed_at.is_some() && !preloads.contains(id) {
                        replies.notify_released(id.clone(), output);
                    }
                }
                previous.clone_from(&visible);
                continue;
            }
            result = preloads.next(), if interrupted.is_none() => {
                if let Some(commit) = result {
                    commit.install(requests, replies, output).await;
                }
                continue;
            }
            _ = output.closed() => break,
            () = replies.next_event(output) => continue,
            command = async {
                match waiting.pop_front() {
                    Some(command) => Some(command),
                    None => commands.recv().await,
                }
            } => match command { Some(command) => command, None => break },
            command = async {
                match &mut prepared {
                    Some(candidate) => candidate.history.recv().await,
                    None => std::future::pending().await,
                }
            }, if interrupted.is_none() => {
                let Some(candidate) = prepared.take() else {
                    continue;
                };
                prepared = advance_prepared_resume(candidate, command, requests, Some(replies), output).await;
                continue;
            }
        };
        if let CloudOperation::Request(request) = &command.operation
            && let protocol::ClientRequest::ThreadArchive { params, .. } = request.as_ref()
            && let Some(catalog) = &catalog
        {
            let verify = |by| Box::pin(timeout_at(by, catalog.bound_login_is_current()));
            let mut stale = interrupted.is_some();
            let (by, mut check) = interrupted.take().unwrap_or_else(|| {
                preloads.cancel(&params.thread_id);
                let by =
                    tokio::time::Instant::now() + std::time::Duration::from_secs(/*secs*/ 8);
                (by, verify(by))
            });
            loop {
                tokio::select! {
                    biased;
                    _ = output.closed() => break 'worker,
                    // Wake even at capacity. The queued Shutdown still orders earlier writes.
                    _ = stopping.wait_for(|stop| *stop) => {
                        draining = true;
                        prepared = None;
                        preloads = Default::default();
                        continue 'worker;
                    }
                    current = &mut check => {
                        if !matches!(current, Ok(true)) || tokio::time::Instant::now() >= by {
                            let _ = command.response.send(Err(io::Error::other(CloudRecoverySignInChanged)));
                            continue 'worker;
                        }
                        if !stale { break; }
                        // An intervening command can outlive the read. Finish that read
                        // before starting another, keeping the original dispatch deadline.
                        stale = false;
                        check = verify(by);
                    }
                    next = commands.recv(), if waiting.len() < commands.max_capacity() => {
                        let Some(next) = next else { break 'worker };
                        // Keep attachment, turn admission and lifecycle changes in FIFO order.
                        use protocol::ClientRequest as Request;
                        let allowed = matches!(&next.operation, CloudOperation::Request(r)
                            if matches!(r.as_ref(),
                                Request::TurnInterrupt { .. }
                                | Request::ThreadRealtimeStop { .. }
                                | Request::ThreadRead { .. }
                                | Request::ThreadItemsList { .. }
                                | Request::ThreadTurnsList { .. }
                            ));
                        let independent = allowed && command_thread(&next.operation).is_some_and(|id| {
                            id != params.thread_id && !waiting.iter().any(|prior| {
                                command_thread(&prior.operation).is_some_and(|other| other == id)
                            })
                        });
                        if independent {
                            interrupted = Some((by, check));
                            waiting.push_front(command);
                            command = next;
                            break;
                        }
                        waiting.push_back(next);
                    }
                    () = replies.next_event(output) => {}
                }
            }
        }
        let (is_thread_start, selects_attachment) = match &command.operation {
            CloudOperation::Request(request) => match request.as_ref() {
                protocol::ClientRequest::ThreadStart { .. } => (true, true),
                protocol::ClientRequest::ThreadResume { .. } => (false, true),
                _ => (false, false),
            },
            CloudOperation::StartThreadWithEnvironment { .. } => (true, true),
            CloudOperation::PrepareVisibleThread { .. }
            | CloudOperation::PrepareThreadResume { .. }
                if draining =>
            {
                continue;
            }
            CloudOperation::PrepareThreadResume { .. } if command.response.is_closed() => continue,
            CloudOperation::PrepareThreadResume { .. } => (false, true),
            _ => (false, false),
        };
        // A queued start that nobody owns must leave the existing recovery alone.
        if is_thread_start && command.response.is_closed() {
            continue;
        }
        // A picker miss can fall through to a fresh resume on the same pinned client.
        if (selects_attachment && !is_thread_start)
            || matches!(
                command.operation,
                CloudOperation::SelectLoadedThread(_) | CloudOperation::ForkThread { .. }
            )
        {
            let Some(allowed) = replies.authorize(requests, command.response, output).await else {
                continue;
            };
            command.response = allowed;
        }
        // A deliberate selection owns the next attachment, even if its handshake fails.
        let canceled = if selects_attachment {
            replies.settings_read_at = Some(tokio::time::Instant::now());
            let previous = prepared
                .take()
                .and_then(|candidate| candidate.canceled_recovery);
            replies
                .idle
                .as_mut()
                .and_then(idle::Recovery::cancel)
                .or(previous)
        } else {
            None
        };
        let request = match command.operation {
            CloudOperation::Shutdown => {
                shutdown = Some(command.response);
                break;
            }
            CloudOperation::Request(request) if realtime::handles(&request) => {
                let admission = match &*request {
                    protocol::ClientRequest::ThreadRealtimeStart { params, .. } => {
                        replies.admit_turn(&params.thread_id, output)
                    }
                    _ => Ok(()),
                };
                if let Some(voice) = &replies.voice {
                    let command = realtime::Command::Request(request, admission, command.response);
                    let _ = voice.send(command);
                }
                continue;
            }
            CloudOperation::PrepareVisibleThread { .. } => {
                preloads.start(requests, replies, prepared.as_ref(), command, output);
                continue;
            }
            CloudOperation::SelectLoadedThread(id) => {
                if prepared.is_some() || preloads.contains(&id) {
                    let _ = command.response.send(Ok(Ok(Value::Bool(false))));
                } else {
                    replies.select_loaded_thread(&id, requests, output, command.response);
                }
                continue;
            }
            CloudOperation::ForkThread {
                thread_id,
                last_turn_id,
            } => {
                let client = Arc::clone(&requests.client);
                let output = output.clone();
                let mut response = command.response;
                tokio::spawn(async move {
                    let result = tokio::select! {
                        biased;
                        _ = response.closed() => return,
                        _ = output.closed() => return,
                        result = client.fork_thread(&thread_id, last_turn_id) => result,
                    };
                    let result = result.map(Value::String).map_err(Into::into);
                    let _ = response.send(Ok(request_result(result)));
                });
                continue;
            }
            CloudOperation::ThreadNameSaved(params) => {
                preloads.cancel(&params.thread_id);
                replies.thread_name_saved(requests, params, output);
                let _ = command.response.send(Ok(Ok(Value::Null)));
                continue;
            }
            CloudOperation::UnsubscribeIfIdle {
                thread_id,
                identified,
            } => {
                if command.response.is_closed() {
                    continue;
                }
                let retained = replies.retain_for_navigation(&thread_id, output, identified);
                if replies
                    .active
                    .as_ref()
                    .is_none_or(|active| active.thread_id != thread_id)
                {
                    replies.park_loaded(
                        requests
                            .loaded
                            .take_if(|settings| settings.thread.id == thread_id),
                    );
                }
                let _ = command.response.send(Ok(Ok(Value::Bool(retained))));
                continue;
            }
            CloudOperation::Request(request) => {
                use protocol::ClientRequest as Request;
                match request.as_ref() {
                    Request::ThreadSetName { params, .. } => preloads.cancel(&params.thread_id),
                    Request::ThreadSectionMove { params, .. } => preloads.cancel(&params.thread_id),
                    Request::ThreadArchive { params, .. } if catalog.is_none() => {
                        preloads.cancel(&params.thread_id)
                    }
                    Request::ThreadUnsubscribe { params, .. } => preloads.cancel(&params.thread_id),
                    Request::ThreadResume { params, .. } => preloads.cancel(&params.thread_id),
                    _ => {}
                }
                Ok((*request, cloud::SubmissionMode::StartIfIdle, None))
            }
            CloudOperation::PrepareThreadResume {
                request_id,
                params,
                history,
            } => {
                preloads.cancel(&params.thread_id);
                prepared = tokio::select! {
                    _ = output.closed() => break,
                    candidate = prepare_thread_resume(
                        protocol::ClientRequest::ThreadResume { request_id, params: *params },
                        history, command.response, requests, replies, output,
                    ) => candidate,
                };
                if let Some(candidate) = &mut prepared {
                    candidate.canceled_recovery = canceled;
                } else if let Some(root) = canceled {
                    replies.report_loss(&root, /*reason*/ None, output);
                }
                continue;
            }
            CloudOperation::CommitPreparedResume => Err(eyre!(
                "Cloud resume commit requires its scoped history handle."
            )),
            CloudOperation::StartThreadWithEnvironment {
                request_id,
                params,
                environment,
            } => Ok((
                protocol::ClientRequest::ThreadStart {
                    request_id,
                    params: *params,
                },
                cloud::SubmissionMode::StartIfIdle,
                Some(environment),
            )),
            CloudOperation::SubmitUserMessage(params) => Ok((
                protocol::ClientRequest::TurnStart {
                    // Native admission is keyed by the caller's stable message ID.
                    request_id: protocol::RequestId::Integer(0),
                    params: *params,
                },
                cloud::SubmissionMode::Steer,
                None,
            )),
            CloudOperation::ProbeRestoredTurn {
                thread_id,
                cursor,
                timeout,
                refresh,
            } => {
                let Some(recovery) = replies.idle.as_ref().filter(|_| {
                    !replies.probe_suspended
                        && replies
                            .active
                            .as_ref()
                            .is_some_and(|active| active.thread_id == thread_id)
                }) else {
                    // A real loss or navigation owns recovery now.
                    let _ = command
                        .response
                        .send(Err(io::ErrorKind::ConnectionAborted.into()));
                    continue;
                };
                if command.response.is_closed() {
                    continue;
                }
                let (lifetime, retired) = oneshot::channel();
                replies.refresh = Some((refresh, lifetime));
                let client = Arc::clone(&requests.client);
                let login = Arc::clone(&recovery.login);
                let params = protocol::ThreadTurnsListParams {
                    thread_id,
                    defer_images: false,
                    cursor,
                    limit: Some(5),
                    sort_direction: Some(protocol::SortDirection::Desc),
                    items_view: Some(protocol::TurnItemsView::NotLoaded),
                };
                // A stalled header lookup must leave the worker free to interrupt a turn.
                tokio::spawn(async move {
                    let result = tokio::select! {
                        biased;
                        _ = command.response.closed() => return,
                        _ = retired => Err(io::ErrorKind::ConnectionAborted.into()),
                        page = read_recovery_history(&login, timeout, list_turns(&client, params)) => page,
                    };
                    let _ = command.response.send(result);
                });
                continue;
            }
            CloudOperation::ResumeDisconnectedThread {
                thread_id,
                require_history,
                timeout,
                dispatched,
                release,
            } => {
                preloads.cancel(&thread_id);
                if dispatched.send(()).is_err() {
                    continue;
                }
                // Retire canceled holds, but commit a ready handoff through its normal ACK.
                if replies
                    .idle
                    .as_ref()
                    .is_some_and(|recovery| recovery.held.is_some())
                {
                    let _ = replies.next_foreground_event(output).now_or_never();
                }
                if let Some(recovery) = &mut replies.idle
                    && let Some(cached) = requests
                        .loaded
                        .as_ref()
                        .filter(|settings| settings.thread.id == thread_id)
                    && replies.active.is_none()
                    && recovery.held.is_none()
                {
                    replies
                        .parked
                        .retain(|r| r.attachment.thread_id != thread_id);
                    // Start a fresh warning epoch before any recovery history is read.
                    requests.warned_partial_history = None;
                    recovery.start(
                        thread_id,
                        cached.clone(),
                        require_history,
                        timeout,
                        release,
                        command.response,
                    );
                } else {
                    let _ = command.response.send(Ok(Err(idle::recovery_error(
                        "This cloud conversation no longer has a reply attachment to restore.",
                    ))));
                }
                continue;
            }
            CloudOperation::Notify(_) => {
                Err(eyre!("Cloud client notifications are not supported yet."))
            }
            CloudOperation::Resolve { .. } | CloudOperation::Reject { .. } => Err(eyre!(
                "Answer this cloud approval in another client; TUI approval replies are not supported yet."
            )),
        };
        let result = match request {
            Ok((request, mode, environment)) => {
                let unloads = prepared.as_ref().is_some_and(|candidate| {
                    let id = match &request {
                        protocol::ClientRequest::ThreadArchive { params, .. } => &params.thread_id,
                        protocol::ClientRequest::ThreadUnsubscribe { params, .. } => {
                            &params.thread_id
                        }
                        _ => return false,
                    };
                    let loaded = requests.loaded.as_deref();
                    candidate.settings.thread.id == *id
                        || loaded.is_some_and(|loaded| loaded.thread.id == *id)
                });
                // Inventory and history reads have no conversation state to commit.
                let history_thread = match &request {
                    protocol::ClientRequest::ThreadTurnsList { params, .. } => {
                        Some(&params.thread_id)
                    }
                    protocol::ClientRequest::ThreadItemsList { params, .. } => {
                        Some(&params.thread_id)
                    }
                    _ => None,
                };
                let is_read = history_thread.is_some()
                    || matches!(&request, protocol::ClientRequest::ThreadList { .. });
                let login = history_thread.and_then(|id| replies.idle.as_ref()?.history_login(id));
                // When closure and the handshake are both ready, cancel before
                // the handshake can replace the active attachment.
                let result = tokio::select! {
                    biased;
                    _ = output.closed() => break,
                    _ = stopping.wait_for(|stop| *stop), if is_read && interrupted.is_some() => continue,
                    _ = command.response.closed(), if is_read || is_thread_start => {
                        if let Some(root) = canceled {
                            replies.report_loss(&root, /*reason*/ None, output);
                        }
                        continue;
                    }
                    result = async {
                        let read = handle_request(request, mode, environment, command.download, requests, replies, output);
                        match login {
                            Some((login, timeout)) => read_recovery_history(&login, timeout, read).await,
                            None => Ok(request_result(read.await)),
                        }
                    } => result,
                };
                if unloads
                    && matches!(result, Ok(Ok(_)))
                    && let Some(root) = prepared
                        .take()
                        .and_then(|candidate| candidate.canceled_recovery)
                    && requests.loaded.is_some()
                {
                    replies.report_loss(&root, /*reason*/ None, output);
                }
                result
            }
            Err(error) => Ok(request_result(Err(error))),
        };
        if !matches!(result, Ok(Ok(_)))
            && let Some(root) = canceled
        {
            replies.report_loss(&root, /*reason*/ None, output);
        }
        let _ = command.response.send(result);
    }
    replies.voice = None;
    let _ = stop_voice.send(());
    // Give the scoped stop a chance to reach Cloud, but never hold client shutdown
    // behind an unresponsive sideband (the caller has a five-second shutdown budget).
    if tokio::time::timeout(std::time::Duration::from_secs(1), &mut voice_worker)
        .await
        .is_err()
    {
        voice_worker.abort();
        let _ = voice_worker.await;
    }
    if let Some(response) = shutdown {
        let _ = response.send(Ok(Ok(Value::Null)));
    }
}

async fn read_recovery_history(
    login: &idle::Login,
    timeout: std::time::Duration,
    read: impl Future<Output = Result<Value>>,
) -> io::Result<crate::RequestResult> {
    let checked = login.permit.run(async {
        if !login.current().await {
            return Err(io::Error::other(CloudRecoverySignInChanged));
        }
        let result = read.await;
        if !login.current().await {
            return Err(io::Error::other(CloudRecoverySignInChanged));
        }
        if login.permit.check().is_err() {
            return Ok(request_result(Err(eyre!(CLOUD_RECOVERY_NETWORK_BLOCKED))));
        }
        if let Err(error) = &result
            && let Some(cause) = error.downcast_ref::<cloud::Error>()
        {
            return Err(idle::reply_stream_error(Some(cause)));
        }
        Ok(request_result(result))
    });
    match tokio::time::timeout(timeout, checked).await {
        Err(_) => Err(io::ErrorKind::TimedOut.into()),
        Ok(Err(_)) => Ok(request_result(Err(eyre!(CLOUD_RECOVERY_NETWORK_BLOCKED)))),
        Ok(Ok(result)) => result,
    }
}

pub(crate) fn request_result(result: Result<Value>) -> crate::RequestResult {
    result.map_err(|error| {
        if let Some(cloud::MutationError::ThreadArchived { thread_id }) = error.downcast_ref() {
            return protocol::JSONRPCErrorError {
                code: -32600,
                message: error.to_string(),
                data: Some(
                    serde_json::json!({"errorType": "thread_archived", "threadId": thread_id}),
                ),
            };
        }
        protocol::JSONRPCErrorError {
            code: if error
                .downcast_ref::<requests::UnsupportedOperation>()
                .is_some()
            {
                -32601
            } else if error.is::<PreflightRejection>() || error.is::<MissingReplyAttachment>() {
                -32602
            } else {
                -32000
            },
            message: error.to_string(),
            // This local rejection proves the worker never sent the request.
            data: error
                .is::<MissingReplyAttachment>()
                .then(|| serde_json::json!("missingReplyAttachment")),
        }
    })
}

struct PreparedResume {
    settings: Box<protocol::ThreadResumeResponse>,
    opened: Option<OpenReplyStream>,
    history: mpsc::Receiver<crate::CloudCommand>,
    generation: u64,
    // Dropping the candidate releases its parked stream, including on cancellation.
    reservation: Arc<()>,
    canceled_recovery: Option<Arc<str>>,
    warning: Option<AppServerEvent>,
}

const PREPARED_EVENT_LIMIT: usize = 8;

fn check_prepared_stream(
    stream: &mut ReplyStream,
    first: Option<&cloud::Event>,
) -> Result<(), Option<cloud::Error>> {
    let mut prefix = Vec::new();
    let mut result = Ok(());
    for _ in usize::from(first.is_some())..PREPARED_EVENT_LIMIT {
        match check_reply_stream(stream) {
            Ok(Some(event)) => prefix.push(Ok(event)),
            Ok(None) => break,
            Err(error) => {
                result = Err(error);
                break;
            }
        }
    }
    // A failed promotion still owes events to the parked thread. Preserve the
    // prefix, replacing the tail with EOF only if the probe found it terminal.
    if result.is_err() || !prefix.is_empty() {
        let tail = std::mem::replace(stream, futures::stream::empty().boxed());
        *stream = if result.is_ok() {
            futures::stream::iter(prefix).chain(tail).boxed()
        } else {
            futures::stream::iter(prefix).boxed()
        };
    }
    result
}

async fn prepare_thread_resume(
    request: protocol::ClientRequest,
    history: mpsc::Receiver<crate::CloudCommand>,
    mut ready: oneshot::Sender<std::io::Result<crate::RequestResult>>,
    requests: &mut requests::Requests,
    replies: &mut Replies,
    output: &mpsc::UnboundedSender<AppServerEvent>,
) -> Option<PreparedResume> {
    let prepared = tokio::select! {
        biased;
        _ = ready.closed() => return None,
        prepared = async {
            let response = replies.while_listening(
                requests.handle(request, cloud::SubmissionMode::StartIfIdle, /*environment*/ None, Vec::new(), output),
                output,
            ).await?;
            let requests::Response::Attach(settings) = response else {
                bail!("Cloud resume did not return attachment settings.");
            };
            let value = serde_json::to_value(&settings)?;
            let id = &settings.thread.id;
            let reservation = Arc::new(());
            let opened = if let Some((index, _)) = replies.connected_parked(id, output) {
                replies.parked[index].reservation = Arc::downgrade(&reservation);
                None
            } else {
                replies.open_attachment(id, requests.client.attach(id), output).await?
            };
            Ok((settings, value, opened, reservation))
        } => prepared,
    };
    let (settings, value, opened, reservation) = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
            let _ = ready.send(Ok(request_result(Err(error))));
            return None;
        }
    };
    ready.send(Ok(Ok(value))).ok()?;
    Some(PreparedResume {
        settings,
        opened,
        history,
        generation: replies.generation,
        reservation,
        canceled_recovery: None,
        warning: None,
    })
}

pub(crate) fn history_result(page: Result<Value>, visible: bool) -> io::Result<RequestResult> {
    match page {
        Err(error) if visible => visible::rejected(error),
        page => Ok(request_result(page)),
    }
}

async fn advance_prepared_resume(
    mut candidate: PreparedResume,
    command: Option<crate::CloudCommand>,
    requests: &mut requests::Requests,
    mut replies: Option<&mut Replies>,
    output: &mpsc::UnboundedSender<AppServerEvent>,
) -> Option<PreparedResume> {
    if let Some(crate::CloudCommand {
        operation,
        mut response,
        ..
    }) = command.filter(|command| !command.response.is_closed())
    {
        let id = &candidate.settings.thread.id;
        match operation {
            CloudOperation::CommitPreparedResume => {
                let replies = replies.as_deref_mut()?;
                let Some(response) = replies.authorize(requests, response, output).await else {
                    if let Some(id) = candidate.canceled_recovery {
                        replies.report_loss(&id, /*reason*/ None, output);
                    }
                    return None;
                };
                let ready = match candidate.opened {
                    Some((mut stream, first)) => check_prepared_stream(&mut stream, first.as_ref())
                        .map(|()| Some((stream, first)))
                        .map_err(activation_stream_error),
                    None if replies.admit_turn(id, output).is_ok()
                        && replies.generation == candidate.generation =>
                    {
                        Ok(None)
                    }
                    None => replies
                        .parked
                        .iter_mut()
                        .find(|reply| {
                            reply
                                .reservation
                                .ptr_eq(&Arc::downgrade(&candidate.reservation))
                        })
                        .ok_or_else(|| MissingReplyAttachment.into())
                        .and_then(parked::Reply::check_connected)
                        .map(|()| None),
                };
                match ready {
                    Ok(opened) => {
                        // No await between accepting the handoff and replacing the state.
                        let continued = opened.is_none();
                        if response.send(Ok(Ok(Value::Bool(continued)))).is_ok() {
                            if continued {
                                replies.promote_parked(id, output);
                            }
                            if let Some(opened) = opened {
                                replies.install_replacement(id, opened, output);
                                let status = &candidate.settings.thread.status;
                                if let Some(recovery) = &mut replies.idle {
                                    let initial_idle = *status == protocol::ThreadStatus::Idle;
                                    recovery.observed_idle.get_or_insert(initial_idle);
                                }
                            }
                            requests.warned_partial_history =
                                candidate.warning.as_ref().map(|_| id.clone());
                            replies.set_loaded(requests, candidate.settings);
                            if let Some(warning) = candidate.warning {
                                let _ = output.send(warning);
                            }
                            return None;
                        }
                    }
                    Err(error) => {
                        let _ = response.send(Ok(request_result(Err(error))));
                    }
                }
            }
            CloudOperation::Request(request)
                if match request.as_ref() {
                    protocol::ClientRequest::ThreadTurnsList { params, .. } => {
                        params.thread_id == *id
                    }
                    protocol::ClientRequest::ThreadItemsList { params, .. } => {
                        params.thread_id == *id
                    }
                    _ => false,
                } =>
            {
                // Ordinary requests keep their own warning marker between scoped pages.
                let previous = requests.warned_partial_history.take();
                let (warning_output, mut warnings) = mpsc::unbounded_channel();
                let page = tokio::select! {
                    biased;
                    _ = response.closed() => None,
                    _ = output.closed() => None,
                    page = async {
                        let read = requests.handle(*request, cloud::SubmissionMode::StartIfIdle, /*environment*/ None, Vec::new(), &warning_output);
                        match &mut replies {
                            Some(replies) => replies.while_listening(read, output).await,
                            None => read.await,
                        }
                    } => Some(page),
                };
                requests.warned_partial_history = previous;
                if let Some(page) = page {
                    let page = page.and_then(|response| match response {
                        requests::Response::Value(value) => Ok(value),
                        _ => Err(eyre!("Expected a Cloud history page.")),
                    });
                    let ok = page.is_ok();
                    let result = history_result(page, replies.is_none());
                    if response.send(result).is_ok() && ok {
                        candidate.warning = candidate.warning.or_else(|| warnings.try_recv().ok());
                        return Some(candidate);
                    }
                }
            }
            _ => {
                let _ = response.send(Ok(request_result(Err(eyre!(
                    "Only the prepared Cloud conversation's history may be read here."
                )))));
            }
        }
    }
    if let (Some(root), Some(replies)) = (candidate.canceled_recovery, replies) {
        replies.report_loss(&root, /*reason*/ None, output);
    }
    None
}

fn send_rejection(error: color_eyre::Report) -> PreflightRejection {
    PreflightRejection(if error.to_string() == CLOUD_RECOVERY_NETWORK_BLOCKED {
        CLOUD_RECOVERY_NETWORK_BLOCKED
    } else {
        "Not sent. Check your Cloud login. If it changed, save your draft and restart Codex."
    })
}

async fn handle_request(
    request: protocol::ClientRequest,
    mode: cloud::SubmissionMode,
    environment: Option<cloud::EnvironmentSelection>,
    download: Option<crate::cloud::SkillDownload>,
    requests: &mut requests::Requests,
    replies: &mut Replies,
    output: &mpsc::UnboundedSender<AppServerEvent>,
) -> Result<Value> {
    if let protocol::ClientRequest::ThreadRealtimeListVoices { .. } = &request {
        // Cloud and the local app server both advertise this built-in catalog.
        return Ok(serde_json::to_value(
            protocol::ThreadRealtimeListVoicesResponse {
                voices: codex_protocol::protocol::RealtimeVoicesList::builtin(),
            },
        )?);
    }
    if let protocol::ClientRequest::ThreadLoadedList { .. } = &request {
        // The archive RPC can fail after closing Attach. Observe a ready EOF even
        // when the RPC result won the worker's select before the stream did.
        let _ = tokio::task::unconstrained(replies.forward_next(output)).now_or_never();
        return Ok(serde_json::json!({
            "data": replies.active.iter().map(|active| &active.thread_id).chain(replies.parked.iter().map(|reply| &reply.attachment.thread_id)).collect::<Vec<_>>(),
            "nextCursor": null,
        }));
    }
    if let protocol::ClientRequest::ThreadRead { params, .. } = &request {
        let parked = replies
            .parked
            .iter()
            .find(|reply| reply.attachment.thread_id == params.thread_id);
        let status = match parked {
            Some(reply) => reply.status.as_ref().map(|(_, status)| status),
            None => replies.thread_status(&params.thread_id),
        };
        return requests.read_thread(
            params,
            status,
            parked.and_then(|reply| reply.settings.as_ref().map(|settings| &settings.thread)),
        );
    }
    if let protocol::ClientRequest::ThreadUnsubscribe { params, .. } = &request {
        let status = if requests
            .loaded
            .as_ref()
            .is_some_and(|loaded| loaded.thread.id == params.thread_id)
        {
            replies.detach(&params.thread_id);
            requests.loaded = None;
            protocol::ThreadUnsubscribeStatus::Unsubscribed
        } else if replies
            .parked
            .iter()
            .any(|reply| reply.attachment.thread_id == params.thread_id)
        {
            replies.detach(&params.thread_id);
            protocol::ThreadUnsubscribeStatus::Unsubscribed
        } else {
            protocol::ThreadUnsubscribeStatus::NotSubscribed
        };
        return Ok(serde_json::json!({ "status": status }));
    }
    let mut skill_files = Vec::new();
    let selected_mutation = match &request {
        protocol::ClientRequest::TurnStart { params, .. } => {
            let login = replies.idle.as_ref().map(|idle| Arc::clone(&idle.login));
            let verify = async {
                if let Some(login) = login.filter(|login| login.supports_recovery()) {
                    visible::check_login(Some(&login), &requests.client)
                        .await
                        .map_err(send_rejection)?;
                }
                Ok::<_, PreflightRejection>(())
            };
            if let Some(mut download) = download {
                let catalog = replies.plugin_catalog.clone().ok_or(PreflightRejection(
                    "Reopen Cloud to load the selected ChatGPT skill.",
                ))?;
                let selected = std::mem::take(&mut download.selected);
                // Keep cancellation open through the final login check, after the download.
                let files = Box::pin(async {
                    let files = catalog.builtin_skill_files(&selected).await?;
                    verify.await?;
                    Ok::<_, color_eyre::Report>(files)
                });
                let canceled = PreflightRejection("Skill download canceled. Prompt not sent.");
                skill_files = download
                    .run(replies.while_listening(files, output))
                    .await
                    .ok_or(canceled)??;
            } else {
                replies.while_listening(Box::pin(verify), output).await?;
            }
            replies.admit_turn(&params.thread_id, output)?;
            true
        }
        protocol::ClientRequest::TurnInterrupt { params, .. } => replies
            .active
            .as_ref()
            .is_some_and(|attachment| attachment.thread_id == params.thread_id),
        _ => false,
    };
    let generation = replies.generation;
    let previous_turn = replies
        .active
        .as_ref()
        .and_then(|active| active.turn.clone());
    if matches!(&request, protocol::ClientRequest::TurnStart { .. }) {
        replies.admission_completions = Some(Default::default());
    }
    let response = {
        let handling = requests.handle(request, mode, environment, skill_files, output);
        tokio::pin!(handling);
        let immediate = if selected_mutation && let Some(recovery) = &mut replies.idle {
            // Local admission validation finishes before the RPC yields. Poll without
            // listening to the stream so a pending mutation cannot inherit stale idle.
            match handling.as_mut().now_or_never() {
                Some(Err(error)) if error.is::<PreflightRejection>() => Some(Err(error)),
                result => {
                    recovery.observed_idle = None;
                    result
                }
            }
        } else {
            None
        };
        match immediate {
            Some(result) => result,
            None => replies.while_listening(handling, output).await,
        }
    };
    let completed = replies.admission_completions.take();
    match response? {
        requests::Response::Value(value) => Ok(value),
        requests::Response::SectionMoved(change) => {
            // A move returns no placement metadata. Invalidate the previous section.
            let parked = replies
                .parked
                .iter_mut()
                .filter_map(|reply| reply.settings.as_mut());
            for cached in requests.loaded.iter_mut().chain(parked) {
                let thread = &mut cached.thread;
                if thread.id == change.thread_id
                    && thread.section.as_ref().map(|s| &s.id) != change.section_id.as_ref()
                {
                    thread.section = None;
                    thread.section_entered_at = None;
                }
            }
            let event = protocol::ServerNotification::ThreadSectionChanged(change);
            send_notification(output, event);
            let response = protocol::ThreadSectionMoveResponse {};
            Ok(serde_json::to_value(response)?)
        }
        requests::Response::NameSaved(params) => {
            replies.thread_name_saved(requests, params, output);
            Ok(serde_json::to_value(protocol::ThreadSetNameResponse {})?)
        }
        requests::Response::Admission {
            value,
            running_turn,
        } => {
            if generation == replies.generation
                && let Some(active) = &mut replies.active
                && let Some(id) = running_turn
                && completed.is_some_and(|completed| !completed.contains(&id))
                && active.turn.as_ref().is_none_or(|running| {
                    Some(running) == previous_turn.as_ref() || running.matches(&id)
                })
            {
                active.identify(id);
            }
            Ok(value)
        }
        requests::Response::Archived(thread_id) => {
            replies.detach(&thread_id);
            replies.stream_losses.supersede(&thread_id);
            if requests
                .loaded
                .as_ref()
                .is_some_and(|loaded| loaded.thread.id == thread_id)
            {
                requests.loaded = None;
            }
            send_notification(
                output,
                protocol::ServerNotification::ThreadArchived(
                    protocol::ThreadArchivedNotification { thread_id },
                ),
            );
            Ok(serde_json::to_value(protocol::ThreadArchiveResponse {})?)
        }
        requests::Response::Attach(settings) => {
            let id = &settings.thread.id;
            let result = serde_json::to_value(&settings)?;
            replies
                .replace(id, requests.client.attach(id), output)
                .await?;
            if let Some(idle) = &mut replies.idle {
                idle.observed_idle.get_or_insert(matches!(
                    settings.thread.status,
                    protocol::ThreadStatus::Idle
                ));
            }
            replies.set_loaded(requests, settings);
            requests.warned_partial_history = None;
            Ok(result)
        }
    }
}

fn forward(
    id: &str,
    event: cloud::Event,
    output: &mpsc::UnboundedSender<AppServerEvent>,
    latest_status: &mut Option<(String, cloud::ThreadStatus)>,
    recovery: Option<&mut idle::Recovery>,
    voice_closes: &realtime_closes::Closes,
) {
    if let Some(status) = event.thread_status_for(id) {
        if let Some(recovery) = recovery {
            if matches!(status, cloud::ThreadStatus::Idle) {
                recovery.observed_idle = Some(true);
                recovery.notify_connected(id, output);
            } else {
                recovery.observe_busy();
            }
        }
        if let Ok(status) = serde_json::from_value(serde_json::json!(&status)) {
            let change = protocol::ThreadStatusChangedNotification {
                thread_id: id.to_owned(),
                status,
            };
            let _ = output.send(AppServerEvent::CloudInventoryChanged(Some(Box::new(
                protocol::ServerNotification::ThreadStatusChanged(change),
            ))));
        }
        *latest_status = Some((id.to_owned(), status));
        return;
    }
    if let Some(recovery) = recovery
        && let cloud::Event::Transcript(item) = &event
        && item.thread_id == id
    {
        match &item.update {
            cloud::TranscriptUpdate::TurnStarted(_) => recovery.observe_busy(),
            // The ordinary StartIfIdle admission still decides if the next turn can start.
            cloud::TranscriptUpdate::TurnCompleted(_) => recovery.notify_connected(id, output),
            _ => {}
        }
    }
    let notification = match event {
        cloud::Event::Transcript(event) => {
            if let cloud::TranscriptUpdate::Voice(voice) = event.update {
                return voice_closes.native(output, event.thread_id, voice);
            }
            match events::transcript(event.thread_id, event.update) {
                Ok(Some(notification)) => notification,
                Ok(None) => return,
                Err(_) => protocol::ServerNotification::Error(cloud_error(
                    id,
                    "The cloud sent an unsupported transcript event.",
                )),
            }
        }
        cloud::Event::ServerRequest(_) => protocol::ServerNotification::Warning(protocol::WarningNotification {
            thread_id: Some(id.to_owned()),
            message: "This cloud turn requested an unsupported interaction. Open it in another client to continue.".into(),
        }),
        event @ cloud::Event::Notification(_) => {
            let lifecycle = match event.inventory_change() {
                Some(cloud::InventoryChange::Archived(thread_id)) => Some(
                    protocol::ServerNotification::ThreadArchived(
                        protocol::ThreadArchivedNotification { thread_id },
                    ),
                ),
                Some(cloud::InventoryChange::Unarchived(thread_id)) => Some(
                    protocol::ServerNotification::ThreadUnarchived(
                        protocol::ThreadUnarchivedNotification { thread_id },
                    ),
                ),
                Some(cloud::InventoryChange::Refresh) => None,
                Some(cloud::InventoryChange::SettingsUpdated(_)) => return,
                None => return,
            };
            let _ = output.send(AppServerEvent::CloudInventoryChanged(lifecycle.map(Box::new)));
            return;
        }
    };
    send_notification(output, notification);
}

fn send_notification(
    output: &mpsc::UnboundedSender<AppServerEvent>,
    notification: protocol::ServerNotification,
) {
    let _ = output.send(AppServerEvent::ServerNotification(Box::new(notification)));
}

fn cloud_error(id: &str, message: &str) -> protocol::ErrorNotification {
    protocol::ErrorNotification {
        thread_id: id.to_owned(),
        turn_id: String::new(),
        will_retry: false,
        error: protocol::TurnError {
            message: message.to_owned(),
            additional_details: None,
            codex_error_info: None,
            misalignment: None,
        },
    }
}

#[cfg(test)]
#[path = "connection_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "submission_tests.rs"]
mod submission_tests;

#[cfg(test)]
#[path = "realtime_tests.rs"]
mod realtime_tests;
