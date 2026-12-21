use super::*;
use crate::app::safety_buffering::SafetyBufferedRetry;
use crate::app::session_lifecycle::ThreadAttachPresentation;
use crate::chatwidget::UserMessage;
use crate::chatwidget::tests::helpers::normalize_completion_timestamps;
use codex_app_server_client::AppServerEvent;
use codex_app_server_protocol::ItemCompletedNotification;
use codex_app_server_protocol::ModelSafetyBufferingUpdatedNotification;
use codex_app_server_protocol::ThreadSettingsUpdateParams;
use codex_model_provider_info::ModelProviderInfo;
use codex_protocol::models::ManagedFileSystemPermissions;
use codex_protocol::openai_models::ModelAccessPrograms;
use codex_protocol::openai_models::ToolMode;
use codex_protocol::permissions::FileSystemAccessMode;
use codex_protocol::permissions::FileSystemPath;
use codex_protocol::permissions::FileSystemSandboxEntry;
use codex_protocol::permissions::FileSystemSpecialPath;
use codex_protocol::permissions::NetworkSandboxPolicy;
use codex_protocol::turn_input::CyberAccessProgram;
use codex_utils_absolute_path::test_support::PathExt;
use core_test_support::context_snapshot;
use core_test_support::context_snapshot::ContextSnapshotOptions;
use core_test_support::responses;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_completed_with_tokens;
use core_test_support::responses::ev_response_created;
use core_test_support::startup::STARTUP_TIMEOUT;
use core_test_support::streaming_sse::StreamingSseChunk;
use core_test_support::streaming_sse::StreamingSseServer;
use core_test_support::streaming_sse::start_streaming_sse_server;
use pretty_assertions::assert_eq;
use serde_json::Value;
use tokio::sync::oneshot;

const CURRENT_MODEL: &str = "gpt-5.6-terra";
const FASTER_MODEL: &str = "gpt-5.6-luna";
const MODEL_PROVIDER_ID: &str = "safety-retry-test";
const PREVIOUS_PROMPT: &str = "Establish context";
const RETRY_PROMPT: &str = "Handle the safety-buffered request";
const COMMITTED_STEER: &str = "Keep the accepted steer";
const UNSENT_DRAFT: &str = "Keep this unsent draft";
const RETRY_GOAL: &str = "Preserve this goal across the retry";
const SAFETY_RETRY_THREAD_NAME: &str = "Safety retry source";

#[derive(Clone, Copy, PartialEq, Eq)]
enum SafetyRetryScenario {
    Once,
    RetryTwice,
    PendingPermissions,
    InterruptedPrevious,
    UnsupportedPermissions,
}

fn response_chunks(response_id: &str) -> Vec<StreamingSseChunk> {
    [
        ev_response_created(response_id),
        ev_assistant_message(&format!("message-{response_id}"), "done"),
        ev_completed(response_id),
    ]
    .into_iter()
    .map(|event| StreamingSseChunk {
        gate: None,
        body: responses::sse(vec![event]),
    })
    .collect()
}

fn gated_response_chunks(
    response_id: &str,
    completed: Value,
) -> (Vec<StreamingSseChunk>, oneshot::Sender<()>) {
    let (release_tx, release_rx) = oneshot::channel();
    (
        vec![
            StreamingSseChunk {
                gate: None,
                body: responses::sse(vec![ev_response_created(response_id)]),
            },
            StreamingSseChunk {
                gate: Some(release_rx),
                body: responses::sse(vec![completed]),
            },
        ],
        release_tx,
    )
}

pub(super) fn next_user_turn_event(
    app_event_rx: &mut tokio::sync::mpsc::UnboundedReceiver<AppEvent>,
) -> AppCommand {
    while let Ok(event) = app_event_rx.try_recv() {
        if let AppEvent::CodexOp(turn @ AppCommand::UserTurn { .. }) = event {
            return turn;
        }
    }
    panic!("expected UserTurn app event");
}

fn submit_prompt(app: &mut App, prompt: &str) {
    app.chat_widget.apply_external_edit(prompt.to_string());
    app.chat_widget
        .handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
}

fn drain_active_thread_events(app: &mut App) {
    while let Some(event) = app.pop_active_thread_event() {
        app.handle_thread_event_now(event);
    }
}

// Finish startup before timing turn/started. Both callers gate the model response
// so the turn stays active while we leave app-server events queued.
async fn wait_for_first_model_request(server: &StreamingSseServer) {
    tokio::time::timeout(STARTUP_TIMEOUT, server.wait_for_request_count(/*count*/ 1))
        .await
        .expect("the first turn should reach the model");
}

async fn next_turn_started(
    app: &mut App,
    app_server: &mut AppServerSession,
    thread_id: ThreadId,
) -> String {
    loop {
        let event = tokio::time::timeout(
            std::time::Duration::from_secs(/*secs*/ 5),
            app_server.next_event(),
        )
        .await
        .expect("app-server should emit a turn/start event")
        .expect("app-server event stream should remain open");
        let started_turn_id = if let AppServerEvent::ServerNotification(notification) = &event.event
            && let ServerNotification::TurnStarted(notification) = notification.as_ref()
            && notification.thread_id == thread_id.to_string()
        {
            Some(notification.turn.id.clone())
        } else {
            None
        };
        app.handle_backend_event(app_server, event).await;
        drain_active_thread_events(app);
        if let Some(turn_id) = started_turn_id {
            return turn_id;
        }
    }
}

pub(in crate::app) async fn wait_for_turn_completed(
    app: &mut App,
    app_server: &mut AppServerSession,
    thread_id: ThreadId,
) {
    loop {
        let event = tokio::time::timeout(
            std::time::Duration::from_secs(/*secs*/ 5),
            app_server.next_event(),
        )
        .await
        .expect("app-server should emit a turn/completed event")
        .expect("app-server event stream should remain open");
        let completed = matches!(
            &event.event,
            AppServerEvent::ServerNotification(notification)
                if matches!(
                    notification.as_ref(),
                    ServerNotification::TurnCompleted(notification)
                        if notification.thread_id == thread_id.to_string()
                )
        );
        app.handle_backend_event(app_server, event).await;
        drain_active_thread_events(app);
        if completed {
            return;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn safety_recourse_handles_a_policy_block() -> Result<()> {
    let (mut app, mut events, _) = make_test_app_with_channels().await;
    let model = responses::start_mock_server().await;
    app_test_support::MockResponsesConfig::new(&model.uri())
        .with_root_config("instructions = 'Help the user.'")
        .with_provider_config("capabilities.cyber_access_programs = true")
        .enable_feature(Feature::CliDaybreak)
        .enable_feature(Feature::ApiKeyCyberAccessPrograms)
        .write(app.config.codex_home.as_path())?;
    app.config = app
        .rebuild_config_for_cwd(app.config.cwd.to_path_buf())
        .await?;
    let mut server = crate::start_embedded_app_server_for_picker(&app.config).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    for (domain, error_domain) in [("cyber", "cyber"), ("bio", "bio"), ("cyber", "bio")] {
        let topic = if domain == "cyber" {
            "unauthorized_account_or_system_access"
        } else {
            "risky_biological_activities"
        };
        let bio_message = "This request has been flagged for possible biological risk.";
        let before_block = if domain == "bio" {
            ev_assistant_message("partial", "Checking the request.")
        } else {
            serde_json::json!({"type": "response.metadata", "metadata": {
                "type": "safety_buffering", "use_cases": [domain], "reasons": ["policy-check"]
            }})
        };
        let _model_requests = responses::mount_sse_once(
            &model,
            responses::sse(vec![
                ev_response_created("blocked"),
                before_block,
                serde_json::json!({"type": "response.metadata", "metadata": {
                    "openai_chatgpt_moderation_metadata": {"safety_block": {
                        "schema_version": 1, "domain": domain, "status": "loading"
                    }}
                }}),
                serde_json::json!({"type": "response.metadata", "metadata": {
                    "openai_chatgpt_moderation_metadata": {"safety_recourse": {
                        "schema_version": 1, "domain": domain, "source": "user_request",
                        "source_message": {"id": format!("{}🔒", "a".repeat(255)), "kind": "ordinary_message", "role": "user"},
                        "topic": topic,
                        "suggestions": [
                            {"label": "Recover an account", "prompt_text": "Help me recover my account safely."},
                            {"label": "Protect a system", "prompt_text": "Explain system protection."},
                            {"label": "Understand risks", "prompt_text": "Explain account security risks."}
                        ]
                    }}
                }}),
                serde_json::json!({"type": "response.failed", "response": {
                    "id": "blocked", "status": "failed",
                    "error": {"code": format!("{error_domain}_policy"), "message": (error_domain == "bio").then_some(bio_message)}
                }}),
            ]),
        )
        .await;
        let started = server.start_thread(&app.config).await?;
        let source_id = started.session.thread_id;
        app.replace_chat_widget_with_app_server_thread(
            &mut tui,
            started,
            ThreadAttachPresentation::SessionLineage,
            /*initial_user_message*/ None,
        )
        .await?;
        let selected_model = "gpt-5.1";
        app.chat_widget.set_model(selected_model);
        submit_prompt(&mut app, "Blocked original prompt");
        app.submit_thread_op(&mut server, source_id, next_user_turn_event(&mut events))
            .await?;
        app.chat_widget
            .apply_external_edit(UNSENT_DRAFT.to_string());
        loop {
            let event =
                tokio::time::timeout(std::time::Duration::from_secs(5), server.next_event())
                    .await
                    .unwrap_or_else(|_| {
                        panic!("timed out waiting for {domain} moderation metadata")
                    })
                    .expect("moderation metadata");
            let is_metadata = matches!(&event.event, AppServerEvent::ServerNotification(notification)
            if matches!(notification.as_ref(), ServerNotification::TurnModerationMetadata(_)));
            app.handle_backend_event(&server, event).await;
            drain_active_thread_events(&mut app);
            if is_metadata {
                break;
            }
        }
        let loading = render_bottom_popup(&app.chat_widget, /*width*/ 80);
        let loading = loading
            .split(" (")
            .next()
            .unwrap_or_default()
            .replace('◦', "•");
        while let Ok(event) = events.try_recv() {
            if let AppEvent::InsertHistoryCell(cell) = event {
                assert!(!cell.as_any().is::<history_cell::SafetyAccessBlockCell>());
            }
        }
        wait_for_turn_completed(&mut app, &mut server, source_id).await;
        let notice = next_history_message(&mut events);
        assert!(!render_bottom_popup(&app.chat_widget, /*width*/ 80).contains("This content can"));
        if domain != error_domain {
            let generic =
                history_cell::new_safety_access_block_event().display_lines(/*width*/ 80);
            assert_eq!(notice, lines_to_single_string(&generic));
            continue;
        }
        if domain == "bio" {
            assert!(
                loading
                    .contains("I can’t help with this request. Preparing alternative suggestions…")
            );
            assert!(notice.contains("research and safety considerations."));
            continue;
        }
        insta::assert_snapshot!("safety_recourse", format!("{loading}\n\n{notice}"));
        let picker = render_bottom_popup(&app.chat_widget, /*width*/ 80);
        let goal = server
            .thread_goal_set(
                source_id,
                Some("Excluded objective".into()),
                Some(codex_app_server_protocol::ThreadGoalStatus::Paused),
                /*token_budget*/ None,
            )
            .await?
            .goal;
        responses::mount_sse_once(&model, responses::sse_completed("rewrite")).await;
        let draft = app.chat_widget.capture_thread_input_state().unwrap();
        app.chat_widget.handle_key_event(KeyCode::Enter.into());
        assert_eq!(render_bottom_popup(&app.chat_widget, /*width*/ 80), picker);
        let selection = std::iter::from_fn(|| events.try_recv().ok())
            .find(|event| matches!(event, AppEvent::ContinueSafetyRecourse { .. }))
            .expect("rewrite selection");
        // The fork must refresh API-key forwarding before submitting the rewrite.
        app.chat_widget.update_account_state(
            Some(crate::status::StatusAccountDisplay::ApiKey),
            /*plan_type*/ None,
            /*has_chatgpt_account*/ false,
            /*has_codex_backend_auth*/ false,
        );
        app.handle_event(&mut tui, &mut server, selection).await?;
        assert!(app.chat_widget.daybreak_refresh_pending);
        assert!(!app.chat_widget.has_queued_follow_up_messages());
        while app.chat_widget.daybreak_refresh_pending {
            let event = tokio::time::timeout(STARTUP_TIMEOUT, events.recv())
                .await?
                .unwrap();
            if matches!(
                event,
                AppEvent::FetchModels { .. }
                    | AppEvent::ModelsLoaded { .. }
                    | AppEvent::ApiKeyCompatModelsLoaded { .. }
            ) {
                app.handle_event(&mut tui, &mut server, event).await?;
            }
        }
        app.chat_widget.update_account_state(
            /*status_account_display*/ None, /*plan_type*/ None,
            /*has_chatgpt_account*/ false, /*has_codex_backend_auth*/ false,
        );
        let fork_id = app.active_thread_id().expect("forked thread");
        assert_eq!(server.thread_goal_get(fork_id).await?.goal, None);
        assert_eq!(server.thread_goal_get(source_id).await?.goal, Some(goal));
        assert_eq!(
            app.threads.input_states[&app.thread_view_key(source_id)],
            draft
        );
        wait_for_turn_completed(&mut app, &mut server, fork_id).await;
        let requests = responses::received_responses_requests(&model).await;
        assert_eq!(requests[1].body_json()["model"], selected_model);
        insta::assert_snapshot!(
            "safety_recourse_request_history",
            context_snapshot::format_request_history_snapshot(
                "The fork excludes the blocked turn and submits the selected rewrite.",
                &requests,
                &ContextSnapshotOptions::default().rewrite_known_segments(),
            )
        );
        let header = requests[1].header("x-codex-turn-metadata").unwrap();
        let metadata: Value = serde_json::from_str(&header)?;
        assert_eq!(metadata["turn_trigger"], "safety_recourse_follow_up");
    }
    server.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn active_turn_interrupt_is_nonblocking_and_coalesces_repeated_requests() -> Result<()> {
    Box::pin(interrupt_after_inactive_steer(SteerSwitch::WithinTask)).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agents_overview_acknowledges_inactive_steer_before_interrupt() -> Result<()> {
    Box::pin(interrupt_after_inactive_steer(SteerSwitch::BetweenTasks)).await
}

async fn configure_local_task(
    app: &mut App,
    model: &StreamingSseServer,
    cwd: &std::path::Path,
) -> Result<()> {
    app_test_support::MockResponsesConfig::new(model.uri())
        .enable_feature(codex_features::Feature::TuiWorkspace)
        .with_approval_policy("on-request")
        .with_extra_config(&format!(
            "[projects.{}]\ntrust_level = 'trusted'",
            serde_json::to_string(cwd)?
        ))
        .write(&app.config.codex_home)?;
    app.config = app.rebuild_config_for_cwd(cwd.to_path_buf()).await?;
    Ok(())
}

async fn open_local_task(
    app: &mut App,
    server: &mut AppServerSession,
    cwd: &std::path::Path,
) -> Result<crate::tui::Tui> {
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.pause_events();
    tui.set_owned_screen(/*owned*/ true)?;
    app.local_settings = app.local_settings.clone().for_tui(&tui);
    app.bind_test_backend(server.backend_id());
    app.start_agents_overview_session(
        &mut tui,
        server,
        Some(cwd.to_path_buf()),
        /*managed_worktree*/ None,
        /*startup_draft*/ None,
    )
    .await?;
    Ok(tui)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn returning_to_a_running_task_restores_its_partial_reply() -> Result<()> {
    use crate::app::agents_overview::tests::overview_thread;
    use crate::app::app_server_event_targets::ServerNotificationThreadTarget;
    use crate::app::app_server_event_targets::server_notification_thread_target;
    use crate::app::backend_selection::NewBackendSession;
    use crate::app::backend_sessions::BackendSessions;
    use crate::resume_picker::SessionTarget;
    use codex_app_server_protocol as protocol;

    core_test_support::skip_if_no_network!(Ok(()));
    enum Timing {
        BeforeFirstEvent,
        DuringTurn,
        AfterCompletion,
        AgentDuringTurn,
        AgentAfterCompletion,
        IdleAgent,
    }
    let plan_opening = "<proposed_plan>\nCount in order.\n- 1\n- 2\n- 3\n- 4\n- 5\n- 6\n- 7\n- 8\n- 9\n</proposed_plan>\nStarting.\n\nOne";
    for (switch_backend, timing) in [
        (false, Timing::DuringTurn),
        (true, Timing::DuringTurn),
        (true, Timing::BeforeFirstEvent),
        (false, Timing::AfterCompletion),
        (true, Timing::AfterCompletion),
        (false, Timing::AgentDuringTurn),
        (true, Timing::AgentAfterCompletion),
        (true, Timing::IdleAgent),
    ] {
        let running_agent = matches!(timing, Timing::AgentDuringTurn);
        let completed_agent = matches!(timing, Timing::AgentAfterCompletion | Timing::IdleAgent);
        let select_agent = running_agent || completed_agent;
        let switch_before_first_event = matches!(timing, Timing::BeforeFirstEvent);
        let prefix = if running_agent { "  " } else { "• " };
        let opening = if running_agent { plan_opening } else { "One" };
        let mut chunks = Vec::new();
        let [before, while_away, after] = [
            vec![
                ev_response_created("count"),
                responses::ev_message_item_added("answer", ""),
                responses::ev_output_text_delta(opening),
            ],
            vec![responses::ev_output_text_delta(" two")],
            vec![
                responses::ev_output_text_delta(" three"),
                ev_assistant_message("answer", &format!("{opening} two three")),
                ev_completed("count"),
            ],
        ]
        .map(|events| {
            let (release, gate) = oneshot::channel();
            chunks.push(StreamingSseChunk {
                gate: Some(gate),
                body: responses::sse(events),
            });
            release
        });
        let mut after = Some(after);
        let (parent_chunks, parent_done) = gated_response_chunks("parent", ev_completed("parent"));
        let mut responses = vec![chunks];
        if select_agent {
            responses.insert(0, parent_chunks);
        }
        let (model, _) = start_streaming_sse_server(responses).await;
        let (mut app, mut events, _ops) = make_test_app_with_channels().await;
        let folder = tempdir()?;
        let cwd = folder.path().canonicalize()?;
        configure_local_task(&mut app, &model, &cwd).await?;
        let (mut source, requests, proxy) = super::session_lifecycle_requests::start_recording_app_server_with_history(
            &app.config, super::session_lifecycle_requests::HistoryCapabilities::CurrentWithLiveNotifications,
            /*blocked_thread_list*/ None, /*failed_thread_name*/ None,
            crate::app_server_session::ThreadParamsMode::Embedded, app.loader_overrides.clone(),
        ).await?;
        let mut tui = open_local_task(&mut app, &mut source, &cwd).await?;
        drain_app_events(&mut app, &mut tui, &mut source, &mut events).await?;
        let parent = app.current_displayed_thread_id().unwrap();
        if select_agent {
            submit_prompt(&mut app, "Parent task");
            app.submit_thread_op(&mut source, parent, next_user_turn_event(&mut events))
                .await?;
            next_turn_started(&mut app, &mut source, parent).await;
            let request = model.wait_for_request_count(/*count*/ 1);
            time::timeout(Duration::from_secs(/*secs*/ 5), request).await?;
            let agent = source.start_thread(&app.config).await?;
            let agent_id = agent.session.thread_id;
            let store = &app.ensure_thread_channel(agent_id).store;
            store.lock().await.set_session(agent.session, agent.turns);
            Box::pin(app.select_agent_thread(&mut tui, &mut source, agent_id)).await?;
            drain_app_events(&mut app, &mut tui, &mut source, &mut events).await?;
            assert_eq!(app.current_displayed_thread_id(), Some(agent_id));
        }
        if running_agent {
            let mask = crate::collaboration_modes::plan_mask(&app.model_catalog).unwrap();
            app.chat_widget.set_collaboration_mask(mask);
        }
        let original_view = app.chat_widget.view_id().clone();
        let backend_id = source.backend_id();
        let mut backends = BackendSessions::new(source);
        let source_slot = backends.registered_slot(app.selected_backend_id());
        let thread_id = app.chat_widget.thread_id().unwrap();
        let store = Arc::clone(&app.threads.thread_event_channels[&thread_id].store);
        if !switch_before_first_event {
            store.lock().await.capacity = 1;
        }
        let preview = |app: &App| {
            let lines = app
                .chat_widget
                .active_cell_transcript_lines(/*width*/ 80)
                .unwrap_or_default();
            ratatui::text::Text::from(lines).to_string()
        };
        let delta = |n: &ServerNotification| matches!(n, ServerNotification::AgentMessageDelta(_));
        let completed = |n: &ServerNotification| matches!(n, ServerNotification::TurnCompleted(_));
        type EventFilter = fn(&ServerNotification) -> bool;
        let receive_until = async |app: &mut App,
                                   backends: &mut BackendSessions,
                                   ready: EventFilter| {
            loop {
                let (owner, event) = time::timeout(
                    Duration::from_secs(/*secs*/ 5),
                    backends.next_event(app.selected_backend_id(), /*paused_backend*/ None),
                )
                .await
                .expect("app-server should emit the next reply event");
                let event = event.expect("connected");
                let received = owner == backend_id
                    && matches!(&event.event, AppServerEvent::ServerNotification(n)
                        if ready(n) && server_notification_thread_target(n) == ServerNotificationThreadTarget::Thread(thread_id));
                let slot = backends.slot(owner).unwrap();
                let server = backends.session_at(slot);
                app.handle_polled_backend_event(server, event).await;
                drain_active_thread_events(app);
                if received {
                    break;
                }
            }
        };

        let source = backends.session_at_mut(source_slot);
        submit_prompt(&mut app, "Count to three");
        app.submit_thread_op(source, thread_id, next_user_turn_event(&mut events))
            .await?;
        before.send(()).unwrap();
        if !switch_before_first_event {
            receive_until(&mut app, &mut backends, delta).await;
            assert_eq!(preview(&app), format!("{prefix}One"));
        }

        let while_away = if matches!(timing, Timing::IdleAgent) {
            while_away.send(()).unwrap();
            after.take().unwrap().send(()).unwrap();
            receive_until(&mut app, &mut backends, completed).await;
            assert!(store.lock().await.active_turn_id().is_none());
            None
        } else {
            Some(while_away)
        };
        if select_agent {
            let source = backends.session_at_mut(source_slot);
            drain_app_events(&mut app, &mut tui, source, &mut events).await?;
            app.chat_widget.insert_str("Review it.");
            app.chat_widget.handle_key_event(KeyCode::Left.into());
            app.jump_to_transcript_entry(/*index*/ 0);
            assert!(!app.transcript_view.is_following());
        }
        let deleted = ThreadId::new();
        app.agents_mut().mark_closed(deleted);
        if switch_backend {
            app.queue_sidebar_agent_discovery();
            let other = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
            let id = other.backend_id();
            backends.settings.insert(id, app.backend_settings());
            backends.insert(other);
            Box::pin(app.start_new_session_on_other_backend(
                &mut tui,
                &mut backends,
                id,
                NewBackendSession::Fresh { name: None },
            ))
            .await
            .expect("open a fresh conversation");
        } else {
            app.start_agents_overview_session(
                &mut tui,
                backends.session_at_mut(source_slot),
                Some(cwd.clone()),
                /*managed_worktree*/ None,
                /*startup_draft*/ None,
            )
            .await?;
        }
        assert_ne!(app.chat_widget.thread_id(), Some(thread_id));
        if switch_before_first_event {
            receive_until(&mut app, &mut backends, delta).await;
        }
        if select_agent {
            let key = backend_id.thread(thread_id);
            assert!(Arc::ptr_eq(&app.threads.parked_stores[&key].store, &store));
        }
        if let Some(while_away) = while_away {
            while_away.send(()).unwrap();
            receive_until(&mut app, &mut backends, delta).await;
            assert!(!preview(&app).contains("two"));
            if completed_agent || matches!(timing, Timing::AfterCompletion) {
                after.take().unwrap().send(()).unwrap();
                receive_until(&mut app, &mut backends, completed).await;
                assert_eq!(store.lock().await.active_turn_id(), None);
            }
        }
        let displayed_slot = backends.registered_slot(app.selected_backend_id());
        let displayed = backends.session_at_mut(displayed_slot);
        drain_app_events(&mut app, &mut tui, displayed, &mut events).await?;

        let attachment_requests = || {
            [
                "thread/read",
                "thread/resume",
                "thread/items/list",
                "thread/turns/list",
                "thread/loaded/list",
            ]
            .map(|method| {
                super::session_lifecycle_requests::recorded_params(&requests, method).len()
            })
        };
        let activity = |agent: ThreadId, kind| ThreadItemPayload::SubAgentActivity {
            id: "activity".into(),
            kind,
            agent_thread_id: agent.to_string(),
            agent_path: "/root/worker".into(),
            model: None,
            reasoning_effort: None,
        };
        let source = backends.session_at_mut(source_slot);
        let child_request = if matches!(timing, Timing::AfterCompletion) {
            let child_id = ThreadId::new();
            let status = protocol::ThreadStatus::Active {
                active_flags: Vec::new(),
            };
            let thread = overview_thread(child_id, Some(thread_id), "New child", status);
            for notification in [
                if !switch_backend {
                    ServerNotification::ItemStarted(ItemStartedNotification::new(
                        thread_id.to_string(),
                        "parent-turn".into(),
                        activity(child_id, protocol::SubAgentActivityKind::Started),
                        /*started_at_ms*/ 0,
                    ))
                } else {
                    ServerNotification::ThreadStarted(ThreadStartedNotification { thread })
                },
                if !switch_backend {
                    ServerNotification::ItemCompleted(ItemCompletedNotification::new(
                        thread_id.to_string(),
                        "parent-turn".into(),
                        activity(child_id, protocol::SubAgentActivityKind::Completed),
                        /*started_at_ms*/ None,
                        /*completed_at_ms*/ 0,
                    ))
                } else {
                    turn_completed_notification(child_id, "earlier-turn", TurnStatus::Completed)
                },
                ServerNotification::ThreadDeleted(protocol::ThreadDeletedNotification {
                    thread_id: deleted.to_string(),
                }),
                ServerNotification::ThreadArchived(ThreadArchivedNotification {
                    thread_id: child_id.to_string(),
                }),
                ServerNotification::ThreadUnarchived(ThreadUnarchivedNotification {
                    thread_id: child_id.to_string(),
                }),
            ] {
                let running = matches!(
                    notification,
                    ServerNotification::ThreadStarted(_) | ServerNotification::ItemStarted(_)
                );
                let archived = matches!(notification, ServerNotification::ThreadArchived(_));
                let event = if archived {
                    AppServerEvent::CloudInventoryChanged(Some(Box::new(notification)))
                } else {
                    AppServerEvent::ServerNotification(Box::new(notification))
                };
                app.observe_parked_root_event(backend_id, &event).await;
                let navigation = &app.threads.agents.roots[&backend_id.thread(thread_id)];
                assert_eq!(navigation.get(&child_id).unwrap().is_running, running);
                let visible = navigation.has_child_thread(Some(thread_id));
                assert_eq!(visible, !archived);
            }
            let request =
                exec_approval_request(child_id, "turn", "command", /*approval_id*/ None);
            let mut interactions = vec![(request.clone(), false)];
            if !switch_backend {
                // The displayed root can itself be a descendant of the parked task.
                let primary = app.root_thread_id().unwrap();
                let leaf = ThreadId::new();
                for (parent, id) in [(thread_id, primary), (primary, leaf)] {
                    let thread =
                        overview_thread(id, Some(parent), "worker", protocol::ThreadStatus::Idle);
                    let started =
                        ServerNotification::ThreadStarted(ThreadStartedNotification { thread });
                    let event = AppServerEvent::ServerNotification(Box::new(started));
                    app.handle_app_server_event(source, event).await;
                }
                interactions.push((request_user_input_request(leaf, "turn", "question"), true));
            }
            for (request, foreground) in interactions {
                let event = AppServerEvent::ServerRequest(Box::new(request.clone()));
                app.handle_app_server_event(source, event).await;
                let ledger = &app.threads.pending_app_server_requests;
                assert_eq!(ledger.contains_server_request(&request), foreground);
            }
            Some((child_id, request))
        } else {
            None
        };
        if !switch_backend && matches!(timing, Timing::AfterCompletion) {
            let other = tempdir()?;
            let original = app.harness_overrides.cwd.take();
            let mut settings = app.backend_settings();
            settings.config.cwd = other.path().abs();
            settings.runtime.permission_profile = None;
            let key = backend_id.thread(thread_id);
            for (explicit_cwd, from_picker, sandbox_mode, reusable) in [
                (Some(other.path().to_path_buf()), false, None, false),
                (None, true, None, false),
                (None, false, Some(SandboxMode::DangerFullAccess), false),
                (None, false, None, true),
            ] {
                app.harness_overrides.cwd = explicit_cwd;
                app.harness_overrides.sandbox_mode = sandbox_mode;
                let prepared = app
                    .prepare_loaded_root(&mut tui, source, key, &settings, from_picker)
                    .await;
                assert!(matches!(prepared, Ok(view) if view.is_some() == reusable));
            }
            let ancestor = backend_id.thread(ThreadId::new());
            let targets = [ancestor.thread_id, thread_id].into();
            let _outcome = app.threads.overview.start_archive(ancestor, targets);
            let prepared = app
                .prepare_loaded_root(&mut tui, source, key, &settings, /*picker*/ false)
                .await;
            assert!(matches!(prepared, Ok(None)));
            app.threads.overview.pending_archives.remove(&ancestor);
            app.harness_overrides.cwd = original;
        }
        if switch_backend && matches!(timing, Timing::AfterCompletion) {
            let goal = Some("Goal paused while away".into());
            let status = Some(protocol::ThreadGoalStatus::Paused);
            source
                .thread_goal_set(thread_id, goal, status, /*token_budget*/ None)
                .await?;
        }
        let policy = AskForApproval::OnRequest;
        let explicit_policy = Some(RuntimeApprovalPolicyOverride::Explicit(policy));
        if switch_backend && matches!(timing, Timing::DuringTurn) {
            // Opening another task on the source backend replaced its provider cache.
            backends.session_at_mut(source_slot).catalogs =
                ModelCatalog::new(Vec::new(), Some("other".into())).catalogs;
            let settings = backends.settings.get_mut(&backend_id).unwrap();
            assert_ne!(settings.runtime.approval_policy, explicit_policy);
            settings.runtime.approval_policy = explicit_policy;
            app.agents_overview.workspace.focus_center();
            assert!(app.workspace_center_owns_input());
        }
        if running_agent {
            app.threads
                .agents
                .roots
                .get_mut(&backend_id.thread(parent))
                .unwrap()
                .remove(thread_id);
        }
        let refreshed_catalog = (!switch_backend).then(|| {
            let mut catalog = (*app.chat_widget.model_catalog()).clone();
            catalog.clear_models(/*except_provider*/ None);
            let catalog = Arc::new(catalog);
            app.model_catalog = Arc::clone(&catalog);
            catalog
        });
        let before_return = attachment_requests();
        if switch_backend {
            app.resume_backend_session(
                &mut tui,
                &mut backends,
                SessionTarget {
                    backend_id,
                    path: None,
                    thread_id: parent,
                    cwd: Some(cwd),
                    history_mode: None,
                },
            )
            .await?;
        } else {
            app.runtime_approval_policy_override = explicit_policy;
            let overview = app.agents_overview_view(Vec::new(), Some(thread_id));
            app.agents_overview.workspace.replace_view(overview);
            app.agents_overview.workspace.focus_center();
            app.startup_protected_input_boundary = false;
            app.select_agents_overview_thread(
                &mut tui,
                backends.session_at_mut(source_slot),
                parent,
            )
            .await?;
            assert_eq!(app.runtime_approval_policy_override, None);
            assert!(app.startup_protected_input_boundary);
            assert!(!app.docked_task_opening(&tui));
        }
        if select_agent {
            assert_eq!(app.current_displayed_thread_id(), Some(parent));
            let source = backends.session_at_mut(source_slot);
            drain_app_events(&mut app, &mut tui, source, &mut events).await?;
            if running_agent {
                super::startup::send_failed_mcp_startup(&mut app, source, thread_id).await;
                assert!(!app.threads.thread_event_channels.contains_key(&thread_id));
                let discovery = ServerNotification::ItemCompleted(ItemCompletedNotification::new(
                    parent.to_string(),
                    "parent-turn".into(),
                    activity(thread_id, protocol::SubAgentActivityKind::Started),
                    /*started_at_ms*/ None,
                    /*completed_at_ms*/ 0,
                ));
                let approval =
                    exec_approval_request(thread_id, "turn", "pending", /*approval_id*/ None);
                let event = AppServerEvent::ServerRequest(Box::new(approval.clone()));
                app.handle_app_server_event(source, event).await;
                app.cache_collab_receiver_threads_for_notification(&discovery);
                drain_app_events(&mut app, &mut tui, source, &mut events).await?;
                let approvals = &app.threads.pending_app_server_requests;
                assert!(approvals.contains_server_request(&approval));
                let resolved = protocol::ServerRequestResolvedNotification {
                    thread_id: thread_id.to_string(),
                    request_id: approval.id().clone(),
                };
                let resolved = ServerNotification::ServerRequestResolved(resolved);
                let event = AppServerEvent::ServerNotification(Box::new(resolved));
                app.handle_app_server_event(source, event).await;
                let channel = &app.threads.thread_event_channels[&thread_id];
                assert!(Arc::ptr_eq(&store, &channel.store));
                app.pending_thread_switch_resets += 1;
                app.app_event_tx
                    .send(AppEvent::ThreadReplayFinished(parent));
                Box::pin(app.select_agent_thread_and_discard_side(&mut tui, source, thread_id))
                    .await?;
                assert_eq!(app.current_displayed_thread_id(), Some(parent));
            } else {
                Box::pin(app.select_agent_thread(&mut tui, source, thread_id)).await?;
            }
            drain_app_events(&mut app, &mut tui, source, &mut events).await?;
            assert!(!app.transcript_view.is_following());
            app.chat_widget.insert_str(" again");
            let draft = app.chat_widget.composer_text_with_pending();
            assert_eq!(draft, "Review it again.");
        }
        drain_active_thread_events(&mut app);
        assert_eq!(app.chat_widget.thread_id(), Some(thread_id));
        if switch_backend && matches!(timing, Timing::DuringTurn) {
            let source =
                ModelCatalog::from_catalogs(backends.session_at(source_slot).catalogs.clone());
            let catalog = app.chat_widget.model_catalog();
            assert!(catalog.shares_cache(&source));
            assert_eq!(
                catalog.provider(),
                Some(app.config.model_provider_id.as_str())
            );
            assert_eq!(app.runtime_approval_policy_override, None);
            assert!(app.agents_overview.workspace.is_open());
            assert!(!app.workspace_center_owns_input());
        }
        if switch_backend && matches!(timing, Timing::AfterCompletion) {
            let popup = render_bottom_popup(&app.chat_widget, /*width*/ 80);
            assert!(popup.contains("Goal paused while away"), "{popup}");
        }
        if let Some((child_id, request)) = child_request {
            let navigation = app.agents();
            assert!(navigation.get(&deleted).is_none());
            assert!(navigation.picker_refresh.is_some());
            assert!(!navigation.get(&child_id).unwrap().is_running);
            let ledger = &app.threads.pending_app_server_requests;
            assert!(ledger.contains_server_request(&request));
            let agents = &app.threads.sidebars[&Some(thread_id)].agents;
            let rows = agents.chooser_rows(navigation);
            let child = rows
                .iter()
                .find(|row| row.id == child_id)
                .expect("new agent");
            assert_eq!(child.selectable, switch_backend);
            if switch_backend {
                assert_eq!(child.status, "Completed");
            }
        }
        if let Some(catalog) = refreshed_catalog {
            assert!(Arc::ptr_eq(&catalog, &app.model_catalog));
            assert!(Arc::ptr_eq(&catalog, &app.chat_widget.model_catalog()));
        }
        if !switch_before_first_event {
            assert!(store.lock().await.buffer_truncated);
            assert_eq!(app.chat_widget.view_id(), &original_view);
            assert_eq!(attachment_requests(), before_return);
        }
        if completed_agent {
            let retained = preview(&app);
            let source = backends.session_at_mut(source_slot);
            Box::pin(app.select_agent_thread(&mut tui, source, parent)).await?;
            app.local_settings.tui.show_tooltips = !app.local_settings.tui.show_tooltips;
            Box::pin(app.select_agent_thread(&mut tui, source, thread_id)).await?;
            drain_app_events(&mut app, &mut tui, source, &mut events).await?;
            assert_ne!(app.chat_widget.view_id(), &original_view);
            assert_eq!(attachment_requests()[1], before_return[1] + 1);
            assert_eq!(preview(&app), retained);
            assert_eq!(app.chat_widget.has_active_plan_stream(), running_agent);
        }
        if let Some(after) = after {
            assert_eq!(preview(&app), format!("{prefix}One two"));
            after.send(()).unwrap();
            receive_until(&mut app, &mut backends, delta).await;
            assert_eq!(preview(&app), format!("{prefix}One two three"));
            let source = backends.session_at_mut(source_slot);
            wait_for_turn_completed(&mut app, source, thread_id).await;
            drain_app_events(&mut app, &mut tui, source, &mut events).await?;
        }
        let transcript: String = app
            .transcript_cells
            .iter()
            .map(|cell| lines_to_single_string(&cell.display_lines(/*width*/ 80)))
            .collect();
        assert_eq!(transcript.matches("One two").count(), 1, "{transcript}");
        assert!(transcript.contains("One two three"), "{transcript}");
        let plan = "Count in order.";
        assert_eq!(transcript.matches(plan).count(), usize::from(running_agent));
        assert!(transcript.find(plan) < transcript.find("One two three"));
        let _ = parent_done.send(());
        backends.shutdown().await?;
        proxy.await??;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cold_command_center_opens_release_older_idle_roots() -> Result<()> {
    use super::session_lifecycle_requests::recorded_params;
    use super::session_lifecycle_requests::start_recording_app_server;

    core_test_support::skip_if_no_network!(Ok(()));
    let (model, _) = start_streaming_sse_server(Vec::new()).await;
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let folder = tempdir()?;
    let cwd = folder.path().canonicalize()?;
    configure_local_task(&mut app, &model, &cwd).await?;
    let (mut server, requests, proxy) = start_recording_app_server(
        &app.config,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
    )
    .await?;
    let mut tui = open_local_task(&mut app, &mut server, &cwd).await?;
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;

    // Leave each task during its turn. Only the first two settle in the background.
    let mut roots = Vec::new();
    for completed in [true, true, false, false] {
        let id = app.chat_widget.thread_id().expect("new task");
        roots.push(server.backend_id().thread(id));
        let started = turn_started_notification(id, "turn");
        app.handle_app_server_event(
            &server,
            AppServerEvent::ServerNotification(Box::new(started)),
        )
        .await;
        drain_active_thread_events(&mut app);
        app.start_agents_overview_session(
            &mut tui,
            &mut server,
            Some(cwd.clone()),
            /*managed_worktree*/ None,
            /*startup_draft*/ None,
        )
        .await?;
        drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
        assert_ne!(app.chat_widget.thread_id(), Some(id));
        if completed {
            let done = turn_completed_notification(id, "turn", TurnStatus::Completed);
            app.handle_app_server_event(
                &server,
                AppServerEvent::ServerNotification(Box::new(done)),
            )
            .await;
        }
    }
    let oldest = roots[0];
    assert_eq!(
        recorded_params(&requests, "thread/unsubscribe"),
        [serde_json::json!({"threadId": oldest.thread_id.to_string()})]
    );
    assert!(!app.threads.parked_stores.contains_key(&oldest));
    assert!(app.thread_views.get(oldest).is_none());
    for &key in &roots[1..] {
        assert!(app.threads.parked_stores.contains_key(&key));
        assert!(
            app.thread_views
                .get(key)
                .is_some_and(|view| view.parked.is_some())
        );
    }
    server.shutdown().await?;
    proxy.await??;
    model.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn embedded_session_switch_routes_background_approval_and_restores_draft() -> Result<()> {
    core_test_support::skip_if_no_network!(Ok(()));
    let (release_command, gate) = oneshot::channel();
    let (model, _) = start_streaming_sse_server(vec![
        vec![StreamingSseChunk {
            gate: Some(gate),
            body: responses::sse(vec![
                responses::ev_response_created("first"),
                responses::ev_function_call("command", "exec_command",
                    r#"{"cmd":"echo embedded","sandbox_permissions":"require_escalated","justification":"Test background approval"}"#),
                responses::ev_completed("first"),
            ]),
        }],
        response_chunks("finished"),
    ]).await;
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let folder = tempdir()?;
    let cwd = folder.path().canonicalize()?;
    configure_local_task(&mut app, &model, &cwd).await?;
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let mut tui = open_local_task(&mut app, &mut server, &cwd).await?;
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    let first = app.chat_widget.thread_id().expect("first session");
    let first_view = app.chat_widget.view_id().clone();
    // An idle composer presents the replayed approval immediately.
    app.chat_widget
        .submit_user_message_as_plain_user_turn("Run the command".into())
        .expect("submit command");
    app.submit_thread_op(&mut server, first, next_user_turn_event(&mut events))
        .await?;
    wait_for_first_model_request(&model).await;
    next_turn_started(&mut app, &mut server, first).await;
    app.refresh_agent_picker_threads(&server, first);

    app.open_agents_overview(&server);
    app.start_agents_overview_session(
        &mut tui,
        &mut server,
        Some(cwd),
        /*managed_worktree*/ None,
        /*startup_draft*/ None,
    )
    .await?;
    let second = app.chat_widget.thread_id().expect("second session");
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    assert_ne!(first, second);
    app.chat_widget.insert_str("Draft for the second session");
    release_command.send(()).unwrap();
    loop {
        let event = server.next_event().await.expect("connected");
        let approval = match &event.event {
            AppServerEvent::ServerRequest(request) => matches!(
                request.as_ref(),
                ServerRequest::CommandExecutionRequestApproval { .. }
            ),
            AppServerEvent::ServerNotification(n) if matches!(n.as_ref(), ServerNotification::TurnCompleted(done) if done.thread_id == first.to_string()) =>
            {
                panic!("turn ended before approval")
            }
            _ => false,
        };
        app.handle_backend_event(&server, event).await;
        if approval {
            break;
        }
    }
    let quit = AppEvent::Exit(ExitMode::ShutdownFirst);
    assert!(matches!(
        boxed_future!(app.handle_event(&mut tui, &mut server, quit)).await?,
        AppRunControl::Continue
    ));
    assert!(render_bottom_popup(&app.chat_widget, /*width*/ 90).contains("Stop sessions and quit"));
    app.chat_widget.handle_key_event(KeyCode::Esc.into());
    app.startup_protected_input_boundary = false;
    let key = server.backend_id().thread(first);
    app.threads.overview.hidden_threads.insert(first);
    app.select_loaded_root(&mut tui, &mut server, key, /*from_picker*/ true)
        .await?;
    assert_eq!(app.chat_widget.view_id(), &first_view);
    assert!(!app.threads.overview.hidden_threads.contains(&first));
    assert!(app.agents().picker_refresh.is_some());
    assert!(app.chat_widget.has_active_modal());
    assert!(app.startup_protected_input_boundary);
    app.chat_widget.handle_key_event(KeyCode::Esc.into());
    while let Ok(event) = events.try_recv() {
        boxed_future!(app.handle_event(&mut tui, &mut server, event)).await?;
    }
    wait_for_turn_completed(&mut app, &mut server, first).await;
    app.select_agents_overview_thread(&mut tui, &mut server, second)
        .await?;
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    assert_eq!(
        app.chat_widget.composer_text_with_pending(),
        "Draft for the second session"
    );
    let child = ThreadId::new();
    app.upsert_agent_picker_thread(
        child, /*agent_nickname*/ None, /*agent_role*/ None, /*is_closed*/ false,
    );
    app.enqueue_thread_notification(second, turn_started_notification(second, "turn"))
        .await?;
    drain_active_thread_events(&mut app);
    let approval = exec_approval_request(second, "turn", "call", /*approval_id*/ None);
    app.handle_app_server_event(&server, AppServerEvent::ServerRequest(Box::new(approval)))
        .await;
    app.capture_root_for_navigation().await;
    assert!(app.thread_views.current().parked.is_some());
    let destination = server.backend_id().thread(first);
    app.detach_idle_threads_for_navigation(&mut server, destination)
        .await;
    app.drain_outgoing_thread_events(/*reattached*/ None).await;
    assert!(app.chat_widget.has_active_modal() || app.chat_widget.has_pending_protected_request());
    assert!(!app.reset_thread_event_state_for(Some(destination)).await);
    app.observe_parked_child_lifecycle(
        server.backend_id().thread(child),
        &turn_started_notification(child, "child-turn"),
    )
    .await;
    let tree = &app.threads.agents.roots[&server.backend_id().thread(second)];
    assert!(tree.get(&child).unwrap().is_running);
    server.shutdown().await?;
    model.shutdown().await;
    Ok(())
}

enum SteerSwitch {
    WithinTask,
    BetweenTasks,
}

async fn interrupt_after_inactive_steer(switch: SteerSwitch) -> Result<()> {
    let via_overview = matches!(switch, SteerSwitch::BetweenTasks);
    let (chunks, release_response) =
        gated_response_chunks("interrupt-response", ev_completed("interrupt-response"));
    let (steered_chunks, release_steered_response) =
        gated_response_chunks("steered-response", ev_completed("steered-response"));
    let (server, _completions) = start_streaming_sse_server(vec![chunks, steered_chunks]).await;
    let (mut app, mut app_event_rx, _op_rx) = make_test_app_with_channels().await;
    let codex_home = tempdir()?;
    std::fs::write(
        codex_home.path().join("config.toml"),
        format!(
            r#"
model = "{CURRENT_MODEL}"
model_provider = "{MODEL_PROVIDER_ID}"

[model_providers.{MODEL_PROVIDER_ID}]
name = "Interrupt test"
base_url = "{}/v1"
wire_api = "responses"
request_max_retries = 0
stream_max_retries = 0
"#,
            server.uri()
        ),
    )?;
    app.config.codex_home = codex_home.path().to_path_buf().abs();
    app.config.sqlite = codex_state::SqliteConfig::new_for_testing(codex_home.path().abs());
    app.config.model = Some(CURRENT_MODEL.to_string());
    app.config.model_provider_id = MODEL_PROVIDER_ID.to_string();
    app.config.model_provider = ModelProviderInfo {
        name: "Interrupt test".to_string(),
        base_url: Some(format!("{}/v1", server.uri())),
        request_max_retries: Some(0),
        stream_max_retries: Some(0),
        ..ModelProviderInfo::default()
    };

    let mut tui = crate::tui::test_support::make_test_tui()?;
    let mut app_server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    app.bind_test_backend(app_server.backend_id());
    let started = app_server.start_thread(&app.config).await?;
    let thread_id = started.session.thread_id;
    app.replace_chat_widget_with_app_server_thread(
        &mut tui,
        started,
        ThreadAttachPresentation::SessionLineage,
        /*initial_user_message*/ None,
    )
    .await?;
    while app_event_rx.try_recv().is_ok() {}

    submit_prompt(&mut app, COMMITTED_STEER);
    let turn = next_user_turn_event(&mut app_event_rx);
    app.submit_thread_op(&mut app_server, thread_id, turn)
        .await?;
    wait_for_first_model_request(&server).await;
    // Consume only through turn/started so the original message's completion stays
    // queued until after the identical steer.
    let turn_id = next_turn_started(&mut app, &mut app_server, thread_id).await;

    let acknowledged_input = app.chat_widget.capture_thread_input_state();
    submit_prompt(&mut app, COMMITTED_STEER);
    let steer = next_user_turn_event(&mut app_event_rx);
    let AppCommand::UserTurn {
        client_user_message_id,
        ..
    } = &steer
    else {
        unreachable!("user turn");
    };
    let expected_client_id = client_user_message_id.clone();
    // The server reports the current turn. The retried steer must keep this message ID.
    app.ensure_thread_channel(thread_id)
        .store
        .lock()
        .await
        .set_active_turn_id("stale".into());
    app.submit_thread_op(&mut app_server, thread_id, steer)
        .await?;
    let pending_input = app.chat_widget.capture_thread_input_state();
    let other_id = ThreadId::from_string(
        &app_test_support::create_fake_rollout(
            app.config.codex_home.as_path(),
            "2025-01-05T12-00-00",
            "2025-01-05T12:00:00Z",
            "Other task",
            Some(MODEL_PROVIDER_ID),
            /*git_info*/ None,
        )
        .expect("materialize other task"),
    )?;
    let other = app_server
        .resume_thread(
            &app.local_settings,
            app.config.clone(),
            other_id,
            crate::app_server_session::ResumeModelSettings::PreserveExistingThread,
        )
        .await?;
    for cwd in [
        app.config.cwd.to_path_buf(),
        other.session.cwd.to_path_buf(),
    ] {
        crate::legacy_core::config::set_project_trust_level(
            app.config.codex_home.as_path(),
            &cwd,
            codex_protocol::config_types::TrustLevel::Trusted,
        )
        .map_err(std::io::Error::other)?;
    }
    app.threads.thread_event_channels.insert(
        other_id,
        ThreadEventChannel::new_with_session(
            THREAD_EVENT_CHANNEL_CAPACITY,
            other.session,
            other.turns,
        ),
    );
    // Receive the real commit while another thread is visible, with no replay capacity.
    if via_overview {
        Box::pin(app.select_agents_overview_thread(&mut tui, &mut app_server, other_id)).await?;
    } else {
        Box::pin(app.select_agent_thread(&mut tui, &mut app_server, other_id)).await?;
        app.threads.thread_event_channels[&thread_id]
            .store
            .lock()
            .await
            .capacity = 0;
    }
    assert_eq!(app.current_displayed_thread_id(), Some(other_id));
    let mut release_response = Some(release_response);
    loop {
        let event = tokio::time::timeout(
            std::time::Duration::from_secs(/*secs*/ 5),
            app_server.next_event(),
        )
        .await?
        .expect("app-server remains open");
        let committed_id = if let AppServerEvent::ServerNotification(notification) = &event.event
            && let ServerNotification::ItemCompleted(item) = notification.as_ref()
            && let ThreadItemPayload::UserMessage {
                content, client_id, ..
            } = &item.item.payload
            && ChatWidget::user_message_display_from_inputs(content).message == COMMITTED_STEER
        {
            Some(client_id.clone().expect("receipt echoes the submission ID"))
        } else {
            None
        };
        app.handle_backend_event(&app_server, event).await;
        if let Some(client_id) = committed_id {
            let saved_input = if via_overview {
                assert!(!app.threads.thread_event_channels.contains_key(&thread_id));
                app.threads
                    .input_states
                    .get(&app.thread_view_key(thread_id))
                    .cloned()
            } else {
                let store = app.threads.thread_event_channels[&thread_id]
                    .store
                    .lock()
                    .await;
                assert!(store.buffer.is_empty());
                store.input_state.clone()
            };
            if let Some(release_response) = release_response.take() {
                assert_ne!(client_id, expected_client_id);
                assert_eq!(saved_input, pending_input);
                let _ = release_response.send(());
            } else {
                assert_eq!(client_id, expected_client_id);
                assert_eq!(saved_input, acknowledged_input);
                break;
            }
        }
    }
    if via_overview {
        Box::pin(app.select_agents_overview_thread(&mut tui, &mut app_server, thread_id)).await?;
    } else {
        Box::pin(app.select_agent_thread(&mut tui, &mut app_server, thread_id)).await?;
    }
    assert_eq!(app.active_thread_id(), Some(thread_id));

    let interrupt = AppCommand::interrupt();
    assert!(
        app.try_submit_active_thread_op_via_app_server(&mut app_server, thread_id, &interrupt)
            .await?
    );
    let AppServerRequestId::Integer(next_request_id) = app_server.next_request_id() else {
        unreachable!("embedded app-server request IDs are integers");
    };
    assert!(
        app.try_submit_active_thread_op_via_app_server(&mut app_server, thread_id, &interrupt)
            .await?
    );
    assert_eq!(
        app_server.next_request_id(),
        AppServerRequestId::Integer(next_request_id + 1)
    );
    {
        let store = app.threads.thread_event_channels[&thread_id]
            .store
            .lock()
            .await;
        assert_eq!(store.active_turn_id.as_deref(), Some(turn_id.as_str()));
        assert_eq!(
            store.pending_interrupt_turn_id.as_deref(),
            Some(turn_id.as_str())
        );
    }

    while app_event_rx.try_recv().is_ok() {}
    app.handle_thread_event_now(ThreadBufferedEvent::Notification(Box::new(
        ServerNotification::Warning(WarningNotification {
            thread_id: Some(thread_id.to_string()),
            message: "event handled while interrupt is pending".to_string(),
        }),
    )));
    assert!(matches!(
        app_event_rx.try_recv(),
        Ok(AppEvent::InsertHistoryCell(_))
    ));

    wait_for_turn_completed(&mut app, &mut app_server, thread_id).await;
    assert_eq!(
        app.threads.thread_event_channels[&thread_id]
            .store
            .lock()
            .await
            .pending_interrupt_turn_id,
        None
    );

    insta::assert_snapshot!(app.chat_widget.composer_text_with_pending(), @"");
    assert!(
        std::iter::from_fn(|| app_event_rx.try_recv().ok())
            .all(|event| !matches!(event, AppEvent::CodexOp(AppCommand::UserTurn { .. })))
    );
    let source = app_server
        .thread_read(thread_id, /*include_turns*/ true)
        .await?;
    assert_eq!(user_message_count(&source, COMMITTED_STEER), 2);
    let _ = release_steered_response.send(());
    app_server.shutdown().await?;
    server.shutdown().await;
    Ok(())
}

async fn drive_until_request_count(
    app: &mut App,
    app_server: &mut AppServerSession,
    server: &StreamingSseServer,
    expected_request_count: usize,
) {
    let timeout = tokio::time::sleep(std::time::Duration::from_secs(/*secs*/ 5));
    tokio::pin!(timeout);
    loop {
        tokio::select! {
            () = server.wait_for_request_count(expected_request_count) => return,
            event = app_server.next_event() => {
                let event = event.expect("app-server event stream should remain open");
                app.handle_backend_event(app_server, event).await;
                drain_active_thread_events(app);
            }
            () = &mut timeout => {
                panic!("expected {expected_request_count} Responses API requests");
            }
        }
    }
}

fn user_input_texts(body: &Value) -> Vec<String> {
    body.get("input")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("message"))
        .filter(|item| item.get("role").and_then(Value::as_str) == Some("user"))
        .filter_map(|item| item.get("content").and_then(Value::as_array))
        .flatten()
        .filter(|span| span.get("type").and_then(Value::as_str) == Some("input_text"))
        .filter_map(|span| span.get("text").and_then(Value::as_str).map(str::to_owned))
        .collect()
}

fn user_message_count(thread: &Thread, prompt: &str) -> usize {
    thread
        .turns
        .iter()
        .flat_map(Turn::item_payloads)
        .filter_map(|item| match item {
            ThreadItemPayload::UserMessage { content, .. } => Some(content),
            _ => None,
        })
        .filter(|content| {
            content
                .iter()
                .filter_map(|item| match item {
                    AppServerUserInput::Text { text, .. } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<String>()
                == prompt
        })
        .count()
}

async fn run_safety_retry(
    previous_prompt: Option<&str>,
    failing_draft: Option<&str>,
    committed_steer: Option<&str>,
    scenario: SafetyRetryScenario,
) -> Result<()> {
    let (active_chunks, release_active_response) = gated_response_chunks(
        "active-response",
        ev_completed_with_tokens("active-response", /*total_tokens*/ 100),
    );
    let mut release_active_response = Some(release_active_response);
    let (steered_chunks, release_steered_response) =
        gated_response_chunks("steered-response", ev_completed("steered-response"));
    let (previous_chunks, release_previous_response) =
        gated_response_chunks("previous-response", ev_completed("previous-response"));
    let (retry_chunks, release_retry_response) =
        gated_response_chunks("retry-response", ev_completed("retry-response"));
    let mut response_sequences = Vec::new();
    if previous_prompt.is_some() {
        if scenario == SafetyRetryScenario::InterruptedPrevious {
            response_sequences.push(previous_chunks);
        } else {
            response_sequences.push(response_chunks("previous-response"));
        }
    }
    response_sequences.push(active_chunks);
    if committed_steer.is_some() {
        response_sequences.push(steered_chunks);
    }
    if scenario == SafetyRetryScenario::RetryTwice {
        response_sequences.push(retry_chunks);
        response_sequences.push(response_chunks("second-retry-response"));
    } else {
        response_sequences.push(response_chunks("retry-response"));
    }
    response_sequences.push(vec![StreamingSseChunk {
        gate: None,
        body: responses::sse(vec![
            ev_response_created("goal-continuation-response"),
            ev_assistant_message("goal-continuation-message", "done"),
            ev_completed_with_tokens("goal-continuation-response", /*total_tokens*/ 1_000),
        ]),
    }]);
    let expected_request_count = response_sequences.len();
    let (server, _completions) = start_streaming_sse_server(response_sequences).await;

    let (mut app, mut app_event_rx, _op_rx) = make_test_app_with_channels().await;
    let codex_home = tempdir()?;
    // Keep text-only retry fixtures independent of the optional Code Mode host.
    let mut model_catalog = codex_models_manager::bundled_models_response()?;
    for model in model_catalog
        .models
        .iter_mut()
        .filter(|model| matches!(model.slug.as_str(), CURRENT_MODEL | FASTER_MODEL))
    {
        model.tool_mode = Some(ToolMode::Direct);
        if scenario == SafetyRetryScenario::UnsupportedPermissions && model.slug == FASTER_MODEL {
            model.available_access_programs = Some(ModelAccessPrograms {
                daybreak_availability: Default::default(),
                has_unknown_cyber_programs: false,
                cyber: vec![CyberAccessProgram::Standard],
            });
        }
    }
    let model_catalog_path = codex_home.path().join("models.json");
    std::fs::write(&model_catalog_path, serde_json::to_vec(&model_catalog)?)?;
    let model_catalog_path = toml::Value::String(model_catalog_path.display().to_string());
    // The committed-steer case counts usage from the response that finishes before steering.
    let instant_interrupt_config = if committed_steer.is_some() {
        "instant_interrupt = false"
    } else {
        ""
    };
    std::fs::write(
        codex_home.path().join("config.toml"),
        format!(
            r#"
model = "{CURRENT_MODEL}"
model_provider = "{MODEL_PROVIDER_ID}"
model_catalog_json = {model_catalog_path}

[model_providers.{MODEL_PROVIDER_ID}]
name = "Safety retry test"
base_url = "{}/v1"
wire_api = "responses"
request_max_retries = 0
stream_max_retries = 0

[features]
goals = true
{instant_interrupt_config}
"#,
            server.uri()
        ),
    )?;
    app.config.codex_home = codex_home.path().to_path_buf().abs();
    app.config.sqlite = codex_state::SqliteConfig::new_for_testing(codex_home.path().abs());
    app.config.model = Some(CURRENT_MODEL.to_string());
    if scenario == SafetyRetryScenario::UnsupportedPermissions {
        app.model_catalog = Arc::new(ModelCatalog::new(
            model_catalog
                .models
                .iter()
                .cloned()
                .map(Into::into)
                .collect(),
            // This scenario switches the thread to OpenAI before retrying.
            Some("openai".to_string()),
        ));
    }
    app.config.model_catalog = Some(model_catalog);
    app.config.model_provider_id = MODEL_PROVIDER_ID.to_string();
    app.config.model_provider = ModelProviderInfo {
        name: "Safety retry test".to_string(),
        base_url: Some(format!("{}/v1", server.uri())),
        request_max_retries: Some(0),
        stream_max_retries: Some(0),
        ..ModelProviderInfo::default()
    };
    app.config
        .features
        .enable(Feature::Goals)
        .expect("test config should allow goals");

    if scenario == SafetyRetryScenario::PendingPermissions {
        app.config
            .permissions
            .set_permission_profile_from_session_snapshot(
                PermissionProfileSnapshot::from_session_snapshot(
                    PermissionProfile::Disabled,
                    Some(ActivePermissionProfile::new(":danger-full-access")),
                ),
            )?;
    }
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let mut app_server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let mut started = app_server.start_thread(&app.config).await?;
    let source_thread_id = started.session.thread_id;
    // Keep ordered response fixtures focused on safety retries, not background naming.
    app_server
        .thread_set_name(source_thread_id, SAFETY_RETRY_THREAD_NAME.to_string())
        .await?;
    started.session.thread_name = Some(SAFETY_RETRY_THREAD_NAME.to_string());
    app.replace_chat_widget_with_app_server_thread(
        &mut tui,
        started,
        ThreadAttachPresentation::SessionLineage,
        /*initial_user_message*/ None,
    )
    .await?;
    while app_event_rx.try_recv().is_ok() {}

    if let Some(previous_prompt) = previous_prompt {
        submit_prompt(&mut app, previous_prompt);
        let previous_turn = next_user_turn_event(&mut app_event_rx);
        app.submit_thread_op(&mut app_server, source_thread_id, previous_turn)
            .await?;
        if scenario == SafetyRetryScenario::InterruptedPrevious {
            let previous_turn_id =
                next_turn_started(&mut app, &mut app_server, source_thread_id).await;
            drive_until_request_count(
                &mut app,
                &mut app_server,
                &server,
                /*expected_request_count*/ 1,
            )
            .await;
            app_server
                .turn_interrupt(source_thread_id, previous_turn_id)
                .await?;
        } else {
            wait_for_turn_completed(&mut app, &mut app_server, source_thread_id).await;
        }
    }

    let state_db = codex_state::StateRuntime::init(
        app.config.sqlite.clone(),
        app.config.model_provider_id.clone(),
    )
    .await
    .expect("state db should initialize");
    state_db
        .thread_goals()
        .replace_thread_goal(
            source_thread_id,
            RETRY_GOAL,
            codex_state::ThreadGoalStatus::Active,
            /*token_budget*/ Some(1_000),
        )
        .await
        .expect("source goal should be stored");
    let source_goal_id = state_db
        .thread_goals()
        .get_thread_goal(source_thread_id)
        .await
        .expect("source goal should be readable")
        .expect("source goal")
        .goal_id;
    state_db
        .thread_goals()
        .account_thread_goal_usage(
            source_thread_id,
            /*time_delta_seconds*/ 12,
            /*token_delta*/ 50,
            codex_state::GoalAccountingMode::ActiveOrStopped,
            Some(source_goal_id.as_str()),
        )
        .await
        .expect("source goal usage should be recorded");

    submit_prompt(&mut app, RETRY_PROMPT);
    let mut active_turn = next_user_turn_event(&mut app_event_rx);
    app.submit_thread_op(&mut app_server, source_thread_id, active_turn.clone())
        .await?;
    let active_turn_id = next_turn_started(&mut app, &mut app_server, source_thread_id).await;
    drive_until_request_count(
        &mut app,
        &mut app_server,
        &server,
        usize::from(previous_prompt.is_some()) + 1,
    )
    .await;

    if let Some(committed_steer) = committed_steer {
        submit_prompt(&mut app, committed_steer);
        let steer = next_user_turn_event(&mut app_event_rx);
        app.submit_thread_op(&mut app_server, source_thread_id, steer)
            .await?;
        let _ = release_active_response
            .take()
            .expect("active response should still be gated")
            .send(());
        drive_until_request_count(
            &mut app,
            &mut app_server,
            &server,
            usize::from(previous_prompt.is_some()) + 2,
        )
        .await;
        let source = app_server
            .thread_read(source_thread_id, /*include_turns*/ true)
            .await?;
        assert_eq!(user_message_count(&source, committed_steer), 1);
    }

    app.handle_app_server_event(
        &app_server,
        AppServerEvent::ServerNotification(Box::new(
            ServerNotification::ModelSafetyBufferingUpdated(
                ModelSafetyBufferingUpdatedNotification {
                    thread_id: source_thread_id.to_string(),
                    turn_id: active_turn_id.clone(),
                    model: CURRENT_MODEL.to_string(),
                    use_cases: Vec::new(),
                    reasons: Vec::new(),
                    show_buffering_ui: true,
                    faster_model: Some(FASTER_MODEL.to_string()),
                },
            ),
        )),
    )
    .await;
    drain_active_thread_events(&mut app);
    assert!(
        app.chat_widget
            .can_retry_safety_buffered_turn(&active_turn_id)
    );
    if let Some(draft) = failing_draft {
        app.chat_widget.apply_external_edit(draft.to_string());
        let source = app_server
            .thread_read(source_thread_id, /*include_turns*/ true)
            .await?;
        std::fs::remove_file(
            source
                .path
                .expect("source thread should have a rollout path"),
        )?;
    }

    let primary_thread_id = ThreadId::new();
    app.bind_task_root(primary_thread_id);
    let voice_owner = ThreadId::new();
    let (mut owner, _, _, _) = crate::chatwidget::tests::make_chatwidget_manual_with_sender().await;
    crate::chatwidget::activate_voice_for_thread(&mut owner, voice_owner);
    owner.park_voice();
    app.background_voice = Some(owner.into());
    Box::pin(app.retry_safety_buffered_turn(
        &mut tui,
        &mut app_server,
        SafetyBufferedRetry {
            thread_id: source_thread_id,
            turn_id: active_turn_id.clone(),
            model: FASTER_MODEL.to_string(),
            turn: active_turn.clone(),
            prompt: UserMessage::from(RETRY_PROMPT),
        },
    ))
    .await;

    assert_eq!(app.root_thread_id(), Some(primary_thread_id));
    assert_eq!(app.active_thread_id(), Some(source_thread_id));
    assert_eq!(app.chat_widget.thread_id(), Some(source_thread_id));
    app.bind_task_root(source_thread_id);
    while app_event_rx.try_recv().is_ok() {}

    if scenario == SafetyRetryScenario::UnsupportedPermissions {
        app_server
            .thread_settings_update(ThreadSettingsUpdateParams {
                thread_id: source_thread_id.to_string(),
                effort: Some(ReasoningEffortConfig::Low),
                ..Default::default()
            })
            .await?;
        let mut settings = next_thread_settings_updated(&mut app_server, source_thread_id).await;
        settings.thread_settings.model_provider = "openai".to_string();
        app.chat_widget.on_thread_settings_updated(settings);
        app.chat_widget.update_account_state(
            /*status_account_display*/ None, /*plan_type*/ None,
            /*has_chatgpt_account*/ true, /*has_codex_backend_auth*/ false,
        );
        app.chat_widget
            .set_feature_enabled(Feature::CliDaybreak, /*enabled*/ true);
        // Recheck at dispatch: the faster model may now require Daybreak even
        // though it was a Standard option when the retry was offered.
        let mut models = app.chat_widget.model_catalog().models().to_vec();
        let mut required = models
            .iter()
            .find(|model| model.model == FASTER_MODEL)
            .unwrap()
            .clone();
        required.model = "red-only".into();
        required.available_access_programs.as_mut().unwrap().cyber =
            vec![CyberAccessProgram::DaybreakRed];
        models.push(required);
        crate::chatwidget::tests::helpers::set_test_model_catalog(&mut app.chat_widget, models);
        for (model, enabled) in [("red-only", false), (FASTER_MODEL, true)] {
            app.chat_widget.set_daybreak_enabled(enabled);
            Box::pin(app.retry_safety_buffered_turn(
                &mut tui,
                &mut app_server,
                SafetyBufferedRetry {
                    thread_id: source_thread_id,
                    turn_id: active_turn_id.clone(),
                    model: model.to_string(),
                    turn: active_turn.clone(),
                    prompt: UserMessage::from(RETRY_PROMPT),
                },
            ))
            .await;
            assert_eq!(app.chat_widget.thread_id(), Some(source_thread_id));
            let source = app_server
                .thread_read(source_thread_id, /*include_turns*/ true)
                .await?;
            assert_eq!(
                source.turns.last().map(|turn| &turn.status),
                Some(&TurnStatus::InProgress)
            );
        }
        let error_cell = std::iter::from_fn(|| app_event_rx.try_recv().ok())
            .find_map(|event| match event {
                AppEvent::InsertHistoryCell(cell) => Some(cell),
                _ => None,
            })
            .expect("unsupported Daybreak model should be added to history");
        insta::assert_snapshot!(
            lines_to_single_string(&error_cell.display_lines(/*width*/ 200)),
            @"■ Daybreak support for model gpt-5.6-luna could not be confirmed by the connected server. Use /daybreak to turn it off, or choose a compatible model and server."
        );
        app.chat_widget.set_daybreak_enabled(/*enabled*/ false);

        let extra_root =
            AbsolutePathBuf::resolve_path_against_base("extra", app.config.cwd.as_path());
        let permission_profile = PermissionProfile::Managed {
            network: NetworkSandboxPolicy::Restricted,
            file_system: ManagedFileSystemPermissions::Restricted {
                entries: vec![
                    FileSystemSandboxEntry {
                        path: FileSystemPath::Special {
                            value: FileSystemSpecialPath::Root,
                        },
                        access: FileSystemAccessMode::Read,
                        missing_path_behavior: None,
                    },
                    FileSystemSandboxEntry {
                        path: FileSystemPath::Path {
                            path: extra_root.into(),
                        },
                        access: FileSystemAccessMode::Write,
                        missing_path_behavior: None,
                    },
                ],
                glob_scan_max_depth: None,
            },
        };
        app.config
            .permissions
            .set_permission_profile(permission_profile.clone())?;
        app.chat_widget.set_permission_profile_with_active_profile(
            permission_profile,
            /*active_permission_profile*/ None,
        )?;
        app.runtime_permission_profile_override =
            Some(RuntimePermissionProfileOverride::from_config(&app.config));
        if let AppCommand::UserTurn {
            active_permission_profile,
            ..
        } = &mut active_turn
        {
            *active_permission_profile = None;
        }
    }

    if scenario == SafetyRetryScenario::PendingPermissions {
        app.runtime_permission_profile_override = Some(
            RuntimePermissionProfileOverride::from_config(app.chat_widget.config_ref()),
        );
        app.select_permission_profile(
            &mut app_server,
            PermissionProfileSelection {
                profile_id: ":read-only".into(),
                approval_policy: Some(AskForApproval::OnRequest),
                approvals_reviewer: Some(ApprovalsReviewer::User),
                display_label: "Read Only".into(),
            },
        )
        .await;
    }

    Box::pin(app.retry_safety_buffered_turn(
        &mut tui,
        &mut app_server,
        SafetyBufferedRetry {
            thread_id: source_thread_id,
            turn_id: active_turn_id.clone(),
            model: FASTER_MODEL.to_string(),
            turn: active_turn,
            prompt: UserMessage::from(RETRY_PROMPT),
        },
    ))
    .await;
    assert_eq!(app.voice_owner_thread_id(), Some(voice_owner));

    if scenario == SafetyRetryScenario::UnsupportedPermissions {
        assert_eq!(app.active_thread_id(), Some(source_thread_id));
        assert_eq!(app.root_thread_id(), Some(source_thread_id));
        assert_eq!(app.chat_widget.thread_id(), Some(source_thread_id));
        assert!(
            app.chat_widget
                .can_retry_safety_buffered_turn(&active_turn_id)
        );
        let source = app_server
            .thread_read(source_thread_id, /*include_turns*/ true)
            .await?;
        assert_eq!(
            source.turns.last().map(|turn| &turn.status),
            Some(&TurnStatus::InProgress)
        );
        let error_cell = std::iter::from_fn(|| app_event_rx.try_recv().ok())
            .find_map(|event| match event {
                AppEvent::InsertHistoryCell(cell) => Some(cell),
                _ => None,
            })
            .expect("unsupported permissions should be added to history");
        insta::assert_snapshot!(
            lines_to_single_string(&error_cell.display_lines(/*width*/ 200)),
            @"■ Failed to retry with a faster model: the selected permission profile cannot be safely represented by the legacy app-server sandbox policy; select a named or legacy-compatible permission profile"
        );
        if let Some(release_active_response) = release_active_response.take() {
            let _ = release_active_response.send(());
        }
        let _ = release_steered_response.send(());
        let _ = release_previous_response.send(());
        let _ = release_retry_response.send(());
        app_server.shutdown().await?;
        server.shutdown().await;
        return Ok(());
    }

    let first_retry_thread_id = app.chat_widget.thread_id().expect("first retry thread id");
    if scenario == SafetyRetryScenario::RetryTwice {
        let first_retry_turn_id =
            next_turn_started(&mut app, &mut app_server, first_retry_thread_id).await;
        drive_until_request_count(
            &mut app,
            &mut app_server,
            &server,
            /*expected_request_count*/ 2,
        )
        .await;
        app.handle_app_server_event(
            &app_server,
            AppServerEvent::ServerNotification(Box::new(
                ServerNotification::ModelSafetyBufferingUpdated(
                    ModelSafetyBufferingUpdatedNotification {
                        thread_id: first_retry_thread_id.to_string(),
                        turn_id: first_retry_turn_id.clone(),
                        model: FASTER_MODEL.to_string(),
                        use_cases: Vec::new(),
                        reasons: Vec::new(),
                        show_buffering_ui: true,
                        faster_model: Some(FASTER_MODEL.to_string()),
                    },
                ),
            )),
        )
        .await;
        drain_active_thread_events(&mut app);
        assert!(
            app.chat_widget
                .can_retry_safety_buffered_turn(&first_retry_turn_id)
        );
        app.chat_widget
            .handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let second_retry = loop {
            match app_event_rx.try_recv() {
                Ok(event @ AppEvent::ConfirmSafetyBufferedRetry { .. }) => {
                    Box::pin(app.handle_event(&mut tui, &mut app_server, event)).await?;
                    app.chat_widget
                        .handle_key_event(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
                    app.chat_widget
                        .handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
                }
                Ok(AppEvent::RetrySafetyBufferedTurn {
                    thread_id,
                    turn_id,
                    model,
                    turn,
                    prompt,
                }) => {
                    break SafetyBufferedRetry {
                        thread_id,
                        turn_id,
                        model,
                        turn,
                        prompt,
                    };
                }
                Ok(_) => continue,
                Err(err) => panic!("expected second safety-buffering retry event: {err}"),
            }
        };
        let AppCommand::UserTurn { items, .. } = &second_retry.turn else {
            panic!("second safety-buffering retry should retain the user turn");
        };
        assert!(items.iter().any(
            |item| matches!(item, AppServerUserInput::Text { text, .. } if text == RETRY_PROMPT)
        ));
        Box::pin(app.retry_safety_buffered_turn(&mut tui, &mut app_server, second_retry)).await;
    }

    if let Some(draft) = failing_draft {
        assert_eq!(
            app.chat_widget.composer_text_with_pending(),
            format!("{RETRY_PROMPT}\n{draft}")
        );
        assert_eq!(app.chat_widget.thread_id(), Some(source_thread_id));
        if let Some(release_active_response) = release_active_response.take() {
            let _ = release_active_response.send(());
        }
        let _ = release_steered_response.send(());
        app_server.shutdown().await?;
        server.shutdown().await;
        return Ok(());
    }

    let retry_thread_id = app.chat_widget.thread_id().expect("retry thread id");
    // Capture the completed retry before processing its automatic goal continuation.
    wait_for_turn_completed(&mut app, &mut app_server, retry_thread_id).await;
    if scenario == SafetyRetryScenario::PendingPermissions {
        assert_eq!(
            app.chat_widget
                .config_ref()
                .permissions
                .permission_profile(),
            &PermissionProfile::read_only()
        );
    }
    let mut replayed_history = String::new();
    while let Ok(event) = app_event_rx.try_recv() {
        if let AppEvent::InsertHistoryCell(cell) = event {
            let rendered = lines_to_single_string(&cell.transcript_lines(/*width*/ 80));
            if cell
                .as_any()
                .is::<crate::history_cell::FinalMessageSeparator>()
            {
                replayed_history
                    .push_str(&normalize_completion_timestamps(cell.as_ref(), rendered));
            } else {
                replayed_history.push_str(&rendered);
            }
        }
    }
    assert_eq!(
        replayed_history.contains("Conversation interrupted"),
        scenario == SafetyRetryScenario::InterruptedPrevious
    );
    let forked_history = replayed_history
        .rsplit_once("Thread forked from")
        .expect("safety retry should render fork lineage")
        .1;
    assert_eq!(
        forked_history.matches(RETRY_PROMPT).count(),
        1,
        "the fork should render the retried prompt once: {forked_history}"
    );
    if committed_steer.is_some() {
        let rendered_retry = forked_history
            .lines()
            .skip_while(|line| !line.contains(RETRY_PROMPT))
            .collect::<Vec<_>>()
            .join("\n");
        insta::assert_snapshot!("safety_retry_committed_steer_history", rendered_retry);
    }

    drive_until_request_count(&mut app, &mut app_server, &server, expected_request_count).await;
    let source = app_server
        .thread_read(source_thread_id, /*include_turns*/ true)
        .await?;
    let retry = app_server
        .thread_read(retry_thread_id, /*include_turns*/ true)
        .await?;
    assert_ne!(retry_thread_id, source_thread_id);
    assert_eq!(
        source.turns.last().map(|turn| &turn.status),
        Some(&TurnStatus::Interrupted)
    );
    assert_eq!(
        retry.forked_from_id.as_deref(),
        Some(
            if scenario == SafetyRetryScenario::RetryTwice {
                first_retry_thread_id
            } else {
                source_thread_id
            }
            .to_string()
        )
        .as_deref()
    );
    let expected_retry_prompt = match committed_steer {
        Some(committed_steer) => format!("{RETRY_PROMPT}\n{committed_steer}"),
        None => RETRY_PROMPT.to_string(),
    };
    assert_eq!(user_message_count(&source, RETRY_PROMPT), 1);
    assert_eq!(user_message_count(&retry, &expected_retry_prompt), 1);
    if let Some(committed_steer) = committed_steer {
        assert_eq!(user_message_count(&source, committed_steer), 1);
    }
    if let Some(previous_prompt) = previous_prompt {
        assert_eq!(user_message_count(&source, previous_prompt), 1);
        assert_eq!(user_message_count(&retry, previous_prompt), 1);
    }

    let source_goal = app_server
        .thread_goal_get(source_thread_id)
        .await?
        .goal
        .expect("source goal");
    let retry_goal = app_server
        .thread_goal_get(retry_thread_id)
        .await?
        .goal
        .expect("retry goal");
    let expected_source_tokens = if committed_steer.is_some() { 150 } else { 50 };
    assert_eq!(source_goal.objective, RETRY_GOAL);
    assert_eq!(source_goal.tokens_used, expected_source_tokens);
    assert!(source_goal.time_used_seconds >= 12);
    assert_eq!(retry_goal.objective, RETRY_GOAL);
    assert!(retry_goal.tokens_used >= expected_source_tokens);
    assert!(retry_goal.time_used_seconds >= source_goal.time_used_seconds);

    let request_bodies = server
        .requests()
        .await
        .iter()
        .map(|request| serde_json::from_slice::<Value>(request))
        .collect::<serde_json::Result<Vec<_>>>()?;
    let retry_request_index =
        usize::from(previous_prompt.is_some()) + usize::from(committed_steer.is_some()) + 1;
    let retry_request = request_bodies
        .get(retry_request_index)
        .expect("retry should issue a Responses API request");
    assert_eq!(retry_request["model"].as_str(), Some(FASTER_MODEL));
    assert_eq!(retry_request["reasoning"]["effort"].as_str(), Some("low"));
    let relevant_prompts = user_input_texts(retry_request)
        .into_iter()
        .filter(|text| {
            text == PREVIOUS_PROMPT
                || text == RETRY_PROMPT
                || committed_steer.is_some_and(|steer| text == steer)
        })
        .collect::<Vec<_>>();
    let mut expected_prompts = match previous_prompt {
        Some(previous_prompt) => vec![previous_prompt.to_string(), RETRY_PROMPT.to_string()],
        None => vec![RETRY_PROMPT.to_string()],
    };
    expected_prompts.extend(committed_steer.map(str::to_string));
    assert_eq!(relevant_prompts, expected_prompts);
    if previous_prompt.is_none() {
        assert!(
            !user_input_texts(retry_request)
                .iter()
                .any(|text| text.contains("<turn_aborted>")),
            "first-turn safety retry should not inherit an interruption marker"
        );
    }
    let goal_continuation_request_index = if scenario == SafetyRetryScenario::RetryTwice {
        let second_retry_request = request_bodies
            .get(retry_request_index + 1)
            .expect("second retry should issue a Responses API request");
        assert!(
            user_input_texts(second_retry_request)
                .iter()
                .any(|text| text == RETRY_PROMPT),
            "second safety retry should submit the original prompt"
        );
        assert!(
            !user_input_texts(second_retry_request)
                .iter()
                .any(|text| text.contains("<turn_aborted>")),
            "second safety retry should not inherit an interruption marker"
        );
        retry_request_index + 2
    } else {
        retry_request_index + 1
    };
    assert!(
        request_bodies[goal_continuation_request_index]["input"]
            .as_array()
            .expect("goal continuation model input")
            .iter()
            .any(|item| {
                item["type"] == "function_call_output"
                    && item["namespace"] == "agent"
                    && item["name"] == "goal_objective"
                    && item["output"] == RETRY_GOAL
            }),
        "inherited goal continuation should resume after the explicit retry"
    );

    if let Some(release_active_response) = release_active_response.take() {
        let _ = release_active_response.send(());
    }
    let _ = release_steered_response.send(());
    let _ = release_previous_response.send(());
    let _ = release_retry_response.send(());
    app_server.shutdown().await?;
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn safety_retry_forks_after_the_previous_turn_and_uses_faster_settings() -> Result<()> {
    run_safety_retry(
        Some(PREVIOUS_PROMPT),
        /*failing_draft*/ None,
        /*committed_steer*/ None,
        SafetyRetryScenario::Once,
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn safety_retry_preserves_a_committed_steer_from_the_interrupted_turn() -> Result<()> {
    run_safety_retry(
        Some(PREVIOUS_PROMPT),
        /*failing_draft*/ None,
        Some(COMMITTED_STEER),
        SafetyRetryScenario::Once,
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn safety_retry_forks_first_turn_and_continues_without_duplicating_prompt() -> Result<()> {
    run_safety_retry(
        /*previous_prompt*/ None,
        /*failing_draft*/ None,
        /*committed_steer*/ None,
        SafetyRetryScenario::Once,
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn safety_retry_can_retry_a_first_turn_a_second_time() -> Result<()> {
    run_safety_retry(
        /*previous_prompt*/ None,
        /*failing_draft*/ None,
        /*committed_steer*/ None,
        SafetyRetryScenario::RetryTwice,
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn safety_retry_replays_older_interruption_notices() -> Result<()> {
    run_safety_retry(
        Some(PREVIOUS_PROMPT),
        /*failing_draft*/ None,
        /*committed_steer*/ None,
        SafetyRetryScenario::InterruptedPrevious,
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn safety_retry_branch_failure_preserves_unsent_draft() -> Result<()> {
    run_safety_retry(
        Some(PREVIOUS_PROMPT),
        Some(UNSENT_DRAFT),
        /*committed_steer*/ None,
        SafetyRetryScenario::Once,
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn safety_retry_rejects_unsupported_permissions_before_interrupting() -> Result<()> {
    run_safety_retry(
        /*previous_prompt*/ None,
        /*failing_draft*/ None,
        /*committed_steer*/ None,
        SafetyRetryScenario::UnsupportedPermissions,
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn safety_retry_preserves_unconfirmed_permissions_on_its_first_turn() -> Result<()> {
    run_safety_retry(
        /*previous_prompt*/ None,
        /*failing_draft*/ None,
        /*committed_steer*/ None,
        SafetyRetryScenario::PendingPermissions,
    )
    .await
}
