//! Publish the selected turns after Sentry accepts a customer’s feedback.

use super::*;
use codex_app_server_protocol::FeedbackModelRequestShare;
use codex_cloud_config::configured_discovery_url;
use codex_core::config::ProjectLayers;
use codex_login::AuthOwner;
use codex_model_provider::provider_uses_first_party_auth_path;
use codex_otel::auth_storage::AuthStorageOriginator;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_rollout::RolloutRecorder;
use url::Url;

pub(super) struct ModelRequestShare {
    owner: AuthOwner,
    auth_manager: Arc<AuthManager>,
    config_manager: ConfigManager,
    config: Arc<Config>,
    pub(super) session_id: codex_protocol::SessionId,
    thread_id: ThreadId,
    turn_ids: Vec<String>,
}

impl ModelRequestShare {
    pub(super) async fn prepare(
        feedback: &FeedbackRequestProcessor,
        report_auth: Option<&CodexAuth>,
        account: &FeedbackModelRequestShare,
        thread_id: ThreadId,
        selected_turn_id: &str,
    ) -> Option<Self> {
        let manager = &feedback.auth_manager;
        let auth = report_auth?;
        if manager.is_workload_identity_selected()
            || !matches!(
                auth,
                CodexAuth::Chatgpt(_) | CodexAuth::ChatgptAuthTokens(_)
            )
            || auth.get_chatgpt_user_id().as_ref() != Some(&account.user_id)
            || auth.get_account_id().as_ref() != Some(&account.chatgpt_account_id)
        {
            return None;
        }
        let owner = manager.auth_owner_for(auth)?;
        let thread = feedback.thread_manager.get_thread(thread_id).await.ok()?;
        let config = thread.config().await;
        if !allows_direct_share(&config) {
            return None;
        }
        let store = feedback.thread_manager.thread_store();
        let turn_ids = share_turn_ids(&thread, store.as_ref(), selected_turn_id).await?;
        Some(Self {
            owner,
            auth_manager: Arc::clone(manager),
            config_manager: feedback.config_manager.clone(),
            config,
            session_id: thread.startup_metadata().session_id,
            thread_id,
            turn_ids,
        })
    }

    async fn checked_config(&self) -> Option<Config> {
        let current = &self.config;
        // thread/start can select a provider outside the config layers. Managed
        // requirements still take precedence over this session selection.
        let mut session = current.workspace_routing_session();
        session.config_layer_stack = session
            .config_layer_stack
            .with_session_config(
                toml::toml! { model_provider = (current.model_provider_id.as_str()) }.into(),
            )
            .ok()?;
        let retained = self
            .config_manager
            .load_workspace_routing_config(Some(&session), ProjectLayers::Refreshed)
            .await
            .ok()?;
        (allows_direct_share(&retained)
            && retained.model_provider_id == current.model_provider_id
            && retained.model_provider == current.model_provider
            && retained.chatgpt_base_url == current.chatgpt_base_url)
            .then_some(retained)
    }

    pub(super) async fn publish(self, report_id: String, setups: Arc<Semaphore>) {
        // Setup may outlive the deadline to finish saving rotated credentials.
        // Bound it separately so detached work cannot exhaust feedback upload slots.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let send = async {
            let permit = setups.try_acquire_owned().ok()?;
            let retained = self.checked_config().await?;
            let discovery_url =
                configured_discovery_url(&retained.config_layer_stack).map(str::to_owned);
            let provider = codex_model_provider::create_model_provider(
                retained.model_provider.clone(),
                Some(self.auth_manager.clone()),
            );
            let setup = async move {
                let _permit = permit;
                let factory = retained.http_client_factory();
                let policy = factory.network_policy().clone().for_current_account();
                codex_model_provider::resolve_request(
                    provider.as_ref(),
                    /*scope*/ None,
                    Some(&retained.workspace_routing_context()),
                    factory.with_network_policy(policy),
                )
                .await
                .ok()
            };
            let setup = tokio::spawn(AuthStorageOriginator::current().scope(setup));
            let request = setup.await.ok()??;
            let after = self.checked_config().await?.config_layer_stack;
            if discovery_url.as_deref() != configured_discovery_url(&after) {
                return None;
            }
            // Discovery reloads policy independently, so check the actual destination.
            if let Some(required) = &after.requirements_toml().chatgpt_base_url
                && Url::parse(required).ok()?.origin()
                    != Url::parse(&request.api_provider.base_url).ok()?.origin()
            {
                return None;
            }
            if request.auth_owner.as_ref() != Some(&self.owner) || !self.owner.is_current() {
                return None;
            }
            BackendClient::share_feedback(
                request,
                &report_id,
                self.session_id,
                self.thread_id,
                &self.turn_ids,
            )
            .await
            .ok()
        };
        let _ = tokio::time::timeout_at(deadline, send).await;
    }
}

fn allows_direct_share(config: &Config) -> bool {
    config.feedback_enabled
        && !config.features.enabled(Feature::RuntimeAgentInstances)
        && provider_uses_first_party_auth_path(&config.model_provider)
        && config.model_provider.supports_codex_backend_routes()
        && config.model_provider.gateway_oauth.is_none()
        && codex_http_client::is_openai_api_url(&config.chatgpt_base_url)
        && !config.chatgpt_base_url.contains(['?', '#'])
}

const MAX_SHARED_TURNS: usize = 10_000;

async fn share_turn_ids(
    thread: &CodexThread,
    store: &dyn ThreadStore,
    selected: &str,
) -> Option<Vec<String>> {
    let snapshot = thread.configured_snapshot().await;
    let forked = snapshot.forked_from_thread_id.is_some();
    let mode = snapshot.history_mode;
    let mut ids = history_turn_ids(store, thread, mode, forked).await;
    let skip = match ids.iter().rposition(|id| id == selected) {
        Some(index) => index + 1,
        None if thread.current_turn_id().await.as_deref() == Some(selected) => 0,
        None => {
            // The turn may have finished since the snapshot. Require its position in
            // fresh history so a reverted turn cannot authorize sharing newer turns.
            ids = history_turn_ids(store, thread, mode, forked).await;
            ids.iter().rposition(|id| id == selected)? + 1
        }
    };
    ids.drain(..skip);
    // Older turn counters can be reused when a thread resumes.
    ids.retain(|id| uuid::Uuid::parse_str(id).is_ok());
    ids.truncate(MAX_SHARED_TURNS - 1);
    ids.reverse();
    ids.push(selected.to_owned());
    Some(ids)
}

async fn history_turn_ids(
    store: &dyn ThreadStore,
    thread: &CodexThread,
    mode: ThreadHistoryMode,
    forked: bool,
) -> Vec<String> {
    let thread_id = thread.startup_metadata().thread_id;
    // Ordinary paginated threads only need turn IDs from the index.
    let items = if forked || mode == ThreadHistoryMode::Legacy {
        // An unreadable rollout item may be a rollback boundary.
        let Some(path) = thread.rollout_path() else {
            return Vec::new();
        };
        let Ok((items, _, 0)) = RolloutRecorder::load_rollout_items(&path).await else {
            return Vec::new();
        };
        items
    } else {
        Vec::new()
    };
    let rollout = items.as_slice();
    // Copied settings retain the ancestor ID. The child's settings mark its local suffix.
    let rollout = if forked {
        let start = rollout.iter().position(|item| {
            matches!(item.event_msg(), Some(EventMsg::ThreadSettingsApplied(event))
                if event.thread_id == Some(thread_id))
        });
        &rollout[start.unwrap_or(rollout.len())..]
    } else {
        rollout
    };
    // A different root can indicate a forwarded review turn. History alone cannot
    // prove it belongs to this thread, so this also omits some genuine spawned turns.
    let is_root = |id: &str, root: Option<&str>| root.is_none_or(|root| root == id);
    // Before a legacy rollback, the transcript and model can disagree on which
    // turns were removed. Only the suffix after the last rollback is unambiguous.
    let local = rollout
        .iter()
        .rev()
        .filter_map(RolloutItem::event_msg)
        .take_while(|event| !matches!(event, EventMsg::ThreadRolledBack(_)))
        .filter_map(|event| match event {
            EventMsg::TurnStarted(turn) if is_root(&turn.turn_id, turn.root_turn_id.as_deref()) => {
                Some(turn.turn_id.as_str())
            }
            EventMsg::EnteredReviewMode(review) => review.turn_id.as_deref(),
            _ => None,
        })
        .take(MAX_SHARED_TURNS);
    match mode {
        ThreadHistoryMode::Legacy => local.map(str::to_owned).collect(),
        ThreadHistoryMode::Paginated => {
            // A revert can reuse the ordinal in a cursor between separate page reads.
            let page = store.list_turns(StoreListTurnsParams {
                thread_id,
                include_archived: true,
                cursor: None,
                page_size: MAX_SHARED_TURNS,
                sort_direction: StoreSortDirection::Desc,
                items_view: StoredTurnItemsView::NotLoaded,
            });
            match tokio::time::timeout(Duration::from_secs(2), page).await {
                Ok(Ok(page)) => {
                    let mut ids: Vec<_> = page
                        .turns
                        .into_iter()
                        .filter_map(|turn| {
                            is_root(&turn.turn_id, turn.root_turn_id.as_deref())
                                .then_some(turn.turn_id)
                        })
                        .collect();
                    if forked {
                        let local: std::collections::HashSet<_> = local.collect();
                        ids.retain(|id| local.contains(id.as_str()));
                    }
                    ids
                }
                _ => Vec::new(),
            }
        }
    }
}
