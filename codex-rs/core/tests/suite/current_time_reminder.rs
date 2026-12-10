use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicI64;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Result;
use anyhow::anyhow;
use chrono::DateTime;
use chrono::Utc;
use codex_config::test_support::CloudConfigBundleFixture;
use codex_core::SleepFuture;
use codex_core::TimeProvider;
use codex_core::TurnInputRequest;
use codex_core::config::CurrentTimeReminderConfig;
use codex_features::CurrentTimeReminderDeliveryMode;
use codex_features::CurrentTimeSource;
use codex_features::Feature;
use codex_model_provider_info::built_in_model_providers;
use codex_protocol::ThreadId;
use codex_protocol::models::PermissionProfile;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::Op;
use codex_protocol::user_input::UserInput;
use core_test_support::assert_regex_match;
use core_test_support::responses::ResponsesRequest;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_completed_with_tokens;
use core_test_support::responses::ev_custom_tool_call;
use core_test_support::responses::ev_function_call;
use core_test_support::responses::ev_function_call_with_namespace;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::mount_sse_once;
use core_test_support::responses::mount_sse_sequence;
use core_test_support::responses::sse;
use core_test_support::responses::start_mock_server;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use pretty_assertions::assert_eq;
use serde_json::json;
use test_case::test_case;

use super::code_mode::custom_tool_output_last_non_empty_text;

const FIRST_REMINDER: &str =
    "<current_time_reminder>It is 2026-06-17 17:34:15 UTC.</current_time_reminder>";
const EARLIER_REMINDER: &str =
    "<current_time_reminder>It is 2026-06-17 17:33:15 UTC.</current_time_reminder>";
const SECOND_REMINDER: &str =
    "<current_time_reminder>It is 2026-06-17 17:35:15 UTC.</current_time_reminder>";
const THIRD_REMINDER: &str =
    "<current_time_reminder>It is 2026-06-17 17:36:15 UTC.</current_time_reminder>";
const CLOCK_UNAVAILABLE: &str =
    "<current_time_unavailable>failed to read current time</current_time_unavailable>";
const FIRST_TIME_UNIX_SECONDS: i64 = 1_781_717_655;

#[derive(Clone, Copy)]
enum ClockSetup {
    Configured,
    Persistent,
    OrdinaryEffort,
    ModelTools,
    ExplicitlyDisabled,
    RequiredOff,
}

/// Each clock read advances one minute, including reads within a turn.
pub(super) fn test_codex_with_advancing_clock() -> core_test_support::test_codex::TestCodexBuilder {
    test_codex()
        .with_config(|config| {
            enable_current_time_reminder(config, /*interval*/ 0, CurrentTimeSource::External);
        })
        .with_external_time_provider(Arc::new(TestTimeProvider::default()))
}

/// Advance only on sleep, so extra reads cannot move a request across a deadline.
pub(super) fn with_sleep_clock(
    builder: core_test_support::test_codex::TestCodexBuilder,
) -> core_test_support::test_codex::TestCodexBuilder {
    builder
        .with_config(|config| {
            enable_current_time_reminder(config, /*interval*/ 60, CurrentTimeSource::External);
            config
                .current_time_reminder
                .as_mut()
                .expect("test clock")
                .sleep_tool = true;
        })
        .with_external_time_provider(Arc::new(TestTimeProvider {
            step_seconds: 0,
            ..Default::default()
        }))
}

pub(super) fn persistent_deadlines(request: &ResponsesRequest) -> Vec<String> {
    request
        .message_input_texts("developer")
        .into_iter()
        .filter_map(|text| {
            let (_, deadline) = text.split_once("Finish by ")?;
            Some(deadline.split_once(" UTC.")?.0.to_owned())
        })
        .collect()
}

/// Keep the environment date stable across turns without enabling time reminders.
pub(super) fn test_codex_with_fixed_clock() -> core_test_support::test_codex::TestCodexBuilder {
    test_codex()
        .with_config(|config| {
            config.current_time_reminder = Some(CurrentTimeReminderConfig {
                clock_source: CurrentTimeSource::External,
                ..Default::default()
            });
        })
        .with_external_time_provider(Arc::new(TestTimeProvider {
            step_seconds: 0,
            ..Default::default()
        }))
}

struct TestTimeProvider {
    step_seconds: i64,
    current_time: AtomicI64,
    sleep_seconds: AtomicU64,
    scripted_current_time: Option<Mutex<VecDeque<Result<i64, &'static str>>>>,
}

impl Default for TestTimeProvider {
    fn default() -> Self {
        Self {
            step_seconds: 60,
            current_time: AtomicI64::new(FIRST_TIME_UNIX_SECONDS),
            sleep_seconds: AtomicU64::new(0),
            scripted_current_time: None,
        }
    }
}

impl TimeProvider for TestTimeProvider {
    fn current_time(&self, _thread_id: ThreadId) -> anyhow::Result<chrono::DateTime<chrono::Utc>> {
        let timestamp = if let Some(script) = &self.scripted_current_time {
            script
                .lock()
                .expect("test clock script should not be poisoned")
                .pop_front()
                .expect("unexpected test clock read")
        } else {
            Ok(self
                .current_time
                .fetch_add(self.step_seconds, Ordering::Relaxed))
        };

        let timestamp = timestamp.map_err(anyhow::Error::msg)?;
        Ok(DateTime::<Utc>::from_timestamp(timestamp, 0).expect("test timestamp should be valid"))
    }

    fn sleep(&self, _thread_id: ThreadId, duration: Duration) -> SleepFuture<'_> {
        self.sleep_seconds
            .store(duration.as_secs(), Ordering::Relaxed);
        self.current_time.fetch_add(
            i64::try_from(duration.as_secs()).expect("test sleep fits in seconds"),
            Ordering::Relaxed,
        );
        Box::pin(async { Ok(()) })
    }
}

struct FailingTimeProvider;

impl TimeProvider for FailingTimeProvider {
    fn current_time(&self, _thread_id: ThreadId) -> anyhow::Result<chrono::DateTime<chrono::Utc>> {
        Err(anyhow!("test clock unavailable"))
    }

    fn sleep(&self, _thread_id: ThreadId, _duration: Duration) -> SleepFuture<'_> {
        Box::pin(async { Err(anyhow!("test clock unavailable")) })
    }
}

fn current_time_reminders(request: &ResponsesRequest) -> Vec<String> {
    request
        .message_input_texts("developer")
        .into_iter()
        .filter(|text| text.starts_with("<current_time_reminder>"))
        .collect()
}

fn enable_current_time_reminder(
    config: &mut codex_core::config::Config,
    interval: u64,
    clock_source: CurrentTimeSource,
) {
    config.include_environment_context = false;
    config
        .features
        .enable(Feature::CurrentTimeReminder)
        .expect("test config should allow current-time reminders");
    config.current_time_reminder = Some(CurrentTimeReminderConfig {
        reminder_interval_seconds: interval,
        clock_source,
        ..CurrentTimeReminderConfig::default()
    });
}

#[test_case(true, SECOND_REMINDER; "default")]
#[test_case(false, FIRST_REMINDER; "time_omitted")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn environment_context_time_follows_config(
    include_time: bool,
    expected_reminder: &str,
) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let responses = mount_sse_sequence(
        &server,
        vec![
            sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
            sse(vec![ev_response_created("resp-2"), ev_completed("resp-2")]),
            sse(vec![ev_response_created("resp-3"), ev_completed("resp-3")]),
        ],
    )
    .await;
    let time_provider = Arc::new(TestTimeProvider::default());
    let test = test_codex()
        .with_config(move |config| {
            enable_current_time_reminder(config, /*interval*/ 0, CurrentTimeSource::External);
            config.include_environment_context = true;
            config
                .features
                .enable(Feature::UtcEnvironmentDate)
                .expect("enable UTC environment date");
            if !include_time {
                config.include_environment_context_time = false;
            }
        })
        .with_external_time_provider(time_provider.clone())
        .build_with_auto_env(&server)
        .await?;

    test.submit_turn("first simulated day").await?;
    let next_day = DateTime::parse_from_rfc3339("2026-06-18T00:00:00Z")?.timestamp();
    time_provider
        .current_time
        .store(next_day, Ordering::Relaxed);
    test.submit_turn("second simulated day").await?;
    time_provider
        .current_time
        .store(next_day + 3_600, Ordering::Relaxed);
    test.submit_turn("same simulated day").await?;

    let requests = responses.requests();
    assert_eq!(requests.len(), 3);
    for pair in requests.windows(2) {
        let previous = pair[0].input();
        assert_eq!(&pair[1].input()[..previous.len()], previous.as_slice());
    }
    for (index, (request, timestamp)) in requests
        .iter()
        .zip([FIRST_TIME_UNIX_SECONDS, next_day, next_day + 3_600])
        .enumerate()
    {
        assert!(request.has_content_kinds(&["environments.environment_context"]));
        let text = request.message_input_texts("user").join("\n");
        assert_eq!(
            text.matches("<environment_context>").count(),
            if include_time { index.min(1) + 1 } else { 1 }
        );
        assert_eq!(text.contains("<current_date_utc"), include_time);
        assert_eq!(text.contains("<timezone"), include_time);
        if include_time {
            let current_date = DateTime::<Utc>::from_timestamp(timestamp, 0)
                .expect("test timestamp should be valid")
                .format("%Y-%m-%d")
                .to_string();
            assert!(text.contains(&format!(
                "<current_date_utc>{current_date}</current_date_utc>"
            )));
        }
    }
    assert_eq!(
        current_time_reminders(&requests[0]),
        vec![expected_reminder]
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn current_time_reminders_follow_time_interval_and_persist_in_history() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let tool_args = json!({
        "cmd": "echo current time",
        "yield_time_ms": 1_000,
    });
    let responses = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-1"),
                ev_function_call(
                    "current-time-tool-call",
                    "exec_command",
                    &serde_json::to_string(&tool_args)?,
                ),
                ev_completed("resp-1"),
            ]),
            sse(vec![
                ev_response_created("resp-2"),
                ev_assistant_message("msg-2", "done"),
                ev_completed("resp-2"),
            ]),
            sse(vec![ev_response_created("resp-3"), ev_completed("resp-3")]),
        ],
    )
    .await;
    let test = test_codex()
        .with_config(|config| {
            enable_current_time_reminder(config, /*interval*/ 120, CurrentTimeSource::External)
        })
        .with_external_time_provider(Arc::new(TestTimeProvider::default()))
        .build(&server)
        .await?;

    test.submit_turn_with_permission_profile("first turn", PermissionProfile::Disabled)
        .await?;
    test.submit_turn("second turn").await?;

    let requests = responses.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(current_time_reminders(&requests[0]), vec![FIRST_REMINDER]);
    assert_eq!(current_time_reminders(&requests[1]), vec![FIRST_REMINDER]);
    assert_eq!(
        current_time_reminders(&requests[2]),
        vec![FIRST_REMINDER, THIRD_REMINDER]
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zero_current_time_reminder_interval_delivers_when_time_moves_backward() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let responses = mount_sse_sequence(
        &server,
        vec![
            sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
            sse(vec![ev_response_created("resp-2"), ev_completed("resp-2")]),
        ],
    )
    .await;
    let time_provider = Arc::new(TestTimeProvider::default());
    let test = test_codex()
        .with_config(|config| {
            enable_current_time_reminder(config, /*interval*/ 0, CurrentTimeSource::External)
        })
        .with_external_time_provider(time_provider.clone())
        .build(&server)
        .await?;

    test.submit_turn("first turn").await?;
    time_provider
        .current_time
        .store(FIRST_TIME_UNIX_SECONDS - 60, Ordering::Relaxed);
    test.submit_turn("second turn").await?;

    let requests = responses.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(current_time_reminders(&requests[0]), vec![FIRST_REMINDER]);
    assert_eq!(
        current_time_reminders(&requests[1]),
        vec![FIRST_REMINDER, EARLIER_REMINDER]
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn current_time_reminders_can_follow_only_user_or_tool_outputs() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let tool_args = json!({
        "cmd": "echo current time",
        "yield_time_ms": 1_000,
    });
    let mut continue_response = ev_completed("resp-2");
    // Ask for another inference without recording a new user message or tool output.
    continue_response["response"]["end_turn"] = json!(false);
    let responses = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-1"),
                ev_function_call(
                    "current-time-tool-call",
                    "exec_command",
                    &serde_json::to_string(&tool_args)?,
                ),
                ev_completed("resp-1"),
            ]),
            sse(vec![
                ev_response_created("resp-2"),
                ev_assistant_message("msg-2", "continue"),
                continue_response,
            ]),
            sse(vec![ev_response_created("resp-3"), ev_completed("resp-3")]),
        ],
    )
    .await;
    let test = test_codex()
        .with_config(|config| {
            enable_current_time_reminder(config, /*interval*/ 0, CurrentTimeSource::External);
            config
                .current_time_reminder
                .as_mut()
                .expect("current-time reminder should be configured")
                .delivery_mode = CurrentTimeReminderDeliveryMode::AfterUserOrToolOutput;
        })
        .with_external_time_provider(Arc::new(TestTimeProvider::default()))
        .build(&server)
        .await?;

    test.submit_turn_with_permission_profile("first turn", PermissionProfile::Disabled)
        .await?;

    let requests = responses.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(current_time_reminders(&requests[0]), vec![FIRST_REMINDER]);
    assert_eq!(
        current_time_reminders(&requests[1]),
        vec![FIRST_REMINDER, SECOND_REMINDER]
    );
    assert_eq!(
        current_time_reminders(&requests[2]),
        vec![FIRST_REMINDER, SECOND_REMINDER]
    );
    Ok(())
}

#[test_case(ClockSetup::Configured; "configured")]
#[test_case(ClockSetup::Persistent; "persistent")]
#[test_case(ClockSetup::OrdinaryEffort; "ordinary_effort")]
#[test_case(ClockSetup::ModelTools; "model_tools_without_reminders")]
#[test_case(ClockSetup::ExplicitlyDisabled; "explicitly_disabled")]
#[test_case(ClockSetup::RequiredOff; "required_off")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn system_time_source_adds_current_time_reminder(clock_setup: ClockSetup) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let responses = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
    )
    .await;
    let mut builder = test_codex()
        .with_model_info_override("gpt-5.5", move |model_info| {
            if matches!(clock_setup, ClockSetup::Configured | ClockSetup::ModelTools) {
                model_info
                    .experimental_supported_tools
                    .push("clock".to_string());
            }
        })
        .with_pre_build_hook(move |home| {
            let config = match clock_setup {
                ClockSetup::Configured => Some("[features]\ncurrent_time_reminder = true\n"),
                ClockSetup::ModelTools | ClockSetup::ExplicitlyDisabled => {
                    Some("[features]\ncurrent_time_reminder = false\n")
                }
                ClockSetup::Persistent | ClockSetup::OrdinaryEffort | ClockSetup::RequiredOff => {
                    None
                }
            };
            if let Some(config) = config {
                std::fs::write(home.join("config.toml"), config)
                    .expect("clock configuration should be written");
            }
        })
        .with_config(move |config| {
            config.include_environment_context = false;
            config.model_reasoning_effort = Some(match clock_setup {
                ClockSetup::OrdinaryEffort | ClockSetup::ModelTools => ReasoningEffort::High,
                ClockSetup::Configured
                | ClockSetup::Persistent
                | ClockSetup::ExplicitlyDisabled
                | ClockSetup::RequiredOff => ReasoningEffort::Persistent,
            });
        });
    if matches!(clock_setup, ClockSetup::RequiredOff) {
        builder = builder.with_cloud_config_bundle(
            CloudConfigBundleFixture::loader_with_enterprise_requirement(
                "[features]\ncurrent_time_reminder = false\n",
            ),
        );
    }
    let test = builder.build_with_auto_env(&server).await?;

    test.submit_text_turn("what time is it?").await?;

    let request = responses.single_request();
    assert_eq!(
        ["curr_time", "sleep"].map(|name| request.tool_by_name("clock", name).is_some()),
        match clock_setup {
            ClockSetup::Configured => [true, false],
            ClockSetup::Persistent | ClockSetup::ModelTools => [true, true],
            ClockSetup::OrdinaryEffort
            | ClockSetup::ExplicitlyDisabled
            | ClockSetup::RequiredOff => [false, false],
        }
    );
    if matches!(
        clock_setup,
        ClockSetup::OrdinaryEffort
            | ClockSetup::ModelTools
            | ClockSetup::ExplicitlyDisabled
            | ClockSetup::RequiredOff
    ) {
        assert!(current_time_reminders(&request).is_empty());
        return Ok(());
    }
    assert!(request.has_content_kinds(&["current_time.reminder"]));
    let reminders = current_time_reminders(&request);
    assert_eq!(reminders.len(), 1);
    assert_regex_match(
        r"^<current_time_reminder>It is \d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2} UTC\.</current_time_reminder>$",
        &reminders[0],
    );

    Ok(())
}

#[test_case(ReasoningEffort::High, true; "model_enabled")]
#[test_case(ReasoningEffort::High, false; "model_disabled")]
#[test_case(ReasoningEffort::Persistent, true; "persistent_enabled")]
#[test_case(ReasoningEffort::Persistent, false; "persistent_disabled")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn client_feature_map_can_disable_sleep_tool(
    reasoning_effort: ReasoningEffort,
    sleep_tool_enabled: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let reminders_enabled = reasoning_effort == ReasoningEffort::Persistent;

    let server = start_mock_server().await;
    let responses = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
    )
    .await;
    let test = test_codex()
        .with_model_info_override("gpt-5.5", |model_info| {
            model_info
                .experimental_supported_tools
                .push("clock".to_string());
        })
        .with_config(move |config| {
            config.model_reasoning_effort = Some(reasoning_effort);
            let mut features = config.features.get().clone();
            features.apply_map(&BTreeMap::from([(
                "sleep_tool".to_string(),
                sleep_tool_enabled,
            )]));
            config
                .features
                .set(features)
                .expect("test features should be allowed");
        })
        .build_with_auto_env(&server)
        .await?;

    test.submit_text_turn("what time is it?").await?;

    let request = responses.single_request();
    assert_eq!(
        ["curr_time", "sleep"].map(|name| request.tool_by_name("clock", name).is_some()),
        [true, sleep_tool_enabled]
    );
    assert_eq!(
        current_time_reminders(&request).is_empty(),
        !reminders_enabled
    );
    Ok(())
}

#[test_case("[features]\nsleep_tool = true", Some(true), [true, true]; "boolean_enabled")]
#[test_case("[features]\nsleep_tool = false", Some(true), [true, false]; "boolean_disabled")]
#[test_case("[features.sleep_tool]\nmode = 'always_on'", None, [false, true]; "always_on_without_model_clock")]
#[test_case("[features.sleep_tool]\nenabled = false\nmode = 'always_on'", Some(true), [true, false]; "disabled_overrides_always_on")]
#[test_case("[features.sleep_tool]\nmode = 'model_driven'", None, [false, false]; "model_driven_without_model_clock")]
#[test_case("[features.sleep_tool]\nmode = 'model_driven'", Some(false), [true, false]; "model_driven_preserves_legacy_disable")]
#[test_case("[features.sleep_tool]\nmode = 'always_on'", Some(false), [true, true]; "always_on_overrides_legacy_disable")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sleep_tool_configuration_controls_registration(
    sleep_config: &str,
    legacy_sleep_tool: Option<bool>,
    expected_tools: [bool; 2],
) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let responses = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
    )
    .await;
    let mut config_toml = sleep_config.to_string();
    if let Some(sleep_tool) = legacy_sleep_tool {
        config_toml.push_str(&format!(
            "\n[features.current_time_reminder]\nenabled = true\nsleep_tool = {sleep_tool}\n"
        ));
    }
    let test = test_codex()
        .with_model_info_override("gpt-5.5", |model_info| {
            model_info
                .experimental_supported_tools
                .retain(|tool| tool != "clock");
        })
        .with_pre_build_hook(move |home| {
            std::fs::write(home.join("config.toml"), config_toml)
                .expect("sleep tool configuration should be written");
        })
        .with_config(|config| {
            config.model_reasoning_effort = Some(ReasoningEffort::High);
        })
        .build_with_auto_env(&server)
        .await?;

    test.submit_text_turn("check the available clock tools")
        .await?;

    let request = responses.single_request();
    assert_eq!(
        ["curr_time", "sleep"].map(|name| request.tool_by_name("clock", name).is_some()),
        expected_tools
    );
    assert_eq!(
        current_time_reminders(&request).is_empty(),
        legacy_sleep_tool.is_none()
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn current_time_reminder_is_refreshed_after_compaction() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let responses = mount_sse_sequence(
        &server,
        vec![
            sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
            sse(vec![
                ev_response_created("resp-compact"),
                ev_assistant_message("msg-compact", "compact summary"),
                ev_completed("resp-compact"),
            ]),
            sse(vec![ev_response_created("resp-2"), ev_completed("resp-2")]),
        ],
    )
    .await;
    let mut model_provider = built_in_model_providers(/*openai_base_url*/ None)["openai"].clone();
    model_provider.name = "OpenAI-compatible test provider".to_string();
    model_provider.base_url = Some(format!("{}/v1", server.uri()));
    model_provider.supports_websockets = false;
    let test = test_codex()
        .with_config(move |config| {
            config.model_provider = model_provider;
            enable_current_time_reminder(
                config,
                /*interval*/ 3_000,
                CurrentTimeSource::External,
            );
            config
                .current_time_reminder
                .as_mut()
                .expect("current-time reminder should be configured")
                .delivery_mode = CurrentTimeReminderDeliveryMode::AfterUserOrToolOutput;
        })
        .with_external_time_provider(Arc::new(TestTimeProvider::default()))
        .build(&server)
        .await?;

    test.submit_turn("before compact").await?;
    test.codex.submit(Op::Compact).await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    test.submit_turn("after compact").await?;

    let requests = responses.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        current_time_reminders(&requests[2]),
        vec![SECOND_REMINDER],
        "a new context window should force a fresh reminder before the next model request"
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn time_provider_failure_stops_before_inference() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let responses = mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("unused-response"),
            ev_completed("unused-response"),
        ]),
    )
    .await;
    let test = test_codex()
        .with_config(|config| {
            enable_current_time_reminder(config, /*interval*/ 1, CurrentTimeSource::External);
            config.include_environment_context = true;
        })
        .with_external_time_provider(Arc::new(FailingTimeProvider))
        .build_with_auto_env(&server)
        .await?;

    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "fail before inference".into(),
            text_elements: Vec::new(),
        }]))
        .await?;

    let EventMsg::Error(error) =
        wait_for_event(&test.codex, |event| matches!(event, EventMsg::Error(_))).await
    else {
        unreachable!();
    };
    assert_eq!(
        error.message,
        "Fatal error: failed to read current time: test clock unavailable"
    );
    assert_eq!(error.codex_error_info, Some(CodexErrorInfo::Other));

    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    assert!(responses.requests().is_empty());

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn opted_in_clock_failures_reach_the_model_without_aborting() -> Result<()> {
    skip_if_no_network!(Ok(()));

    const CALL_ID: &str = "failed-current-time";
    let server = start_mock_server().await;
    let responses = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-1"),
                ev_function_call_with_namespace(CALL_ID, "clock", "curr_time", "{}"),
                ev_completed_with_tokens("resp-1", /*total_tokens*/ 80),
            ]),
            sse(vec![
                ev_response_created("resp-2"),
                ev_function_call_with_namespace("clock-before-compact", "clock", "curr_time", "{}"),
                ev_completed_with_tokens("resp-2", /*total_tokens*/ 500),
            ]),
            sse(vec![
                ev_response_created("resp-compact"),
                ev_assistant_message("msg-compact", "compact summary"),
                ev_completed("resp-compact"),
            ]),
            sse(vec![
                ev_response_created("resp-3"),
                ev_completed_with_tokens("resp-3", /*total_tokens*/ 80),
            ]),
        ],
    )
    .await;
    let mut model_provider = built_in_model_providers(/*openai_base_url*/ None)["openai"].clone();
    model_provider.name = "OpenAI-compatible test provider".to_string();
    model_provider.base_url = Some(format!("{}/v1", server.uri()));
    model_provider.supports_websockets = false;
    let test = test_codex()
        .with_config(move |config| {
            config.model_provider = model_provider;
            config.model_auto_compact_token_limit = Some(200);
            enable_current_time_reminder(config, /*interval*/ 0, CurrentTimeSource::External);
            config.include_environment_context = true;
            config
                .features
                .enable(Feature::NonfatalClockReadErrors)
                .unwrap();
        })
        .with_external_time_provider(Arc::new(FailingTimeProvider))
        .build_with_auto_env(&server)
        .await?;

    test.submit_turn("continue in a new context window").await?;

    let requests = responses.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(
        requests[1].function_call_output_text(CALL_ID),
        Some("failed to read current time".to_string()),
    );
    for index in [0, 1, 3] {
        let request = &requests[index];
        let developer_messages = request.message_input_texts("developer");
        assert_eq!(
            developer_messages
                .iter()
                .map(|text| text.matches(CLOCK_UNAVAILABLE).count())
                .sum::<usize>(),
            1,
            "request {index} developer messages: {developer_messages:?}",
        );
        assert!(current_time_reminders(request).is_empty());
        assert!(
            !request
                .message_input_texts("user")
                .iter()
                .any(|text| text.contains("<current_date"))
        );
    }
    Ok(())
}

/// Consecutive failures share one notice, but a new outage after recovery is reported in the same turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn opted_in_clock_failures_are_reported_again_after_recovery() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let mut model_responses = Vec::new();
    for (response_id, message_id) in [
        ("resp-1", "msg-1"),
        ("resp-2", "msg-2"),
        ("resp-3", "msg-3"),
    ] {
        let mut completion = ev_completed(response_id);
        completion["response"]["end_turn"] = json!(false);
        model_responses.push(sse(vec![
            ev_response_created(response_id),
            ev_assistant_message(message_id, "continue"),
            completion,
        ]));
    }
    model_responses.push(sse(vec![
        ev_response_created("resp-4"),
        ev_completed("resp-4"),
    ]));
    let responses = mount_sse_sequence(&server, model_responses).await;
    let clock = TestTimeProvider {
        scripted_current_time: Some(Mutex::new(VecDeque::from([
            Err("test clock unavailable"),
            Err("test clock unavailable"),
            Ok(FIRST_TIME_UNIX_SECONDS),
            Err("test clock unavailable"),
        ]))),
        ..TestTimeProvider::default()
    };
    let test = test_codex()
        .with_config(|config| {
            enable_current_time_reminder(config, /*interval*/ 0, CurrentTimeSource::External);
            config
                .features
                .enable(Feature::NonfatalClockReadErrors)
                .unwrap();
        })
        .with_external_time_provider(Arc::new(clock))
        .build_with_auto_env(&server)
        .await?;

    test.submit_turn("keep going while the clock changes")
        .await?;

    let clock_messages = responses
        .requests()
        .iter()
        .map(|request| {
            request
                .message_input_texts("developer")
                .into_iter()
                .filter(|text| {
                    text == CLOCK_UNAVAILABLE || text.starts_with("<current_time_reminder>")
                })
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    assert_eq!(
        clock_messages,
        vec![
            vec![CLOCK_UNAVAILABLE],
            vec![CLOCK_UNAVAILABLE],
            vec![CLOCK_UNAVAILABLE, FIRST_REMINDER],
            vec![CLOCK_UNAVAILABLE, FIRST_REMINDER, CLOCK_UNAVAILABLE],
        ]
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn current_time_tool_returns_the_latest_time() -> Result<()> {
    skip_if_no_network!(Ok(()));

    const CALL_ID: &str = "current-time";

    let server = start_mock_server().await;
    let responses = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-1"),
                ev_function_call_with_namespace(CALL_ID, "clock", "curr_time", "{}"),
                ev_completed("resp-1"),
            ]),
            sse(vec![ev_response_created("resp-2"), ev_completed("resp-2")]),
        ],
    )
    .await;
    let test = test_codex()
        .with_config(|config| {
            enable_current_time_reminder(
                config,
                /*interval*/ 3_000,
                CurrentTimeSource::External,
            )
        })
        .with_external_time_provider(Arc::new(TestTimeProvider::default()))
        .build(&server)
        .await?;

    test.submit_turn("check the current time").await?;

    let requests = responses.requests();
    assert!(
        requests[0].tool_by_name("clock", "curr_time").is_some(),
        "clock.curr_time should be exposed when current-time reminders are enabled"
    );
    assert_eq!(
        requests[1].function_call_output_text(CALL_ID),
        Some("It is 2026-06-17 17:35:15 UTC.".to_string())
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn current_time_tool_is_discoverable_in_code_mode() -> Result<()> {
    skip_if_no_network!(Ok(()));

    const CALL_ID: &str = "current-time";
    let server = start_mock_server().await;
    let responses = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-1"),
                ev_custom_tool_call(
                    CALL_ID,
                    "exec",
                    r#"
const clock = ALL_TOOLS.find(({name}) => name === "clock__curr_time");
text((await tools[clock.name]({})).current_time);
"#,
                ),
                ev_completed("resp-1"),
            ]),
            sse(vec![ev_response_created("resp-2"), ev_completed("resp-2")]),
        ],
    )
    .await;
    let test = test_codex_with_fixed_clock()
        .with_model("gpt-5.4")
        .with_config(|config| {
            enable_current_time_reminder(
                config,
                /*interval*/ 3_000,
                CurrentTimeSource::External,
            );
            config
                .features
                .enable(Feature::CodeModeOnly)
                .expect("enable Code Mode Only");
            config
                .features
                .enable(Feature::DeferCurrentTimeTool)
                .expect("defer the current-time tool");
        })
        .build_with_auto_env(&server)
        .await?;

    test.submit_turn("check the current time").await?;

    let requests = responses.requests();
    assert!(!requests[0].body_contains_text("clock__curr_time"));
    assert_eq!(
        custom_tool_output_last_non_empty_text(&requests[1], CALL_ID).as_deref(),
        Some("2026-06-17 17:34:15 UTC")
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sleep_tool_uses_configured_time_provider() -> Result<()> {
    skip_if_no_network!(Ok(()));

    const CALL_ID: &str = "sleep";
    const DURATION_MS: u64 = 12 * 60 * 60 * 1000;

    let server = start_mock_server().await;
    let responses = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-1"),
                ev_function_call_with_namespace(
                    CALL_ID,
                    "clock",
                    "sleep",
                    &json!({ "duration_ms": DURATION_MS }).to_string(),
                ),
                ev_completed("resp-1"),
            ]),
            sse(vec![
                ev_response_created("resp-2"),
                ev_assistant_message("msg-2", "done"),
                ev_completed("resp-2"),
            ]),
        ],
    )
    .await;
    let time_provider = Arc::new(TestTimeProvider::default());
    let test = test_codex()
        .with_config(|config| {
            enable_current_time_reminder(
                config,
                /*interval*/ 3_000,
                CurrentTimeSource::External,
            );
            config
                .current_time_reminder
                .as_mut()
                .expect("current-time reminder config should be present")
                .sleep_tool = true;
        })
        .with_external_time_provider(time_provider.clone())
        .build(&server)
        .await?;

    test.submit_turn("sleep").await?;

    assert_eq!(
        time_provider.sleep_seconds.load(Ordering::Relaxed),
        DURATION_MS / 1_000
    );
    let requests = responses.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[1]
            .function_call_output_text(CALL_ID)
            .is_some_and(|output| output.ends_with("Sleep completed."))
    );

    Ok(())
}
