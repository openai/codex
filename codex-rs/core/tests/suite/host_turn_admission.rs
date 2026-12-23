//! Host capacity is acquired by the ordinary task startup path, including on a root.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use crate::suite::agent_control::HostRuntime;
use anyhow::Context;
use anyhow::Result;
use assert_matches::assert_matches;
use codex_core::AgentExecutionGuard;
use codex_core::AgentRef;
use codex_core::AgentRuntimeOwnership;
use codex_core::AgentSessionReader;
use codex_core::AgentTurnAdmission;
use codex_core::AgentTurnAdmissionRequest;
use codex_core::CodexThread;
use codex_core::InheritedSessionId;
use codex_core::SteerSubmission;
use codex_core::SuspendTurnOutcome;
use codex_core::TurnAdmissionState;
use codex_core::TurnInput;
use codex_core::TurnInputRequest;
use codex_core::TurnInputSubmission;
use codex_extension_api::ExtensionData;
use codex_extension_api::ExtensionRegistryBuilder;
use codex_extension_api::TurnLifecycleContributor;
use codex_extension_api::TurnStartInput;
use codex_extension_api::TurnStartPhase;
use codex_features::Feature;
use codex_history::RolloutItem;
use codex_protocol::AgentPath;
use codex_protocol::ResponseItemId;
use codex_protocol::dynamic_tools::DynamicToolFunctionSpec;
use codex_protocol::dynamic_tools::DynamicToolResponse;
use codex_protocol::dynamic_tools::DynamicToolSpec;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::items::TurnItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::models::input_text;
use codex_protocol::protocol::AdditionalContextEntry;
use codex_protocol::protocol::AdditionalContextKind;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::InterAgentCommunication;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::ReviewRequest;
use codex_protocol::protocol::ReviewTarget;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::protocol::ThreadSource;
use codex_protocol::user_input::UserInput;
use codex_thread_store::LoadThreadHistoryParams;
use core_test_support::ThreadIdle;
use core_test_support::context_snapshot;
use core_test_support::context_snapshot::ContextSnapshotOptions;
use core_test_support::hooks::trust_discovered_hooks;
use core_test_support::responses;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex::TestCodex;
use core_test_support::test_codex::TestCodexBuilder;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use core_test_support::wait_for_successful_turn;
use futures::future::BoxFuture;
use pretty_assertions::assert_eq;
use serde_json::json;
use test_case::test_case;
use tokio::sync::Notify;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use wiremock::MockServer;

type Decision = oneshot::Sender<CodexResult<AgentExecutionGuard>>;
type Attempt = (AgentTurnAdmissionRequest, Decision);
pub(in crate::suite) struct HostAdmission(pub(in crate::suite) mpsc::UnboundedSender<Attempt>);

fn with_idle_notifications(builder: TestCodexBuilder) -> TestCodexBuilder {
    let mut extensions = ExtensionRegistryBuilder::<codex_core::config::Config>::new();
    extensions.thread_lifecycle_contributor(Arc::new(ThreadIdle));
    builder.with_extensions(Arc::new(extensions.build()))
}

async fn wait_for_idle(test: &TestCodex) {
    loop {
        ThreadIdle::wait(&test.codex).await;
        if test.codex.turn_admission_state().await == TurnAdmissionState::Idle {
            return;
        }
    }
}

fn hold_tool() -> DynamicToolSpec {
    DynamicToolSpec::Function(DynamicToolFunctionSpec {
        name: "hold_turn".into(),
        description: "Wait for the test to release this turn.".into(),
        input_schema: json!({"type": "object", "properties": {}}),
        output_schema: None,
        defer_loading: false,
    })
}

impl AgentTurnAdmission for HostAdmission {
    fn admit_turn(
        &self,
        request: AgentTurnAdmissionRequest,
    ) -> BoxFuture<'_, CodexResult<AgentExecutionGuard>> {
        Box::pin(async move {
            let (reply, decision) = oneshot::channel();
            self.0.send((request, reply)).expect("admission receiver");
            decision.await.expect("host decision")
        })
    }
}

#[derive(Default)]
struct PendingRosterRead {
    turn_start_entered: Notify,
    roster_read_entered: Notify,
    release: CancellationToken,
}

impl TurnLifecycleContributor for PendingRosterRead {
    fn turn_start_phase(&self, _: &ExtensionData) -> TurnStartPhase {
        TurnStartPhase::RegularTaskStart
    }

    fn on_turn_start<'a>(&'a self, input: TurnStartInput<'a>) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let thread = input
                .thread_store
                .get::<std::sync::Weak<CodexThread>>()
                .expect("hosted thread")
                .upgrade()
                .expect("running thread");
            // Finish this poll after suspension detaches the task, so startup reaches
            // the initial input handoff instead of taking the early cancellation path.
            tokio::task::block_in_place(|| {
                self.turn_start_entered.notify_one();
                let detached = async {
                    while thread.has_active_turn().await {
                        tokio::task::yield_now().await;
                    }
                };
                tokio::runtime::Handle::current()
                    .block_on(tokio::time::timeout(Duration::from_secs(10), detached))
                    .expect("suspension must detach the active task");
            });
        })
    }
}

impl AgentSessionReader for PendingRosterRead {
    fn root(&self) -> BoxFuture<'_, CodexResult<AgentRef>> {
        unreachable!("roster rendering reads children")
    }

    fn parent(&self) -> BoxFuture<'_, CodexResult<Option<AgentRef>>> {
        unreachable!("roster rendering reads children")
    }

    fn children(&self) -> BoxFuture<'_, CodexResult<Vec<AgentRef>>> {
        Box::pin(async {
            self.roster_read_entered.notify_one();
            self.release.cancelled().await;
            Ok(Vec::new())
        })
    }
}

async fn root_with_admission(
    server: &MockServer,
    mut builder: TestCodexBuilder,
    session_reader: Option<Arc<dyn AgentSessionReader>>,
) -> Result<(TestCodex, mpsc::UnboundedReceiver<Attempt>)> {
    install_host_admission(builder.build_with_auto_env(server).await?, session_reader).await
}

async fn install_host_admission(
    mut test: TestCodex,
    session_reader: Option<Arc<dyn AgentSessionReader>>,
) -> Result<(TestCodex, mpsc::UnboundedReceiver<Attempt>)> {
    let mut options = test.start_thread_options().await;
    let (attempts, requests) = mpsc::unbounded_channel();
    let admission: Arc<dyn AgentTurnAdmission> = Arc::new(HostAdmission(attempts));
    options
        .thread_extension_init
        .insert(codex_core::AgentRuntimeOwnership::Host);
    options.thread_extension_init.insert(admission);
    if let Some(session_reader) = session_reader {
        options.thread_extension_init.insert(session_reader);
    }
    options.dynamic_tools = vec![hold_tool()];
    test.codex.shutdown_and_wait().await?;
    let root = test.thread_manager.start_thread(options).await?;
    test.codex = root.thread;
    test.session_configured = root.session_configured;
    Ok((test, requests))
}

async fn submit(thread: &CodexThread, text: &str) -> CodexResult<TurnInputSubmission> {
    thread
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: text.into(),
            text_elements: vec![],
        }]))
        .await
}

async fn start(
    test: &TestCodex,
    attempts: &mut mpsc::UnboundedReceiver<Attempt>,
    text: &str,
) -> Result<(String, Decision)> {
    let submitted =
        tokio::time::timeout(Duration::from_secs(10), submit(&test.codex, text)).await??;
    let TurnInputSubmission::Started { turn_id, .. } = submitted else {
        anyhow::bail!("expected a new turn, got {submitted:?}");
    };
    let (request, decision) = tokio::time::timeout(Duration::from_secs(10), attempts.recv())
        .await?
        .context("admission provider dropped")?;
    assert_eq!(request.thread_id, test.session_configured.thread_id);
    assert_eq!(request.turn_id, turn_id);
    Ok((turn_id, decision))
}

fn deny(decision: Decision) {
    let error = CodexErr::new(CodexErrorDetails::AgentLimitReached { max_threads: 1 });
    assert!(decision.send(Err(error)).is_ok());
}

fn is_terminal(event: &EventMsg) -> bool {
    matches!(event, EventMsg::TurnComplete(_) | EventMsg::TurnAborted(_))
}

fn assert_denied(event: &EventMsg, turn_id: &str) {
    assert!(
        matches!(event, EventMsg::TurnComplete(done) if done.turn_id == turn_id && done.error.is_some()),
        "expected failed turn {turn_id}, got {event:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn steered_audio_keeps_bytes_captured_while_admission_is_pending() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let mock = responses::mount_sse_sequence(
        &server,
        ["initial", "after-steer"]
            .map(|id| {
                responses::sse(vec![
                    responses::ev_response_created(id),
                    responses::ev_completed(id),
                ])
            })
            .to_vec(),
    )
    .await;
    let builder = test_codex().with_model_info_override("gpt-5.5", |model| {
        model
            .input_modalities
            .push(codex_protocol::openai_models::InputModality::Audio);
    });
    let (test, mut attempts) =
        root_with_admission(&server, builder, /*session_reader*/ None).await?;
    let (turn_id, decision) = start(&test, &mut attempts, "Listen to the attachment.").await?;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("clip.wav");
    std::fs::write(&path, b"audio")?;
    let submission = test
        .codex
        .steer_turn(
            TurnInputRequest::user_input(vec![UserInput::LocalAudio { path: path.clone() }]),
            turn_id.clone(),
        )
        .await?;
    assert_matches!(
        submission,
        SteerSubmission::Steered { turn_id: actual, user_item_uuid: Some(_) } if actual == turn_id
    );
    std::fs::remove_file(path)?;
    assert!(decision.send(Ok(AgentExecutionGuard::new(()))).is_ok());
    wait_for_successful_turn(&test.codex).await;
    let audio = mock.requests()[1]
        .input()
        .into_iter()
        .flat_map(|item| item["content"].as_array().cloned().unwrap_or_default())
        .filter(|part| part["type"] == "input_audio")
        .collect::<Vec<_>>();
    assert_eq!(
        audio,
        [json!({"type": "input_audio", "audio_url": "data:audio/wav;base64,YXVkaW8="})]
    );
    test.codex.shutdown_and_wait().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn root_denial_and_interruption_retain_input_and_grants_span_execution() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let builder = with_idle_notifications(test_codex());
    let (test, mut attempts) =
        root_with_admission(&server, builder, /*session_reader*/ None).await?;
    assert_eq!(
        test.codex.turn_admission_state().await,
        TurnAdmissionState::Idle
    );
    let (turn_id, decision) = start(&test, &mut attempts, "Denied initial prompt.").await?;
    assert_eq!(
        test.codex.turn_admission_state().await,
        TurnAdmissionState::Pending {
            turn_id: Some(turn_id.clone()),
        }
    );
    assert!(
        matches!(submit(&test.codex, "Steered while pending.").await?,
        TurnInputSubmission::Steered { turn_id: steered, .. } if steered == turn_id)
    );
    deny(decision);
    let mut recorded = Vec::new();
    wait_for_event(&test.codex, |event| {
        if let EventMsg::ItemCompleted(done) = event
            && let TurnItem::UserMessage(item) = &done.item
        {
            recorded.push(item.message());
        }
        matches!(event, EventMsg::Error(_))
    })
    .await;
    assert_eq!(
        recorded,
        ["Denied initial prompt.", "Steered while pending."]
    );

    // Retry on the first visible error, while the failed turn may still be finishing.
    let (retry_id, pending) = start(&test, &mut attempts, "Interrupted before admission.").await?;
    assert_eq!(
        test.codex.turn_admission_state().await,
        TurnAdmissionState::Pending {
            turn_id: Some(retry_id.clone()),
        }
    );
    assert_denied(&wait_for_event(&test.codex, is_terminal).await, &turn_id);
    test.codex.submit(Op::Interrupt).await?;
    let event = wait_for_event(&test.codex, is_terminal).await;
    assert!(
        matches!(&event, EventMsg::TurnAborted(done) if done.turn_id.as_ref() == Some(&retry_id)),
        "expected interrupted turn {retry_id}, got {event:?}"
    );
    assert!(pending.is_closed());
    assert_eq!(
        test.codex.turn_admission_state().await,
        TurnAdmissionState::Idle
    );

    responses::mount_function_call_agent_response(&server, "hold", "{}", "hold_turn").await;
    let (admitted_id, grant) = start(&test, &mut attempts, "Continue the work.").await?;
    let released = CancellationToken::new();
    assert!(
        grant
            .send(Ok(AgentExecutionGuard::new(released.clone().drop_guard())))
            .is_ok()
    );
    wait_for_event(
        &test.codex,
        |event| matches!(event, EventMsg::DynamicToolCallRequest(call) if call.call_id == "hold"),
    )
    .await;
    assert_eq!(
        test.codex.turn_admission_state().await,
        TurnAdmissionState::Admitted {
            turn_id: admitted_id,
        }
    );
    assert!(!released.is_cancelled());
    test.codex
        .submit(Op::DynamicToolResponse {
            id: "hold".into(),
            response: DynamicToolResponse {
                content_items: vec![],
                success: true,
            },
        })
        .await?;
    wait_for_successful_turn(&test.codex).await;
    assert!(released.is_cancelled());
    wait_for_idle(&test).await;
    insta::assert_snapshot!(
        "retained_input_after_admission",
        context_snapshot::format_request_history_snapshot(
            "The admitted turn receives input retained after denial and interruption, then completes its tool call.",
            &responses::received_responses_requests(&server).await,
            &ContextSnapshotOptions::default().rewrite_known_segments(),
        )
    );
    test.codex.shutdown_and_wait().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn controller_root_is_admitted_without_a_host_guard() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let mut builder = with_idle_notifications(
        test_codex().with_config(|config| config.allow_persistent_dynamic_tool_updates = true),
    );
    let test = builder.build_with_auto_env(&server).await?;
    test.codex.replace_dynamic_tools(vec![hold_tool()]).await?;
    assert_eq!(
        test.codex.turn_admission_state().await,
        TurnAdmissionState::Idle
    );
    responses::mount_function_call_agent_response(&server, "native-hold", "{}", "hold_turn").await;
    let TurnInputSubmission::Started { turn_id, .. } =
        submit(&test.codex, "Hold this turn.").await?
    else {
        anyhow::bail!("expected a new controller turn");
    };
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::DynamicToolCallRequest(call) if call.call_id == "native-hold")
    })
    .await;
    assert_eq!(
        test.codex.turn_admission_state().await,
        TurnAdmissionState::Admitted { turn_id }
    );
    test.codex
        .submit(Op::DynamicToolResponse {
            id: "native-hold".into(),
            response: DynamicToolResponse {
                content_items: vec![],
                success: true,
            },
        })
        .await?;
    wait_for_successful_turn(&test.codex).await;
    wait_for_idle(&test).await;
    test.codex.shutdown_and_wait().await?;
    Ok(())
}

const SUBMIT_HOOK_RAN: &str = "submit-hook-ran";

#[test_case(false, Op::Interrupt; "blocking submit hook")]
#[test_case(true, Op::Interrupt; "async submit hook")]
#[test_case(false, Op::Compact; "replacement with a blocking submit hook")]
#[test_case(true, Op::Compact; "replacement with an async submit hook")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settles_the_submit_hook_before_admission(asynchronous: bool, stop: Op) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let mut builder = test_codex()
        .with_pre_build_hook(move |home| {
            let command = format!(r#"echo {{}} > "{}""#, home.join(SUBMIT_HOOK_RAN).display());
            let hooks = json!({"hooks": {"UserPromptSubmit": [{"hooks": [
                {"type": "command", "command": command, "async": asynchronous}
            ]}]}});
            std::fs::write(home.join("hooks.json"), hooks.to_string())
                .expect("write UserPromptSubmit hook");
        })
        .with_config(trust_discovered_hooks)
        .with_config(|config| {
            config
                .features
                .enable(Feature::MultiAgentV2)
                .expect("enable multi-agent V2");
        });
    // The home hook runs on the app host and needs a working directory there.
    let (test, mut attempts) =
        install_host_admission(builder.build(&server).await?, /*session_reader*/ None).await?;
    let interrupted = "Interrupted before inspection.";
    let (turn_id, _pending) = start(&test, &mut attempts, interrupted).await?;
    let replace = matches!(stop, Op::Compact);
    let stop_id = test.codex.submit(stop).await?;
    let mut inspected = Vec::new();
    wait_for_event(&test.codex, |event| {
        if let EventMsg::HookStarted(start) = event {
            inspected.push(start.turn_id.clone());
        }
        matches!(event, EventMsg::TurnAborted(done) if done.turn_id.as_ref() == Some(&turn_id))
    })
    .await;
    if replace && !asynchronous {
        assert_eq!(inspected, [Some(turn_id)]);
    } else {
        assert!(inspected.is_empty(), "{inspected:?}");
    }
    if replace {
        // Async handlers don't emit HookStarted. Observe the hook itself
        // before submitting the follow-up that runs the same hook.
        core_test_support::fs_wait::wait_for_path_exists(
            test.codex_home_path().join(SUBMIT_HOOK_RAN),
            Duration::from_secs(10),
        )
        .await?;
        let (request, _pending_compaction) =
            tokio::time::timeout(Duration::from_secs(10), attempts.recv())
                .await
                .context("timed out waiting for compact admission")?
                .context("admission provider dropped")?;
        assert_eq!(request.turn_id, stop_id);
        test.codex.submit(Op::Interrupt).await?;
        wait_for_event(&test.codex, |event| {
            matches!(event, EventMsg::TurnAborted(done) if done.turn_id.as_ref() == Some(&stop_id))
        })
        .await;
    }

    let model = responses::mount_sse_once(
        &server,
        responses::sse(vec![responses::ev_completed("done")]),
    )
    .await;
    let (turn_id, grant) = start(&test, &mut attempts, "Continue.").await?;
    assert!(grant.send(Ok(AgentExecutionGuard::new(()))).is_ok());
    if !asynchronous {
        wait_for_event(&test.codex, |event| {
            matches!(event, EventMsg::HookStarted(start) if start.turn_id.as_ref() == Some(&turn_id))
        })
        .await;
    }
    wait_for_successful_turn(&test.codex).await;
    assert_eq!(
        test.codex.multi_agent_version(),
        Some(MultiAgentVersion::V2)
    );
    let input = model.single_request().message_input_texts("user");
    assert_eq!(input.iter().filter(|text| *text == "Continue.").count(), 1);
    assert_eq!(
        input.iter().filter(|text| *text == interrupted).count(),
        usize::from(replace)
    );
    assert!(
        input
            .iter()
            .any(|text| text.contains("<environment_context>"))
    );
    assert!(input.iter().all(|text| !text.contains("<subagents>")));
    test.codex.shutdown_and_wait().await?;
    Ok(())
}

#[test_case(false; "native")]
#[test_case(true; "hosted")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn followup_task_then_send_message_reaches_worker_in_order(hosted: bool) -> Result<()> {
    let server = responses::start_mock_server().await;
    let mock = responses::mount_sse_sequence(
        &server,
        vec![
            responses::sse(vec![
                responses::ev_response_created("work"),
                responses::ev_function_call("hold", "hold_turn", "{}"),
                responses::ev_completed("work"),
            ]),
            responses::sse_completed("done"),
        ],
    )
    .await;
    let test = test_codex()
        .with_model("gpt-5.4")
        .build_with_auto_env(&server)
        .await?;
    let worker = AgentPath::try_from("/root/worker").expect("valid path");
    let mut options = test.start_thread_options().await;
    options.config.features.enable(Feature::MultiAgentV2)?;
    options.config.multi_agent_v2.disable_native_tools = hosted;
    options.thread_source = Some(ThreadSource::Subagent);
    options.session_source = Some(if hosted {
        options
            .thread_extension_init
            .insert(AgentRuntimeOwnership::Host);
        options
            .thread_extension_init
            .insert(Arc::new(HostRuntime) as Arc<dyn AgentTurnAdmission>);
        options
            .thread_extension_init
            .insert(InheritedSessionId(test.session_configured.session_id));
        SessionSource::Custom("host".into())
    } else {
        SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
            parent_thread_id: test.session_configured.thread_id,
            depth: 1,
            agent_path: Some(worker.clone()),
            agent_nickname: None,
            agent_role: None,
        })
    });
    options.dynamic_tools = vec![hold_tool()];
    let child = test.thread_manager.start_thread(options).await?.thread;
    submit(&child, "Work").await?;
    wait_for_event(
        &child,
        |event| matches!(event, EventMsg::DynamicToolCallRequest(call) if call.call_id == "hold"),
    )
    .await;

    // Native delivery sends both through the mailbox. Hosts submit followup_task as
    // typed turn input and inject send_message as an already formatted Responses item.
    let task = InterAgentCommunication::new(
        AgentPath::root(),
        worker.clone(),
        vec![],
        "Check main".into(),
        /*trigger_turn*/ true,
    );
    assert_eq!(
        child
            .start_or_steer_turn(TurnInputRequest::new(TurnInput::InterAgentCommunication(
                task
            )))
            .await?,
        TurnInputSubmission::Accepted
    );
    let mut correction = InterAgentCommunication::new(
        AgentPath::root(),
        worker,
        vec![],
        "Message Type: MESSAGE\nTask name: /root/worker\nSender: /root\nPayload:\nUse release instead".into(),
        /*trigger_turn*/ false,
    );
    correction.id = Some(ResponseItemId::with_suffix("amsg", "correction"));
    child
        .inject_response_items(vec![correction.to_model_input_item()])
        .await?;
    if hosted {
        // A retry while the follow-up is still queued must not repeat its correction.
        child
            .inject_response_items(vec![correction.to_model_input_item()])
            .await?;
    }
    child
        .submit(Op::DynamicToolResponse {
            id: "hold".into(),
            response: DynamicToolResponse {
                content_items: vec![],
                success: true,
            },
        })
        .await?;
    wait_for_successful_turn(&child).await;
    child.shutdown_and_wait().await?;
    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    let mail = requests[1].inputs_of_type("agent_message");
    let order: Vec<_> = mail
        .iter()
        .map(|item| {
            item["content"][0]["text"]
                .as_str()
                .expect("plaintext agent message")
        })
        .collect();
    assert_eq!(
        order,
        [
            "Message Type: NEW_TASK\nTask name: /root/worker\nSender: /root\nPayload:\nCheck main",
            correction.content.as_str(),
        ]
    );
    assert_eq!(mail[1]["id"], "amsg_correction");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_correction_survives_worker_shutdown_and_resume() -> Result<()> {
    let server = responses::start_mock_server().await;
    let model = responses::mount_sse_sequence(
        &server,
        vec![
            responses::sse(vec![
                responses::ev_response_created("work"),
                responses::ev_function_call("hold", "hold_turn", "{}"),
                responses::ev_completed("work"),
            ]),
            responses::sse_completed("continued"),
        ],
    )
    .await;
    let test = test_codex()
        .with_model("gpt-5.4")
        .build_with_auto_env(&server)
        .await?;
    let worker_options = async || {
        let mut options = test.start_thread_options().await;
        options
            .config
            .features
            .enable(Feature::MultiAgentV2)
            .expect("enable multi-agent");
        options.config.multi_agent_v2.disable_native_tools = true;
        options.thread_source = Some(ThreadSource::Subagent);
        options.session_source = Some(SessionSource::Custom("host".into()));
        options
            .thread_extension_init
            .insert(AgentRuntimeOwnership::Host);
        options
            .thread_extension_init
            .insert(Arc::new(HostRuntime) as Arc<dyn AgentTurnAdmission>);
        options.dynamic_tools = vec![hold_tool()];
        options
    };
    let mut options = worker_options().await;
    options
        .thread_extension_init
        .insert(InheritedSessionId(test.session_configured.session_id));
    let worker = test.thread_manager.start_thread(options).await?;
    let task = |text: &str| {
        TurnInputRequest::new(TurnInput::InterAgentCommunication(
            InterAgentCommunication::new(
                AgentPath::root(),
                AgentPath::try_from("/root/worker").expect("worker path"),
                vec![],
                text.to_owned(),
                /*trigger_turn*/ true,
            ),
        ))
    };
    worker.thread.start_or_steer_turn(task("Work")).await?;
    wait_for_event(
        &worker.thread,
        |event| matches!(event, EventMsg::DynamicToolCallRequest(call) if call.call_id == "hold"),
    )
    .await;
    assert_eq!(
        worker
            .thread
            .start_or_steer_turn(task("Check main"))
            .await?,
        TurnInputSubmission::Accepted
    );
    let correction = json!({
        "type": "agent_message", "id": "amsg_correction", "author": "/root", "recipient": "/root/worker",
        "content": [{"type": "input_text", "text": "Use release instead"}]
    });
    worker
        .thread
        .inject_response_items(vec![serde_json::from_value(correction.clone())?])
        .await?;
    // Stop before the tool can return, then load the worker from durable history.
    worker.thread.shutdown_and_wait().await?;
    let path = worker.thread.rollout_path().expect("worker rollout");
    test.thread_manager.remove_thread(&worker.thread_id).await;
    let mut options = worker_options().await;
    options.initial_history = codex_rollout::RolloutRecorder::get_rollout_history(&path).await?;
    let resumed = test.thread_manager.start_thread(options).await?.thread;
    resumed.start_or_steer_turn(task("Continue")).await?;
    wait_for_successful_turn(&resumed).await;
    resumed.shutdown_and_wait().await?;
    let corrections: Vec<_> = model.requests()[1]
        .inputs_of_type("agent_message")
        .into_iter()
        .filter(|item| item["id"] == "amsg_correction")
        .map(responses::strip_metadata_from_json)
        .collect();
    assert_eq!(corrections, [correction]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn injected_child_final_survives_parent_interrupt() -> Result<()> {
    let server = responses::start_mock_server().await;
    let sampling = Arc::new(Notify::new());
    let sampled = Arc::clone(&sampling);
    let model = responses::mount_response_handler(&server, move |request| {
        let response = responses::sse_response(responses::sse_completed("done"));
        if request
            .message_input_texts("user")
            .iter()
            .any(|text| text == "Continue work.")
        {
            response
        } else {
            sampled.notify_one();
            response.set_delay(Duration::from_secs(60))
        }
    })
    .await;
    let builder = test_codex().with_config(|config| {
        config
            .features
            .disable(Feature::InstantInterrupt)
            .expect("keep mail queued during sampling");
        // Mail must be durable even when no interruption marker is written.
        config.agent_interrupt_message_enabled = false;
    });
    let (test, mut attempts) =
        root_with_admission(&server, builder, /*session_reader*/ None).await?;
    let (_, grant) = start(&test, &mut attempts, "Start work.").await?;
    assert!(grant.send(Ok(AgentExecutionGuard::new(()))).is_ok());
    sampling.notified().await;
    let message: ResponseItem = serde_json::from_value(json!({
        "type": "agent_message", "id": "agent_child-final", "author": "/root/worker", "recipient": "/root",
        "content": [{"type": "input_text", "text": "Message Type: FINAL_ANSWER\nTask name: /root\nSender: /root/worker\nPayload:\nThe worker finished."}]
    }))?;
    // Injection has acknowledged the final, but the blocked sample has not consumed it.
    test.codex
        .inject_response_items(vec![message.clone()])
        .await?;
    test.codex.submit(Op::Interrupt).await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnAborted(_))
    })
    .await;
    let history = test
        .thread_store
        .load_latest_model_context(LoadThreadHistoryParams {
            thread_id: test.session_configured.thread_id,
            include_archived: false,
        })
        .await?;
    let persisted = history
        .items
        .into_iter()
        .filter_map(|item| match item {
            RolloutItem::ResponseItem(envelope)
                if matches!(envelope.item, ResponseItem::AgentMessage { .. }) =>
            {
                Some(responses::strip_metadata(envelope.item))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(persisted, vec![message.clone()]);

    let (_, grant) = start(&test, &mut attempts, "Continue work.").await?;
    assert!(grant.send(Ok(AgentExecutionGuard::new(()))).is_ok());
    wait_for_successful_turn(&test.codex).await;
    let mail = model
        .requests()
        .iter()
        .map(|request| request.inputs_of_type("agent_message"))
        .collect::<Vec<_>>();
    assert_eq!(
        responses::strip_metadata_from_json(json!(mail)),
        json!([[], [message]])
    );
    insta::assert_snapshot!(context_snapshot::format_request_history_snapshot(
        "An acknowledged child final queued during parent sampling survives interruption and appears once in the next request.",
        &responses::received_responses_requests(&server).await,
        &ContextSnapshotOptions::default().rewrite_known_segments(),
    ));
    test.codex.shutdown_and_wait().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_suspension_can_retry_after_roster_read() -> Result<()> {
    let server = responses::start_mock_server().await;
    let model = responses::mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_response_created("work"),
            responses::ev_function_call("hold", "hold_turn", "{}"),
            responses::ev_completed("work"),
        ]),
    )
    .await;
    let builder = test_codex().with_config(|config| {
        config
            .features
            .enable(Feature::MultiAgentV2)
            .expect("enable multi-agent V2");
        config.multi_agent_v2.disable_native_tools = true;
    });
    let roster = Arc::new(PendingRosterRead::default());
    let (test, mut attempts) = root_with_admission(&server, builder, Some(roster.clone())).await?;
    let prompt = "Keep this prompt across handoff.";
    let (turn_id, grant) = start(&test, &mut attempts, prompt).await?;
    assert_eq!(
        test.codex.suspend_turn_and_shutdown().await?,
        SuspendTurnOutcome::UnsupportedTask
    );
    assert!(grant.send(Ok(AgentExecutionGuard::new(()))).is_ok());
    tokio::time::timeout(
        Duration::from_secs(10),
        roster.roster_read_entered.notified(),
    )
    .await?;
    assert!(test.codex.interrupted_turn().await.is_none());
    assert_eq!(
        test.codex.suspend_turn_and_shutdown().await?,
        SuspendTurnOutcome::UnsupportedTask
    );
    roster.release.cancel();
    wait_for_event(
        &test.codex,
        |event| matches!(event, EventMsg::DynamicToolCallRequest(call) if call.call_id == "hold"),
    )
    .await;
    assert!(model.single_request().body_contains_text(prompt));
    assert_eq!(
        test.codex.suspend_turn_and_shutdown().await?,
        SuspendTurnOutcome::Suspended {
            turn_id: turn_id.clone()
        }
    );
    let history = test
        .thread_store
        .load_latest_model_context(LoadThreadHistoryParams {
            thread_id: test.session_configured.thread_id,
            include_archived: false,
        })
        .await?;
    assert!(history.items.iter().any(|item| {
        matches!(item, RolloutItem::TurnContext(ctx) if ctx.turn_id.as_ref() == Some(&turn_id))
    }));
    let expected = vec![input_text(prompt)];
    assert!(history.items.iter().any(|item| {
        matches!(item, RolloutItem::ResponseItem(item)
            if matches!(&item.item, ResponseItem::Message { role, content, .. }
                if role == "user" && content == &expected))
    }));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn suspending_root_during_admission_preserves_the_recoverable_prompt() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let (test, mut attempts) =
        root_with_admission(&server, test_codex(), /*session_reader*/ None).await?;
    let prompt = "Save this prompt across handoff.";
    let (turn_id, pending) = start(&test, &mut attempts, prompt).await?;
    suspend_and_check_recoverable_prompt(&test, &server, turn_id, prompt).await?;
    assert!(pending.is_closed());
    Ok(())
}

#[tokio::test]
async fn tree_suspension_leaves_an_ephemeral_turn_running() -> Result<()> {
    let server = responses::start_mock_server().await;
    let reply = responses::mount_sse_once(&server, responses::sse_completed("done")).await;
    let builder = test_codex().with_config(|config| config.ephemeral = true);
    let (test, mut attempts) =
        root_with_admission(&server, builder, /*session_reader*/ None).await?;
    let prompt = "Keep working after the suspension attempt.";
    let (_, grant) = start(&test, &mut attempts, prompt).await?;
    assert_eq!(
        test.thread_manager.suspend_agent_tree(&test.codex).await?,
        None
    );
    assert!(grant.send(Ok(AgentExecutionGuard::new(()))).is_ok());
    wait_for_successful_turn(&test.codex).await;
    assert!(reply.single_request().body_contains_text(prompt));
    Ok(())
}

#[test_case::test_case(/*before_roster*/ true, /*with_instructions*/ false; "before roster preparation")]
#[test_case::test_case(/*before_roster*/ false, /*with_instructions*/ false; "during roster read")]
#[test_case::test_case(/*before_roster*/ false, /*with_instructions*/ true; "during roster read with instructions")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn suspending_root_with_host_roster_preserves_the_recoverable_prompt(
    before_roster: bool,
    with_instructions: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let builder = test_codex().with_config(|config| {
        config
            .features
            .enable(Feature::MultiAgentV2)
            .expect("enable multi-agent V2");
    });
    let roster = Arc::new(PendingRosterRead::default());
    let (builder, entered) = if before_roster {
        let mut extensions = ExtensionRegistryBuilder::new();
        extensions.turn_lifecycle_contributor(roster.clone());
        (
            builder.with_extensions(Arc::new(extensions.build())),
            &roster.turn_start_entered,
        )
    } else {
        (builder, &roster.roster_read_entered)
    };
    let builder = builder.with_pre_build_hook(move |home| {
        if with_instructions {
            std::fs::write(home.join("AGENTS.md"), "Project guidance.").expect("write AGENTS.md");
        }
    });
    let (test, mut attempts) = root_with_admission(&server, builder, Some(roster.clone())).await?;
    test.codex
        .thread_extension_data()
        .insert(Arc::downgrade(&test.codex));
    let prompt = "Save this admitted prompt across handoff.";
    let (turn_id, grant) = start(&test, &mut attempts, prompt).await?;
    assert!(grant.send(Ok(AgentExecutionGuard::new(()))).is_ok());
    tokio::time::timeout(Duration::from_secs(10), entered.notified()).await?;
    suspend_and_check_recoverable_prompt(&test, &server, turn_id, prompt).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repro_16086_context_only_host_handoff() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let builder = test_codex().with_config(|config| {
        config
            .features
            .enable(Feature::MultiAgentV2)
            .expect("enable multi-agent V2");
    });
    let roster = Arc::new(PendingRosterRead::default());
    let (test, mut attempts) = root_with_admission(&server, builder, Some(roster.clone())).await?;
    let context = BTreeMap::from([(
        "handoff".to_owned(),
        AdditionalContextEntry::new(
            "roster case 16086".to_owned(),
            AdditionalContextKind::Application,
        ),
    )]);
    let submitted = test
        .codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(Vec::new()).with_additional_context(context),
        )
        .await?;
    let TurnInputSubmission::Started { turn_id, .. } = submitted else {
        anyhow::bail!("expected a new turn, got {submitted:?}");
    };
    let (request, grant) = tokio::time::timeout(Duration::from_secs(10), attempts.recv())
        .await?
        .context("admission provider dropped")?;
    assert_eq!(request.turn_id, turn_id);
    assert!(grant.send(Ok(AgentExecutionGuard::new(()))).is_ok());
    tokio::time::timeout(
        Duration::from_secs(10),
        roster.roster_read_entered.notified(),
    )
    .await?;

    assert_eq!(
        test.codex.suspend_turn_and_shutdown().await?,
        SuspendTurnOutcome::Suspended { turn_id }
    );
    let history = test
        .thread_store
        .load_latest_model_context(LoadThreadHistoryParams {
            thread_id: test.session_configured.thread_id,
            include_archived: false,
        })
        .await?;
    let expected = vec![input_text("<handoff>roster case 16086</handoff>")];
    let saved_context_items = history
        .items
        .iter()
        .filter(|entry| {
            let RolloutItem::ResponseItem(envelope) = entry else {
                return false;
            };
            matches!(&envelope.item, ResponseItem::Message { role, content, .. }
            if role == "developer" && content == &expected)
        })
        .count();
    let requests = responses::received_responses_requests(&server).await;
    assert!(requests.is_empty(), "expected suspension before inference");
    assert_eq!(
        saved_context_items, 1,
        "context-only submission must survive host handoff"
    );
    Ok(())
}

async fn suspend_and_check_recoverable_prompt(
    test: &TestCodex,
    server: &MockServer,
    turn_id: String,
    prompt: &str,
) -> Result<()> {
    assert_eq!(
        test.codex.suspend_turn_and_shutdown().await?,
        SuspendTurnOutcome::Suspended { turn_id }
    );
    let history = test
        .thread_store
        .load_latest_model_context(LoadThreadHistoryParams {
            thread_id: test.session_configured.thread_id,
            include_archived: false,
        })
        .await?;
    let expected_content = vec![input_text(prompt)];
    let saved_prompts = history
        .items
        .iter()
        .filter(|entry| {
            let RolloutItem::ResponseItem(item) = entry else {
                return false;
            };
            matches!(&item.item, ResponseItem::Message { role, content, .. }
            if role == "user" && content == &expected_content)
        })
        .count();
    assert_eq!(saved_prompts, 1);
    assert!(
        responses::received_responses_requests(server)
            .await
            .is_empty()
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn denied_review_exits_review_mode() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let builder = with_idle_notifications(test_codex());
    let (test, mut attempts) =
        root_with_admission(&server, builder, /*session_reader*/ None).await?;
    test.codex
        .submit(Op::Review {
            review_request: ReviewRequest {
                target: ReviewTarget::Custom {
                    instructions: "Review this change.".into(),
                },
                user_facing_hint: None,
            },
        })
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::ItemCompleted(done)
        if matches!(done.item, TurnItem::EnteredReviewMode(_)))
    })
    .await;
    let (review, decision) = tokio::time::timeout(Duration::from_secs(10), attempts.recv())
        .await?
        .context("review admission provider dropped")?;
    deny(decision);
    let mut exited = false;
    let terminal = wait_for_event(&test.codex, |event| {
        if let EventMsg::ItemCompleted(done) = event {
            assert!(!matches!(done.item, TurnItem::UserMessage(_)), "{event:?}");
            exited |= matches!(done.item, TurnItem::ExitedReviewMode(_));
        }
        is_terminal(event)
    })
    .await;
    assert!(exited);
    assert_denied(&terminal, &review.turn_id);
    wait_for_idle(&test).await;
    assert!(
        responses::received_responses_requests(&server)
            .await
            .is_empty()
    );
    test.codex.shutdown_and_wait().await?;
    Ok(())
}
