use crate::event_transport::AnalyticsEventTransport;
use crate::event_transport::retain_http_events;
use crate::events::AppServerRpcTransport;
use crate::events::GuardianReviewAnalyticsResult;
use crate::events::GuardianReviewTrackContext;
use crate::events::TrackEventRequest;
use crate::events::TrackEventsRequest;
use crate::events::current_runtime_metadata;
use crate::facts::AnalyticsFact;
use crate::facts::AnalyticsJsonRpcError;
use crate::facts::AppInvocation;
use crate::facts::AppMentionedInput;
use crate::facts::AppUsedInput;
use crate::facts::ArtifactOperation;
use crate::facts::ArtifactOperationInput;
use crate::facts::CodexGoalEvent;
use crate::facts::CustomAnalyticsFact;
use crate::facts::ElicitationType;
use crate::facts::ExternalAgentConfigImportCompletedInput;
use crate::facts::ExternalAgentConfigImportFailureInput;
use crate::facts::HookRunFact;
use crate::facts::HookRunInput;
use crate::facts::ImagePreparationFact;
use crate::facts::McpToolCallElicitation;
use crate::facts::PluginEventMetadata;
use crate::facts::PluginInstallFailedInput;
use crate::facts::PluginInstallRequested;
use crate::facts::PluginInstallRequestedInput;
use crate::facts::PluginInstallSource;
use crate::facts::PluginMeasurementsInput;
use crate::facts::PluginState;
use crate::facts::PluginStateChangedInput;
use crate::facts::SkillInvocation;
use crate::facts::SkillInvokedInput;
use crate::facts::SubAgentThreadStartedInput;
use crate::facts::TrackEventsContext;
use crate::facts::TurnCodexErrorFact;
use crate::facts::TurnProfileFact;
use crate::facts::TurnResolvedConfigFact;
use crate::facts::TurnTokenUsageFact;
use crate::guardian_v2::GuardianV2Event;
use crate::now_unix_millis;
use crate::product_attribution::MAX_THREAD_PRODUCTS;
use crate::product_attribution::ThreadProductUpdate;
use crate::product_attribution::ThreadProducts;
use crate::product_attribution::product_event_batches;
use crate::reducer::AnalyticsReducer;
use crate::reducer::MAX_PLUGIN_MEASUREMENTS_PER_BATCH;
use crate::reducer::tracked_tool_item_id;
use crate::reducer::valid_plugin_measurement_identifier;
use crate::reducer::valid_plugin_measurement_row;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::ClientResponsePayload;
use codex_app_server_protocol::InitializeParams;
use codex_app_server_protocol::ItemCompletedNotification;
use codex_app_server_protocol::ItemStartedNotification;
use codex_app_server_protocol::JSONRPCErrorError;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::ServerRequest;
use codex_app_server_protocol::ServerResponse;
use codex_app_server_protocol::Turn;
use codex_app_server_protocol::TurnCompletedNotification;
use codex_app_server_protocol::TurnError;
use codex_app_server_protocol::TurnItemsView;
use codex_app_server_protocol::TurnStartedNotification;
use codex_app_server_protocol::TurnStatus;
use codex_app_server_protocol::item_event_to_server_notification;
use codex_features::RuntimeAuthMode;
use codex_http_client::OPENAI_ORGANIZATION_HEADER;
use codex_http_client::OPENAI_PROJECT_HEADER;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_model_provider::ChatgptBaseUrl;
use codex_plugin::PluginId;
use codex_plugin::PluginTelemetryMetadata;
use codex_protocol::ThreadId;
use codex_protocol::items::CollabAgentToolCallItem;
use codex_protocol::items::CollabAgentToolCallStatus;
use codex_protocol::items::TurnItem;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::request_permissions::RequestPermissionsResponse;
use codex_runtime_agent_instance::RuntimeAuthSlot;
use http::HeaderMap;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::oneshot;

const ANALYTICS_EVENTS_QUEUE_SIZE: usize = 256;
const ANALYTICS_EVENTS_TIMEOUT: Duration = Duration::from_secs(10);
// Covers two sequential POSTs plus queue/barrier scheduling; additional queued sends remain best-effort.
const ANALYTICS_EVENTS_FLUSH_TIMEOUT: Duration = Duration::from_secs(25);
const ANALYTICS_EVENT_DEDUPE_MAX_KEYS: usize = 4096;

pub(crate) enum AnalyticsEventsQueueMessage {
    Fact(Box<AnalyticsFact>),
    ThreadProduct {
        thread_id: String,
        product_sku: Option<String>,
        generation: u64,
    },
    Flush(oneshot::Sender<()>),
}

#[derive(Clone)]
pub(crate) struct AnalyticsEventsQueue {
    pub(crate) sender: mpsc::Sender<AnalyticsEventsQueueMessage>,
    pub(crate) product_generation: Arc<AtomicU64>,
    pub(crate) app_used_emitted_keys: Arc<Mutex<HashSet<(String, String)>>>,
    pub(crate) plugin_used_emitted_keys: Arc<Mutex<HashSet<(String, String)>>>,
}

#[derive(Clone)]
pub struct AnalyticsEventsClient {
    queue: Option<AnalyticsEventsQueue>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum AnalyticsEventsDestination {
    Http {
        base_url: ChatgptBaseUrl,
        api_key_headers: HeaderMap,
    },
    #[cfg(debug_assertions)]
    CaptureFile { path: PathBuf },
}

impl AnalyticsEventsDestination {
    fn from_base_url(base_url: ChatgptBaseUrl, headers: HeaderMap) -> Self {
        let capture_file = analytics_capture_file_from_env();
        let mut destination = Self::from_base_url_and_capture_file(base_url, capture_file);
        match &mut destination {
            Self::Http {
                api_key_headers, ..
            } => {
                // Model-provider secrets and gateway headers do not belong on analytics requests.
                for name in [OPENAI_ORGANIZATION_HEADER, OPENAI_PROJECT_HEADER] {
                    if let Some(value) = headers.get(name) {
                        api_key_headers.insert(name, value.clone());
                    }
                }
            }
            #[cfg(debug_assertions)]
            Self::CaptureFile { .. } => {}
        }
        destination
    }

    fn from_base_url_and_capture_file(
        base_url: ChatgptBaseUrl,
        capture_file: Option<PathBuf>,
    ) -> Self {
        #[cfg(debug_assertions)]
        if let Some(path) = capture_file {
            if let Err(err) = crate::analytics_capture::initialize(&path) {
                tracing::error!(
                    path = %path.display(),
                    "failed to initialize analytics event capture; network delivery remains disabled: {err}"
                );
            }
            tracing::warn!(
                path = %path.display(),
                "analytics event capture enabled; network delivery is disabled"
            );
            return Self::CaptureFile { path };
        }

        #[cfg(not(debug_assertions))]
        let _ = capture_file;

        Self::Http {
            base_url,
            api_key_headers: HeaderMap::new(),
        }
    }

    fn url_for_auth(&self, auth: &CodexAuth) -> Option<String> {
        match self {
            Self::Http { base_url, .. } => {
                let base_url = base_url.resolve(auth).trim_end_matches('/');
                Some(format!("{base_url}/codex/analytics-events/events"))
            }
            #[cfg(debug_assertions)]
            Self::CaptureFile { .. } => None,
        }
    }
}

fn analytics_capture_file_from_env() -> Option<PathBuf> {
    #[cfg(debug_assertions)]
    {
        std::env::var_os(crate::analytics_capture::ANALYTICS_EVENTS_CAPTURE_FILE_ENV_VAR)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    }

    #[cfg(not(debug_assertions))]
    None
}

impl AnalyticsEventsQueue {
    fn new(
        auth_manager: Arc<AuthManager>,
        destination: AnalyticsEventsDestination,
        runtime_auth: Option<(RuntimeAuthSlot, RuntimeAuthMode)>,
        event_transport: Option<Arc<dyn AnalyticsEventTransport>>,
    ) -> Self {
        let (sender, mut receiver) = mpsc::channel(ANALYTICS_EVENTS_QUEUE_SIZE);
        let product_generation = Arc::new(AtomicU64::new(0));
        let worker_product_generation = Arc::clone(&product_generation);
        tokio::spawn(async move {
            let mut reducer = AnalyticsReducer::default();
            let mut thread_products = ThreadProducts::default();
            let mut registered_generation = 0;
            while let Some(input) = receiver.recv().await {
                let generation = worker_product_generation.load(Ordering::Acquire);
                if generation != registered_generation {
                    // A dropped registration invalidates both current and queued attribution.
                    thread_products = ThreadProducts::default();
                    registered_generation = generation;
                }
                let input = match input {
                    AnalyticsEventsQueueMessage::Fact(input) => *input,
                    AnalyticsEventsQueueMessage::ThreadProduct {
                        thread_id,
                        product_sku,
                        generation,
                    } => {
                        if generation != registered_generation {
                            continue;
                        }
                        // Pending tool events belong to the configuration that collected them.
                        let mut events = Vec::new();
                        if thread_products.get(&thread_id) != product_sku.as_deref() {
                            reducer.flush_thread(&thread_id, &mut events);
                        }
                        if product_sku.is_some()
                            && !thread_products.products.contains_key(&thread_id)
                            && thread_products.products.len() >= MAX_THREAD_PRODUCTS
                            && let Some(evicted) = thread_products.registered_threads.front()
                        {
                            reducer.flush_thread(evicted, &mut events);
                        }
                        send_track_events(
                            &auth_manager,
                            &destination,
                            events,
                            &thread_products,
                            runtime_auth.as_ref(),
                            event_transport.as_ref(),
                        )
                        .await;
                        thread_products.register(thread_id, product_sku);
                        continue;
                    }
                    AnalyticsEventsQueueMessage::Flush(done_tx) => {
                        let mut events = Vec::new();
                        reducer.flush(&mut events);
                        send_track_events(
                            &auth_manager,
                            &destination,
                            events,
                            &thread_products,
                            runtime_auth.as_ref(),
                            event_transport.as_ref(),
                        )
                        .await;
                        let _ = done_tx.send(());
                        continue;
                    }
                };
                let mut events = Vec::new();
                reducer.ingest(input, &mut events).await;
                send_track_events(
                    &auth_manager,
                    &destination,
                    events,
                    &thread_products,
                    runtime_auth.as_ref(),
                    event_transport.as_ref(),
                )
                .await;
            }
        });
        Self {
            sender,
            product_generation,
            app_used_emitted_keys: Arc::new(Mutex::new(HashSet::new())),
            plugin_used_emitted_keys: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    fn try_send(&self, input: AnalyticsFact) {
        if let Err(error) = self
            .sender
            .try_send(AnalyticsEventsQueueMessage::Fact(Box::new(input)))
        {
            report_queue_drop("fact", error);
        }
    }

    pub(crate) fn should_enqueue_app_used(
        &self,
        tracking: &TrackEventsContext,
        app: &AppInvocation,
    ) -> bool {
        let Some(connector_id) = app.connector_id.as_ref() else {
            return true;
        };
        let mut emitted = self
            .app_used_emitted_keys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if emitted.len() >= ANALYTICS_EVENT_DEDUPE_MAX_KEYS {
            emitted.clear();
        }
        emitted.insert((tracking.turn_id.clone(), connector_id.clone()))
    }

    pub(crate) fn should_enqueue_plugin_used(
        &self,
        tracking: &TrackEventsContext,
        plugin: &PluginTelemetryMetadata,
    ) -> bool {
        let mut emitted = self
            .plugin_used_emitted_keys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if emitted.len() >= ANALYTICS_EVENT_DEDUPE_MAX_KEYS {
            emitted.clear();
        }
        let Some(plugin_id) = plugin
            .plugin_id
            .as_ref()
            .map(PluginId::as_key)
            .or_else(|| plugin.remote_plugin_id.clone())
        else {
            return true;
        };
        emitted.insert((tracking.turn_id.clone(), plugin_id))
    }
}

fn report_queue_drop(kind: &'static str, error: TrySendError<AnalyticsEventsQueueMessage>) {
    let reason = match error {
        TrySendError::Full(_) => "full",
        TrySendError::Closed(_) => "closed",
    };
    tracing::warn!(
        name: "codex.analytics.queue_drop",
        target: "codex_analytics::delivery",
        message = "analytics queue dropped item",
        event.name = "codex.analytics.queue_drop",
        kind,
        reason,
    );
}

impl AnalyticsEventsClient {
    /// Registers this thread's product attribution without changing authentication.
    /// A full queue clears shared attribution until threads register again, without blocking startup.
    pub fn update_thread_product_sku(&self, thread_id: ThreadId, update: ThreadProductUpdate) {
        let product_sku = match update {
            ThreadProductUpdate::Set(product) => Some(product),
            ThreadProductUpdate::Clear => None,
        };
        let Some(queue) = &self.queue else {
            return;
        };
        if let Err(error) = queue
            .sender
            .try_send(AnalyticsEventsQueueMessage::ThreadProduct {
                thread_id: thread_id.to_string(),
                product_sku,
                generation: queue.product_generation.load(Ordering::Acquire),
            })
        {
            queue.product_generation.fetch_add(1, Ordering::AcqRel);
            report_queue_drop("thread_product", error);
        }
    }

    pub fn new(
        auth_manager: Arc<AuthManager>,
        base_url: impl Into<ChatgptBaseUrl>,
        analytics_enabled: Option<bool>,
    ) -> Self {
        Self::new_with_runtime(
            auth_manager,
            base_url,
            analytics_enabled,
            /*runtime_auth*/ None,
            /*api_key_headers*/ HeaderMap::new(),
        )
    }

    /// Installs a host-owned transport for events selected by the host.
    ///
    /// The host owns envelope construction, policy, identity refresh, and bounded delivery.
    /// Disabled analytics and local capture never invoke the transport. Rebinding through
    /// `for_auth_context` resets it to HTTP so an old actor's transport cannot follow a new actor.
    pub fn new_with_event_transport(
        auth_manager: Arc<AuthManager>,
        base_url: impl Into<ChatgptBaseUrl>,
        analytics_enabled: Option<bool>,
        event_transport: Arc<dyn AnalyticsEventTransport>,
    ) -> Self {
        let destination =
            AnalyticsEventsDestination::from_base_url(base_url.into(), HeaderMap::new());
        Self {
            queue: (analytics_enabled != Some(false)).then(|| {
                AnalyticsEventsQueue::new(
                    auth_manager,
                    destination,
                    /*runtime_auth*/ None,
                    Some(event_transport),
                )
            }),
        }
    }

    /// Share runtime identity for OpenAI delivery; file capture never authenticates.
    pub fn new_with_runtime(
        auth_manager: Arc<AuthManager>,
        base_url: impl Into<ChatgptBaseUrl>,
        analytics_enabled: Option<bool>,
        runtime_auth: Option<(RuntimeAuthSlot, RuntimeAuthMode)>,
        api_key_headers: HeaderMap,
    ) -> Self {
        let base_url = base_url.into();
        let runtime_auth = runtime_auth.filter(|_| match &base_url {
            ChatgptBaseUrl::Default => true,
            ChatgptBaseUrl::Configured(url) => {
                codex_http_client::classify_openai_api_url(url)
                    != codex_http_client::OpenAiDestination::Other
            }
        });
        let destination = AnalyticsEventsDestination::from_base_url(base_url, api_key_headers);
        Self {
            queue: (analytics_enabled != Some(false)).then(|| {
                AnalyticsEventsQueue::new(
                    Arc::clone(&auth_manager),
                    destination,
                    runtime_auth,
                    /*event_transport*/ None,
                )
            }),
        }
    }

    /// Give a resumed actor its own queue while preserving the caller's analytics setting.
    pub fn for_auth_context(
        &self,
        auth_manager: Arc<AuthManager>,
        base_url: String,
        runtime_auth: Option<(RuntimeAuthSlot, RuntimeAuthMode)>,
        api_key_headers: HeaderMap,
    ) -> Self {
        Self::new_with_runtime(
            auth_manager,
            base_url,
            Some(self.queue.is_some()),
            runtime_auth,
            api_key_headers,
        )
    }

    pub fn disabled() -> Self {
        Self { queue: None }
    }

    pub async fn flush(&self) {
        let Some(queue) = self.queue.as_ref() else {
            return;
        };
        let (done_tx, done_rx) = oneshot::channel();
        let flushed = tokio::time::timeout(ANALYTICS_EVENTS_FLUSH_TIMEOUT, async {
            if queue
                .sender
                .send(AnalyticsEventsQueueMessage::Flush(done_tx))
                .await
                .is_err()
            {
                return false;
            }
            done_rx.await.is_ok()
        })
        .await;

        if !matches!(flushed, Ok(true)) {
            tracing::warn!("timed out or failed while flushing analytics events");
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.queue.is_some()
    }

    pub fn track_plugin_measurements(&self, mut input: PluginMeasurementsInput) {
        if input.rows.is_empty()
            || input.rows.len() > MAX_PLUGIN_MEASUREMENTS_PER_BATCH
            || !valid_plugin_measurement_identifier(&input.operation)
        {
            return;
        }
        input.rows.retain(valid_plugin_measurement_row);
        if input.rows.is_empty() {
            return;
        }
        self.record_fact(AnalyticsFact::Custom(
            CustomAnalyticsFact::PluginMeasurements(input),
        ));
    }

    pub fn track_skill_invocations(
        &self,
        tracking: TrackEventsContext,
        invocations: Vec<SkillInvocation>,
    ) {
        if invocations.is_empty() {
            return;
        }
        self.record_fact(AnalyticsFact::Custom(CustomAnalyticsFact::SkillInvoked(
            SkillInvokedInput {
                tracking,
                invocations,
            },
        )));
    }

    pub fn track_artifact_operation(
        &self,
        tracking: TrackEventsContext,
        operation: ArtifactOperation,
    ) {
        self.record_fact(AnalyticsFact::Custom(
            CustomAnalyticsFact::ArtifactOperation(ArtifactOperationInput {
                tracking,
                operation,
            }),
        ));
    }

    pub fn track_initialize(
        &self,
        connection_id: u64,
        params: InitializeParams,
        product_client_id: String,
        rpc_transport: AppServerRpcTransport,
    ) {
        self.record_fact(AnalyticsFact::Initialize {
            connection_id,
            params,
            product_client_id,
            runtime: current_runtime_metadata(),
            rpc_transport,
        });
    }

    pub fn track_subagent_thread_started(&self, input: SubAgentThreadStartedInput) {
        self.record_fact(AnalyticsFact::Custom(
            CustomAnalyticsFact::SubAgentThreadStarted(input),
        ));
    }

    /// Logs Guardian turn and tool events that bypass the app-server listener.
    pub fn track_guardian_session_event(&self, thread_id: ThreadId, event: &Event) {
        if let Some(notification) = session_event_to_analytics_notification(thread_id, event) {
            self.track_notification(&notification);
        }
    }

    pub fn track_collab_tool_call(
        &self,
        turn_id: String,
        mut item: CollabAgentToolCallItem,
        started_at_ms: i64,
        completed_at_ms: i64,
    ) {
        let thread_id = item.sender_thread_id.to_string();
        let completed_item = codex_app_server_protocol::ThreadItemPayload::from(
            TurnItem::CollabAgentToolCall(item.clone()),
        );
        item.status = CollabAgentToolCallStatus::InProgress;

        self.track_notification(&ServerNotification::ItemStarted(
            ItemStartedNotification::new(
                thread_id.clone(),
                turn_id.clone(),
                codex_app_server_protocol::ThreadItemPayload::from(TurnItem::CollabAgentToolCall(
                    item,
                )),
                started_at_ms,
            ),
        ));
        self.track_notification(&ServerNotification::ItemCompleted(
            ItemCompletedNotification::new(
                thread_id,
                turn_id,
                completed_item,
                Some(started_at_ms),
                completed_at_ms,
            ),
        ));
    }

    pub fn track_code_mode_tool_call(&self, input: crate::facts::CodeModeToolCallFact) {
        self.record_fact(AnalyticsFact::Custom(
            CustomAnalyticsFact::CodeModeToolCall(input),
        ));
    }

    pub fn track_control_tool_call(&self, input: crate::facts::ControlToolCallFact) {
        self.record_fact(AnalyticsFact::Custom(CustomAnalyticsFact::ControlToolCall(
            input,
        )));
    }

    pub fn track_guardian_review(
        &self,
        tracking: &GuardianReviewTrackContext,
        result: GuardianReviewAnalyticsResult,
        completed_at_ms: u64,
        elapsed: Duration,
    ) {
        self.record_fact(AnalyticsFact::Custom(CustomAnalyticsFact::GuardianReview(
            Box::new(tracking.event_params(result, completed_at_ms, elapsed)),
        )));
    }

    pub fn track_app_mentioned(&self, tracking: TrackEventsContext, mentions: Vec<AppInvocation>) {
        if mentions.is_empty() {
            return;
        }
        self.record_fact(AnalyticsFact::Custom(CustomAnalyticsFact::AppMentioned(
            AppMentionedInput { tracking, mentions },
        )));
    }

    pub fn track_request(
        &self,
        connection_id: u64,
        request_id: RequestId,
        request: &ClientRequest,
    ) {
        if let ClientRequest::TurnInterrupt { params, .. } = request {
            if params.turn_id.is_empty() {
                return;
            }
            self.record_fact(AnalyticsFact::ExplicitClientInterruptRequest {
                connection_id,
                request_id,
                turn_id: params.turn_id.clone(),
                requested_at_ms: now_unix_millis(),
            });
            return;
        }
        if !matches!(
            request,
            ClientRequest::TurnStart { .. } | ClientRequest::TurnSteer { .. }
        ) {
            return;
        }
        self.record_fact(AnalyticsFact::ClientRequest {
            connection_id,
            request_id,
            request: Box::new(request.clone()),
        });
    }

    pub fn track_app_used(
        &self,
        tracking: TrackEventsContext,
        app: AppInvocation,
        elicitation_type: Option<ElicitationType>,
    ) {
        let Some(queue) = self.queue.as_ref() else {
            return;
        };
        if !queue.should_enqueue_app_used(&tracking, &app) {
            return;
        }
        self.record_fact(AnalyticsFact::Custom(CustomAnalyticsFact::AppUsed(
            AppUsedInput {
                tracking,
                app,
                elicitation_type,
            },
        )));
    }

    pub fn track_mcp_tool_call_elicitation(&self, input: McpToolCallElicitation) {
        self.record_fact(AnalyticsFact::Custom(
            CustomAnalyticsFact::McpToolCallElicitation(input),
        ));
    }

    pub fn track_hook_run(&self, tracking: TrackEventsContext, hook: HookRunFact) {
        self.record_fact(AnalyticsFact::Custom(CustomAnalyticsFact::HookRun(
            HookRunInput { tracking, hook },
        )));
    }

    pub fn track_plugin_used(&self, tracking: TrackEventsContext, plugin: PluginTelemetryMetadata) {
        let Some(queue) = self.queue.as_ref() else {
            return;
        };
        if !queue.should_enqueue_plugin_used(&tracking, &plugin) {
            return;
        }
        self.record_fact(AnalyticsFact::Custom(CustomAnalyticsFact::PluginUsed(
            crate::facts::PluginUsedInput { tracking, plugin },
        )));
    }

    pub fn track_plugin_install_requested(
        &self,
        tracking: TrackEventsContext,
        request: PluginInstallRequested,
    ) {
        self.record_fact(AnalyticsFact::Custom(
            CustomAnalyticsFact::PluginInstallRequested(PluginInstallRequestedInput {
                tracking,
                request,
            }),
        ));
    }

    pub fn track_compaction(&self, event: crate::facts::CodexCompactionEvent) {
        self.record_fact(AnalyticsFact::Custom(CustomAnalyticsFact::Compaction(
            Box::new(event),
        )));
    }

    pub fn track_realtime_session_updated(&self, thread_id: String, realtime_session_id: String) {
        self.record_fact(AnalyticsFact::RealtimeSessionUpdated {
            thread_id,
            realtime_session_id,
        });
    }

    pub fn track_guardian_v2_event(&self, event: GuardianV2Event) {
        self.record_fact(AnalyticsFact::Custom(CustomAnalyticsFact::GuardianV2(
            Box::new(event),
        )));
    }

    pub fn track_goal_event(&self, event: CodexGoalEvent) {
        self.record_fact(AnalyticsFact::Custom(CustomAnalyticsFact::Goal(Box::new(
            event,
        ))));
    }

    pub fn track_model_fallback(&self, event: crate::CodexModelFallbackEvent) {
        self.record_fact(AnalyticsFact::Custom(CustomAnalyticsFact::ModelFallback {
            event: Box::new(event),
            occurred_at_ms: crate::now_unix_millis(),
        }));
    }

    pub fn track_thread_hint_status(&self, event: crate::thread_hint::ThreadHintStatusEvent) {
        self.record_fact(AnalyticsFact::Custom(
            CustomAnalyticsFact::ThreadHintStatus(Box::new(event)),
        ));
    }

    pub fn track_mcp_runtime_refresh(
        &self,
        event: crate::mcp_runtime_refresh::McpRuntimeRefreshEvent,
    ) {
        self.record_fact(AnalyticsFact::Custom(
            CustomAnalyticsFact::McpRuntimeRefresh(Box::new(event)),
        ));
    }

    pub fn track_image_preparation(&self, fact: ImagePreparationFact) {
        self.record_fact(AnalyticsFact::Custom(
            CustomAnalyticsFact::ImagePreparation(Box::new(fact)),
        ));
    }

    pub fn track_turn_resolved_config(&self, fact: TurnResolvedConfigFact) {
        self.record_fact(AnalyticsFact::Custom(
            CustomAnalyticsFact::TurnResolvedConfig(Box::new(fact)),
        ));
    }

    pub fn track_turn_token_usage(&self, fact: TurnTokenUsageFact) {
        self.record_fact(AnalyticsFact::Custom(CustomAnalyticsFact::TurnTokenUsage(
            Box::new(fact),
        )));
    }

    pub fn track_turn_profile(&self, fact: TurnProfileFact) {
        self.record_fact(AnalyticsFact::Custom(CustomAnalyticsFact::TurnProfile(
            Box::new(fact),
        )));
    }

    pub fn track_turn_codex_error(&self, fact: TurnCodexErrorFact) {
        self.record_fact(AnalyticsFact::Custom(CustomAnalyticsFact::TurnCodexError(
            Box::new(fact),
        )));
    }

    /// Record the provenance of one user input after it is added to turn history.
    pub fn track_accepted_user_input(&self, turn_id: &str, used_dictation: Option<bool>) {
        self.record_fact(AnalyticsFact::Custom(
            CustomAnalyticsFact::AcceptedUserInput {
                turn_id: turn_id.to_owned(),
                used_dictation,
            },
        ));
    }

    pub fn track_plugin_installed(&self, plugin: PluginEventMetadata) {
        self.record_fact(AnalyticsFact::Custom(
            CustomAnalyticsFact::PluginStateChanged(PluginStateChangedInput {
                plugin,
                state: PluginState::Installed,
            }),
        ));
    }

    pub fn track_plugin_install_failed(
        &self,
        plugin: PluginEventMetadata,
        source: PluginInstallSource,
        error_type: String,
        sub_error_type: Option<String>,
    ) {
        self.record_fact(AnalyticsFact::Custom(
            CustomAnalyticsFact::PluginInstallFailed(PluginInstallFailedInput {
                plugin,
                source,
                error_type,
                sub_error_type,
            }),
        ));
    }

    pub fn track_external_agent_config_import_completed(
        &self,
        input: ExternalAgentConfigImportCompletedInput,
    ) {
        self.record_fact(AnalyticsFact::Custom(
            CustomAnalyticsFact::ExternalAgentConfigImportCompleted(input),
        ));
    }

    pub fn track_external_agent_config_import_failure(
        &self,
        input: ExternalAgentConfigImportFailureInput,
    ) {
        self.record_fact(AnalyticsFact::Custom(
            CustomAnalyticsFact::ExternalAgentConfigImportFailure(input),
        ));
    }

    pub fn track_plugin_uninstalled(&self, plugin: PluginTelemetryMetadata) {
        self.record_fact(AnalyticsFact::Custom(
            CustomAnalyticsFact::PluginStateChanged(PluginStateChangedInput {
                plugin: plugin.into(),
                state: PluginState::Uninstalled,
            }),
        ));
    }

    pub fn track_plugin_enabled(&self, plugin: PluginTelemetryMetadata) {
        self.record_fact(AnalyticsFact::Custom(
            CustomAnalyticsFact::PluginStateChanged(PluginStateChangedInput {
                plugin: plugin.into(),
                state: PluginState::Enabled,
            }),
        ));
    }

    pub fn track_plugin_disabled(&self, plugin: PluginTelemetryMetadata) {
        self.record_fact(AnalyticsFact::Custom(
            CustomAnalyticsFact::PluginStateChanged(PluginStateChangedInput {
                plugin: plugin.into(),
                state: PluginState::Disabled,
            }),
        ));
    }

    pub(crate) fn record_fact(&self, input: AnalyticsFact) {
        if let Some(queue) = self.queue.as_ref() {
            queue.try_send(input);
        }
    }

    pub fn track_response(
        &self,
        connection_id: u64,
        request_id: RequestId,
        response: &ClientResponsePayload,
    ) {
        self.track_response_inner(
            connection_id,
            request_id,
            response,
            /*thread_originator*/ None,
        );
    }

    pub fn track_response_with_thread_originator(
        &self,
        connection_id: u64,
        request_id: RequestId,
        response: &ClientResponsePayload,
        thread_originator: String,
    ) {
        self.track_response_inner(connection_id, request_id, response, Some(thread_originator));
    }

    fn track_response_inner(
        &self,
        connection_id: u64,
        request_id: RequestId,
        response: &ClientResponsePayload,
        thread_originator: Option<String>,
    ) {
        if !matches!(
            response,
            ClientResponsePayload::ThreadStart(_)
                | ClientResponsePayload::ThreadResume(_)
                | ClientResponsePayload::ThreadFork(_)
                | ClientResponsePayload::TurnStart(_)
                | ClientResponsePayload::TurnSteer(_)
                | ClientResponsePayload::TurnInterrupt(_)
        ) {
            return;
        }
        if serde_json::to_writer(std::io::sink(), response).is_err() {
            return;
        }
        self.record_fact(AnalyticsFact::ClientResponse {
            connection_id,
            request_id,
            response: Box::new(response.clone()),
            thread_originator,
        });
    }

    pub fn track_error_response(
        &self,
        connection_id: u64,
        request_id: RequestId,
        error: JSONRPCErrorError,
        error_type: Option<AnalyticsJsonRpcError>,
    ) {
        self.record_fact(AnalyticsFact::ErrorResponse {
            connection_id,
            request_id,
            error,
            error_type,
        });
    }

    pub fn track_server_request(&self, connection_id: u64, request: ServerRequest) {
        self.record_fact(AnalyticsFact::ServerRequest {
            connection_id,
            request: Box::new(request),
        });
    }

    pub fn track_server_response(&self, completed_at_ms: u64, response: ServerResponse) {
        self.record_fact(AnalyticsFact::ServerResponse {
            completed_at_ms,
            response: Box::new(response),
        });
    }

    pub fn track_effective_permissions_approval_response(
        &self,
        completed_at_ms: u64,
        request_id: RequestId,
        response: RequestPermissionsResponse,
    ) {
        self.record_fact(AnalyticsFact::EffectivePermissionsApprovalResponse {
            completed_at_ms,
            request_id,
            response: Box::new(response),
        });
    }

    pub fn track_server_request_aborted(&self, completed_at_ms: u64, request_id: RequestId) {
        self.record_fact(AnalyticsFact::ServerRequestAborted {
            completed_at_ms,
            request_id,
        });
    }

    /// Records analytics-relevant notifications without cloning ignored variants.
    pub fn track_notification(&self, notification: &ServerNotification) {
        match notification {
            ServerNotification::ThreadRealtimeStarted(started) => {
                self.record_fact(AnalyticsFact::RealtimeSessionStarted {
                    thread_id: started.thread_id.clone(),
                    realtime_session_id: started.realtime_session_id.clone(),
                    started_at: crate::now_unix_seconds(),
                });
                return;
            }
            ServerNotification::ThreadRealtimeClosed(closed) => {
                self.record_fact(AnalyticsFact::RealtimeSessionClosed {
                    thread_id: closed.thread_id.clone(),
                    closed_at: crate::now_unix_seconds(),
                });
                return;
            }
            _ => {}
        }
        if let ServerNotification::ThreadRealtimeItemAdded(handoff) = notification {
            if handoff.item.get("type").and_then(serde_json::Value::as_str)
                == Some("handoff_request")
            {
                self.record_fact(AnalyticsFact::RealtimeHandoffRequested {
                    thread_id: handoff.thread_id.clone(),
                });
            }
            return;
        }
        if !matches!(
            notification,
            ServerNotification::ThreadArchived(_)
                | ServerNotification::ThreadClosed(_)
                | ServerNotification::ThreadUnarchived(_)
                | ServerNotification::TurnStarted(_)
                | ServerNotification::TurnCompleted(_)
                | ServerNotification::TurnDiffUpdated(_)
                | ServerNotification::ItemStarted(_)
                | ServerNotification::ItemCompleted(_)
                | ServerNotification::ItemGuardianApprovalReviewStarted(_)
                | ServerNotification::ItemGuardianApprovalReviewCompleted(_)
        ) {
            return;
        }
        self.record_fact(AnalyticsFact::Notification(Box::new(notification.clone())));
    }
}

fn session_event_to_analytics_notification(
    thread_id: ThreadId,
    event: &Event,
) -> Option<ServerNotification> {
    let notification = match &event.msg {
        EventMsg::ItemStarted(started) => item_event_to_server_notification(
            event.msg.clone(),
            &started.thread_id.to_string(),
            &started.turn_id,
        ),
        EventMsg::ItemCompleted(completed) => item_event_to_server_notification(
            event.msg.clone(),
            &completed.thread_id.to_string(),
            &completed.turn_id,
        ),
        EventMsg::TurnStarted(started) => {
            ServerNotification::TurnStarted(TurnStartedNotification {
                thread_id: thread_id.to_string(),
                turn: Turn {
                    started_at: started.started_at,
                    root_turn_id: started.root_turn_id.clone(),
                    ..analytics_turn(&started.turn_id, TurnStatus::InProgress)
                },
            })
        }
        EventMsg::TurnComplete(completed) => {
            let error = completed.error.as_ref().map(|error| TurnError {
                message: String::new(),
                codex_error_info: error.codex_error_info.clone().map(Into::into),
                additional_details: None,
                misalignment: None,
            });
            let status = if error.is_some() {
                TurnStatus::Failed
            } else {
                TurnStatus::Completed
            };
            ServerNotification::TurnCompleted(TurnCompletedNotification {
                thread_id: thread_id.to_string(),
                turn: Turn {
                    error,
                    started_at: completed.started_at,
                    completed_at: completed.completed_at,
                    duration_ms: completed.duration_ms,
                    ..analytics_turn(&completed.turn_id, status)
                },
            })
        }
        EventMsg::TurnAborted(aborted) => {
            ServerNotification::TurnCompleted(TurnCompletedNotification {
                thread_id: thread_id.to_string(),
                turn: Turn {
                    started_at: aborted.started_at,
                    completed_at: aborted.completed_at,
                    duration_ms: aborted.duration_ms,
                    ..analytics_turn(
                        aborted.turn_id.as_deref().unwrap_or(&event.id),
                        TurnStatus::Interrupted,
                    )
                },
            })
        }
        // Legacy tool events accompany canonical items. Messages, reasoning, and review
        // content must not enter the analytics queue.
        _ => return None,
    };
    match &notification {
        ServerNotification::ItemStarted(ItemStartedNotification { item, .. })
        | ServerNotification::ItemCompleted(ItemCompletedNotification { item, .. }) => {
            tracked_tool_item_id(&item.payload)?;
        }
        _ => {}
    }
    Some(notification)
}

fn analytics_turn(turn_id: &str, status: TurnStatus) -> Turn {
    Turn {
        id: turn_id.to_string(),
        client_turn_id: None,
        root_turn_id: None,
        items: Vec::new(),
        items_view: TurnItemsView::NotLoaded,
        status,
        error: None,
        started_at: None,
        completed_at: None,
        duration_ms: None,
    }
}

async fn send_track_events(
    auth_manager: &AuthManager,
    destination: &AnalyticsEventsDestination,
    mut events: Vec<TrackEventRequest>,
    thread_products: &ThreadProducts,
    runtime_auth: Option<&(RuntimeAuthSlot, RuntimeAuthMode)>,
    event_transport: Option<&Arc<dyn AnalyticsEventTransport>>,
) {
    if events.is_empty() {
        return;
    }

    let Some((auth, http_client_factory)) = auth_manager.auth_with_http_client_factory().await
    else {
        return;
    };
    if auth.is_api_key_auth() {
        events.retain(TrackEventRequest::can_send_with_api_key_auth);
    } else if !auth.uses_codex_backend() {
        return;
    }
    if events.is_empty() {
        return;
    }

    // Product streams are capped by product_event_batches. Parallel streams add no
    // timeout waves to the existing sequential isolated-event request splitting.
    let mut requests = tokio::task::JoinSet::new();
    for (product_sku, events) in product_event_batches(events, thread_products) {
        let (auth, destination, factory) = (
            auth.clone(),
            destination.clone(),
            http_client_factory.clone(),
        );
        let product_sku = product_sku.map(str::to_string);
        let runtime_auth = runtime_auth.cloned();
        let event_transport = event_transport.cloned();
        requests.spawn(async move {
            for events in track_event_request_batches(events) {
                let events = match (&destination, event_transport.as_deref()) {
                    (AnalyticsEventsDestination::Http { .. }, Some(transport)) => {
                        retain_http_events(events, product_sku.as_deref(), transport).await
                    }
                    _ => events,
                };
                send_track_events_request(
                    &auth,
                    &destination,
                    events,
                    &factory,
                    product_sku.as_deref(),
                    runtime_auth.as_ref(),
                )
                .await;
            }
        });
    }
    while let Some(result) = requests.join_next().await {
        if let Err(error) = result {
            tracing::warn!(%error, "analytics product stream failed");
        }
    }
}

fn track_event_request_batches(events: Vec<TrackEventRequest>) -> Vec<Vec<TrackEventRequest>> {
    let mut batches = Vec::new();
    let mut current_batch = Vec::new();

    for event in events {
        if event.should_send_in_isolated_request() {
            if !current_batch.is_empty() {
                batches.push(current_batch);
                current_batch = Vec::new();
            }
            batches.push(vec![event]);
        } else {
            current_batch.push(event);
        }
    }

    if !current_batch.is_empty() {
        batches.push(current_batch);
    }

    batches
}

async fn send_track_events_request(
    auth: &CodexAuth,
    destination: &AnalyticsEventsDestination,
    events: Vec<TrackEventRequest>,
    http_client_factory: &codex_http_client::HttpClientFactory,
    product_sku: Option<&str>,
    runtime_auth: Option<&(RuntimeAuthSlot, RuntimeAuthMode)>,
) {
    if events.is_empty() {
        return;
    }

    let payload = TrackEventsRequest { events };

    #[cfg(debug_assertions)]
    if capture_track_events_request(destination, &payload) {
        return;
    }

    let Some(url) = destination.url_for_auth(auth) else {
        return;
    };
    if runtime_auth.is_some()
        && let Err(error) = codex_model_provider::validate_runtime_destination(Some(&url))
    {
        tracing::warn!("failed to authenticate events request: {error}");
        return;
    }
    let runtime = match runtime_auth {
        Some((slot, mode)) => {
            let Some(manager) = slot.get() else {
                tracing::warn!("runtime authentication has not been initialized for events");
                return;
            };
            Some((Arc::clone(manager), *mode))
        }
        None => None,
    };
    let headers = match destination {
        AnalyticsEventsDestination::Http {
            api_key_headers, ..
        } if auth.is_api_key_auth() => api_key_headers.clone(),
        _ => HeaderMap::new(),
    };
    let resolved = async {
        let resolved =
            codex_model_provider::auth_provider_for_request(auth, runtime.as_ref(), &headers)
                .await?;
        let factory = resolved.bind_http_client_factory(http_client_factory.clone())?;
        resolved
            .auth
            .apply_auth_headers(headers)
            .await
            .map(|headers| (headers, factory))
    }
    .await;
    let (headers, factory) = match resolved {
        Ok(resolved) => resolved,
        Err(error) => {
            tracing::warn!("failed to authenticate events request: {error}");
            return;
        }
    };
    let client = codex_login::default_client::create_client_for_route_async(
        factory,
        url.clone(),
        codex_http_client::ClientRouteClass::Api,
        codex_login::default_client::ClientRedirectPolicy::Default,
    )
    .await;
    let client = match client {
        Ok(client) => client,
        Err(error) => {
            tracing::warn!(%error, "failed to build events client");
            return;
        }
    };
    let mut request = client
        .post(&url)
        .timeout(ANALYTICS_EVENTS_TIMEOUT)
        .headers(headers)
        .header("Content-Type", "application/json")
        .json(&payload);
    if let Some(product_sku) = product_sku {
        request = request.header("X-OpenAI-Product-Sku", product_sku);
    }
    // Error bodies and request errors can contain private data.
    let reason = match request.send().await {
        Ok(response) if response.status().is_success() => return,
        Ok(response) if response.status().is_client_error() => "4xx",
        Ok(response) if response.status().is_server_error() => "5xx",
        Ok(_) => "other_status",
        Err(_) => "request",
    };
    tracing::warn!(
        name: "codex.analytics.delivery_failed",
        target: "codex_analytics::delivery",
        message = "analytics delivery failed",
        event.name = "codex.analytics.delivery_failed",
        reason,
        event_count = payload.events.len(),
    );
}

#[cfg(debug_assertions)]
fn capture_track_events_request(
    destination: &AnalyticsEventsDestination,
    payload: &TrackEventsRequest,
) -> bool {
    let AnalyticsEventsDestination::CaptureFile { path } = destination else {
        return false;
    };

    use std::sync::PoisonError;
    static CAPTURE_LOCK: Mutex<()> = Mutex::new(());
    let _capture_guard = CAPTURE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    if let Err(err) = crate::analytics_capture::append_payload(path, payload) {
        tracing::error!(
            path = %path.display(),
            "failed to capture analytics events; network delivery remains disabled: {err}"
        );
    }
    true
}

#[cfg(test)]
#[path = "client_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "client_runtime_auth_tests.rs"]
mod runtime_auth_tests;
