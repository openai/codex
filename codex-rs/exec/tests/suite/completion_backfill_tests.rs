use codex_exec::ThreadEvent;
use core_test_support::responses;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex_exec::test_codex_exec;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;

const TRACE_REQUESTS: &str =
    "codex_app_server::message_processor=trace,codex_app_server::outgoing_message=trace";

const PARENT_PROMPT: &str = "spawn a child and wait for it";
const CHILD_PROMPT: &str = "child: finish first";
const SPAWN_CALL_ID: &str = "spawn-call";
const WAIT_CALL_ID: &str = "wait-call";

fn body_contains(request: &wiremock::Request, text: &str) -> bool {
    std::str::from_utf8(&request.body).is_ok_and(|body| body.contains(text))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ignores_unrelated_turn_completion_before_backfilling_primary_turn() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    let spawn_args = json!({
        "message": CHILD_PROMPT,
        "task_name": "worker",
        "fork_turns": "none",
    })
    .to_string();
    let _parent_turn = responses::mount_sse_once_match(
        &server,
        |request: &wiremock::Request| body_contains(request, PARENT_PROMPT),
        responses::sse(vec![
            responses::ev_response_created("resp-parent-1"),
            responses::ev_function_call_with_namespace(
                SPAWN_CALL_ID,
                "collaboration",
                "spawn_agent",
                &spawn_args,
            ),
            responses::ev_completed("resp-parent-1"),
        ]),
    )
    .await;
    let child_turn = responses::mount_sse_once_match(
        &server,
        |request: &wiremock::Request| {
            body_contains(request, CHILD_PROMPT) && !body_contains(request, SPAWN_CALL_ID)
        },
        responses::sse(vec![
            responses::ev_response_created("resp-child"),
            responses::ev_assistant_message("msg-child", "child done"),
            responses::ev_completed("resp-child"),
        ]),
    )
    .await;
    let _parent_wait = responses::mount_sse_once_match(
        &server,
        |request: &wiremock::Request| {
            body_contains(request, SPAWN_CALL_ID) && !body_contains(request, WAIT_CALL_ID)
        },
        responses::sse(vec![
            responses::ev_response_created("resp-parent-2"),
            responses::ev_function_call_with_namespace(
                WAIT_CALL_ID,
                "collaboration",
                "wait_agent",
                "{}",
            ),
            responses::ev_completed("resp-parent-2"),
        ]),
    )
    .await;
    let _parent_completion = responses::mount_sse_once_match(
        &server,
        |request: &wiremock::Request| body_contains(request, WAIT_CALL_ID),
        responses::sse(vec![
            responses::ev_response_created("resp-parent-3"),
            responses::ev_assistant_message("msg-parent", "parent done"),
            responses::ev_completed("resp-parent-3"),
        ]),
    )
    .await;

    let test = test_codex_exec();
    let mock_provider = format!(
        "model_providers.mock_provider={{name=\"Mock provider for test\",base_url=\"{}/v1\",wire_api=\"responses\",supports_websockets=false}}",
        server.uri()
    );
    let output = test
        .cmd()
        .env("RUST_LOG", TRACE_REQUESTS)
        .arg("--skip-git-repo-check")
        .arg("--json")
        .arg("-c")
        .arg(mock_provider)
        .args([
            "-c",
            "model_provider=\"mock_provider\"",
            "-c",
            "features.multi_agent=true",
            "-c",
            "features.multi_agent_v2=true",
            "-c",
            "features.enable_request_compression=false",
        ])
        .arg(PARENT_PROMPT)
        .output()?;
    assert!(output.status.success(), "exec run failed: {output:?}");

    let stdout = String::from_utf8(output.stdout)?;
    assert!(
        stdout.contains("parent done"),
        "primary completion was not processed: {stdout}"
    );
    let child = child_turn.last_request().expect("child request");
    let metadata = &child.body_json()["client_metadata"];
    let mut spawns = Vec::new();
    for line in stdout.lines() {
        let event: Value = serde_json::from_str(line)?;
        if event["item"]["tool"] == "spawn_agent" {
            spawns.push(event);
        }
    }
    let [started, completed] = spawns.as_slice() else {
        panic!("expected one spawn lifecycle: {stdout}");
    };
    let spawn = |kind: &str, status: &str| {
        json!({"type": kind, "item": {
            "id": started["item"]["id"].as_str().expect("spawn item ID"),
            "type": "collab_tool_call",
            "tool": "spawn_agent",
            "sender_thread_id": metadata["x-codex-parent-thread-id"],
            "receiver_thread_ids": [metadata["thread_id"]],
            "prompt": null,
            "agents_states": {},
            "status": status,
        }})
    };
    assert_eq!(*started, spawn("item.started", "in_progress"));
    assert_eq!(*completed, spawn("item.completed", "completed"));
    let stderr = String::from_utf8(output.stderr)?;
    let lines = stderr.lines().collect::<Vec<_>>();
    let turn_completions = lines
        .iter()
        .enumerate()
        .filter_map(|(index, line)| {
            line.contains("app-server event: turn/completed")
                .then_some(index)
        })
        .collect::<Vec<_>>();
    assert_eq!(
        turn_completions.len(),
        2,
        "expected the child completion before the primary completion: {stderr}"
    );

    let [child_completion, primary_completion] = turn_completions.as_slice() else {
        unreachable!("checked turn/completed count")
    };
    assert_eq!(
        lines[*child_completion + 1..*primary_completion]
            .iter()
            .filter(|line| line.contains("app-server typed request"))
            .count(),
        0,
        "the unrelated completion must not read history: {stderr}"
    );
    assert_eq!(
        lines[*primary_completion + 1..]
            .iter()
            .filter(|line| line.contains("app-server typed request"))
            .count(),
        2,
        "the primary completion should read its items and unsubscribe: {stderr}"
    );

    assert_eq!(
        lines
            .iter()
            .filter(|line| line.contains("app-server typed request"))
            .count(),
        5,
        "only the primary completion should issue an extra request: {stderr}"
    );

    Ok(())
}

#[test]
fn failed_review_target_ends_turn_with_git_error() -> anyhow::Result<()> {
    let test = test_codex_exec();
    let result = test
        .cmd()
        .env("GIT_DIR", test.cwd_path().join("missing"))
        .args(["-c", "features.api_key_model_discovery=false"])
        .args(["--skip-git-repo-check", "--json"])
        .args(["review", "--base", "main"])
        .timeout(std::time::Duration::from_secs(30))
        .assert()
        .code(1);
    let events = std::str::from_utf8(&result.get_output().stdout)?
        .lines()
        .map(serde_json::from_str::<ThreadEvent>)
        .collect::<Result<Vec<_>, _>>()?;
    let [
        ..,
        ThreadEvent::Error(error),
        ThreadEvent::TurnFailed(failed),
    ] = events.as_slice()
    else {
        anyhow::bail!("expected a terminal review failure, got {events:?}");
    };
    assert!(error.message.contains("not a git repository"));
    assert_eq!(failed.error, *error);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_fork_recovers_only_its_own_turn() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    let test = test_codex_exec();
    let last_message = test.cwd_path().join("last-message");
    let mut events = vec![responses::ev_response_created("parent")];
    // The parent's final answer must survive recovery across multiple item pages.
    for index in 0..120 {
        events.push(responses::ev_assistant_message(
            &format!("msg-{index}"),
            "working",
        ));
    }
    events.push(responses::ev_assistant_message("answer", "parent done"));
    events.push(responses::ev_completed("parent"));
    let _parent_response = responses::mount_sse_once(&server, responses::sse(events)).await;
    let parent = test
        .cmd_with_server(&server)
        .args(["--skip-git-repo-check", "--json", "--output-last-message"])
        .arg(&last_message)
        .arg("Produce a long turn")
        .assert()
        .success();
    assert_eq!(std::fs::read_to_string(last_message)?, "parent done");
    let stdout = std::str::from_utf8(&parent.get_output().stdout)?;
    let started: serde_json::Value = serde_json::from_str(stdout.lines().next().unwrap())?;
    let parent_id = started["thread_id"].as_str().expect("parent thread ID");

    let error = wiremock::ResponseTemplate::new(400).set_body_json(json!({
        "error": {"code": "model_not_found", "message": "Unknown model", "type": "invalid_request_error"}
    }));
    let _fork_response = responses::mount_response_once(&server, error).await;
    let fork = test
        .cmd_with_server(&server)
        .env("RUST_LOG", TRACE_REQUESTS)
        .args(["--skip-git-repo-check", "--json", "fork", parent_id, "Fail"])
        .assert()
        .code(1);
    let stdout = std::str::from_utf8(&fork.get_output().stdout)?;
    let terminal: serde_json::Value = serde_json::from_str(stdout.lines().last().unwrap())?;
    assert_eq!(
        terminal,
        json!({"type": "turn.failed", "error": {"message": "Unknown model"}})
    );

    let stderr = std::str::from_utf8(&fork.get_output().stderr)?;
    let (_, completion) = stderr
        .split_once("app-server event: turn/completed")
        .expect("fork completed");
    assert!(
        !completion.contains("app-server event: deprecationNotice"),
        "{completion}"
    );
    assert_eq!(
        completion.matches("app-server typed request").count(),
        2,
        "the failed turn needs one item page and an unsubscribe: {completion}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn follows_active_goal_until_final_answer() -> anyhow::Result<()> {
    let server = responses::start_mock_server().await;
    let reply = |id, item| {
        responses::sse(vec![
            item,
            responses::ev_completed_with_tokens(id, /*total_tokens*/ 5),
        ])
    };
    let goal = |name, args| responses::ev_function_call_with_namespace(name, "goals", name, args);
    responses::mount_sse_sequence(
        &server,
        vec![
            reply("r1", goal("create_goal", r#"{"objective":"two turns"}"#)),
            reply("r2", responses::ev_assistant_message("first", "working")),
            reply("r3", goal("update_goal", r#"{"status":"complete"}"#)),
            reply("r4", responses::ev_assistant_message("last", "finished")),
        ],
    )
    .await;

    let test = test_codex_exec();
    let output = test
        .cmd_with_server(&server)
        .timeout(std::time::Duration::from_secs(60))
        .args(["--skip-git-repo-check", "--json", "-o", "answer"])
        .args(["-c", "features.goals=true"])
        .arg("Create a goal and finish it in two turns.")
        .assert()
        .success();
    let stdout = std::str::from_utf8(&output.get_output().stdout)?;
    assert_eq!(stdout.matches(r#""type":"turn.started""#).count(), 2);
    let mut usage = Vec::new();
    for line in stdout.lines() {
        if let ThreadEvent::TurnCompleted(turn) = serde_json::from_str(line)? {
            usage.push(turn.usage.input_tokens);
        }
    }
    assert_eq!(usage, [10, 10]);
    assert!(stdout.contains("finished"), "{stdout}");
    assert_eq!(
        std::fs::read_to_string(test.cwd_path().join("answer"))?,
        "finished"
    );
    Ok(())
}
