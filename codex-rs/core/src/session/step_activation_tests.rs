use super::*;
use crate::McpRefreshReason;
use crate::agents_md_manager::AgentsMdManager;
use crate::agents_md_manager::SessionInstructions;
use crate::context::UserGoalUpdate;
use crate::environment_selection::ThreadEnvironments;
use crate::session::SessionSettingsUpdate;
use crate::session::Submission;
use crate::session::handlers::submission_loop;
use crate::session::step_context::StepContext;
use crate::session::step_settings::StepSettings;
use crate::session::tests::HeldStepTask;
use crate::session::tests::make_session_and_context;
use crate::session::tests::update_selected_settings_for_test;
use crate::session::tests::update_turn_settings_for_test;
use crate::session::turn_context::TurnEnvironment;
use crate::state::TaskKind;
use codex_config::AutoReviewRequirementsToml;
use codex_config::ConfigLayerStack;
use codex_config::ConfigRequirements;
use codex_config::ConfigRequirementsToml;
use codex_config::ConfigRequirementsWithSources;
use codex_config::RequirementSource;
use codex_config::Sourced;
use codex_extension_api::Instructions;
use codex_extension_api::LoadInstructionsFuture;
use codex_extension_api::LoadedUserInstructions;
use codex_extension_api::ThreadInstructionsProvider;
use codex_extension_api::UserInstructionsProvider;
use codex_http_client::HttpClientFactory;
use codex_login::AuthManager;
use codex_models_manager::ModelsManagerConfig;
use codex_models_manager::bundled_models_response;
use codex_models_manager::manager::ModelsManager;
use codex_models_manager::manager::ModelsManagerFuture;
use codex_models_manager::manager::RefreshStrategy;
use codex_models_manager::manager::StaticModelsManager;
use codex_models_manager::model_info::with_config_overrides;
use codex_protocol::RequestCountry;
use codex_protocol::config_types::ApprovalsReviewer;
use codex_protocol::config_types::CollaborationModeMask;
use codex_protocol::config_types::ReasoningSummary;
use codex_protocol::config_types::ServiceTier;
use codex_protocol::openai_models::AsyncClassifierMode;
use codex_protocol::openai_models::AutoReviewMessages;
use codex_protocol::openai_models::CatalogModel;
use codex_protocol::openai_models::GuardianV2ModelConfig;
use codex_protocol::openai_models::GuardianV2TranscriptModelConfig;
use codex_protocol::openai_models::ModelOrigin;
use codex_protocol::openai_models::ModelTokenBudgetConfig;
use codex_protocol::openai_models::ModelsResponse;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::EnvironmentConfigState;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::TurnAbortReason;
use codex_protocol::protocol::TurnEnvironmentSelections;
use pretty_assertions::assert_eq;
use std::collections::BTreeSet;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use test_case::test_case;
use tokio::sync::Notify;
use tokio::sync::TryLockError;
use tokio::sync::oneshot;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

const MODEL_A: &str = "step-activation-a";
const MODEL_B: &str = "step-activation-b";

struct GatedInstructionsProvider {
    instructions: StdMutex<Option<Instructions>>,
    block_next_read: AtomicBool,
    read_started: Notify,
}

impl GatedInstructionsProvider {
    fn load(&self) -> LoadInstructionsFuture<'_> {
        let instructions = self
            .instructions
            .lock()
            .expect("instruction snapshot")
            .clone();
        let block = self.block_next_read.swap(/*val*/ false, Ordering::SeqCst);
        Box::pin(async move {
            if block {
                self.read_started.notify_one();
                std::future::pending::<()>().await;
            }
            LoadedUserInstructions {
                instructions,
                warnings: Vec::new(),
            }
        })
    }
}

impl UserInstructionsProvider for GatedInstructionsProvider {
    fn load_user_instructions(&self) -> LoadInstructionsFuture<'_> {
        self.load()
    }
}

impl ThreadInstructionsProvider for GatedInstructionsProvider {
    fn load_thread_instructions(&self) -> LoadInstructionsFuture<'_> {
        self.load()
    }
}

#[tokio::test]
async fn instruction_refresh_serializes_reads_and_releases_on_cancellation() {
    let (mut session, turn) = make_session_and_context().await;
    let turn = Arc::new(turn);
    let source = turn.config.codex_home.join("AGENTS.md");
    let instructions = |text: &str| {
        Some(Instructions {
            text: text.to_string(),
            source: Some(source.clone()),
        })
    };
    let provider = Arc::new(GatedInstructionsProvider {
        instructions: StdMutex::new(instructions("initial")),
        block_next_read: AtomicBool::new(/*v*/ false),
        read_started: Notify::new(),
    });
    session.services.agents_md_manager = Arc::new(AgentsMdManager::new(SessionInstructions {
        user_provider: Some(provider.clone()),
        ..Default::default()
    }));
    let session = Arc::new(session);
    session
        .services
        .agents_md_manager
        .refresh(&turn.config, &turn.initial_environments)
        .await
        .0
        .expect("install initial provider");
    *provider.instructions.lock().expect("instruction snapshot") = instructions("cancelled");
    provider
        .block_next_read
        .store(/*val*/ true, Ordering::SeqCst);

    let cancellation = CancellationToken::new();
    let first_capture = session.capture_step_context(Arc::clone(&turn), &cancellation);
    tokio::pin!(first_capture);
    tokio::select! {
        _ = &mut first_capture => panic!("capture must wait for provider"),
        () = provider.read_started.notified() => {}
    }

    *provider.instructions.lock().expect("instruction snapshot") = instructions("latest");
    let next_cancellation = CancellationToken::new();
    let next_capture = session.capture_step_context(turn, &next_cancellation);
    tokio::pin!(next_capture);
    assert!(futures::poll!(&mut next_capture).is_pending());
    assert_eq!(
        session.inherited_instructions().await.user,
        instructions("initial")
    );

    cancellation.cancel();
    assert!(first_capture.await.is_err());
    next_capture
        .await
        .expect("cancelled read releases the refresh guard");
    assert_eq!(
        session.inherited_instructions().await.user,
        instructions("latest")
    );
}

#[tokio::test]
async fn next_step_waits_for_environment_publication_before_capturing() {
    let ActivationFixture { session, turn, .. } = activation_fixture(activation_models()).await;
    let next_cwd = turn.config.cwd.join("next-step-environment");
    std::fs::create_dir_all(&next_cwd).expect("create next workspace");
    let next_cwd = codex_utils_path_uri::PathUri::from_abs_path(&next_cwd);
    let mut selections = session.services.turn_environments.selections();
    let primary = selections.first_mut().expect("initial environment");
    assert_ne!(primary.cwd, next_cwd);
    primary.cwd = next_cwd.clone();
    primary.workspace_roots = vec![next_cwd.clone()];
    let mut next_settings = turn.next_step_settings.load_full().as_ref().clone();
    Arc::make_mut(&mut next_settings.model_info).slug = "next-step-model".to_string();

    let cancellation = CancellationToken::new();
    let capture = session.capture_step_context(Arc::clone(&turn), &cancellation);
    tokio::pin!(capture);
    {
        let _active = session.active_turn.lock().await;
        let mut context = std::task::Context::from_waker(futures::task::noop_waker_ref());
        assert!(std::future::Future::poll(capture.as_mut(), &mut context).is_pending());
        turn.next_step_settings.store(Arc::new(next_settings));
        session
            .services
            .turn_environments
            .update_selections(&selections);
    }
    {
        // Thread attachments publish under state independently of active-turn settings.
        // A capture waiting for that publication must not retain the previous attachments.
        let mut state = session.state.lock().await;
        let mut context = std::task::Context::from_waker(futures::task::noop_waker_ref());
        assert!(std::future::Future::poll(capture.as_mut(), &mut context).is_pending());
        session
            .services
            .turn_environments
            .update_configured_selections(&selections);
        state.session_configuration.environments = selections.clone();
    }

    let step = capture.await.expect("capture after publication");
    assert_eq!(
        (
            step.settings.model_info.slug.as_str(),
            step.environments
                .resolve_env(/*target*/ None)
                .ok()
                .map(TurnEnvironment::cwd),
            step.inherited_environments.all_selections(),
        ),
        ("next-step-model", Some(&next_cwd), selections),
    );
    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
}

enum PendingUpdate {
    TurnOverride,
    ThreadOverride,
    ReplacementReady,
    ReplacementFailed,
    ActivatedWhilePending,
}

#[test_case(PendingUpdate::TurnOverride; "return to pending after a turn override")]
#[test_case(PendingUpdate::ThreadOverride; "return to pending after a thread override")]
#[test_case(PendingUpdate::ReplacementReady)]
#[test_case(PendingUpdate::ReplacementFailed)]
#[test_case(PendingUpdate::ActivatedWhilePending)]
#[tokio::test]
async fn inherited_pending_configuration_survives_reselection(
    case: PendingUpdate,
) -> anyhow::Result<()> {
    let (mut session, turn) = make_session_and_context().await;
    let parent = &session.services.turn_environments;
    let local = turn
        .initial_environments
        .single_local_environment()
        .unwrap();
    let ready = &local.selection;
    let pending = TurnEnvironmentSelection {
        config: EnvironmentConfigState::Pending,
        ..ready.clone()
    };
    let selected = std::slice::from_ref(&pending);
    parent.update_selections(selected);
    let inherited = parent.snapshot_now();
    let child = Arc::new(ThreadEnvironments::for_test(
        &parent.environment_manager(),
        selected,
        inherited,
    ));
    let parent = std::mem::replace(&mut session.services.turn_environments, Arc::clone(&child));
    child.activate_configured(async_channel::unbounded().0);
    let session = Arc::new(session);
    session.follow_inherited_environment_configurations();
    let settings = |selections| SessionSettingsUpdate {
        environments: Some(TurnEnvironmentSelections::new(
            turn.config.cwd.clone(),
            selections,
        )),
        ..Default::default()
    };
    session.update_settings(settings(selected.to_vec())).await?;
    match case {
        PendingUpdate::TurnOverride => {
            child.update_selections(std::slice::from_ref(ready));
            child.activate_selections(selected);
        }
        PendingUpdate::ThreadOverride => {
            session
                .update_settings(settings(vec![ready.clone()]))
                .await?;
            session.update_settings(settings(selected.to_vec())).await?;
        }
        _ => {
            // Even selecting the same executor again establishes a distinct binding.
            session.update_settings(settings(vec![])).await?;
            session.update_settings(settings(selected.to_vec())).await?;
        }
    }
    let waiting = child.snapshot_now();
    let waiter = waiting
        .starting()
        .next()
        .expect("inherited configuration pending");
    let config = match case {
        PendingUpdate::TurnOverride | PendingUpdate::ThreadOverride => ready.config.clone(),
        PendingUpdate::ReplacementReady => {
            let mut config = local.config().clone();
            config.allow_login_shell = !config.allow_login_shell;
            session.environment_ready(&pending, config.clone()).await?;
            EnvironmentConfigState::Ready(config)
        }
        PendingUpdate::ReplacementFailed => {
            session
                .environment_failed(&pending, "offline".into())
                .await?;
            EnvironmentConfigState::Failed("offline".into())
        }
        PendingUpdate::ActivatedWhilePending => {
            child.activate_selections(selected);
            EnvironmentConfigState::Pending
        }
    };
    assert_eq!(child.selections(), selected);
    parent.update_selections(std::slice::from_ref(ready));
    // The owner callback holds the only status receiver in this fixture.
    timeout(Duration::from_secs(5), session.agent_status.closed()).await?;
    if matches!(case, PendingUpdate::ActivatedWhilePending) {
        assert_eq!(child.selections(), selected);
    } else {
        timeout(Duration::from_secs(5), waiter.wait_until_ready()).await??;
        assert_eq!(child.selections(), std::slice::from_ref(ready));
    }
    let configured = session.configured_environment_selections().await;
    assert_eq!(configured, [TurnEnvironmentSelection { config, ..pending }]);
    child.activate_selections(&configured);
    assert_eq!(child.selections(), configured);
    Ok(())
}

#[test_case(None; "thread only")]
#[test_case(Some("global instructions"); "with global instructions")]
#[tokio::test]
async fn thread_instruction_refresh_serializes_reads_and_releases_on_cancellation(
    global_text: Option<&str>,
) {
    let (mut session, mut turn) = make_session_and_context().await;
    // This tests provider snapshots, not the checkout's repository instructions.
    Arc::make_mut(&mut turn.config).project_doc_max_bytes = 0;
    let turn = Arc::new(turn);
    let global = global_text.map(|text| Instructions {
        text: text.to_string(),
        source: Some(turn.config.codex_home.join("AGENTS.md")),
    });
    let instructions = |text: &str| {
        Some(Instructions {
            text: text.to_string(),
            source: None,
        })
    };
    let provider = Arc::new(GatedInstructionsProvider {
        instructions: StdMutex::new(instructions("initial")),
        block_next_read: AtomicBool::new(/*v*/ false),
        read_started: Notify::new(),
    });
    session.services.agents_md_manager = Arc::new(AgentsMdManager::new(SessionInstructions {
        user: global.clone(),
        thread_provider: Some(provider.clone()),
        ..Default::default()
    }));
    let session = Arc::new(session);
    session
        .services
        .agents_md_manager
        .refresh(&turn.config, &turn.initial_environments)
        .await
        .0
        .expect("install initial provider");
    *provider.instructions.lock().expect("instruction snapshot") = instructions("cancelled");
    provider
        .block_next_read
        .store(/*val*/ true, Ordering::SeqCst);

    let cancellation = CancellationToken::new();
    let first_capture = session.capture_step_context(Arc::clone(&turn), &cancellation);
    tokio::pin!(first_capture);
    tokio::select! {
        _ = &mut first_capture => panic!("capture must wait for provider"),
        () = provider.read_started.notified() => {}
    }

    *provider.instructions.lock().expect("instruction snapshot") = instructions("latest");
    let next_cancellation = CancellationToken::new();
    let next_capture = session.capture_step_context(turn, &next_cancellation);
    tokio::pin!(next_capture);
    assert!(futures::poll!(&mut next_capture).is_pending());
    let inherited = session.inherited_instructions().await;
    assert_eq!(
        (inherited.user, inherited.thread),
        (global.clone(), instructions("initial"))
    );

    cancellation.cancel();
    assert!(first_capture.await.is_err());
    let step = next_capture
        .await
        .expect("cancelled read releases the refresh guard");
    let inherited = session.inherited_instructions().await;
    assert_eq!(
        (inherited.user, inherited.thread),
        (global, instructions("latest"))
    );
    let expected = global_text.map_or_else(
        || "latest".to_string(),
        |global| format!("{global}\n\nlatest"),
    );
    assert_eq!(
        step.loaded_agents_md
            .as_ref()
            .expect("captured instructions")
            .text(),
        expected
    );
}

fn activation_models() -> Vec<ModelInfo> {
    let model = bundled_models_response()
        .expect("bundled models")
        .models
        .into_iter()
        .find(|model| model.slug == "gpt-5.5")
        .expect("bundled gpt-5.5");
    [MODEL_A, MODEL_B]
        .into_iter()
        .map(|slug| ModelInfo {
            slug: slug.to_string(),
            ..model.clone()
        })
        .collect()
}

#[derive(Debug, Default)]
struct ModelLookupGate {
    started: Notify,
    resume: Notify,
}

impl ModelLookupGate {
    async fn wait_until_blocked(&self) {
        timeout(Duration::from_secs(/*secs*/ 10), self.started.notified())
            .await
            .expect("model lookup started");
    }

    fn release(&self) {
        self.resume.notify_one();
    }
}

#[derive(Debug)]
struct GatedModelsManager {
    inner: StaticModelsManager,
    first_b_lookup: StdMutex<Option<Arc<ModelLookupGate>>>,
}

impl GatedModelsManager {
    fn new(models: Vec<ModelInfo>) -> (Arc<Self>, Arc<ModelLookupGate>) {
        let lookup = Arc::new(ModelLookupGate::default());
        (
            Arc::new(Self {
                inner: StaticModelsManager::new(
                    /*auth_manager*/ None,
                    ModelsResponse { models },
                    codex_models_manager::ModelOrigin::ExplicitConfig,
                ),
                first_b_lookup: StdMutex::new(Some(Arc::clone(&lookup))),
            }),
            lookup,
        )
    }
}

impl ModelsManager for GatedModelsManager {
    fn ensure_initialized(&self, factory: HttpClientFactory) -> ModelsManagerFuture<'_, ()> {
        self.inner.ensure_initialized(factory)
    }

    fn model_catalog_with_origins(
        &self,
        strategy: RefreshStrategy,
        factory: HttpClientFactory,
    ) -> ModelsManagerFuture<'_, Vec<codex_models_manager::CatalogModel>> {
        self.inner.model_catalog_with_origins(strategy, factory)
    }

    fn get_remote_models(&self) -> ModelsManagerFuture<'_, Vec<ModelInfo>> {
        self.inner.get_remote_models()
    }

    fn try_get_remote_models(&self) -> Result<Vec<ModelInfo>, TryLockError> {
        self.inner.try_get_remote_models()
    }

    fn auth_manager(&self) -> Option<&AuthManager> {
        self.inner.auth_manager()
    }

    fn list_collaboration_modes(&self) -> Vec<CollaborationModeMask> {
        self.inner.list_collaboration_modes()
    }

    fn refresh_if_new_etag(
        &self,
        etag: String,
        factory: HttpClientFactory,
    ) -> ModelsManagerFuture<'_, ()> {
        self.inner.refresh_if_new_etag(etag, factory)
    }

    fn get_model_info<'a>(
        &'a self,
        model: &'a str,
        config: &'a ModelsManagerConfig,
    ) -> ModelsManagerFuture<'a, CatalogModel> {
        Box::pin(async move {
            let pause = if model == MODEL_B {
                self.first_b_lookup.lock().expect("lookup gate").take()
            } else {
                None
            };
            if let Some(pause) = pause {
                pause.started.notify_one();
                pause.resume.notified().await;
            }
            self.inner.get_model_info(model, config).await
        })
    }
}

#[tokio::test]
async fn thread_metadata_and_goal_recording_do_not_resolve_the_selected_model() {
    let (mut session, _) = make_session_and_context().await;
    let (tx_event, rx_event) = async_channel::unbounded();
    session.tx_event = tx_event;
    let (models, lookup) = GatedModelsManager::new(activation_models());
    session.services.models_manager = models;
    let configuration = &mut session.state.get_mut().session_configuration;
    let settings = Arc::make_mut(&mut configuration.step_settings);
    settings.collaboration_mode = settings.collaboration_mode.with_updates(
        Some(MODEL_B.to_owned()),
        /*effort*/ None,
        /*developer_instructions*/ None,
    );
    settings.service_tier = Some("unsupported".into());

    // The first lookup of MODEL_B blocks until we release it.
    let local = tokio::select! {
        snapshot = session.configured_snapshot() => snapshot,
        _ = lookup.started.notified() => panic!("thread metadata requested model info"),
    };
    assert_eq!(local.model, MODEL_B);
    assert_eq!(local.service_tier.as_deref(), Some("unsupported"));

    let view = tokio::select! {
        settings = session.thread_view_settings() => settings,
        _ = lookup.started.notified() => panic!("list settings requested model info"),
    };
    assert_eq!(
        view,
        crate::ThreadViewSettings {
            model: local.model.clone(),
            reasoning_effort: local.reasoning_effort.clone(),
            environments: local
                .environment_selections()
                .iter()
                .map(Into::into)
                .collect(),
            session_source: local.session_source.clone(),
        },
    );

    let update = UserGoalUpdate::Set {
        objective: Some("Keep the existing tests".into()),
        status: None,
    };
    tokio::select! {
        result = session.record_user_goal_update(update) => result.expect("record goal"),
        _ = lookup.started.notified() => panic!("goal recording requested model info"),
    }
    let event = rx_event.try_recv().expect("goal event");
    let EventMsg::RawResponseItem(raw) = event.msg else {
        panic!("expected raw goal instruction");
    };
    assert_eq!(raw.item.turn_id(), Some(event.id.as_str()));
    assert!(
        UserGoalUpdate::message_text(&raw.item)
            .unwrap()
            .contains("Keep the existing tests")
    );
    assert_eq!(
        session.clone_history().await.raw_items().last(),
        Some(&raw.item)
    );

    lookup.release();
    let effective = session.thread_config_snapshot().await;
    assert_eq!(effective.model, local.model);
    assert_eq!(effective.service_tier, None);
}

struct ActivationFixture {
    session: Arc<Session>,
    turn: Arc<TurnContext>,
    finish: Arc<Notify>,
    lookup: Arc<ModelLookupGate>,
}

async fn activation_fixture(models: Vec<ModelInfo>) -> ActivationFixture {
    let (session, _) = make_session_and_context().await;
    let mut session = Arc::new(session);
    let mutable = Arc::get_mut(&mut session).expect("unshared test session");
    let (models, lookup) = GatedModelsManager::new(models);
    mutable.services.models_manager = models;
    for feature in [
        Feature::SubagentThreadEnvironments,
        Feature::StepModelSwitching,
        Feature::FastMode,
        Feature::TokenBudget,
    ] {
        mutable
            .features
            .enable(feature)
            .expect("enable test feature");
    }
    let configuration = &mut mutable.state.get_mut().session_configuration;
    let config = Arc::make_mut(&mut configuration.original_config_do_not_use);
    config.model = Some(MODEL_A.to_string());
    config.features = mutable.features.clone();
    let settings = Arc::make_mut(&mut configuration.step_settings);
    settings.collaboration_mode = settings.collaboration_mode.with_updates(
        Some(MODEL_A.to_string()),
        Some(Some(ReasoningEffort::Low)),
        /*developer_instructions*/ None,
    );
    settings.reasoning_summary = Some(ReasoningSummary::Concise);
    settings.service_tier = None;
    let prepared = session
        .new_turn_with_default_settings("step-activation-turn".to_string(), Default::default())
        .await;
    let turn = Arc::clone(&prepared);
    let finish = Arc::new(Notify::new());
    session
        .spawn_task(
            prepared,
            Vec::new(),
            HeldStepTask {
                kind: TaskKind::Compact,
                finish: Arc::clone(&finish),
            },
        )
        .await;
    ActivationFixture {
        session,
        turn,
        finish,
        lookup,
    }
}

fn step_values(
    step: &StepContext,
) -> (
    &str,
    Option<ReasoningEffort>,
    ReasoningSummary,
    Option<&str>,
) {
    (
        step.settings.model_info.slug.as_str(),
        step.settings.reasoning_effort().cloned(),
        step.settings.reasoning_summary,
        step.settings.service_tier.as_deref(),
    )
}

async fn desired_step_settings(session: &Session) -> Arc<StepSettings> {
    Arc::clone(
        &session
            .state
            .lock()
            .await
            .session_configuration
            .step_settings,
    )
}

fn settings_submission(
    id: &str,
    turn_id: &str,
    update: TurnSettingsUpdate,
) -> (Submission, oneshot::Receiver<TurnSettingsUpdateOutcome>) {
    let (reply, receiver) = oneshot::channel();
    (
        Submission {
            id: id.to_string(),
            turn_extension_init: None,
            op: Op::TurnSettings {
                turn_id: turn_id.to_string(),
                update,
                reply,
            }
            .into(),
            trace: None,
            parent_turn_id: None,
            root_turn_id: None,
            residency_guard: None,
            message_delivery: None,
        },
        receiver,
    )
}

#[tokio::test]
async fn submitted_sparse_updates_preserve_captured_steps_and_ordering() {
    let mut models = activation_models();
    for model in &mut models {
        model
            .model_messages
            .as_mut()
            .expect("model messages")
            .token_budget = Some(ModelTokenBudgetConfig {
            enabled: false,
            use_history_notes_extension: false,
            history_notes_tools_in_code_mode: false,
            history_notes_api_version: None,
            reminder_threshold_tokens: 2_000,
            reminder_message_template: "{n_remaining} tokens remain.".into(),
            guidance_message: format!("Guidance for {}.", model.slug).into(),
            auto_compact_fallback_prompt: "Save state before rollover.".into(),
            auto_compact_fallback_buffer_tokens: 4_000,
        });
    }
    let initial_model = models
        .iter_mut()
        .find(|model| model.slug == MODEL_A)
        .expect("initial model");
    initial_model.context_window = Some(272_000);
    initial_model.max_context_window = Some(272_000);
    initial_model.auto_compact_token_limit = None;
    initial_model.effective_context_window_percent = 95;
    let destination = models
        .iter_mut()
        .find(|model| model.slug == MODEL_B)
        .expect("destination model");
    destination.context_window = Some(190_000);
    destination.max_context_window = Some(190_000);
    destination.auto_compact_token_limit = Some(150_000);
    destination.effective_context_window_percent = 80;
    destination.default_reasoning_summary = ReasoningSummary::Detailed;
    destination
        .model_messages
        .as_mut()
        .expect("model messages")
        .instructions_template = Some("Destination-model instructions.".into());
    let expected_destination = destination.clone();
    let ActivationFixture {
        session,
        turn,
        lookup,
        finish,
    } = activation_fixture(models).await;
    let model_manager_config = {
        let state = session.state.lock().await;
        let configuration = &state.session_configuration;
        configuration
            .model_info_overrides
            .models_manager_config(configuration.step_settings.personality)
    };
    let expected_destination = with_config_overrides(expected_destination, &model_manager_config);
    let desired = desired_step_settings(&session).await;
    let (submissions, receiver) = async_channel::unbounded();
    let loop_task = tokio::spawn(submission_loop(
        Arc::clone(&session),
        session.get_config().await,
        receiver,
    ));
    let before = session
        .capture_step_context(Arc::clone(&turn), &CancellationToken::new())
        .await
        .expect("capture initial step");
    let active_model = || {
        session
            .services
            .thread_extension_data
            .get::<CatalogModel>()
            .expect("active model selection")
    };
    assert!(Arc::ptr_eq(&active_model(), &before.settings.model_info));
    let (submission, first_reply) = settings_submission(
        "activate-model",
        &turn.sub_id,
        TurnSettingsUpdate {
            model: Some(MODEL_B.to_string()),
            effort: Some(Some(ReasoningEffort::Low)),
            ..Default::default()
        },
    );
    submissions
        .send(Box::new(submission))
        .await
        .expect("submit model update");
    lookup.wait_until_blocked().await;
    let refresh = session
        .mcp_refresh
        .acquire("test")
        .await
        .expect("MCP refresh lock");
    session.mark_mcp_runtime_dirty(McpRefreshReason::ExplicitInvalidation);
    let capture_cancel = CancellationToken::new();
    let mut during = Box::pin(tokio::task::unconstrained(
        session.capture_step_context(Arc::clone(&turn), &capture_cancel),
    ));
    // Capture A, then hold asynchronous planning across publication of B.
    {
        let mut context = std::task::Context::from_waker(futures::task::noop_waker_ref());
        assert!(std::future::Future::poll(during.as_mut(), &mut context).is_pending());
    }
    let priority = ServiceTier::Fast.request_value();
    let mut replies = vec![first_reply];
    for (id, update) in [
        (
            "activate-reasoning",
            TurnSettingsUpdate {
                effort: Some(Some(ReasoningEffort::High)),
                summary: Some(ReasoningSummary::Detailed),
                ..Default::default()
            },
        ),
        (
            "activate-tier",
            TurnSettingsUpdate {
                service_tier: Some(Some(priority.to_string())),
                ..Default::default()
            },
        ),
    ] {
        let (submission, reply) = settings_submission(id, &turn.sub_id, update);
        submissions
            .send(Box::new(submission))
            .await
            .expect("queue update");
        replies.push(reply);
    }
    lookup.release();
    // Await each operation's publication result, including the patches queued
    // behind the blocked model lookup.
    for reply in replies {
        assert_eq!(
            timeout(Duration::from_secs(/*secs*/ 10), reply)
                .await
                .expect("settings completion")
                .expect("settings reply"),
            TurnSettingsUpdateOutcome::Applied,
        );
    }
    drop(refresh);
    let during = during.await.expect("capture spanning activation");
    assert!(Arc::ptr_eq(
        &before.settings.model_info,
        &during.settings.model_info
    ));
    let after = session
        .capture_step_context(Arc::clone(&turn), &CancellationToken::new())
        .await
        .expect("capture published settings");
    let initial = (
        MODEL_A,
        Some(ReasoningEffort::Low),
        ReasoningSummary::Concise,
        None,
    );
    assert_eq!(
        [
            step_values(&before),
            step_values(&during),
            step_values(&after)
        ],
        [
            initial.clone(),
            initial,
            (
                MODEL_B,
                Some(ReasoningEffort::High),
                ReasoningSummary::Detailed,
                Some(priority),
            ),
        ]
    );
    assert!(Arc::ptr_eq(&before.turn, &after.turn));
    assert!(Arc::ptr_eq(&active_model(), &after.settings.model_info));
    assert_eq!(
        after.settings.model_info.as_ref(),
        &CatalogModel {
            model: expected_destination.into(),
            origin: ModelOrigin::ExplicitConfig
        }
    );
    let initial_budget = turn
        .config
        .token_budget
        .clone()
        .expect("initial model budget");
    let destination_budget = crate::config::TokenBudgetConfig {
        guidance_message: Some(format!("Guidance for {MODEL_B}.")),
        ..initial_budget.clone()
    };
    assert_eq!(
        [&before, &during, &after].map(|step| step.token_budget.clone()),
        [
            Some(initial_budget.clone()),
            Some(initial_budget),
            Some(destination_budget),
        ]
    );
    assert_eq!(
        [&before, &during, &after].map(|step| {
            (
                step.settings.model_info.resolved_context_window(),
                step.settings.model_info.usable_context_window(),
                step.settings.model_info.auto_compact_token_limit(),
            )
        }),
        [
            (Some(272_000), Some(258_400), Some(244_800)),
            (Some(272_000), Some(258_400), Some(244_800)),
            (Some(190_000), Some(152_000), Some(150_000)),
        ]
    );
    assert_eq!(desired_step_settings(&session).await, desired);
    assert!(Arc::ptr_eq(&before.settings, &during.settings));
    assert!(Arc::ptr_eq(&before.settings, &turn.initial_settings));
    assert_eq!(turn.model_info().slug, MODEL_A);

    let done = {
        let active = session.active_turn.lock().await;
        Arc::clone(&active.as_ref().unwrap().task.as_ref().unwrap().done)
    };
    let completed = done.notified();
    finish.notify_one();
    timeout(Duration::from_secs(/*secs*/ 10), completed)
        .await
        .expect("original task completed");
    assert!(session.active_turn.lock().await.is_none());

    // A retained context owns its last published snapshot even after the task
    // is unregistered. Capture must not fall back to the initial turn model.
    let retained = session
        .capture_step_context(Arc::clone(&turn), &CancellationToken::new())
        .await
        .expect("capture retained context after task completion");
    assert!(Arc::ptr_eq(&retained.settings, &after.settings));
    assert_eq!(step_values(&retained), step_values(&after));
    assert_eq!(before.settings.model_info.slug, MODEL_A);
    assert_eq!(turn.model_info().slug, MODEL_A);
    for step in [&before, &during, &after, &retained] {
        let extension_model = step
            .extension_data
            .get::<ModelInfo>()
            .expect("step metadata");
        assert!(Arc::ptr_eq(
            &step.settings.model_info.model,
            &extension_model
        ));
    }
    drop(submissions);
    loop_task.await.expect("submission loop teardown");
}

#[derive(Clone, Copy)]
enum TaskChangeDuringLookup {
    CancelledWithRejectedDestination,
    FinishedAndReplaced,
    FinishedAndReusedContext,
}

#[test_case(TaskChangeDuringLookup::CancelledWithRejectedDestination; "cancelled task is unavailable even when destination is rejected")]
#[test_case(TaskChangeDuringLookup::FinishedAndReplaced; "completed task is replaced")]
#[test_case(TaskChangeDuringLookup::FinishedAndReusedContext; "completed context is reused by another task")]
#[tokio::test]
async fn delayed_activation_does_not_retarget_a_task(change: TaskChangeDuringLookup) {
    let mut models = activation_models();
    if matches!(
        change,
        TaskChangeDuringLookup::CancelledWithRejectedDestination
    ) {
        models
            .iter_mut()
            .find(|model| model.slug == MODEL_B)
            .expect("destination model")
            .node_repl_disabled = true;
    }
    let ActivationFixture {
        session,
        turn,
        finish,
        lookup,
    } = activation_fixture(models).await;
    let desired = desired_step_settings(&session).await;
    let original = turn.next_step_settings.load_full();
    let update_session = Arc::clone(&session);
    let turn_id = turn.sub_id.clone();
    let update = tokio::spawn(async move {
        update_session
            .apply_turn_settings(
                &turn_id,
                TurnSettingsUpdate {
                    model: Some(MODEL_B.to_string()),
                    ..Default::default()
                },
            )
            .await
    });
    lookup.wait_until_blocked().await;
    assert_eq!(desired_step_settings(&session).await, desired);
    let (cancellation_token, done) = {
        let active = session.active_turn.lock().await;
        let task = active
            .as_ref()
            .and_then(|active| active.task.as_ref())
            .expect("active task");
        (task.cancellation_token.clone(), Arc::clone(&task.done))
    };
    let (expected_turn, expected_inputs) = match change {
        TaskChangeDuringLookup::CancelledWithRejectedDestination => {
            cancellation_token.cancel();
            (Arc::clone(&turn), original)
        }
        TaskChangeDuringLookup::FinishedAndReplaced
        | TaskChangeDuringLookup::FinishedAndReusedContext => {
            let completed = done.notified();
            finish.notify_one();
            timeout(Duration::from_secs(/*secs*/ 10), completed)
                .await
                .expect("original task completed");
            let replacement = match change {
                TaskChangeDuringLookup::FinishedAndReplaced => {
                    session
                        .new_turn_with_default_settings(
                            "replacement-turn".to_string(),
                            Default::default(),
                        )
                        .await
                }
                TaskChangeDuringLookup::FinishedAndReusedContext => Arc::clone(&turn),
                TaskChangeDuringLookup::CancelledWithRejectedDestination => unreachable!(),
            };
            let inputs = replacement.next_step_settings.load_full();
            session
                .spawn_task(
                    Arc::clone(&replacement),
                    Vec::new(),
                    HeldStepTask {
                        kind: TaskKind::Compact,
                        finish: Arc::new(Notify::new()),
                    },
                )
                .await;
            assert!(Arc::ptr_eq(&turn.next_step_settings.load_full(), &original));
            (replacement, inputs)
        }
    };
    lookup.release();
    assert_eq!(
        update.await.expect("activation task"),
        TurnSettingsUpdateOutcome::TargetUnavailable
    );
    assert!(Arc::ptr_eq(
        &expected_turn.next_step_settings.load_full(),
        &expected_inputs,
    ));
    assert_eq!(desired_step_settings(&session).await, desired);
    session.abort_all_tasks(TurnAbortReason::Replaced).await;
}

#[derive(Clone, Copy)]
enum ManagedAuthorizationChange {
    ApprovalPolicy,
    ApprovalsReviewer,
}

#[tokio::test]
async fn country_updates_preserve_captured_steps_without_model_switching() {
    let (mut session, turn) = make_session_and_context().await;
    session
        .features
        .disable(Feature::StepModelSwitching)
        .unwrap();
    let session = Arc::new(session);
    let turn = Arc::new(turn);
    session
        .spawn_task(
            Arc::clone(&turn),
            Vec::new(),
            HeldStepTask {
                kind: TaskKind::Compact,
                finish: Arc::new(Notify::new()),
            },
        )
        .await;
    let original = turn.next_step_settings.load_full();
    let defaults = desired_step_settings(&session).await;
    for request_country in [
        RequestCountry::from_iso_code("DE").unwrap(),
        RequestCountry::UNKNOWN,
    ] {
        let captured = turn.next_step_settings.load_full();
        let expected = captured.request_country().clone();
        assert_eq!(
            session
                .apply_turn_settings(
                    &turn.sub_id,
                    TurnSettingsUpdate {
                        request_country: Some(request_country.clone()),
                        ..Default::default()
                    },
                )
                .await,
            TurnSettingsUpdateOutcome::Applied,
        );
        assert_eq!(
            turn.next_step_settings.load().request_country(),
            &request_country
        );
        assert_eq!(captured.request_country(), &expected);
    }
    let issuing_step = session
        .capture_step_context(Arc::clone(&turn), &CancellationToken::new())
        .await
        .unwrap();
    let review = crate::guardian::GuardianReviewContext::from(&issuing_step);
    assert_eq!(review.request_country, RequestCountry::UNKNOWN);
    assert_eq!(original.request_country(), &RequestCountry::default());
    assert_eq!(desired_step_settings(&session).await, defaults);
    session.abort_all_tasks(TurnAbortReason::Replaced).await;
}

#[test_case(false; "reviewer allow-list")]
#[test_case(true; "model-required review")]
#[tokio::test]
async fn reviewer_only_activation_enforces_managed_authority(required_review: bool) {
    let ActivationFixture { session, turn, .. } = activation_fixture(activation_models()).await;
    let original = turn.next_step_settings.load_full();
    let desired = desired_step_settings(&session).await;
    let source = RequirementSource::Unknown;
    let mut sourced = ConfigRequirementsWithSources::default();
    let reviewer = if required_review {
        sourced.auto_review = Some(Sourced::new(
            AutoReviewRequirementsToml {
                required_on_models: Some(vec![turn.model_info().slug.clone()]),
                ..Default::default()
            },
            source,
        ));
        ApprovalsReviewer::User
    } else {
        sourced.allowed_approvals_reviewers =
            Some(Sourced::new(vec![ApprovalsReviewer::User], source));
        ApprovalsReviewer::AutoReview
    };
    {
        let mut state = session.state.lock().await;
        let config = Arc::make_mut(&mut state.session_configuration.original_config_do_not_use);
        config.config_layer_stack = ConfigLayerStack::new(
            config
                .config_layer_stack
                .all_layers_low_to_high()
                .cloned()
                .collect(),
            ConfigRequirements::try_from(sourced.clone()).expect("managed requirements"),
            sourced.into_toml(),
        )
        .expect("managed config stack");
    }
    assert!(matches!(
        session
            .apply_turn_settings(
                &turn.sub_id,
                TurnSettingsUpdate {
                    approvals_reviewer: Some(reviewer),
                    ..Default::default()
                }
            )
            .await,
        TurnSettingsUpdateOutcome::Rejected { .. }
    ));
    assert!(Arc::ptr_eq(&turn.next_step_settings.load_full(), &original));
    assert_eq!(desired_step_settings(&session).await, desired);
    session.abort_all_tasks(TurnAbortReason::Replaced).await;
}

#[test_case(ManagedAuthorizationChange::ApprovalPolicy; "approval policy refreshed during lookup")]
#[test_case(ManagedAuthorizationChange::ApprovalsReviewer; "approvals reviewer refreshed during lookup")]
#[tokio::test]
async fn delayed_activation_rechecks_live_managed_authorization(
    change: ManagedAuthorizationChange,
) {
    let ActivationFixture {
        session,
        turn,
        lookup,
        ..
    } = activation_fixture(activation_models()).await;
    let original = turn.next_step_settings.load_full();
    let desired = desired_step_settings(&session).await;
    let update_session = Arc::clone(&session);
    let turn_id = turn.sub_id.clone();
    let update = tokio::spawn(async move {
        update_session
            .apply_turn_settings(
                &turn_id,
                TurnSettingsUpdate {
                    model: Some(MODEL_B.to_string()),
                    ..Default::default()
                },
            )
            .await
    });
    lookup.wait_until_blocked().await;
    assert_eq!(desired_step_settings(&session).await, desired);

    // Refresh only a live constraint, leaving the admitted settings and the
    // legacy model-authority classifications unchanged.
    let source = RequirementSource::EnterpriseManaged {
        id: "refreshed-policy".to_string(),
        name: "Refreshed policy".to_string(),
    };
    let sourced = match change {
        ManagedAuthorizationChange::ApprovalPolicy => {
            let allowed = if original.approval_policy() == AskForApproval::Never {
                AskForApproval::OnRequest
            } else {
                AskForApproval::Never
            };
            ConfigRequirementsWithSources {
                allowed_approval_policies: Some(Sourced::new(vec![allowed], source)),
                ..Default::default()
            }
        }
        ManagedAuthorizationChange::ApprovalsReviewer => {
            let allowed = if original.approvals_reviewer() == ApprovalsReviewer::User {
                ApprovalsReviewer::AutoReview
            } else {
                ApprovalsReviewer::User
            };
            ConfigRequirementsWithSources {
                allowed_approvals_reviewers: Some(Sourced::new(vec![allowed], source)),
                ..Default::default()
            }
        }
    };
    let requirements =
        ConfigRequirements::try_from(sourced.clone()).expect("normalize refreshed requirements");
    let expected_error = {
        let mut state = session.state.lock().await;
        let config = Arc::make_mut(&mut state.session_configuration.original_config_do_not_use);
        config.config_layer_stack = ConfigLayerStack::new(
            config
                .config_layer_stack
                .all_layers_low_to_high()
                .cloned()
                .collect(),
            requirements,
            sourced.into_toml(),
        )
        .expect("build refreshed requirements");
        let requirements = config.config_layer_stack.requirements();
        match change {
            ManagedAuthorizationChange::ApprovalPolicy => requirements
                .approval_policy
                .can_set(&original.approval_policy()),
            ManagedAuthorizationChange::ApprovalsReviewer => requirements
                .approvals_reviewer
                .can_set(&original.approvals_reviewer()),
        }
        .expect_err("the refreshed constraint rejects the admitted value")
    };
    lookup.release();
    assert_eq!(
        update.await.expect("activation task"),
        TurnSettingsUpdateOutcome::Rejected {
            reason: expected_error.to_string(),
        }
    );
    assert!(Arc::ptr_eq(&turn.next_step_settings.load_full(), &original));
    assert_eq!(desired_step_settings(&session).await, desired);
    session.abort_all_tasks(TurnAbortReason::Replaced).await;
}

#[derive(Clone, Copy)]
enum ManagedPolicyChange {
    RequireReview,
    IgnorePrefixRules,
}

#[test_case(ManagedPolicyChange::RequireReview; "required review changed since admission")]
#[test_case(ManagedPolicyChange::IgnorePrefixRules; "prefix rule policy changed since admission")]
#[tokio::test]
async fn activation_must_match_the_retained_turn_authority(change: ManagedPolicyChange) {
    let (mut session, mut turn) = make_session_and_context().await;
    session
        .features
        .enable(Feature::GuardianApproval)
        .expect("enable Guardian for the test");
    let config = Arc::make_mut(&mut turn.config);
    config.approvals_reviewer = ApprovalsReviewer::AutoReview;
    config.config_layer_stack = ConfigLayerStack::new(
        config
            .config_layer_stack
            .all_layers_low_to_high()
            .cloned()
            .collect(),
        ConfigRequirements::default(),
        ConfigRequirementsToml::default(),
    )
    .expect("build admitted requirements");
    update_turn_settings_for_test(&mut turn, |settings| {
        update_selected_settings_for_test(settings, |selected| {
            selected.approvals_reviewer = ApprovalsReviewer::AutoReview;
        });
        let model_info = Arc::make_mut(&mut settings.model_info);
        model_info.model_specialty = None;
        model_info.origin = ModelOrigin::Provider;
    });
    assert!(
        !turn
            .permission_profile()
            .file_system_sandbox_policy()
            .has_full_disk_write_access()
    );

    let prepared = Arc::new(turn);
    let current = &prepared.initial_settings;
    let mut model_info = current.model_info.as_ref().clone();
    model_info.slug = "step-settings-policy-destination".to_string();
    let mut selected = current.selected().clone();
    selected.collaboration_mode.settings.model = model_info.slug.clone();
    let destination =
        ResolvedStepSettings::new(Arc::new(selected), Arc::new(model_info), &session.features);
    let mut live = session.state.lock().await.session_configuration.clone();
    live.original_config_do_not_use = Arc::clone(&prepared.config);
    assert_eq!(
        session.validate_active_step_settings(
            &prepared,
            &destination,
            &live,
            &session.services.turn_environments.selections(),
        ),
        Ok(())
    );
    assert_eq!(
        check_legacy_turn_safety(
            &prepared,
            current,
            &destination,
            &live.original_config_do_not_use,
        ),
        Ok(())
    );

    // Both model names acquire the same live classification. Comparing only
    // those names in the latest requirements would therefore accept the switch,
    // even though remaining consumers still use the admitted turn's authority.
    let models = vec![
        current.model_info.slug.clone(),
        destination.model_info.slug.clone(),
    ];
    let mut requirements = ConfigRequirements::default();
    let auto_review = match change {
        ManagedPolicyChange::RequireReview => {
            requirements.auto_review_required_models = Some(Sourced::new(
                BTreeSet::from_iter(models.iter().cloned()),
                RequirementSource::Unknown,
            ));
            AutoReviewRequirementsToml {
                required_on_models: Some(models),
                ..Default::default()
            }
        }
        ManagedPolicyChange::IgnorePrefixRules => AutoReviewRequirementsToml {
            ignore_rules: Some(models),
            ..Default::default()
        },
    };
    let config = Arc::make_mut(&mut live.original_config_do_not_use);
    config.config_layer_stack = ConfigLayerStack::new(
        config
            .config_layer_stack
            .all_layers_low_to_high()
            .cloned()
            .collect(),
        requirements,
        ConfigRequirementsToml {
            auto_review: Some(auto_review),
            ..Default::default()
        },
    )
    .expect("build refreshed requirements");
    // The destination satisfies today's managed policy. Only the temporary
    // compatibility check rejects the mismatch with retained turn consumers.
    assert_eq!(
        session.validate_active_step_settings(
            &prepared,
            &destination,
            &live,
            &session.services.turn_environments.selections(),
        ),
        Ok(())
    );
    assert_eq!(
        check_legacy_turn_safety(
            &prepared,
            current,
            &destination,
            &live.original_config_do_not_use,
        ),
        Err(match change {
            ManagedPolicyChange::RequireReview => {
                "the destination changes model-required approval authority".to_string()
            }
            ManagedPolicyChange::IgnorePrefixRules => {
                "the destination changes the admitted prefix-rule policy".to_string()
            }
        })
    );
}

fn safety_models() -> (CatalogModel, CatalogModel) {
    let [mut admitted, mut destination]: [ModelInfo; 2] = activation_models()
        .try_into()
        .expect("two activation models");
    for model in [&mut admitted, &mut destination] {
        model.model_specialty = None;
        model.node_repl_auto_review_required = false;
        model.node_repl_disabled = false;
        model.auto_review_model_override = None;
        let messages = model.model_messages.as_mut().expect("model messages");
        messages.auto_review = None;
        messages.guardian_v2 = None;
    }
    (
        CatalogModel {
            model: admitted.into(),
            origin: ModelOrigin::Provider,
        },
        CatalogModel {
            model: destination.into(),
            origin: ModelOrigin::Provider,
        },
    )
}

fn parent_review_messages(model: &mut ModelInfo) -> &mut AutoReviewMessages {
    model
        .model_messages
        .as_mut()
        .expect("model messages")
        .auto_review
        .get_or_insert(AutoReviewMessages {
            deny_threshold_basis_points: None,
            policy: None,
            policy_template: None,
            node_repl_policy: None,
            rejection_instructions: None,
            timeout_instructions: None,
        })
}

#[derive(Clone, Copy)]
enum ModelSafetyChange {
    Cyber,
    NodeReplReview,
    NodeReplDisabled,
    ReviewerOverride,
}

#[test_case(ModelSafetyChange::Cyber, "the destination changes the admitted Guardian rejection policy"; "Cyber rejection policy")]
#[test_case(ModelSafetyChange::NodeReplReview, "the destination changes the admitted node REPL review requirement"; "node REPL review")]
#[test_case(ModelSafetyChange::NodeReplDisabled, "the destination changes the admitted node REPL availability restriction"; "node REPL availability")]
#[test_case(ModelSafetyChange::ReviewerOverride, "the destination changes the explicit Guardian reviewer model"; "explicit reviewer")]
#[tokio::test]
async fn model_safety_changes_must_match_the_admitted_authority(
    change: ModelSafetyChange,
    reason: &str,
) {
    let (_, turn) = make_session_and_context().await;
    let (admitted, mut destination) = safety_models();
    match change {
        ModelSafetyChange::Cyber => {
            destination.model_specialty = Some(MODEL_SPECIALTY_CYBER.to_string());
        }
        ModelSafetyChange::NodeReplReview => destination.node_repl_auto_review_required = true,
        ModelSafetyChange::NodeReplDisabled => destination.node_repl_disabled = true,
        ModelSafetyChange::ReviewerOverride => {
            destination.auto_review_model_override = Some("required-reviewer".to_string());
        }
    }
    for current in [&admitted, &destination] {
        assert_eq!(
            check_legacy_model_safety(&admitted, current, &destination, &turn.config, &turn.config,),
            Err(reason.to_string())
        );
    }
}

#[tokio::test]
async fn model_safety_rejects_fallback_metadata() {
    let (_, turn) = make_session_and_context().await;
    let (admitted, destination) = safety_models();
    let mut fallback = admitted.clone();
    fallback.origin = ModelOrigin::Synthetic;
    for (old, current, next, reason) in [
        (
            &fallback,
            &admitted,
            &destination,
            "the active model has only fallback metadata",
        ),
        (
            &admitted,
            &fallback,
            &destination,
            "the active model has only fallback metadata",
        ),
        (
            &admitted,
            &admitted,
            &fallback,
            "the destination model has only fallback metadata",
        ),
    ] {
        assert_eq!(
            check_legacy_model_safety(old, current, next, &turn.config, &turn.config),
            Err(reason.to_string())
        );
    }
}

#[test_case(None, None, false; "both catalog policies")]
#[test_case(Some("admitted policy"), None, false; "live config unmasks catalog")]
#[test_case(None, Some("live policy"), false; "admitted config unmasks catalog")]
#[test_case(Some("admitted policy"), Some("live policy"), true; "both configured policies mask catalog")]
#[tokio::test]
async fn parent_fallback_policy_uses_both_config_lifetimes(
    admitted_policy: Option<&str>,
    live_policy: Option<&str>,
    allowed: bool,
) {
    let (_, turn) = make_session_and_context().await;
    let mut admitted_config = turn.config.as_ref().clone();
    admitted_config.guardian_policy_config = admitted_policy.map(str::to_string);
    let mut live_config = admitted_config.clone();
    live_config.guardian_policy_config = live_policy.map(str::to_string);
    let (mut admitted, mut destination) = safety_models();
    parent_review_messages(&mut admitted).policy = Some("catalog policy A".into());
    parent_review_messages(&mut destination).policy = Some("catalog policy B".into());
    assert_eq!(
        check_legacy_model_safety(
            &admitted,
            &admitted,
            &destination,
            &admitted_config,
            &live_config,
        ),
        if allowed {
            Ok(())
        } else {
            Err("the destination changes the Guardian parent-fallback policy".to_string())
        }
    );
}

#[tokio::test]
async fn parent_fallback_preserves_explicit_empty_and_bundled_defaults() {
    let defaults = ResolvedModelMessages::bundled().auto_review();
    let (_, turn) = make_session_and_context().await;
    let mut config = turn.config.as_ref().clone();
    config.guardian_policy_config = None;
    let (admitted, mut destination) = safety_models();
    let check = |destination: &CatalogModel| {
        check_legacy_model_safety(&admitted, &admitted, destination, &config, &config)
    };
    parent_review_messages(&mut destination).policy = Some(defaults.policy.into());
    parent_review_messages(&mut destination).policy_template =
        Some(defaults.policy_template.into());
    assert_eq!(check(&destination), Ok(()));
    parent_review_messages(&mut destination).policy_template = Some("".into());
    assert_eq!(
        check(&destination),
        Err("the destination changes the Guardian parent-fallback policy template".to_string())
    );
    parent_review_messages(&mut destination).policy_template = None;
    parent_review_messages(&mut destination).policy = Some("".into());
    assert_eq!(
        check(&destination),
        Err("the destination changes the Guardian parent-fallback policy".to_string())
    );
    parent_review_messages(&mut destination).policy = None;
    assert_eq!(check(&destination), Ok(()));
    parent_review_messages(&mut destination).node_repl_policy = Some("".into());
    assert_eq!(
        check(&destination),
        Err("the destination changes the Guardian parent-fallback node REPL policy".to_string())
    );
}

#[tokio::test]
async fn unchanged_explicit_reviewer_does_not_use_parent_policy() {
    let (_, turn) = make_session_and_context().await;
    let (mut admitted, mut destination) = safety_models();
    for model in [&mut admitted, &mut destination] {
        model.auto_review_model_override = Some("shared-reviewer".to_string());
    }
    parent_review_messages(&mut admitted).policy = Some("catalog policy A".into());
    parent_review_messages(&mut destination).policy = Some("catalog policy B".into());
    parent_review_messages(&mut destination).policy_template = Some("".into());
    parent_review_messages(&mut destination).node_repl_policy = Some("".into());
    assert_eq!(
        check_legacy_model_safety(
            &admitted,
            &admitted,
            &destination,
            &turn.config,
            &turn.config,
        ),
        Ok(())
    );
}

#[test_case(GuardianV2ModelConfig {
    review_threshold_basis_points: Some(6_000),
    ..Default::default()
}; "review threshold")]
#[test_case(GuardianV2ModelConfig {
    reasoning_effort: Some(ReasoningEffort::High),
    ..Default::default()
}; "classifier effort")]
#[test_case(GuardianV2ModelConfig {
    transcript: Some(GuardianV2TranscriptModelConfig {
        sources: Some(vec!["reasoning".into()]),
        ..Default::default()
    }),
    ..Default::default()
}; "transcript sources")]
#[test_case(GuardianV2ModelConfig {
    transcript: Some(GuardianV2TranscriptModelConfig {
        max_message_entry_tokens: Some(128),
        ..Default::default()
    }),
    ..Default::default()
}; "transcript bounds")]
#[test_case(GuardianV2ModelConfig {
    max_action_tokens: Some(128),
    ..Default::default()
}; "action limit")]
#[test_case(GuardianV2ModelConfig {
    max_classifier_instruction_tokens: Some(256),
    ..Default::default()
}; "classifier instruction limit")]
#[test_case(GuardianV2ModelConfig {
    max_parent_compaction_tokens: Some(384),
    ..Default::default()
}; "parent compaction limit")]
#[tokio::test]
async fn guardian_v2_classification_settings_match_the_admitted_authority(
    destination_settings: GuardianV2ModelConfig,
) {
    let (_, turn) = make_session_and_context().await;
    let mut config = turn.config.as_ref().clone();
    for feature in [Feature::GuardianV2, Feature::GuardianApproval] {
        config
            .features
            .set_enabled(feature, /*enabled*/ true)
            .expect("enable Guardian V2");
    }
    // V2 classification does not depend on the default approval reviewer or
    // the explicitly selected model used to resolve the security policy.
    config.approvals_reviewer = ApprovalsReviewer::User;
    let (mut admitted, mut destination) = safety_models();
    destination
        .model_messages
        .as_mut()
        .expect("model messages")
        .guardian_v2 = Some(destination_settings);
    for reviewer_override in [None, Some("shared-reviewer".to_string())] {
        admitted.auto_review_model_override = reviewer_override.clone();
        destination.auto_review_model_override = reviewer_override;
        for current in [&admitted, &destination] {
            assert_eq!(
                check_legacy_model_safety(&admitted, current, &destination, &config, &config,),
                Err(
                    "the destination changes the admitted Guardian V2 classification settings"
                        .to_string()
                )
            );
        }
    }
}

#[test_case(false, true; "Guardian V2 disabled")]
#[test_case(true, false; "Guardian approval disabled")]
#[tokio::test]
async fn inactive_guardian_v2_does_not_restrict_model_defaults(
    guardian_v2_enabled: bool,
    guardian_approval_enabled: bool,
) {
    let (_, turn) = make_session_and_context().await;
    let mut admitted_config = turn.config.as_ref().clone();
    admitted_config
        .features
        .set_enabled(Feature::GuardianV2, guardian_v2_enabled)
        .expect("configure admitted Guardian V2");
    admitted_config
        .features
        .set_enabled(Feature::GuardianApproval, guardian_approval_enabled)
        .expect("configure admitted Guardian approval");
    let mut live_config = admitted_config.clone();
    for feature in [Feature::GuardianV2, Feature::GuardianApproval] {
        live_config
            .features
            .set_enabled(feature, /*enabled*/ true)
            .expect("enable live Guardian V2");
    }
    let (admitted, mut destination) = safety_models();
    let destination_settings = GuardianV2ModelConfig {
        review_threshold_basis_points: Some(6_000),
        ..Default::default()
    };
    destination
        .model_messages
        .as_mut()
        .expect("model messages")
        .guardian_v2 = Some(destination_settings);
    assert_eq!(
        check_legacy_model_safety(
            &admitted,
            &admitted,
            &destination,
            &admitted_config,
            &live_config,
        ),
        Ok(())
    );
}

#[test_case(None, None; "default")]
#[test_case(Some(AsyncClassifierMode::Snapshot), None; "remove snapshot")]
#[test_case(Some(AsyncClassifierMode::Conversation), None; "remove conversation")]
#[test_case(None, Some(AsyncClassifierMode::Snapshot); "legacy snapshot")]
#[test_case(None, Some(AsyncClassifierMode::Conversation); "legacy conversation")]
#[test_case(Some(AsyncClassifierMode::Snapshot), Some(AsyncClassifierMode::Conversation); "change legacy mode")]
#[tokio::test]
async fn guardian_v2_allows_compatible_model_defaults(
    admitted_mode: Option<AsyncClassifierMode>,
    destination_mode: Option<AsyncClassifierMode>,
) {
    let (_, turn) = make_session_and_context().await;
    let mut config = turn.config.as_ref().clone();
    for feature in [Feature::GuardianV2, Feature::GuardianApproval] {
        config
            .features
            .set_enabled(feature, /*enabled*/ true)
            .expect("enable Guardian V2");
    }
    let (mut admitted, mut destination) = safety_models();
    admitted
        .model_messages
        .as_mut()
        .expect("model messages")
        .guardian_v2 = admitted_mode.map(|mode| GuardianV2ModelConfig {
        async_classifier_mode: Some(mode),
        ..Default::default()
    });
    destination.context_window = Some(123_456);
    for mut settings in [
        GuardianV2ModelConfig::default(),
        GuardianV2ModelConfig {
            classifier_instructions: Some("Review the complete action.".into()),
            ..Default::default()
        },
        GuardianV2ModelConfig {
            transcript: Some(GuardianV2TranscriptModelConfig::default()),
            ..Default::default()
        },
    ] {
        settings.async_classifier_mode = destination_mode;
        destination
            .model_messages
            .as_mut()
            .expect("model messages")
            .guardian_v2 = Some(settings);
        for current in [&admitted, &destination] {
            assert_eq!(
                check_legacy_model_safety(&admitted, current, &destination, &config, &config,),
                Ok(())
            );
        }
    }
}
