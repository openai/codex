use super::*;
use codex_app_server_protocol::AuthRecoveryNotification;
use codex_app_server_protocol::ThreadItem;
use codex_app_server_protocol::ThreadItemPayload as AppServerThreadItemPayload;
use codex_otel::set_parent_from_w3c_trace_context;
use codex_protocol::config_types::ApprovalsReviewer;
use codex_protocol::models::ActivePermissionProfile;
use codex_protocol::models::BUILT_IN_PERMISSION_PROFILE_WORKSPACE;
use codex_utils_absolute_path::test_support::PathBufExt;
use codex_utils_absolute_path::test_support::test_path_buf;
use opentelemetry::trace::TraceContextExt;
use opentelemetry::trace::TraceId;
use opentelemetry::trace::TracerProvider as _;
use opentelemetry_sdk::trace::SdkTracerProvider;
use pretty_assertions::assert_eq;
use std::io;
use std::io::Write;
use std::sync::Arc;
use std::sync::Mutex;
use tempfile::tempdir;
use tracing_opentelemetry::OpenTelemetrySpanExt;

fn test_tracing_subscriber() -> impl tracing::Subscriber + Send + Sync {
    let provider = SdkTracerProvider::builder().build();
    let tracer = provider.tracer("codex-exec-tests");
    tracing_subscriber::registry().with(tracing_opentelemetry::layer().with_tracer(tracer))
}

#[derive(Clone)]
struct TestLogWriter {
    buffer: Arc<Mutex<Vec<u8>>>,
}

struct TestLogSink {
    buffer: Arc<Mutex<Vec<u8>>>,
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for TestLogWriter {
    type Writer = TestLogSink;

    fn make_writer(&'a self) -> Self::Writer {
        TestLogSink {
            buffer: Arc::clone(&self.buffer),
        }
    }
}

impl Write for TestLogSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.buffer.lock().expect("log buffer lock").extend(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn exec_default_stderr_filter_suppresses_otel_self_diagnostics() {
    let buffer = Arc::new(Mutex::new(Vec::new()));
    let writer = TestLogWriter {
        buffer: Arc::clone(&buffer),
    };
    let subscriber = tracing_subscriber::registry().with(
        tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_writer(writer)
            .with_filter(EnvFilter::try_new(EXEC_DEFAULT_LOG_FILTER).expect("default filter")),
    );

    tracing::subscriber::with_default(subscriber, || {
        tracing::error!(target: "opentelemetry_sdk", "telemetry export failed");
        tracing::error!(target: "opentelemetry_otlp", "telemetry request failed");
        tracing::error!(target: "codex_exec_test", "real exec error");
    });

    let logs = String::from_utf8(buffer.lock().expect("log buffer lock").clone()).expect("utf8");
    assert!(!logs.contains("telemetry export failed"));
    assert!(!logs.contains("telemetry request failed"));
    assert!(logs.contains("real exec error"));
}

#[test]
fn exec_root_span_can_be_parented_from_trace_context() {
    let subscriber = test_tracing_subscriber();
    let _guard = tracing::subscriber::set_default(subscriber);

    let parent = codex_protocol::protocol::W3cTraceContext {
        traceparent: Some("00-00000000000000000000000000000077-0000000000000088-01".into()),
        tracestate: Some("vendor=value".into()),
    };
    let exec_span = exec_root_span();
    assert!(set_parent_from_w3c_trace_context(&exec_span, &parent));

    let trace_id = exec_span.context().span().span_context().trace_id();
    assert_eq!(
        trace_id,
        TraceId::from_hex("00000000000000000000000000000077").expect("trace id")
    );
}

#[test]
fn builds_uncommitted_review_request() {
    let args = ReviewArgs {
        memory: Default::default(),
        new_conversation: Default::default(),
        uncommitted: true,
        base: None,
        commit: None,
        commit_title: None,
        prompt: None,
    };
    let request = build_review_request(&args).expect("builds uncommitted review request");

    let expected = ReviewRequest {
        target: ReviewTarget::UncommittedChanges,
        user_facing_hint: None,
    };

    assert_eq!(request, expected);
}

#[test]
fn builds_commit_review_request_with_title() {
    let args = ReviewArgs {
        memory: Default::default(),
        new_conversation: Default::default(),
        uncommitted: false,
        base: None,
        commit: Some("123456789".to_string()),
        commit_title: Some("Add review command".to_string()),
        prompt: None,
    };
    let request = build_review_request(&args).expect("builds commit review request");

    let expected = ReviewRequest {
        target: ReviewTarget::Commit {
            sha: "123456789".to_string(),
            title: Some("Add review command".to_string()),
        },
        user_facing_hint: None,
    };

    assert_eq!(request, expected);
}

#[test]
fn builds_custom_review_request_trims_prompt() {
    let args = ReviewArgs {
        memory: Default::default(),
        new_conversation: Default::default(),
        uncommitted: false,
        base: None,
        commit: None,
        commit_title: None,
        prompt: Some("  custom review instructions  ".to_string()),
    };
    let request = build_review_request(&args).expect("builds custom review request");

    let expected = ReviewRequest {
        target: ReviewTarget::Custom {
            instructions: "custom review instructions".to_string(),
        },
        user_facing_hint: None,
    };

    assert_eq!(request, expected);
}

#[test]
fn decode_prompt_bytes_strips_utf8_bom() {
    let input = [0xEF, 0xBB, 0xBF, b'h', b'i', b'\n'];

    let out = decode_prompt_bytes(&input).expect("decode utf-8 with BOM");

    assert_eq!(out, "hi\n");
}

#[test]
fn decode_prompt_bytes_decodes_utf16le_bom() {
    // UTF-16LE BOM + "hi\n"
    let input = [0xFF, 0xFE, b'h', 0x00, b'i', 0x00, b'\n', 0x00];

    let out = decode_prompt_bytes(&input).expect("decode utf-16le with BOM");

    assert_eq!(out, "hi\n");
}

#[test]
fn decode_prompt_bytes_decodes_utf16be_bom() {
    // UTF-16BE BOM + "hi\n"
    let input = [0xFE, 0xFF, 0x00, b'h', 0x00, b'i', 0x00, b'\n'];

    let out = decode_prompt_bytes(&input).expect("decode utf-16be with BOM");

    assert_eq!(out, "hi\n");
}

#[test]
fn decode_prompt_bytes_rejects_utf32le_bom() {
    // UTF-32LE BOM + "hi\n"
    let input = [
        0xFF, 0xFE, 0x00, 0x00, b'h', 0x00, 0x00, 0x00, b'i', 0x00, 0x00, 0x00, b'\n', 0x00, 0x00,
        0x00,
    ];

    let err = decode_prompt_bytes(&input).expect_err("utf-32le should be rejected");

    assert_eq!(
        err,
        PromptDecodeError::UnsupportedBom {
            encoding: "UTF-32LE"
        }
    );
}

#[test]
fn decode_prompt_bytes_rejects_utf32be_bom() {
    // UTF-32BE BOM + "hi\n"
    let input = [
        0x00, 0x00, 0xFE, 0xFF, 0x00, 0x00, 0x00, b'h', 0x00, 0x00, 0x00, b'i', 0x00, 0x00, 0x00,
        b'\n',
    ];

    let err = decode_prompt_bytes(&input).expect_err("utf-32be should be rejected");

    assert_eq!(
        err,
        PromptDecodeError::UnsupportedBom {
            encoding: "UTF-32BE"
        }
    );
}

#[test]
fn decode_prompt_bytes_rejects_invalid_utf8() {
    // Invalid UTF-8 sequence: 0xC3 0x28
    let input = [0xC3, 0x28];

    let err = decode_prompt_bytes(&input).expect_err("invalid utf-8 should fail");

    assert_eq!(err, PromptDecodeError::InvalidUtf8 { valid_up_to: 0 });
}

#[test]
fn prompt_with_stdin_context_wraps_stdin_block() {
    let combined = prompt_with_stdin_context("Summarize this concisely", "my output");

    assert_eq!(
        combined,
        "Summarize this concisely\n\n<stdin>\nmy output\n</stdin>"
    );
}

#[test]
fn prompt_with_stdin_context_preserves_trailing_newline() {
    let combined = prompt_with_stdin_context("Summarize this concisely", "my output\n");

    assert_eq!(
        combined,
        "Summarize this concisely\n\n<stdin>\nmy output\n</stdin>"
    );
}

#[test]
fn lagged_event_warning_message_is_explicit() {
    assert_eq!(
        lagged_event_warning_message(/*skipped*/ 7),
        "in-process app-server event stream lagged; dropped 7 events".to_string()
    );
}

#[test]
fn goal_updates_take_effect_in_turn_completion_order() {
    let mut goal = GoalUpdates::default();
    goal.update(Some("first"), ThreadGoalStatus::Active);
    goal.update(Some("second"), ThreadGoalStatus::Complete);

    goal.complete_turn("first");
    assert!(goal.active);
    // A stop notification can also arrive while waiting for the next turn.
    goal.update(Some("first"), ThreadGoalStatus::BudgetLimited);
    assert!(!goal.active);
    goal.update(Some("first"), ThreadGoalStatus::Active);
    assert!(goal.active);
    goal.complete_turn("second");
    assert!(!goal.active);
    // A prompt submitted after an automatic resume turn inherits its result.
    goal.complete_turn("prompt");
    assert!(!goal.active);
}

#[test]
fn mcp_progress_is_filtered_to_the_primary_turn() {
    let progress = ServerNotification::McpToolCallProgress(
        codex_app_server_protocol::McpToolCallProgressNotification {
            thread_id: "thread-1".to_string(),
            turn_id: "turn-1".to_string(),
            item_id: "call-1".to_string(),
            message: "Queued".to_string(),
        },
    );
    let outcomes = [
        ("thread-1", "turn-1"),
        ("thread-2", "turn-1"),
        ("thread-1", "turn-2"),
    ]
    .map(|(thread_id, turn_id)| {
        should_process_notification(
            &progress, thread_id, turn_id, /*cloud_turn_started*/ None,
        )
    });
    assert_eq!(outcomes, [true, false, false]);
}

#[test]
fn runtime_warnings_are_filtered_to_the_primary_thread() {
    let primary_thread_id = "thread-1";
    let turn_id = "turn-1";
    let outcomes = [
        codex_app_server_protocol::WarningNotification {
            thread_id: None,
            message: "global warning".to_string(),
        },
        codex_app_server_protocol::WarningNotification {
            thread_id: Some(primary_thread_id.to_string()),
            message: "primary warning".to_string(),
        },
        codex_app_server_protocol::WarningNotification {
            thread_id: Some("thread-2".to_string()),
            message: "other warning".to_string(),
        },
    ]
    .map(|warning| {
        should_process_notification(
            &ServerNotification::Warning(warning),
            primary_thread_id,
            turn_id,
            /*cloud_turn_started*/ None,
        )
    });

    assert_eq!(outcomes, [true, true, false]);

    let recovery = AuthRecoveryNotification {
        thread_id: primary_thread_id.to_string(),
        turn_id: turn_id.to_string(),
        provider: "example".to_string(),
        message: "Refresh authentication".to_string(),
    };
    let outcomes = [
        ServerNotification::AuthRecoveryStarted(recovery.clone()),
        ServerNotification::AuthRecoveryCompleted(recovery.clone()),
        ServerNotification::AuthRecoveryStarted(AuthRecoveryNotification {
            thread_id: "thread-2".to_string(),
            ..recovery.clone()
        }),
        ServerNotification::AuthRecoveryCompleted(AuthRecoveryNotification {
            turn_id: "turn-2".to_string(),
            ..recovery
        }),
    ]
    .map(|notification| {
        should_process_notification(
            &notification,
            primary_thread_id,
            turn_id,
            /*cloud_turn_started*/ None,
        )
    });

    assert_eq!(outcomes, [true, true, false, false]);
}

#[test]
fn cloud_exec_emits_only_the_first_start_for_the_admitted_turn() {
    let mut started = false;
    let emitted = ["other", "admitted", "admitted"].map(|id| {
        let event = serde_json::from_value(serde_json::json!({
            "method": "turn/started",
            "params": {
                "threadId": "thread",
                "turn": {"id": id, "items": [], "itemsView": "notLoaded", "status": "inProgress"}
            }
        }))
        .unwrap();
        should_process_notification(&event, "thread", "admitted", Some(&mut started))
    });
    assert_eq!(emitted, [false, true, false]);
}

#[tokio::test]
async fn resume_lookup_model_providers_filters_only_last_lookup() {
    let codex_home = tempdir().expect("create temp codex home");
    let cwd = tempdir().expect("create temp cwd");
    let mut config = ConfigBuilder::default()
        .codex_home(codex_home.path().to_path_buf())
        .fallback_cwd(Some(cwd.path().to_path_buf()))
        .build()
        .await
        .expect("build default config");
    config.model_provider_id = "test-provider".to_string();

    let last_args = crate::cli::ResumeArgs {
        prompt_options: Default::default(),
        session_id: None,
        last: true,
        all: false,
        images: vec![],
        prompt: None,
    };
    let named_args = crate::cli::ResumeArgs {
        prompt_options: Default::default(),
        session_id: Some("named-session".to_string()),
        last: false,
        all: false,
        images: vec![],
        prompt: None,
    };

    assert_eq!(
        resume_lookup_model_providers(&config, &last_args),
        Some(vec!["test-provider".to_string()])
    );
    assert_eq!(resume_lookup_model_providers(&config, &named_args), None);
}

#[test]
fn turn_items_for_thread_returns_matching_turn_items() {
    let thread = AppServerThread {
        environments: None,
        id: "thread-1".to_string(),
        extra: None,
        session_id: "thread-1".to_string(),
        forked_from_id: None,
        attached_to_thread_id: None,
        parent_thread_id: None,
        preview: String::new(),
        ephemeral: false,
        section: None,
        section_entered_at: None,
        project_id: None,
        daybreak_enabled: None,
        daybreak_program_propagation_enrolled: None,
        history_mode: Default::default(),
        model_provider: "openai".to_string(),
        model: None,
        reasoning_effort: None,
        created_at: 0,
        updated_at: 0,
        recency_at: Some(0),
        status: codex_app_server_protocol::ThreadStatus::Idle,
        path: None,
        cwd: test_path_buf("/tmp/project").abs().into(),
        cli_version: "0.0.0-test".to_string(),
        originator: None,
        source: codex_app_server_protocol::SessionSource::Exec,
        can_accept_direct_input: None,
        thread_source: None,
        agent_nickname: None,
        agent_role: None,
        git_info: None,
        name: None,
        turns: vec![
            codex_app_server_protocol::Turn {
                id: "turn-1".to_string(),
                client_turn_id: None,
                root_turn_id: None,
                items_view: codex_app_server_protocol::TurnItemsView::Full,
                items: vec![ThreadItem::untimed(
                    AppServerThreadItemPayload::AgentMessage {
                        file_environment: None,
                        moderation: None,
                        id: "msg-1".to_string(),
                        text: "hello".to_string(),
                        phase: None,
                        memory_citation: None,
                        delivery: None,
                        questions: None,
                        intelligent_ui: None,
                    },
                )],
                status: codex_app_server_protocol::TurnStatus::Completed,
                error: None,
                started_at: None,
                completed_at: None,
                duration_ms: None,
            },
            codex_app_server_protocol::Turn {
                id: "turn-2".to_string(),
                client_turn_id: None,
                root_turn_id: None,
                items_view: codex_app_server_protocol::TurnItemsView::Full,
                items: vec![ThreadItem::untimed(AppServerThreadItemPayload::Plan {
                    id: "plan-1".to_string(),
                    text: "ship it".to_string(),
                })],
                status: codex_app_server_protocol::TurnStatus::Completed,
                error: None,
                started_at: None,
                completed_at: None,
                duration_ms: None,
            },
        ],
    };

    assert_eq!(
        turn_items_for_thread(&thread, "turn-1"),
        Some(vec![ThreadItem::untimed(
            AppServerThreadItemPayload::AgentMessage {
                file_environment: None,
                moderation: None,
                id: "msg-1".to_string(),
                text: "hello".to_string(),
                phase: None,
                memory_citation: None,
                delivery: None,
                questions: None,
                intelligent_ui: None,
            }
        )])
    );
    assert_eq!(turn_items_for_thread(&thread, "missing-turn"), None);
}

#[test]
fn should_backfill_turn_completed_items_backfills_persisted_summaries_only() {
    let notification =
        ServerNotification::TurnCompleted(codex_app_server_protocol::TurnCompletedNotification {
            thread_id: "thread-1".to_string(),
            turn: codex_app_server_protocol::Turn {
                id: "turn-1".to_string(),
                client_turn_id: None,
                root_turn_id: None,
                items_view: codex_app_server_protocol::TurnItemsView::Summary,
                items: Vec::new(),
                status: codex_app_server_protocol::TurnStatus::Completed,
                error: None,
                started_at: None,
                completed_at: None,
                duration_ms: None,
            },
        });

    assert!(!should_backfill_turn_completed_items(
        /*thread_ephemeral*/ true,
        &notification
    ));
    assert!(should_backfill_turn_completed_items(
        /*thread_ephemeral*/ false,
        &notification
    ));
}

#[test]
fn canceled_mcp_server_elicitation_response_uses_cancel_action() {
    let request = serde_json::from_value(serde_json::json!({
        "mode": "form",
        "message": "Allow the tool call?",
        "requestedSchema": { "type": "object", "properties": {} },
        "_meta": { APPROVAL_KIND_KEY: APPROVAL_KIND_MCP_TOOL_CALL },
    }))
    .expect("valid MCP tool approval request");
    let value = canceled_mcp_server_elicitation_response(&request)
        .expect("mcp elicitation cancel response should serialize");
    let response: McpServerElicitationRequestResponse =
        serde_json::from_value(value).expect("cancel response should deserialize");

    assert_eq!(
        response,
        McpServerElicitationRequestResponse {
            action: McpServerElicitationAction::Cancel,
            content: None,
            meta: Some(serde_json::json!({
                CANCELLATION_REASON_KEY: McpApprovalCancellationReason::NonInteractive,
            })),
        }
    );
}

#[tokio::test]
async fn thread_start_params_include_review_policy_when_review_policy_is_manual_only() {
    let codex_home = tempdir().expect("create temp codex home");
    let cwd = tempdir().expect("create temp cwd");
    let config = ConfigBuilder::default()
        .loader_overrides(LoaderOverrides::without_managed_config_for_tests())
        .codex_home(codex_home.path().to_path_buf())
        .harness_overrides(ConfigOverrides {
            approvals_reviewer: Some(ApprovalsReviewer::User),
            ..Default::default()
        })
        .fallback_cwd(Some(cwd.path().to_path_buf()))
        .build()
        .await
        .expect("build config with manual-only review policy");

    let params = thread_start_params_from_config(&config, &ThreadSource::User);

    assert_eq!(
        params.approvals_reviewer,
        Some(codex_app_server_protocol::ApprovalsReviewer::User)
    );
    assert_eq!(params.sandbox, None);
    assert_eq!(
        params.permissions,
        permissions_selection_from_config(&config)
    );
}

#[tokio::test]
async fn thread_start_params_include_review_policy_when_auto_review_is_enabled() {
    let codex_home = tempdir().expect("create temp codex home");
    let cwd = tempdir().expect("create temp cwd");
    let config = ConfigBuilder::default()
        .codex_home(codex_home.path().to_path_buf())
        .harness_overrides(ConfigOverrides {
            approvals_reviewer: Some(ApprovalsReviewer::AutoReview),
            ..Default::default()
        })
        .fallback_cwd(Some(cwd.path().to_path_buf()))
        .build()
        .await
        .expect("build config with guardian review policy");

    let params = thread_start_params_from_config(&config, &ThreadSource::User);

    assert_eq!(
        params.approvals_reviewer,
        Some(codex_app_server_protocol::ApprovalsReviewer::AutoReview)
    );
}

#[tokio::test]
async fn thread_resume_params_only_include_explicit_approval_overrides() {
    let codex_home = tempdir().expect("create temp codex home");
    let cwd = tempdir().expect("create temp cwd");
    let config = ConfigBuilder::default()
        .codex_home(codex_home.path().to_path_buf())
        .loader_overrides(LoaderOverrides::without_managed_config_for_tests())
        .harness_overrides(ConfigOverrides {
            approval_policy: Some(AskForApproval::Never),
            approvals_reviewer: Some(ApprovalsReviewer::AutoReview),
            ..Default::default()
        })
        .fallback_cwd(Some(cwd.path().to_path_buf()))
        .build()
        .await
        .expect("build config with guardian review policy");

    let params_without_override = thread_resume_params_from_config(
        &config,
        "thread-id".to_string(),
        &ConfigOverrides::default(),
    )
    .expect("build resume params");
    let params_with_override = thread_resume_params_from_config(
        &config,
        "thread-id".to_string(),
        &ConfigOverrides {
            approval_policy: Some(AskForApproval::Never),
            approvals_reviewer: Some(ApprovalsReviewer::AutoReview),
            ..Default::default()
        },
    )
    .expect("build resume params");

    assert_eq!(params_without_override.approval_policy, None);
    assert_eq!(
        params_with_override.approval_policy,
        Some(codex_app_server_protocol::AskForApproval::Never)
    );
    assert_eq!(params_without_override.approvals_reviewer, None);
    assert_eq!(
        params_with_override.approvals_reviewer,
        Some(codex_app_server_protocol::ApprovalsReviewer::AutoReview)
    );
}

#[tokio::test]
async fn named_and_legacy_permissions_preserve_managed_fallbacks() {
    let codex_home = tempdir().expect("create temp codex home");
    let cwd = tempdir().expect("create temp cwd");
    let config_path = codex_home.path().join("config.toml");
    let config_toml = r#"
default_permissions = "dev"
approval_policy = "on-request"
approvals_reviewer = "auto_review"

[permissions.dev.filesystem]
":root" = "write"
":workspace_roots" = "deny"
"#;
    std::fs::write(&config_path, config_toml).expect("write config");
    let requirements_path = codex_home.path().join("requirements.toml");
    std::fs::write(
        &requirements_path,
        r#"
allowed_approval_policies = ["never", "on-request"]
allowed_sandbox_modes = ["read-only", "workspace-write"]
"#,
    )
    .expect("write requirements");
    let mut loader_overrides = LoaderOverrides::without_managed_config_for_tests();
    loader_overrides.system_requirements_path = Some(requirements_path);
    let resume_overrides = ConfigOverrides {
        cwd: Some(cwd.path().to_path_buf()),
        sandbox_mode: Some(SandboxMode::DangerFullAccess),
        ..Default::default()
    };
    let builder = |overrides| {
        ConfigBuilder::default()
            .codex_home(codex_home.path().to_path_buf())
            .loader_overrides(loader_overrides.clone())
            .harness_overrides(overrides)
    };
    let config = builder(resume_overrides.clone())
        .build()
        .await
        .expect("preflight with on-request allows managed downgrade");
    let legacy = thread_resume_params_from_config(&config, "thread-id".into(), &resume_overrides)
        .expect("build legacy resume params");

    let resume_overrides = ConfigOverrides {
        sandbox_mode: None,
        ..resume_overrides
    };
    let restricted = builder(resume_overrides.clone())
        .build()
        .await
        .expect("load constrained profile");
    // The default can change while exec waits for stdin.
    std::fs::write(
        &config_path,
        config_toml.replace("\"dev\"", "\":workspace\""),
    )
    .unwrap();
    let start = thread_start_params_from_config(&restricted, &ThreadSource::User);
    let fork = inherited_thread_permissions(&restricted, &resume_overrides).unwrap();
    assert_eq!(
        (start.sandbox, start.permissions.as_deref()),
        (None, Some("dev"))
    );
    assert_eq!(
        (fork.sandbox, fork.permissions.as_deref()),
        (None, Some("dev"))
    );
    let reloaded = builder(ConfigOverrides {
        default_permissions: fork.permissions,
        ..resume_overrides.clone()
    })
    .build()
    .await
    .unwrap();
    assert_eq!(
        reloaded.permissions.effective_permission_profile(),
        restricted.permissions.effective_permission_profile()
    );
    let named_config = builder(resume_overrides.clone())
        .cli_overrides(vec![(
            "default_permissions".into(),
            ":danger-full-access".into(),
        )])
        .build()
        .await
        .expect("preflight with on-request allows managed downgrade");
    let named =
        thread_resume_params_from_config(&named_config, "thread-id".into(), &resume_overrides)
            .expect("build named resume params");
    assert_eq!(named.permissions.as_deref(), Some(":danger-full-access"));

    // As on cold resume, validate the transmitted selector against the saved policy.
    for params in [legacy, named] {
        assert_eq!(params.approval_policy, None);
        let error = builder(ConfigOverrides {
            approval_policy: Some(AskForApproval::Never),
            sandbox_mode: params
                .sandbox
                .map(codex_app_server_protocol::SandboxMode::to_core),
            default_permissions: params.permissions,
            ..resume_overrides.clone()
        })
        .build()
        .await
        .expect_err("saved Never must reject a managed downgrade of full access");
        assert!(
            error
                .to_string()
                .contains("`approval_policy = \"never\"` cannot be used")
        );
    }
}

#[tokio::test]
async fn thread_start_params_match_history_to_persistence() {
    let codex_home = tempdir().expect("create temp codex home");
    let cwd = tempdir().expect("create temp cwd");
    let mut config = ConfigBuilder::default()
        .codex_home(codex_home.path().to_path_buf())
        .fallback_cwd(Some(cwd.path().to_path_buf()))
        .build()
        .await
        .expect("build config");

    let params = thread_start_params_from_config(&config, &ThreadSource::User);

    assert_eq!(
        params.thread_source,
        Some(codex_app_server_protocol::ThreadSource::User)
    );
    assert_eq!(params.history_mode, Some(ThreadHistoryMode::Paginated));

    let thread_source = ThreadSource::Feature("automated_review".to_string());
    let params = thread_start_params_from_config(&config, &thread_source);
    assert_eq!(params.thread_source, Some(thread_source));

    config.ephemeral = true;
    let params = thread_start_params_from_config(&config, &ThreadSource::User);

    assert_eq!(params.ephemeral, Some(true));
    assert_eq!(params.history_mode, None);
}

#[tokio::test]
async fn thread_lifecycle_params_preserve_hook_trust_bypass() {
    let codex_home = tempdir().expect("create temp codex home");
    let cwd = tempdir().expect("create temp cwd");
    let config = ConfigBuilder::default()
        .codex_home(codex_home.path().to_path_buf())
        .harness_overrides(ConfigOverrides {
            bypass_hook_trust: Some(true),
            ..Default::default()
        })
        .fallback_cwd(Some(cwd.path().to_path_buf()))
        .build()
        .await
        .expect("build config with hook trust bypass");
    let expected_config = Some(HashMap::from([(
        "bypass_hook_trust".to_string(),
        serde_json::Value::Bool(true),
    )]));

    let start_params = thread_start_params_from_config(&config, &ThreadSource::User);
    let resume_params = thread_resume_params_from_config(
        &config,
        "thread-id".to_string(),
        &ConfigOverrides::default(),
    )
    .expect("build resume params");

    assert_eq!(start_params.config, expected_config);
    assert_eq!(resume_params.config, expected_config);
}

#[test]
fn active_profile_selection_uses_profile_id_only() {
    let selection = permission_profile_id_from_active_profile(ActivePermissionProfile::new(
        BUILT_IN_PERMISSION_PROFILE_WORKSPACE,
    ));

    assert_eq!(selection, BUILT_IN_PERMISSION_PROFILE_WORKSPACE.to_string());
}

#[tokio::test]
async fn thread_lifecycle_params_include_legacy_sandbox_when_no_active_profile() {
    let codex_home = tempdir().expect("create temp codex home");
    let cwd = tempdir().expect("create temp cwd");
    let config = ConfigBuilder::default()
        .loader_overrides(LoaderOverrides::without_managed_config_for_tests())
        .codex_home(codex_home.path().to_path_buf())
        .harness_overrides(ConfigOverrides {
            sandbox_mode: Some(SandboxMode::DangerFullAccess),
            ..Default::default()
        })
        .fallback_cwd(Some(cwd.path().to_path_buf()))
        .build()
        .await
        .expect("build config with legacy sandbox override");

    let start_params = thread_start_params_from_config(&config, &ThreadSource::User);
    let resume_params = thread_resume_params_from_config(
        &config,
        "thread-id".to_string(),
        &ConfigOverrides {
            sandbox_mode: Some(SandboxMode::DangerFullAccess),
            ..Default::default()
        },
    )
    .expect("build resume params");

    assert_eq!(config.permissions.active_permission_profile(), None);
    assert_eq!(
        start_params.sandbox,
        Some(codex_app_server_protocol::SandboxMode::DangerFullAccess)
    );
    assert_eq!(start_params.permissions, None);
    assert_eq!(
        resume_params.sandbox,
        Some(codex_app_server_protocol::SandboxMode::DangerFullAccess)
    );
    assert_eq!(resume_params.permissions, None);
}

#[test]
fn session_configured_from_thread_response_uses_live_permissions_and_review_policy() {
    let response = sample_thread_start_response();

    let event =
        session_configured_from_thread_start_response(&response, PermissionProfile::read_only())
            .expect("build bootstrap session configured event");

    assert_eq!(
        event.session_id.to_string(),
        "67e55044-10b1-426f-9247-bb680e5fe0c7"
    );
    assert_eq!(
        event.thread_id.to_string(),
        "67e55044-10b1-426f-9247-bb680e5fe0c8"
    );
    assert_eq!(event.approvals_reviewer, ApprovalsReviewer::AutoReview);
    assert_eq!(event.permission_profile, PermissionProfile::read_only());
}

#[test]
fn session_configured_from_thread_response_preserves_thread_source() {
    let response = sample_thread_start_response();

    let event =
        session_configured_from_thread_start_response(&response, PermissionProfile::read_only())
            .expect("build bootstrap session configured event");

    assert_eq!(
        event.thread_source,
        Some(codex_protocol::protocol::ThreadSource::User)
    );
}

#[test]
fn session_configured_from_thread_response_preserves_parent_thread_id() {
    let parent_thread_id = ThreadId::new();
    let forked_from_id = ThreadId::new();
    let mut response = sample_thread_start_response();
    response.thread.parent_thread_id = Some(parent_thread_id.to_string());
    response.thread.forked_from_id = Some(forked_from_id.to_string());

    let event =
        session_configured_from_thread_start_response(&response, PermissionProfile::read_only())
            .expect("build bootstrap session configured event");

    assert_eq!(event.parent_thread_id, Some(parent_thread_id));
    assert_eq!(event.forked_from_id, Some(forked_from_id));
}

fn sample_thread_start_response() -> ThreadStartResponse {
    ThreadStartResponse {
        isolated_dynamic_tools: false,
        disabled_plugin_ids: Vec::new(),
        thread: codex_app_server_protocol::Thread {
            originator: None,
            environments: None,
            id: "67e55044-10b1-426f-9247-bb680e5fe0c8".to_string(),
            extra: None,
            session_id: "67e55044-10b1-426f-9247-bb680e5fe0c7".to_string(),
            forked_from_id: None,
            attached_to_thread_id: None,
            parent_thread_id: None,
            preview: String::new(),
            ephemeral: false,
            section: None,
            section_entered_at: None,
            project_id: None,
            daybreak_enabled: None,
            daybreak_program_propagation_enrolled: None,
            history_mode: Default::default(),
            model_provider: "openai".to_string(),
            model: None,
            reasoning_effort: None,
            created_at: 0,
            updated_at: 0,
            recency_at: Some(0),
            status: codex_app_server_protocol::ThreadStatus::Idle,
            path: Some(PathBuf::from("/tmp/rollout.jsonl")),
            cwd: test_path_buf("/tmp").abs().into(),
            cli_version: "0.0.0".to_string(),
            source: codex_app_server_protocol::SessionSource::Cli,
            can_accept_direct_input: None,
            thread_source: Some(codex_app_server_protocol::ThreadSource::User),
            agent_nickname: None,
            agent_role: None,
            git_info: None,
            name: Some("thread".to_string()),
            turns: vec![],
        },
        model: "gpt-5.4".to_string(),
        model_provider: "openai".to_string(),
        service_tier: None,
        cwd: test_path_buf("/tmp").abs().into(),
        runtime_workspace_roots: Vec::new(),
        instruction_sources: Vec::new(),
        approval_policy: codex_app_server_protocol::AskForApproval::OnRequest,
        approvals_reviewer: codex_app_server_protocol::ApprovalsReviewer::AutoReview,
        sandbox: codex_app_server_protocol::SandboxPolicy::WorkspaceWrite {
            writable_roots: vec![],
            network_access: false,
            exclude_tmpdir_env_var: false,
            exclude_slash_tmp: false,
        },
        active_permission_profile: None,
        reasoning_effort: None,
        multi_agent_mode: Default::default(),
    }
}
