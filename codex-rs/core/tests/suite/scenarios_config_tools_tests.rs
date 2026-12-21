#![cfg(test)]

//! Exercise live settings through the nested Code Mode catalog and real confirmations.

use super::super::code_mode::custom_tool_output_last_non_empty_text;
use super::super::reasoning_effort_override::effort_update;
use super::super::step_settings::apply_turn_settings;
use super::*;
use codex_core::AgentConcurrencyLimit;
use codex_core::AgentExecutionGuard;
use codex_core::AgentRuntimeOwnership;
use codex_core::AgentTurnAdmission;
use codex_core::AgentTurnAdmissionRequest;
use codex_core::ThreadSettingsPersistence;
use codex_protocol::approvals::ElicitationAction;
use codex_protocol::approvals::ElicitationRequest;
use codex_protocol::approvals::ElicitationRequestEvent;
use core_test_support::responses::sse_completed;
use core_test_support::wait_for_successful_turn;
use pretty_assertions::assert_eq;
use std::num::NonZeroUsize;
use std::sync::Mutex;

const ORIGINAL: &str = r#"approval_policy = "on-request"
model_reasoning_effort = "medium"
[features]
config_tools = true
step_model_switching = true
[agents]
max_concurrent_threads_per_session = 3
"#;

async fn settings_session() -> Result<(wiremock::MockServer, TestCodex)> {
    settings_session_with_config(ORIGINAL).await
}

async fn settings_session_with_config(config: &str) -> Result<(wiremock::MockServer, TestCodex)> {
    let server = start_mock_server().await;
    let home = Arc::new(TempDir::new()?);
    fs::write(home.path().join("config.toml"), config)?;
    let test = test_codex()
        .with_home(home)
        .with_model("gpt-6-astra")
        .with_extensions(skills_extensions())
        .with_config(configure_scenario_catalog)
        .build_with_auto_env(&server)
        .await?;
    Ok((server, test))
}

async fn respond(
    test: &TestCodex,
    request: ElicitationRequestEvent,
    content: serde_json::Value,
) -> Result<()> {
    test.codex
        .submit(Op::ResolveElicitation {
            server_name: request.server_name,
            request_id: request.id,
            decision: ElicitationAction::Accept,
            content: Some(content),
            meta: None,
        })
        .await?;
    Ok(())
}

async fn confirmation(test: &TestCodex) -> ElicitationRequestEvent {
    wait_for_event_match(&test.codex, |event| match event {
        EventMsg::ElicitationRequest(request) => Some(request.clone()),
        _ => None,
    })
    .await
}

#[test_case::test_case("", false; "tools off")]
#[test_case::test_case(
    r#"
[features]
config_tools = true
[[skills.config]]
name = "match-settings-to-the-task"
enabled = false
"#, true; "skill disabled"
)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrency_hint_follows_config_tools_even_when_skill_is_disabled(
    config: &str,
    expect_hint: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let (server, test) = settings_session_with_config(config).await?;
    let mock = core_test_support::responses::mount_sse_once(&server, sse_completed("done")).await;
    test.submit_text_turn("Plan the review.").await?;
    let request = mock.single_request();
    assert!(!request.body_contains_text("- match-settings-to-the-task"));
    assert_eq!(
        request.body_contains_text("including you. This limit is configurable. If the user’s request suggests or the task could benefit from increasing the limit, consult the match-settings-to-the-task skill."),
        expect_hint
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_settings_from_code_mode() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let (server, test) = settings_session().await?;
    let mock = mount_sse_sequence(&server, vec![
        sse(vec![
            // Cargo and Bazel can order JSON keys differently. Sort before text() serializes the results.
            ev_custom_tool_call("change", "exec", r#"text(ALL_TOOLS.filter(t => t.name.startsWith("codex_settings__")).map(t => t.name));
const {supported_reasoning_efforts, ...before} = await tools.codex_settings__list({});
function sortKeys(value) {
  if (Array.isArray(value)) return value.map(sortKeys);
  if (value === null || typeof value !== "object") return value;
  return Object.fromEntries(Object.keys(value).sort().map(key => [key, sortKeys(value[key])]));
}
text(sortKeys(before));
text(supported_reasoning_efforts.map(level => level.effort));
text(sortKeys(await tools.codex_settings__update({reasoning_effort: "high", max_concurrent_subagents: 8})));
const {reasoning_effort, max_concurrent_subagents} = await tools.codex_settings__list({});
text({reasoning_effort, max_concurrent_subagents});"#),
            ev_completed("change"),
        ]),
        sse_completed("done"),
        sse(vec![
            ev_custom_tool_call("check", "exec", r#"const {reasoning_effort, max_concurrent_subagents} = await tools.codex_settings__list({});
text({reasoning_effort, max_concurrent_subagents});"#),
            ev_completed("check"),
        ]),
        sse_completed("done-again"),
    ]).await;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![text(
            "Use high effort and allow eight helpers for this session.",
        )]))
        .await?;
    let path = test.home.path().join("config.toml");
    let request = confirmation(&test).await;
    let ElicitationRequest::Form {
        message,
        requested_schema,
        ..
    } = &request.request
    else {
        panic!("expected confirmation");
    };
    let choices = requested_schema["properties"]["scope"]["oneOf"]
        .as_array()
        .expect("scope choices")
        .iter()
        .map(|choice| choice["title"].as_str().expect("choice title"))
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!("settings_choices", format!("{message}\n\n{choices}"));
    let fields = &requested_schema["properties"];
    assert_eq!(fields["reasoning_effort"]["default"], "high");
    assert_eq!(
        fields["reasoning_effort"]["enum"],
        json!(["low", "medium", "high", "xhigh", "max", "ultra"])
    );
    assert_eq!(fields["max_concurrent_subagents"]["default"], 8);
    respond(
        &test,
        request,
        json!({
            "scope": "now", "reasoning_effort": "high", "max_concurrent_subagents": 8,
        }),
    )
    .await?;
    wait_for_successful_turn(&test.codex).await;
    // A client can echo the live selection on every turn.
    let mut next = TurnInputRequest::user_input(vec![text("Which settings are active now?")]);
    next.thread_settings.effort = Some(Some(ReasoningEffort::High));
    test.codex.start_or_steer_turn(next).await?;
    wait_for_successful_turn(&test.codex).await;

    assert_eq!(fs::read_to_string(path)?, ORIGINAL);
    // Both records feed resume metadata. The last turn ran at high, but its
    // checkpoint must restore medium when the chat is loaded again.
    test.codex.flush_rollout().await?;
    let (items, _, _) = codex_rollout::RolloutRecorder::load_rollout_items(
        &test.codex.rollout_path().expect("rollout path"),
    )
    .await?;
    let latest = items
        .iter()
        .rev()
        .filter_map(|item| match item {
            RolloutItem::TurnContext(turn) => Some(("turn", turn.effort.as_ref())),
            RolloutItem::EventMsg {
                event: EventMsg::ThreadSettingsApplied(event),
                ..
            } => Some(("resume", event.thread_settings.reasoning_effort.as_ref())),
            _ => None,
        })
        .take(2)
        .collect::<Vec<_>>();
    assert_eq!(
        latest,
        [
            ("resume", Some(&ReasoningEffort::Medium)),
            ("turn", Some(&ReasoningEffort::High)),
        ]
    );
    // An explicit thread edit to that same value must survive reopening.
    test.codex
        .update_thread_settings(ThreadSettingsOverrides {
            effort: Some(Some(ReasoningEffort::High)),
            ..Default::default()
        })
        .await?;
    assert_eq!(
        test.codex.thread_settings_snapshot().await.reasoning_effort,
        Some(ReasoningEffort::High)
    );

    let requests = mock.requests();
    assert!(requests[0].body_contains_text("- match-settings-to-the-task"));
    // The snapshot normalizes role instructions. Check the new count includes the lead.
    assert!(requests[1].body_contains_text("9 available concurrency slots"));
    insta::assert_snapshot!(context_snapshot::format_request_history_snapshot(
        "One approval changes both settings for this turn and later turns in the session.",
        &requests,
        &ContextSnapshotOptions::default().rewrite_known_segments(),
    ));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn editing_only_the_subagent_limit_leaves_effort_unchanged() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let (server, test) = settings_session().await?;
    let mock = mount_sse_sequence(&server, vec![
        sse(vec![
            ev_custom_tool_call("limit", "exec", r#"const {updated} = await tools.codex_settings__update({max_concurrent_subagents: 8});
const {reasoning_effort, max_concurrent_subagents} = await tools.codex_settings__list({});
text({updated, reasoning_effort, max_concurrent_subagents});"#),
            ev_completed("limit"),
        ]),
        sse_completed("done"),
    ]).await;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![text(
            "Raise the subagent limit.",
        )]))
        .await?;
    let request = confirmation(&test).await;
    let ElicitationRequest::Form {
        requested_schema, ..
    } = &request.request
    else {
        panic!("expected settings form");
    };
    assert_eq!(
        requested_schema["required"],
        json!(["max_concurrent_subagents", "scope"])
    );
    assert!(
        requested_schema["properties"]
            .get("reasoning_effort")
            .is_none()
    );
    respond(
        &test,
        request,
        json!({"scope": "now", "max_concurrent_subagents": 32}),
    )
    .await?;
    wait_for_successful_turn(&test.codex).await;

    let output = custom_tool_output_last_non_empty_text(&mock.requests()[1], "limit").unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&output)?,
        json!({
            "updated": {"max_concurrent_subagents": 32},
            "reasoning_effort": "medium", "max_concurrent_subagents": 32,
        })
    );
    assert_eq!(
        fs::read_to_string(test.home.path().join("config.toml"))?,
        ORIGINAL
    );
    Ok(())
}

struct ThreadDefaults {
    writes: Mutex<Vec<(Option<ReasoningEffort>, Option<NonZeroUsize>)>>,
    fail_first: bool,
}

impl ThreadSettingsPersistence for ThreadDefaults {
    fn save(
        &self,
        effort: Option<ReasoningEffort>,
        limit: Option<NonZeroUsize>,
    ) -> futures::future::BoxFuture<'_, codex_protocol::error::Result<()>> {
        Box::pin(async move {
            let mut writes = self.writes.lock().unwrap();
            writes.push((effort, limit));
            if self.fail_first && writes.len() == 1 {
                return Err(codex_protocol::error::CodexErr::InvalidRequest(
                    "store unavailable".into(),
                ));
            }
            Ok(())
        })
    }
}

/// A host's durable settings belong to this thread. A failed save must leave
/// the live change in effect without claiming persistence or editing TOML.
#[test_case::test_case("now", false, false; "apply does not persist")]
#[test_case::test_case("save_for_thread", false, false; "persist edited values")]
#[test_case::test_case("save_for_thread", true, false; "persistence failure")]
#[test_case::test_case("now", false, true; "ephemeral chat only offers apply")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn save_to_thread(scope: &str, fail: bool, ephemeral: bool) -> Result<()> {
    let server = start_mock_server().await;
    let home = Arc::new(TempDir::new()?);
    fs::write(home.path().join("config.toml"), ORIGINAL)?;
    let store = Arc::new(ThreadDefaults {
        writes: Mutex::default(),
        fail_first: fail,
    });
    let test = test_codex()
        .with_home(home)
        .with_model("gpt-6-astra")
        .with_extensions(skills_extensions())
        .with_config(move |config| {
            configure_scenario_catalog(config);
            config.ephemeral = ephemeral;
        })
        .with_thread_extension(Arc::clone(&store) as Arc<dyn ThreadSettingsPersistence>)
        .build_with_auto_env(&server)
        .await?;
    let mock = mount_sse_sequence(&server, vec![
        sse(vec![
            ev_custom_tool_call("change", "exec", r#"const result = await tools.codex_settings__update({reasoning_effort: "high", max_concurrent_subagents: 16});
const {reasoning_effort, max_concurrent_subagents} = await tools.codex_settings__list({});
text([reasoning_effort, max_concurrent_subagents, result.saved_as_default, result.default_scope, !!result.warning]);"#),
            ev_completed("change"),
        ]),
        sse_completed("done"),
    ]).await;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![text(
            "Use high effort and raise the subagent limit.",
        )]))
        .await?;
    let request = confirmation(&test).await;
    let ElicitationRequest::Form {
        requested_schema, ..
    } = &request.request
    else {
        panic!("expected a settings form");
    };
    let mut choices = vec![
        json!({"const": "no", "title": "Keep current settings"}),
        json!({"const": "now", "title": "Apply for this session"}),
    ];
    if !ephemeral {
        choices.push(json!({"const": "save_for_thread", "title": "Apply and save for this chat"}));
    }
    assert_eq!(
        requested_schema["properties"]["scope"]["oneOf"],
        json!(choices)
    );
    respond(
        &test,
        request,
        json!({
            "scope": scope, "reasoning_effort": "high", "max_concurrent_subagents": 32,
        }),
    )
    .await?;
    wait_for_successful_turn(&test.codex).await;
    let saved = scope == "save_for_thread" && !fail;
    let output = custom_tool_output_last_non_empty_text(&mock.requests()[1], "change").unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&output)?,
        json!([
            "high",
            32,
            saved,
            saved.then_some("This chat, including after reopening."),
            fail
        ])
    );
    let expected = if scope == "save_for_thread" {
        vec![(Some(ReasoningEffort::High), NonZeroUsize::new(32))]
    } else {
        vec![]
    };
    assert_eq!(*store.writes.lock().unwrap(), expected);
    assert_eq!(
        fs::read_to_string(test.home.path().join("config.toml"))?,
        ORIGINAL
    );
    Ok(())
}

// Worker count in ORIGINAL before the host initializes its own limit.
const STARTUP_LIMIT: usize = 3;

struct HostCapacity {
    limit: Mutex<Result<Option<usize>, &'static str>>,
    can_increase: bool,
}

impl HostCapacity {
    fn new(limit: Result<Option<usize>, &'static str>) -> Self {
        Self {
            limit: Mutex::new(limit),
            can_increase: true,
        }
    }
}

impl AgentTurnAdmission for HostCapacity {
    fn concurrency_limit(&self) -> Option<&dyn AgentConcurrencyLimit> {
        Some(self)
    }

    fn admit_turn(
        &self,
        _request: AgentTurnAdmissionRequest,
    ) -> futures::future::BoxFuture<'_, codex_protocol::error::Result<AgentExecutionGuard>> {
        Box::pin(async { Ok(AgentExecutionGuard::new(())) })
    }
}

impl AgentConcurrencyLimit for HostCapacity {
    fn can_increase(&self) -> bool {
        self.can_increase
    }

    fn current(
        &self,
    ) -> futures::future::BoxFuture<'_, codex_protocol::error::Result<Option<usize>>> {
        Box::pin(async {
            self.limit
                .lock()
                .unwrap()
                .map_err(|message| codex_protocol::error::CodexErr::InvalidRequest(message.into()))
        })
    }

    fn last_known(&self) -> Option<usize> {
        self.limit.lock().unwrap().ok().flatten()
    }

    fn increase(
        &self,
        expected: usize,
        requested: NonZeroUsize,
    ) -> futures::future::BoxFuture<'_, codex_protocol::error::Result<()>> {
        Box::pin(async move {
            let mut capacity = self.limit.lock().unwrap();
            assert!(
                requested.get() > expected,
                "only request an actual increase"
            );
            if capacity.map(|limit| limit.unwrap_or(STARTUP_LIMIT)) != Ok(expected) {
                return Err(codex_protocol::error::CodexErr::InvalidRequest(
                    "Host limit changed".into(),
                ));
            }
            *capacity = Ok(Some(requested.get()));
            Ok(())
        })
    }
}

pub(super) struct HostedLimit(pub(super) usize);

impl codex_extension_api::ThreadLifecycleContributor<Config> for HostedLimit {
    fn on_thread_start<'a>(
        &'a self,
        input: codex_extension_api::ThreadStartInput<'a, Config>,
    ) -> codex_extension_api::ExtensionFuture<'a, ()> {
        let host = HostCapacity {
            can_increase: !input.session_source.is_non_root_agent(),
            ..HostCapacity::new(Ok(Some(self.0)))
        };
        input
            .thread_store
            .insert(Arc::new(host) as Arc<dyn AgentTurnAdmission>);
        super::super::agent_control::install_host_runtime(input.thread_store);
        Box::pin(async {})
    }
}

async fn hosted_settings_session(
    host: Arc<HostCapacity>,
    store: Option<Arc<ThreadDefaults>>,
) -> Result<(wiremock::MockServer, TestCodex)> {
    let server = start_mock_server().await;
    let home = Arc::new(TempDir::new()?);
    fs::write(home.path().join("config.toml"), ORIGINAL)?;
    let test = test_codex()
        .with_home(home)
        .with_model("gpt-6-astra")
        .with_extensions(skills_extensions())
        .with_config(|config| {
            configure_scenario_catalog(config);
            config.multi_agent_v2.disable_native_tools = true;
        })
        .with_thread_extension(AgentRuntimeOwnership::Host)
        .with_thread_extension(host as Arc<dyn AgentTurnAdmission>);
    let test = match store {
        Some(store) => test.with_thread_extension(store as Arc<dyn ThreadSettingsPersistence>),
        None => test,
    }
    .build_with_auto_env(&server)
    .await?;
    Ok((server, test))
}

/// An uninitialized host starts from config. A failed lookup must not present
/// stale capacity as current or prevent the user from inspecting effort.
#[test_case::test_case(Ok(None), Some(3); "before initial spawn")]
#[test_case::test_case(Err("unavailable"), None; "host unavailable")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discover_host_capacity(
    capacity: Result<Option<usize>, &'static str>,
    expected: Option<usize>,
) -> Result<()> {
    let host = Arc::new(HostCapacity::new(capacity));
    let (server, test) = hosted_settings_session(host, /*store*/ None).await?;
    let mock = mount_sse_sequence(&server, vec![
        sse(vec![
            ev_custom_tool_call("read", "exec", r#"const {reasoning_effort, max_concurrent_subagents, updatable} = await tools.codex_settings__list({});
text([reasoning_effort, max_concurrent_subagents, updatable.includes("max_concurrent_subagents")]);"#),
            ev_completed("read"),
        ]),
        sse_completed("done"),
    ]).await;
    test.submit_text_turn("Read the current settings.").await?;
    let output = custom_tool_output_last_non_empty_text(&mock.requests()[1], "read").unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&output)?,
        json!(["medium", expected, expected.is_some()])
    );
    Ok(())
}

/// A read-only host observes the new session limit in settings and role
/// instructions without offering or executing a change.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_only_host_observes_an_increase_without_offering_updates() -> Result<()> {
    let host = Arc::new(HostCapacity {
        can_increase: false,
        ..HostCapacity::new(Ok(Some(6)))
    });
    let (server, test) = hosted_settings_session(Arc::clone(&host), /*store*/ None).await?;
    let mock = mount_sse_sequence(&server, vec![
        sse_completed("before"),
        sse(vec![
            ev_custom_tool_call("read", "exec", r#"const {max_concurrent_subagents, updatable} = await tools.codex_settings__list({});
const editable = updatable.includes("max_concurrent_subagents");
const denied = !editable && await tools.codex_settings__update({max_concurrent_subagents: 32}).catch(error => String(error).includes("Live subagent limit changes are unavailable"));
text([max_concurrent_subagents, editable, denied]);"#),
            ev_completed("read"),
        ]),
        sse_completed("done"),
    ]).await;
    test.submit_text_turn("Read the role.").await?;
    *host.limit.lock().unwrap() = Ok(Some(16));
    test.submit_text_turn("Check the new limit and try to raise it.")
        .await?;
    let requests = mock.requests();
    let output = custom_tool_output_last_non_empty_text(&requests[2], "read").unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&output)?,
        json!([16, false, true])
    );
    assert!(requests[0].body_contains_text("There are 7 available concurrency slots"));
    assert!(requests[1].body_contains_text("There are 17 available concurrency slots"));
    assert!(!requests[1].body_contains_text("This limit is configurable."));
    assert_eq!(host.last_known(), Some(16));
    Ok(())
}

/// The host can already have a different limit from the startup configuration.
/// Read it for the proposal and commit only the value the user confirms.
#[test_case::test_case("now", 16, None, None, 16; "before first spawn")]
#[test_case::test_case("now", 16, None, Some(3), 16; "first spawn kept startup limit")]
#[test_case::test_case("now", 16, None, Some(12), 12; "first spawn changed limit")]
#[test_case::test_case("now", 16, Some(6), None, 16; "apply")]
#[test_case::test_case("now", 32, Some(6), None, 32; "edit")]
#[test_case::test_case("save", 16, Some(6), None, 16; "save")]
#[test_case::test_case("save", 32, Some(6), None, 32; "edit and save")]
#[test_case::test_case("no", 16, Some(6), None, 6; "decline")]
#[test_case::test_case("save_for_thread", 16, Some(6), None, 6; "unoffered save scope")]
#[test_case::test_case("save", 4, Some(6), None, 6; "decrease")]
#[test_case::test_case("save", 32, Some(6), Some(12), 12; "stale approval")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_limit_uses_the_admission_owner(
    scope: &str,
    confirmed: usize,
    initial: Option<usize>,
    concurrent: Option<usize>,
    expected: usize,
) -> Result<()> {
    let shown = initial.unwrap_or(STARTUP_LIMIT);
    let host = Arc::new(HostCapacity::new(Ok(initial)));
    let (server, test) = hosted_settings_session(Arc::clone(&host), /*store*/ None).await?;
    let mock = mount_sse_sequence(&server, vec![
        sse(vec![
            ev_custom_tool_call("read", "exec", r#"const {max_concurrent_subagents, updatable} = await tools.codex_settings__list({});
text([max_concurrent_subagents, updatable.includes("max_concurrent_subagents")]);"#),
            ev_completed("read"),
        ]),
        sse(vec![
            ev_custom_tool_call("raise", "exec", r#"await tools.codex_settings__update({max_concurrent_subagents: 16}).catch(error => text(String(error)));
text((await tools.codex_settings__list({})).max_concurrent_subagents);"#),
            ev_completed("raise"),
        ]),
        sse_completed("done"),
    ]).await;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![text(
            "Raise the worker limit.",
        )]))
        .await?;
    let request = confirmation(&test).await;
    let ElicitationRequest::Form {
        message,
        requested_schema,
        ..
    } = &request.request
    else {
        panic!("expected a settings form");
    };
    assert!(message.contains(&format!("{shown} → 16")));
    assert_eq!(
        requested_schema["properties"]["max_concurrent_subagents"]["minimum"],
        shown + 1
    );
    let before = custom_tool_output_last_non_empty_text(&mock.requests()[1], "read").unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&before)?,
        json!([shown, true])
    );
    assert_eq!(host.last_known(), initial);
    if let Some(limit) = concurrent {
        *host.limit.lock().unwrap() = Ok(Some(limit));
    }
    respond(
        &test,
        request,
        json!({"scope": scope, "max_concurrent_subagents": confirmed}),
    )
    .await?;
    wait_for_successful_turn(&test.codex).await;
    assert_eq!(host.last_known(), Some(expected));
    if expected != shown {
        let slots = expected + 1;
        assert!(
            mock.requests()[2]
                .body_contains_text(&format!("There are {slots} available concurrency slots"))
        );
    }
    let after = custom_tool_output_last_non_empty_text(&mock.requests()[2], "raise").unwrap();
    assert_eq!(after, expected.to_string());
    if scope == "save" && expected == confirmed {
        let reopened = test_codex()
            .with_model("gpt-6-astra")
            .with_extensions(skills_extensions())
            .with_config(configure_scenario_catalog)
            .restart_with_auto_env(&server, &test)
            .await?;
        assert_eq!(
            reopened
                .codex
                .config()
                .await
                .multi_agent_v2
                .max_concurrent_threads_per_session,
            expected + 1
        );
    } else {
        assert_eq!(
            fs::read_to_string(test.home.path().join("config.toml"))?,
            ORIGINAL
        );
    }
    Ok(())
}

/// The host already applied 16. A retry needs fresh consent to save, and
/// must never have to increase capacity again or persist a superseded value.
#[test_case::test_case(16, true; "retry after failed save")]
#[test_case::test_case(32, false; "stale retry")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retry_hosted_save(at_retry: usize, saved: bool) -> Result<()> {
    let host = Arc::new(HostCapacity::new(Ok(Some(6))));
    let store = Arc::new(ThreadDefaults {
        writes: Mutex::default(),
        fail_first: true,
    });
    let (server, test) =
        hosted_settings_session(Arc::clone(&host), Some(Arc::clone(&store))).await?;
    let update = r#"try {
    const change = await tools.codex_settings__update({max_concurrent_subagents:16});
    text([change.saved_as_default, !!change.warning]);
} catch(error) { text(String(error)); }"#;
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_custom_tool_call("raise", "exec", update),
                ev_completed("raise"),
            ]),
            sse(vec![
                ev_custom_tool_call("retry", "exec", update),
                ev_completed("retry"),
            ]),
            sse_completed("done"),
        ],
    )
    .await;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![text(
            "Save 16 and ask again if the save fails.",
        )]))
        .await?;
    let reply = json!({"scope":"save_for_thread","max_concurrent_subagents":16});
    respond(&test, confirmation(&test).await, reply.clone()).await?;
    let retry = wait_for_event_match(&test.codex, |event| match event {
        EventMsg::ElicitationRequest(request) => Some(Some(request.clone())),
        EventMsg::TurnComplete(_) => Some(None),
        _ => None,
    })
    .await;
    assert_eq!(host.last_known(), Some(16));
    let Some(retry) = retry else {
        let output = custom_tool_output_last_non_empty_text(&mock.requests()[2], "retry");
        panic!("expected a fresh confirmation to retry Save, got {output:?}");
    };
    let ElicitationRequest::Form {
        requested_schema, ..
    } = &retry.request
    else {
        panic!("expected a new settings confirmation");
    };
    let field = &requested_schema["properties"]["max_concurrent_subagents"];
    assert_eq!(field["default"], 16);
    assert_eq!(field["minimum"], 16);
    *host.limit.lock().unwrap() = Ok(Some(at_retry));
    respond(&test, retry, reply).await?;
    wait_for_successful_turn(&test.codex).await;
    let first = custom_tool_output_last_non_empty_text(&mock.requests()[1], "raise").unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&first)?,
        json!([false, true])
    );
    let next = custom_tool_output_last_non_empty_text(&mock.requests()[2], "retry").unwrap();
    if saved {
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&next)?,
            json!([true, false])
        );
    } else {
        assert!(next.contains("limit changed"), "{next}");
    }
    assert_eq!(host.last_known(), Some(at_retry));
    assert_eq!(
        *store.writes.lock().unwrap(),
        vec![(None, NonZeroUsize::new(16)); 1 + usize::from(saved)]
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_and_declined_changes_leave_settings_untouched() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let (server, test) = settings_session().await?;
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_custom_tool_call(
                    "proposals",
                    "exec",
                    r#"const before = await tools.codex_settings__list({});
const replies = [];
for (const edit of [
  {},
  {approval_policy: "never", max_concurrent_subagents: 8},
  {reasoning_effort: "unsupported", max_concurrent_subagents: 8},
  {reasoning_effort: "high", max_concurrent_subagents: 0},
  {reasoning_effort: null, max_concurrent_subagents: 8},
  {max_concurrent_subagents: 8, scope: "save"},
  {reasoning_effort: "high", max_concurrent_subagents: 8},
  {max_concurrent_subagents: 9},
  {max_concurrent_subagents: 10},
  {max_concurrent_subagents: 11},
  {max_concurrent_subagents: 12},
  {max_concurrent_subagents: 13},
  {reasoning_effort: "high", max_concurrent_subagents: 14},
]) {
  const result = await tools.codex_settings__update(edit).catch(() => null);
  if (result) replies.push([edit.max_concurrent_subagents, result.updated]);
}
const after = await tools.codex_settings__list({});
text({replies, unchanged: JSON.stringify(before) === JSON.stringify(after)});"#,
                ),
                ev_completed("proposals"),
            ]),
            sse_completed("done"),
        ],
    )
    .await;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![text(
            "Propose an update.",
        )]))
        .await?;
    respond(&test, confirmation(&test).await, json!({"scope": "no"})).await?;
    // Neither a bare acceptance nor a cancelled form grants permission.
    for (decision, content) in [
        (ElicitationAction::Accept, None),
        (
            ElicitationAction::Cancel,
            Some(json!({"scope": "now", "max_concurrent_subagents": 10})),
        ),
    ] {
        let request = confirmation(&test).await;
        test.codex
            .submit(Op::ResolveElicitation {
                server_name: request.server_name,
                request_id: request.id,
                decision,
                content,
                meta: None,
            })
            .await?;
    }
    // Invalid edits must not fall back to the proposal or apply a partial update.
    for content in [
        json!({"scope": "now"}),
        json!({"scope": "save", "max_concurrent_subagents": 8, "reasoning_effort": "high"}),
        json!({"scope": "now", "max_concurrent_subagents": 0}),
        json!({"scope": "save", "max_concurrent_subagents": 8, "reasoning_effort": "unsupported"}),
    ] {
        respond(&test, confirmation(&test).await, content).await?;
    }
    wait_for_successful_turn(&test.codex).await;
    assert_eq!(
        fs::read_to_string(test.home.path().join("config.toml"))?,
        ORIGINAL
    );
    let output = custom_tool_output_last_non_empty_text(&mock.requests()[1], "proposals")
        .expect("proposal results");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&output)?,
        json!({"replies": [[8, null], [9, null], [10, null]], "unchanged": true})
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saving_defaults_allows_work_while_the_user_decides() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let (server, test) = settings_session().await?;
    let path = test.home.path().join("config.toml");
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_custom_tool_call(
                    "propose",
                    "exec",
                    r#"const answer = tools.codex_settings__update({reasoning_effort: "low", max_concurrent_subagents: 6});
await yield_control();
text(await answer);"#,
                ),
                ev_completed("propose"),
            ]),
            sse(vec![
                ev_custom_tool_call(
                    "work",
                    "exec",
                    "text((await tools.codex_settings__list({})).max_concurrent_subagents);",
                ),
                ev_completed("work"),
            ]),
            sse(vec![
                ev_function_call_with_namespace(
                    "collect",
                    "functions",
                    "wait",
                    r#"{"cell_id":"1","yield_time_ms":60000}"#,
                ),
                ev_completed("collect"),
            ]),
            sse_completed("done"),
            sse_completed("next-turn"),
        ],
    )
    .await;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![text(
            "Use low effort and allow six workers. Check the current limit while I decide.",
        )]))
        .await?;

    // Withhold the answer until another cell has run and the model asks
    // for the pending result. Either event can arrive first.
    let mut question = None;
    let mut collecting = false;
    wait_for_event(&test.codex, |event| {
        if let EventMsg::ElicitationRequest(request) = event {
            question = Some(request.clone());
        }
        collecting |= matches!(event, EventMsg::RawResponseItem(raw)
            if matches!(&raw.item, ResponseItem::FunctionCall { call_id, .. } if call_id == "collect"));
        collecting && question.is_some()
    }).await;
    assert_eq!(fs::read_to_string(&path)?, ORIGINAL);
    // A more specific limit added during confirmation counts the lead too.
    fs::write(
        &path,
        format!(
            "{ORIGINAL}\n[features.multi_agent_v2]\nmax_concurrent_threads_per_session = 4 # total\n"
        ),
    )?;
    // The user edits both fields before saving the defaults.
    respond(
        &test,
        question.unwrap(),
        json!({
            "scope": "save", "reasoning_effort": "high", "max_concurrent_subagents": 8,
        }),
    )
    .await?;
    wait_for_successful_turn(&test.codex).await;
    assert_eq!(
        test.codex.thread_settings_snapshot().await.reasoning_effort,
        Some(ReasoningEffort::High)
    );
    test.submit_text_turn("Continue with the saved settings.")
        .await?;

    let requests = mock.requests();
    assert_eq!(
        custom_tool_output_last_non_empty_text(&requests[2], "work").as_deref(),
        Some("3")
    );
    assert!(requests[3].body_contains_text(r#""saved_as_default":true"#));
    assert!(requests[3].body_contains_text(r#""reasoning_effort":"high""#));
    assert!(requests[3].body_contains_text(r#""max_concurrent_subagents":8"#));
    assert!(requests[3].body_contains_text("9 available concurrency slots"));
    // A thread revert rebuilds the session from this config.
    assert_eq!(
        test.codex
            .config()
            .await
            .multi_agent_v2
            .max_concurrent_threads_per_session,
        9
    );
    // The top-level effort stays pinned. The appended updates govern each request.
    assert_eq!(
        requests[4].inputs_of_type("configuration_update"),
        [effort_update(ReasoningEffort::High)]
    );
    assert_eq!(
        fs::read_to_string(path)?,
        format!(
            "{}\n[features.multi_agent_v2]\nmax_concurrent_threads_per_session = 9 # total\n",
            ORIGINAL.replace("\"medium\"", "\"high\"")
        )
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_save_reports_the_live_change_and_preserves_the_file() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let (server, test) = settings_session().await?;
    let on_resume = test.codex.thread_settings_snapshot().await;
    let mock = mount_sse_sequence(&server, vec![
        sse(vec![
            ev_custom_tool_call("save", "exec", r#"const result = await tools.codex_settings__update({reasoning_effort: "high", max_concurrent_subagents: 8});
const live = await tools.codex_settings__list({});
text({effort: live.reasoning_effort, limit: live.max_concurrent_subagents, saved: result.saved_as_default, warned: !!result.warning});"#),
            ev_completed("save"),
        ]),
        sse_completed("done"),
    ]).await;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![text(
            "Save high effort and eight helpers as my defaults.",
        )]))
        .await?;
    let request = confirmation(&test).await;
    let path = test.home.path().join("config.toml");
    fs::write(&path, "[unfinished edit")?;
    respond(
        &test,
        request,
        json!({
            "scope": "save", "reasoning_effort": "high", "max_concurrent_subagents": 8,
        }),
    )
    .await?;
    wait_for_successful_turn(&test.codex).await;

    assert_eq!(fs::read_to_string(path)?, "[unfinished edit");
    assert_eq!(test.codex.thread_settings_snapshot().await, on_resume);
    let output = custom_tool_output_last_non_empty_text(&mock.requests()[1], "save").unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&output)?,
        json!({
            "effort": "high", "limit": 8, "saved": false, "warned": true
        })
    );
    // Changing the thread model ends the temporary effort.
    test.codex
        .update_thread_settings(ThreadSettingsOverrides {
            model: Some("gpt-5.5".into()),
            ..Default::default()
        })
        .await?;
    assert_eq!(
        test.codex.config_snapshot().await.reasoning_effort,
        Some(ReasoningEffort::Medium)
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_newer_chat_preference_invalidates_the_entire_proposal() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let (server, test) = settings_session().await?;
    let mock = mount_sse_sequence(&server, vec![
        sse(vec![
            ev_custom_tool_call("save", "exec", r#"await tools.codex_settings__update({reasoning_effort: "high", max_concurrent_subagents: 8}).catch(e => text(String(e)));
const {reasoning_effort, max_concurrent_subagents, updatable} = await tools.codex_settings__list({});
text({reasoning_effort, max_concurrent_subagents, updatable});"#),
            ev_completed("save"),
        ]),
        sse_completed("done"),
        sse_completed("next-turn"),
    ]).await;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![text(
            "Use high and eight workers by default.",
        )]))
        .await?;
    let request = confirmation(&test).await;
    test.codex
        .update_thread_settings(ThreadSettingsOverrides {
            effort: Some(Some(ReasoningEffort::Low)),
            ..Default::default()
        })
        .await?;
    respond(
        &test,
        request,
        json!({
            "scope": "save", "reasoning_effort": "high", "max_concurrent_subagents": 8,
        }),
    )
    .await?;
    wait_for_successful_turn(&test.codex).await;
    test.submit_text_turn("Use my newer chat selection.")
        .await?;

    let requests = mock.requests();
    assert!(requests[1].body_contains_text("The chat settings changed"));
    let output = custom_tool_output_last_non_empty_text(&requests[1], "save").unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&output)?,
        json!({
            "reasoning_effort": "medium",
            "max_concurrent_subagents": 3,
            "updatable": ["max_concurrent_subagents"],
        })
    );
    assert_eq!(
        requests[2].inputs_of_type("configuration_update"),
        [effort_update(ReasoningEffort::Low)]
    );
    assert_eq!(
        fs::read_to_string(test.home.path().join("config.toml"))?,
        ORIGINAL
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn confirmation_cannot_overwrite_a_newer_client_setting() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let (server, test) = settings_session().await?;
    let mock = mount_sse_sequence(&server, vec![
        sse(vec![
            ev_custom_tool_call("change", "exec", r#"await tools.codex_settings__update({reasoning_effort: "high"}).catch(e => text(String(e)));
text((await tools.codex_settings__list({})).reasoning_effort);"#),
            ev_completed("change"),
        ]),
        sse_completed("done"),
    ]).await;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![text("Use high effort.")]))
        .await?;
    let request = confirmation(&test).await;
    apply_turn_settings(
        &test.codex,
        request.turn_id.as_deref().expect("active turn"),
        TurnSettingsUpdate {
            effort: Some(Some(ReasoningEffort::Low)),
            ..Default::default()
        },
    )
    .await?;
    respond(
        &test,
        request,
        json!({"scope": "save", "reasoning_effort": "high"}),
    )
    .await?;
    wait_for_successful_turn(&test.codex).await;
    assert_eq!(
        fs::read_to_string(test.home.path().join("config.toml"))?,
        ORIGINAL
    );
    let request = &mock.requests()[1];
    assert!(request.body_contains_text("Turn settings changed concurrently"));
    assert_eq!(
        custom_tool_output_last_non_empty_text(request, "change").as_deref(),
        Some("low")
    );
    Ok(())
}
