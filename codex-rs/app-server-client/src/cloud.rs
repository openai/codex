//! Channel-backed cloud client. Requests and retained replies stay on one owner;
//! events are drained independently so a foreground request cannot block its response.

use crate::AppServerEvent;
use crate::RequestResult;
use crate::TypedRequestError;
use crate::cloud_backend::CloudPluginCatalog;
use crate::cloud_backend::CloudTitleClient;
use codex_app_server_protocol::ClientNotification;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::JSONRPCErrorError;
use codex_app_server_protocol::ModelListParams;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::Result as JsonRpcResult;
use codex_app_server_protocol::ThreadResumeResponse;
use codex_app_server_protocol::ThreadSetNameParams;
use codex_app_server_protocol::Turn;
use codex_app_server_protocol::TurnStartParams;
use codex_utils_path_uri::PathUri;
use codex_utils_path_uri::RegisteredPath;
use std::collections::HashMap;
use std::collections::HashSet;
use std::io;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::sync::oneshot;

/// Rejection from the original network policy during Cloud recovery.
pub const CLOUD_RECOVERY_NETWORK_BLOCKED: &str =
    "The current network policy blocks cloud reconnection.";

pub(super) const MAX_RECOVERY_BACKOFF: Duration = Duration::from_secs(30);

/// Operations the cloud worker must handle without forwarding to another backend.
/// Unsupported operations must return an explicit error; they must not claim success.
pub enum CloudOperation {
    Request(Box<ClientRequest>),
    /// Allocate a child without selecting it or applying local launch settings.
    ForkThread {
        thread_id: String,
        last_turn_id: Option<String>,
    },
    /// Opens a provisional attachment and serves its initial history on a scoped channel.
    PrepareThreadResume {
        request_id: RequestId,
        params: Box<codex_app_server_protocol::ThreadResumeParams>,
        history: mpsc::Receiver<CloudCommand>,
    },
    /// Prepare a visible background conversation without selecting it.
    PrepareVisibleThread {
        request_id: RequestId,
        params: Box<codex_app_server_protocol::ThreadResumeParams>,
        history: mpsc::Receiver<CloudCommand>,
    },
    /// Sent on the scoped channel after the caller has prepared the replacement view.
    CommitPreparedResume,
    /// Select a continuously observed attachment without fetching another snapshot.
    SelectLoadedThread(String),
    /// Environment selection stays on the private transport, outside the app-server wire.
    StartThreadWithEnvironment {
        request_id: RequestId,
        params: Box<codex_app_server_protocol::ThreadStartParams>,
        environment: codex_cloud_client::EnvironmentSelection,
    },
    SubmitUserMessage(Box<TurnStartParams>),
    /// Apply the result of a name write that already succeeded outside the command queue.
    ThreadNameSaved(ThreadSetNameParams),
    ProbeRestoredTurn {
        thread_id: String,
        cursor: Option<String>,
        timeout: Duration,
        refresh: oneshot::Receiver<()>,
    },
    /// Navigation may release this attachment only if it has no live turn.
    UnsubscribeIfIdle {
        thread_id: String,
        identified: oneshot::Sender<String>,
    },
    ResumeDisconnectedThread {
        thread_id: String,
        require_history: bool,
        timeout: Duration,
        dispatched: oneshot::Sender<()>,
        release: oneshot::Receiver<(oneshot::Sender<io::Result<()>>, Option<String>)>,
    },
    Notify(ClientNotification),
    Resolve {
        request_id: RequestId,
        result: JsonRpcResult,
    },
    Reject {
        request_id: RequestId,
        error: JSONRPCErrorError,
    },
    Shutdown,
}

/// One server-decided admission, not completion. A duplicate carries identity
/// only; read history or observe the reply stream before inferring its status.
#[derive(serde::Serialize, serde::Deserialize)]
pub enum CloudUserMessageReceipt {
    Started(Turn),
    Steered(Turn),
    Duplicate { turn_id: Option<String> },
}

/// An operation and its single response. Dropping a caller does not undo admission;
/// cloud workers must not retry mutations when the receiver has gone away.
pub struct CloudCommand {
    pub(super) download: Option<SkillDownload>,
    pub operation: CloudOperation,
    pub response: oneshot::Sender<io::Result<RequestResult>>,
}

/// Allows the worker to install a held stream after the caller reads its history.
/// Dropping the token cancels that replacement.
pub struct CloudRecoveryRelease {
    release: oneshot::Sender<(oneshot::Sender<io::Result<()>>, Option<String>)>,
    timeout: Duration,
}

impl CloudRecoveryRelease {
    /// A replacement may receive the restored turn's terminal header after missing its final item.
    pub async fn install(self, restored_turn_id: Option<String>) -> io::Result<()> {
        let (ack, mut installed) = oneshot::channel();
        let closed = || io::Error::new(io::ErrorKind::BrokenPipe, "Cloud reconnection expired.");
        self.release
            .send((ack, restored_turn_id))
            .map_err(|_| closed())?;
        let response = match tokio::time::timeout(self.timeout, &mut installed).await {
            Ok(result) => return result.map_err(|_| closed())?,
            Err(_) => {
                installed.close();
                installed.try_recv().ok()
            }
        };
        response.unwrap_or_else(|| Err(io::ErrorKind::TimedOut.into()))
    }
}

#[derive(Clone, Default)]
pub(super) enum IdleReconnect {
    #[default]
    Inactive,
    Offered(Arc<str>),
    Opening(Arc<str>),
    Connected(Arc<str>),
    CaughtUp(Arc<str>),
}

/// The scoped worker retired while a direct history read was outstanding.
#[derive(Debug, thiserror::Error)]
#[error("Prepared Cloud resume ended.")]
pub struct PreparedResumeEnded;

/// Each queued skill submission owns a distinct cancellation receiver.
pub(super) struct SkillDownload {
    pub(super) selected: Vec<String>,
    cancel: oneshot::Receiver<()>,
}

impl SkillDownload {
    pub(super) async fn run<T>(mut self, fetch: impl std::future::Future<Output = T>) -> Option<T> {
        tokio::select! {
            biased;
            _ = &mut self.cancel => None,
            result = fetch => {
                // Closing before checking makes a concurrent interrupt either win or
                // report that admission can no longer be withdrawn.
                self.cancel.close();
                self.cancel.try_recv().is_err().then_some(result)
            }
        }
    }
}

#[derive(Clone, Default)]
struct SkillDownloads(tokio::sync::watch::Sender<Vec<(String, oneshot::Sender<()>)>>);

impl SkillDownloads {
    fn register(&self, thread: &str, selected: Vec<String>) -> SkillDownload {
        let (sender, cancel) = oneshot::channel();
        self.0.send_modify(|pending| {
            pending.retain(|(_, sender)| !sender.is_closed());
            pending.push((thread.to_owned(), sender));
        });
        SkillDownload { selected, cancel }
    }

    fn cancel(&self, thread: &str) -> bool {
        let mut canceled = false;
        self.0.send_modify(|pending| {
            for (_, sender) in pending.extract_if(.., |(id, _)| id == thread) {
                canceled |= sender.send(()).is_ok();
            }
        });
        canceled
    }
}

#[derive(Clone)]
pub struct CloudRequestHandle {
    skill_download: SkillDownloads,
    pub(super) reconnect: tokio::sync::watch::Sender<IdleReconnect>,
    pub(super) visible: Option<tokio::sync::watch::Sender<HashSet<String>>>,
    history_login: Option<Arc<CloudPluginCatalog>>,
    pub(super) attached: Arc<AtomicBool>,
    commands: mpsc::Sender<CloudCommand>,
    native: Option<Arc<codex_cloud_client::Client>>,
    viewer: Option<Arc<(String, String)>>,
    prepared_turns: Option<(Arc<str>, Arc<codex_cloud_client::Client>)>,
    title_client: Option<Arc<CloudTitleClient>>,
    pub(super) plugin_catalog: Option<Arc<CloudPluginCatalog>>,
}

/// Tracks disconnects and orderly releases queued for delivery. The worker remains the sole owner
/// of the active attachment. A successful replacement supersedes earlier losses
/// for that conversation, even if the replacement itself later ends.
#[derive(Clone, Default)]
pub(super) struct CloudStreamLosses(Arc<Mutex<HashMap<String, PendingLosses>>>);

#[derive(Default)]
struct PendingLosses {
    remaining: usize,
    superseded: usize,
}

impl CloudStreamLosses {
    fn pending(&self) -> MutexGuard<'_, HashMap<String, PendingLosses>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn record(&self, thread_id: &str) {
        self.pending()
            .entry(thread_id.to_owned())
            .or_default()
            .remaining += 1;
    }

    pub(super) fn supersede(&self, thread_id: &str) {
        if let Some(losses) = self.pending().get_mut(thread_id) {
            losses.superseded = losses.remaining;
        }
    }

    fn should_deliver(&self, thread_id: &str) -> bool {
        let mut pending = self.pending();
        let Some(losses) = pending.get_mut(thread_id) else {
            return true;
        };
        // A single worker sends losses in the same order as it records them.
        let deliver = losses.superseded == 0;
        losses.superseded = losses.superseded.saturating_sub(1);
        losses.remaining -= 1;
        if losses.remaining == 0 {
            pending.remove(thread_id);
        }
        deliver
    }
}

pub struct CloudClient {
    pub(super) stopping: tokio::sync::watch::Sender<bool>,
    pub(super) stream_losses: CloudStreamLosses,
    handle: CloudRequestHandle,
    events: mpsc::UnboundedReceiver<AppServerEvent>,
}

impl CloudClient {
    /// Creates a cloud transport. The owner must drain commands and stop when
    /// its receiver closes. Event delivery is independent of request completion,
    /// matching conventional transports; cloud workers must bound remote payloads.
    pub fn channel(
        capacity: usize,
    ) -> (
        Self,
        mpsc::Receiver<CloudCommand>,
        mpsc::UnboundedSender<AppServerEvent>,
    ) {
        Self::channel_with_native(
            capacity, /*native*/ None, /*viewer*/ None, /*title_client*/ None,
            /*plugin_catalog*/ None,
        )
    }

    pub(super) fn channel_with_native(
        capacity: usize,
        native: Option<codex_cloud_client::Client>,
        viewer: Option<(String, String)>,
        title_client: Option<CloudTitleClient>,
        plugin_catalog: Option<CloudPluginCatalog>,
    ) -> (
        Self,
        mpsc::Receiver<CloudCommand>,
        mpsc::UnboundedSender<AppServerEvent>,
    ) {
        let automatic = native.is_none()
            || plugin_catalog
                .as_ref()
                .is_some_and(CloudPluginCatalog::supports_recovery);
        let (commands, receiver) = mpsc::channel(capacity.max(1));
        let (events, event_receiver) = mpsc::unbounded_channel();
        (
            Self {
                stream_losses: CloudStreamLosses::default(),
                stopping: Default::default(),
                handle: CloudRequestHandle {
                    commands,
                    reconnect: Default::default(),
                    attached: Default::default(),
                    visible: automatic.then(Default::default),
                    history_login: None,
                    native: native.map(Arc::new),
                    viewer: viewer.map(Arc::new),
                    prepared_turns: None,
                    title_client: title_client.map(Arc::new),
                    skill_download: SkillDownloads::default(),
                    plugin_catalog: plugin_catalog.map(Arc::new),
                },
                events: event_receiver,
            },
            receiver,
            events,
        )
    }

    pub(crate) fn request_handle(&self) -> CloudRequestHandle {
        self.handle.clone()
    }

    pub(crate) async fn next_event(&mut self) -> Option<AppServerEvent> {
        while let Some(event) = self.events.recv().await {
            if let AppServerEvent::CloudInventoryChanged(Some(notification)) = &event
                && let codex_app_server_protocol::ServerNotification::ThreadClosed(closed) =
                    notification.as_ref()
                && !self.stream_losses.should_deliver(&closed.thread_id)
            {
                continue;
            }
            if let AppServerEvent::ThreadStreamDisconnected(error) = &event
                && !self.stream_losses.should_deliver(&error.thread_id)
            {
                continue;
            }
            if let AppServerEvent::ThreadStreamReconnected(id) = &event
                && !self.handle.reconnect.send_if_modified(|state| {
                    if matches!(state, IdleReconnect::Connected(root) | IdleReconnect::CaughtUp(root) if root.as_ref() == id) {
                        *state = IdleReconnect::Inactive;
                        return true;
                    }
                    false
                })
            {
                continue;
            }
            return Some(event);
        }
        None
    }

    pub(crate) async fn request(&self, request: ClientRequest) -> io::Result<RequestResult> {
        self.handle.request(request).await
    }

    pub(crate) async fn notify(&self, notification: ClientNotification) -> io::Result<()> {
        self.handle.unit(CloudOperation::Notify(notification)).await
    }

    pub(crate) async fn resolve_server_request(
        &self,
        request_id: RequestId,
        result: JsonRpcResult,
    ) -> io::Result<()> {
        self.handle.resolve_server_request(request_id, result).await
    }

    pub(crate) async fn reject_server_request(
        &self,
        request_id: RequestId,
        error: JSONRPCErrorError,
    ) -> io::Result<()> {
        self.handle.reject_server_request(request_id, error).await
    }

    pub(crate) async fn shutdown(self) -> io::Result<()> {
        self.stopping.send_replace(true);
        tokio::time::timeout(
            crate::SHUTDOWN_TIMEOUT,
            self.handle.unit(CloudOperation::Shutdown),
        )
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "cloud backend shutdown timed out"))?
    }
}

impl CloudRequestHandle {
    /// Wait for this thread's cancellable phase without blocking the worker.
    pub async fn wait_for_skill_download(&self, thread: &str) {
        let mut state = self.skill_download.0.subscribe();
        let _ = state
            .wait_for(|pending| {
                pending
                    .iter()
                    .any(|(id, sender)| id == thread && !sender.is_closed())
            })
            .await;
    }

    /// Returns false once the prompt can no longer be withdrawn.
    pub fn cancel_skill_download(&self, thread: &str) -> bool {
        self.skill_download.cancel(thread)
    }

    pub(crate) async fn uploaded_skills(
        &self,
    ) -> color_eyre::eyre::Result<codex_core_plugins::remote::AccountSkillCatalog> {
        let Some(catalog) = &self.plugin_catalog else {
            return Ok(codex_core_plugins::remote::AccountSkillCatalog {
                linked: Some(Default::default()),
                chatgpt: Some(Vec::new()),
            });
        };
        catalog.uploaded_skills().await
    }

    /// The user and workspace of this connection, even if the local login changes later.
    pub fn viewer(&self) -> Option<(&str, &str)> {
        self.viewer
            .as_deref()
            .map(|(user, account)| (user.as_str(), account.as_str()))
    }

    /// Look up a saved ID outside the current history page without opening the thread.
    pub async fn discover_thread(
        &self,
        thread_id: &str,
    ) -> color_eyre::Result<Option<(codex_app_server_protocol::Thread, bool)>> {
        let Some(client) = &self.native else {
            return Ok(None);
        };
        let Some((mut thread, unread)) = client.discover_thread(thread_id).await? else {
            return Ok(None);
        };
        crate::cloud_backend::use_paginated_history(&mut thread);
        let thread = serde_json::from_value(serde_json::to_value(thread)?)?;
        Ok(Some((thread, unread)))
    }

    /// Whether the worker has an installed reply stream that can deliver inventory updates.
    pub fn has_attachment(&self) -> bool {
        self.attached.load(Ordering::Relaxed) && !self.commands.is_closed()
    }

    /// Generate metadata with Cloud's own account, outside its conversation command queue.
    pub async fn generate_thread_title(
        &self,
        model: &str,
        effort: Option<codex_protocol::openai_models::ReasoningEffort>,
        prompt: String,
        schema: serde_json::Value,
    ) -> color_eyre::Result<String> {
        let client = self
            .title_client
            .as_ref()
            .ok_or_else(|| io::Error::other("Cloud title generation is unavailable"))?;
        client.generate(model, effort, prompt, schema).await
    }

    /// Read metadata for paged history independently of the active attachment.
    pub async fn read_native_thread_for_viewing(
        &self,
        thread_id: &str,
    ) -> Option<color_eyre::Result<codex_app_server_protocol::Thread>> {
        let client = self.native.as_ref()?;
        Some(
            async {
                let mut thread = client.read_thread(thread_id).await?;
                crate::cloud_backend::use_paginated_history(&mut thread);
                serde_json::from_value(serde_json::to_value(thread)?).map_err(|_| {
                    color_eyre::eyre::eyre!("The cloud returned unsupported conversation metadata.")
                })
            }
            .await,
        )
    }

    /// Read a page of referenced turns independently of the active chat. In particular,
    /// a stalled item request must never delay the active chat's interrupt.
    pub async fn read_native_thread_turns(
        &self,
        thread_id: &str,
        cursor: Option<String>,
        turn_limit: u32,
        items_per_turn: u32,
    ) -> color_eyre::Result<codex_app_server_protocol::TurnsPage> {
        let client = self
            .native
            .as_ref()
            .ok_or_else(|| io::Error::other("Cloud history is unavailable"))?;
        tokio::select! {
            biased;
            () = self.commands.closed() => Err(io::Error::other("Cloud backend closed").into()),
            page = crate::cloud_backend::read_reference_turns(client, self, thread_id, cursor, turn_limit, items_per_turn) => page,
        }
    }

    /// Fetch a user-selected file without occupying the conversation command queue.
    pub async fn read_file_preview(
        &self,
        root: &RegisteredPath,
        path: &PathUri,
        max_bytes: usize,
    ) -> color_eyre::Result<Vec<u8>> {
        let client = self
            .native
            .as_ref()
            .ok_or_else(|| io::Error::other("Cloud file previews are unavailable"))?;
        tokio::select! {
            biased;
            () = self.commands.closed() => Err(io::Error::other("Cloud backend closed").into()),
            result = crate::cloud_backend::read_file(client, self, root, path, max_bytes) => result,
        }
    }

    /// Read a bounded recent transcript without occupying the conversation command queue.
    /// This is display-only history; callers must still resume before accepting input.
    pub async fn read_native_thread_preview(
        &self,
        thread_id: &str,
    ) -> Option<color_eyre::Result<Vec<codex_app_server_protocol::ThreadItem>>> {
        let client = self.native.as_ref()?;
        Some(tokio::select! {
            biased;
            () = self.commands.closed() => Err(io::Error::other("Cloud backend closed").into()),
            result = crate::cloud_backend::read_preview(client, self, thread_id) => result,
        })
    }

    /// Revalidate saved credentials before displaying an already cached transcript.
    /// Credential storage can change in another process; call from background work.
    pub async fn preview_login_is_current(&self) -> bool {
        let Some(plugins) = &self.plugin_catalog else {
            return false;
        };
        if self.commands.is_closed() || !self.model_catalog_is_current() {
            return false;
        }
        let current = plugins.bound_login_is_current().await;
        current && !self.commands.is_closed() && self.model_catalog_is_current()
    }

    /// Read the saved title even when another Cloud conversation owns the attachment.
    pub async fn read_native_thread_name(
        &self,
        thread_id: &str,
    ) -> Option<Result<Option<String>, codex_cloud_client::Error>> {
        Some(self.native.as_ref()?.read_thread_name(thread_id).await)
    }

    /// Save an automatic name without occupying the conversation command queue.
    pub async fn save_native_thread_name(
        &self,
        params: ThreadSetNameParams,
    ) -> Option<color_eyre::Result<()>> {
        let client = self.native.as_ref()?;
        Some(
            async {
                client
                    .set_thread_name(&params.thread_id, &params.name)
                    .await?;
                self.unit(CloudOperation::ThreadNameSaved(params)).await?;
                Ok(())
            }
            .await,
        )
    }

    /// Accept a quiet Attach only for the conversation displayed by the caller.
    pub fn reconnect_idle_thread(&self, thread_id: &str) -> bool {
        self.reconnect.send_if_modified(|state| {
            if let IdleReconnect::Offered(root) = state
                && root.as_ref() == thread_id
            {
                *state = IdleReconnect::Opening(Arc::clone(root));
                return true;
            }
            false
        })
    }

    /// Probe saved turn headers under the installed attachment's login.
    /// If this turn has finished, the caller may signal an ordered recovery of
    /// its saved items. Replacing the attachment invalidates that signal.
    pub async fn probe_restored_turn(
        &self,
        thread_id: String,
        turn_id: &str,
        timeout: Duration,
    ) -> Result<Option<oneshot::Sender<()>>, TypedRequestError> {
        let mut cursor = None;
        let mut visited = std::collections::HashSet::new();
        loop {
            let (refresh, receive) = oneshot::channel();
            let response = self
                .send(CloudOperation::ProbeRestoredTurn {
                    thread_id: thread_id.clone(),
                    cursor,
                    timeout,
                    refresh: receive,
                })
                .await;
            let page: codex_app_server_protocol::TurnsPage =
                crate::decode_typed_response("thread/turns/list", response)?;
            if let Some(turn) = page.data.iter().find(|turn| turn.id == turn_id) {
                let finished = turn.status != codex_app_server_protocol::TurnStatus::InProgress;
                return Ok(finished.then_some(refresh));
            }
            let Some(next) = page.next_cursor.filter(|next| visited.insert(next.clone())) else {
                return Ok(None);
            };
            cursor = Some(next);
        }
    }

    pub async fn resume_disconnected_thread(
        &self,
        thread_id: String,
        require_history: bool,
        timeout: Duration,
    ) -> Result<(Option<ThreadResumeResponse>, CloudRecoveryRelease), TypedRequestError> {
        let (release, held) = oneshot::channel();
        let (dispatched, dispatch) = oneshot::channel();
        let request = self.send(CloudOperation::ResumeDisconnectedThread {
            thread_id,
            require_history,
            timeout,
            dispatched,
            release: held,
        });
        // Bound time in the queue separately so it cannot eat into the
        // worker's backoff and Attach budget. Prefer a ready response on expiry.
        let watchdog = async {
            if tokio::time::timeout(timeout, dispatch).await.is_ok() {
                tokio::time::sleep(timeout.saturating_add(MAX_RECOVERY_BACKOFF)).await;
            }
        };
        let response = tokio::select! {
            biased;
            result = request => result,
            () = watchdog => Err(io::ErrorKind::TimedOut.into()),
        };
        let settings: Option<ThreadResumeResponse> =
            crate::decode_typed_response("thread/resume", response)?;
        Ok((settings, CloudRecoveryRelease { release, timeout }))
    }

    /// Whether a completed model read still belongs to the bound Cloud account.
    pub fn model_catalog_is_current(&self) -> bool {
        self.native
            .as_ref()
            .is_none_or(|catalog| catalog.model_catalog_is_current())
    }

    /// Check a voice request against the current credential for this connection's login.
    pub async fn matches_voice_login(&self, account_id: &str, token: &str) -> bool {
        let Some(catalog) = &self.plugin_catalog else {
            return false;
        };
        catalog.current_token_matches(token).await
            && !self.commands.is_closed()
            && self.native.as_ref().is_some_and(|client| {
                client.matches_account(account_id) && client.model_catalog_is_current()
            })
    }

    async fn model_list(
        catalog: &codex_cloud_client::Client,
        params: &ModelListParams,
    ) -> RequestResult {
        if params.model_provider.is_some() {
            return Err(JSONRPCErrorError {
                code: -32602,
                message: "Cloud model discovery uses the server's model provider.".into(),
                data: None,
            });
        }
        let result = async {
            let body = catalog
                .list_models(
                    params.cursor.as_deref(),
                    params.limit,
                    params.include_hidden,
                )
                .await
                .map_err(|error| error.to_string())?;
            if !catalog.model_catalog_is_current() {
                return Err("Cloud model catalog account changed.".into());
            }
            serde_json::from_slice(&body)
                .map_err(|_| "Invalid Cloud model catalog response.".into())
        }
        .await;
        result.map_err(|message| JSONRPCErrorError {
            code: -32000,
            message,
            data: None,
        })
    }

    /// Discover saved environments using this Cloud connection's authenticated account.
    pub async fn list_saved_environments(
        &self,
    ) -> Result<Vec<codex_cloud_client::SavedEnvironment>, codex_cloud_client::Error> {
        let catalog = self
            .native
            .as_ref()
            .ok_or(codex_cloud_client::Error::InvalidCredentials)?;
        let environments = catalog.list_saved_environments().await?;
        if !catalog.model_catalog_is_current() {
            return Err(codex_cloud_client::Error::InvalidCredentials);
        }
        Ok(environments)
    }

    pub(crate) async fn start_thread_with_environment(
        &self,
        request_id: RequestId,
        params: codex_app_server_protocol::ThreadStartParams,
        environment: codex_cloud_client::EnvironmentSelection,
    ) -> io::Result<RequestResult> {
        self.send(CloudOperation::StartThreadWithEnvironment {
            request_id,
            params: Box::new(params),
            environment,
        })
        .await
    }

    /// Submit once with a stable message ID and saved thread settings. The server
    /// starts or steers; an error can mean admission is unknown. Never auto-resend.
    pub async fn submit_user_message(
        &self,
        params: TurnStartParams,
    ) -> Result<CloudUserMessageReceipt, TypedRequestError> {
        let response = self
            .send(CloudOperation::SubmitUserMessage(Box::new(params)))
            .await;
        crate::decode_typed_response("cloud/submitUserMessage", response)
    }

    pub async fn fork_thread(
        &self,
        thread_id: String,
        last_turn_id: Option<String>,
    ) -> Result<String, TypedRequestError> {
        let operation = CloudOperation::ForkThread {
            thread_id,
            last_turn_id,
        };
        crate::decode_typed_response("thread/fork", self.send(operation).await)
    }

    /// Keep these conversations subscribed across navigation and idle turns.
    /// Returns false if the serving login cannot be rechecked for an automatic attach.
    pub fn set_visible_threads(&self, ids: HashSet<String>) -> bool {
        if let Some(visible) = &self.visible {
            visible.send_replace(ids);
        }
        self.visible.is_some()
    }

    /// Returns the activation snapshot and a handle restricted to this resume's history.
    /// Dropping the scoped handle without committing discards the new attachment.
    pub async fn prepare_thread_resume(
        &self,
        request_id: RequestId,
        params: codex_app_server_protocol::ThreadResumeParams,
    ) -> Result<(codex_app_server_protocol::ThreadResumeResponse, Self), TypedRequestError> {
        self.prepare_resume(request_id, params, /*visible*/ false)
            .await
    }

    /// Read history on an independent scope. Committing parks the stream without
    /// granting write admission. Use `select_visible_thread` to select it in the background.
    pub async fn prepare_visible_thread(
        &self,
        request_id: RequestId,
        params: codex_app_server_protocol::ThreadResumeParams,
    ) -> Result<(ThreadResumeResponse, Self), TypedRequestError> {
        self.prepare_resume(request_id, params, /*visible*/ true)
            .await
    }

    async fn prepare_resume(
        &self,
        request_id: RequestId,
        params: codex_app_server_protocol::ThreadResumeParams,
        visible: bool,
    ) -> Result<(ThreadResumeResponse, Self), TypedRequestError> {
        let prepared_turns = self
            .native
            .as_ref()
            .map(|client| (Arc::from(params.thread_id.as_str()), Arc::clone(client)));
        let (commands, history) = mpsc::channel(/*capacity*/ 1);
        let params = Box::new(params);
        let operation = if visible {
            CloudOperation::PrepareVisibleThread {
                request_id,
                params,
                history,
            }
        } else {
            CloudOperation::PrepareThreadResume {
                request_id,
                params,
                history,
            }
        };
        let response = self.send(operation).await;
        let snapshot = crate::decode_typed_response("thread/resume", response)?;
        Ok((
            snapshot,
            Self {
                commands,
                reconnect: self.reconnect.clone(),
                attached: self.attached.clone(),
                visible: None,
                history_login: self.plugin_catalog.clone().filter(|_| visible),
                native: None,
                viewer: None,
                prepared_turns,
                title_client: None,
                skill_download: SkillDownloads::default(),
                plugin_catalog: None,
            },
        ))
    }

    /// Installs the prepared attachment and reports whether its existing reply stream continued.
    pub async fn commit_prepared_resume(&self) -> Result<bool, TypedRequestError> {
        let response = self.send(CloudOperation::CommitPreparedResume).await;
        let reused: Option<bool> = crate::decode_typed_response("thread/resume", response)?;
        Ok(reused.unwrap_or_default())
    }

    /// Makes a loaded stream writable. A miss leaves the foreground attachment in place.
    pub async fn select_loaded_thread(&self, thread_id: String) -> Result<bool, TypedRequestError> {
        Ok(self.select_batch(thread_id).await? == Some(true))
    }

    /// Select without reloading after a busy batch. Call only while the UI can handle input.
    pub async fn select_visible_thread(&self, id: String) -> Result<bool, TypedRequestError> {
        // An unbroken stream of events must not prevent command admission forever.
        for _ in 0..32 {
            if let Some(selected) = self.select_batch(id.clone()).await? {
                return Ok(selected);
            }
        }
        Ok(false)
    }

    async fn select_batch(&self, thread_id: String) -> Result<Option<bool>, TypedRequestError> {
        let select = CloudOperation::SelectLoadedThread(thread_id);
        crate::decode_typed_response("select loaded Cloud thread", self.send(select).await)
    }

    /// Returns a receiver when navigation retains the attachment. It identifies the
    /// live turn as soon as known, or closes if the attachment is released first.
    pub async fn unsubscribe_if_idle(
        &self,
        thread_id: String,
    ) -> io::Result<Option<oneshot::Receiver<String>>> {
        let (identified, receiver) = oneshot::channel();
        let value = self
            .send(CloudOperation::UnsubscribeIfIdle {
                thread_id,
                identified,
            })
            .await?
            .map_err(|error| io::Error::other(error.message))?;
        let retained: Option<bool> = serde_json::from_value(value).map_err(io::Error::other)?;
        Ok(retained.unwrap_or_default().then_some(receiver))
    }

    async fn send(&self, operation: CloudOperation) -> io::Result<RequestResult> {
        let (response, result) = oneshot::channel();
        let params = match &operation {
            CloudOperation::SubmitUserMessage(params) => Some(params.as_ref()),
            CloudOperation::Request(request) => match request.as_ref() {
                ClientRequest::TurnStart { params, .. } => Some(params),
                _ => None,
            },
            _ => None,
        };
        let download = params.and_then(|params| {
            let selected = crate::cloud_backend::selected_builtin_skills(&params.input);
            (!selected.is_empty())
                .then(|| self.skill_download.register(&params.thread_id, selected))
        });
        self.commands
            .send(CloudCommand {
                download,
                operation,
                response,
            })
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "cloud backend is closed"))?;
        result.await.map_err(|_| {
            io::Error::new(
                io::ErrorKind::BrokenPipe,
                "cloud backend dropped its response",
            )
        })?
    }

    async fn unit(&self, operation: CloudOperation) -> io::Result<()> {
        self.send(operation)
            .await?
            .map(|_| ())
            .map_err(|error| io::Error::other(error.message))
    }

    pub(crate) async fn request(&self, request: ClientRequest) -> io::Result<RequestResult> {
        // Limit stack use in the shared TUI request path, including for local sessions.
        let result = Box::pin(self.request_page_or_command(request)).await;
        if let Some(catalog) = &self.history_login
            && !Box::pin(catalog.bound_login_is_current()).await
        {
            return Err(io::Error::other(crate::CloudRecoverySignInChanged));
        }
        result
    }

    async fn request_page_or_command(&self, request: ClientRequest) -> io::Result<RequestResult> {
        if let ClientRequest::TurnInterrupt { params, .. } = &request {
            self.cancel_skill_download(&params.thread_id);
        }
        // Exporting saved history can take a while. Keep it off the live turn queue.
        if let (Some(client), ClientRequest::FeedbackUpload { params, .. }) =
            (&self.native, &request)
        {
            let params = &params.feedback;
            let consent = params
                .tags
                .as_ref()
                .and_then(|tags| tags.get("internal_safety_share_consent"));
            if !params.include_logs
                || consent.map(String::as_str) != Some("v1")
                || params
                    .extra_log_files
                    .as_ref()
                    .is_some_and(|files| !files.is_empty())
            {
                return Ok(Err(JSONRPCErrorError {
                    code: -32602,
                    message: "Cloud feedback requires consent to share saved history and cannot include local files.".into(),
                    data: None,
                }));
            }
            if !Box::pin(self.preview_login_is_current()).await {
                return Err(io::Error::other(crate::CloudRecoverySignInChanged));
            }
            let result = Box::pin(client.upload_feedback_with_history(
                params.thread_id.as_deref().unwrap_or_default(),
                &params.classification,
                params.reason.as_deref(),
            ))
            .await;
            // Cloud's feedback/upload response carries the Sentry event ID in threadId.
            return Ok(crate::cloud_backend::request_result(
                result
                    .map(|id| serde_json::json!({ "threadId": id }))
                    .map_err(Into::into),
            ));
        }
        // Prepared turn metadata is stateless. Read it alongside the worker's item
        // page, which owns partial-history warnings. Retiring the scope cancels the read.
        if let (Some((id, client)), ClientRequest::ThreadTurnsList { params, .. }) =
            (&self.prepared_turns, &request)
            && params.thread_id == id.as_ref()
        {
            return tokio::select! {
                biased;
                () = self.commands.closed() => Err(io::Error::other(PreparedResumeEnded)),
                page = Box::pin(async {
                    if let Some(catalog) = &self.history_login
                        && !catalog.bound_login_is_current().await {
                        return Err(io::Error::other(crate::CloudRecoverySignInChanged));
                    }
                    let page = crate::cloud_backend::list_turns(client, params.clone()).await;
                    crate::cloud_backend::history_result(page, self.history_login.is_some())
                }) => page,
            };
        }
        // Catalog reads must not occupy the serialized send and attachment lane.
        if let (Some(catalog), ClientRequest::ModelList { params, .. }) = (&self.native, &request) {
            // Keep the catalog HTTP state out of the shared request future.
            return Ok(Box::pin(Self::model_list(catalog, params)).await);
        }
        if let (Some(catalog), ClientRequest::PluginInstalled { params, .. }) =
            (&self.plugin_catalog, &request)
            && params.cwds.is_none()
            && params.install_suggestion_plugin_names.is_none()
        {
            return Box::pin(catalog.installed()).await;
        }
        self.send(CloudOperation::Request(Box::new(request))).await
    }

    pub(crate) async fn resolve_server_request(
        &self,
        request_id: RequestId,
        result: JsonRpcResult,
    ) -> io::Result<()> {
        self.unit(CloudOperation::Resolve { request_id, result })
            .await
    }

    pub(crate) async fn reject_server_request(
        &self,
        request_id: RequestId,
        error: JSONRPCErrorError,
    ) -> io::Result<()> {
        self.unit(CloudOperation::Reject { request_id, error })
            .await
    }
}

#[cfg(test)]
#[path = "cloud_tests.rs"]
mod tests;
