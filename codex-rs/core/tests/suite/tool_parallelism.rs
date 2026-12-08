#![cfg(not(target_os = "windows"))]
#![allow(clippy::unwrap_used)]

use std::fs;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use codex_extension_api::ExtensionRegistryBuilder;
use codex_extension_api::ToolLifecycleContributor;
use codex_extension_api::ToolLifecycleFuture;
use codex_extension_api::ToolStartInput;
use codex_features::Feature;
use core_test_support::fs_wait::wait_for_path_exists;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_exec_command_call_with_args;
use core_test_support::responses::ev_function_call;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::mount_sse_once;
use core_test_support::responses::mount_sse_sequence;
use core_test_support::responses::sse;
use core_test_support::responses::start_mock_server;
use core_test_support::skip_if_no_network;
use core_test_support::streaming_sse::StreamingSseChunk;
use core_test_support::streaming_sse::start_streaming_sse_server;
use core_test_support::test_codex::TestCodex;
use core_test_support::test_codex::local;
use core_test_support::test_codex::test_codex;
use pretty_assertions::assert_eq;
use serde_json::json;
use tokio::sync::Barrier;
use tokio::sync::oneshot;
use tokio::time::timeout;

async fn run_turn(test: &TestCodex, prompt: &str) -> anyhow::Result<()> {
    test.submit_turn_with_environments(prompt, Some(vec![local(test.config.cwd.clone())]))
        .await
}

async fn wait_for_shell_starts(test: &TestCodex, ids: &[&str]) -> anyhow::Result<()> {
    futures::future::try_join_all(ids.iter().map(|id| {
        wait_for_path_exists(
            test.cwd.path().join(format!("{id}.started")),
            Duration::from_secs(5),
        )
    }))
    .await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_v2_tool_calls_with_the_same_id_run_in_parallel() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let test = test_codex()
        .with_model("test-gpt-5.1-codex")
        .with_config(|config| {
            config.features.enable(Feature::MultiAgentV2).unwrap();
        })
        .build(&server)
        .await?;
    let args = json!({
        "barrier": { "id": "parallel-test-sync", "participants": 2, "timeout_ms": 5_000 }
    })
    .to_string();
    let calls = sse(vec![
        ev_response_created("resp-1"),
        ev_function_call("shared", "test_sync_tool", &args),
        ev_function_call("shared", "test_sync_tool", &args),
        ev_completed("resp-1"),
    ]);
    let done = sse(vec![
        ev_assistant_message("msg-1", "done"),
        ev_completed("resp-2"),
    ]);
    let responses = mount_sse_sequence(&server, vec![calls, done]).await;

    run_turn(&test, "exercise sync tool").await?;
    // Either call can return "ok" only after both handlers reach the barrier.
    assert_eq!(
        responses.function_call_output_text("shared").as_deref(),
        Some("ok")
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shell_tools_run_in_parallel() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let mut builder = test_codex().with_model("gpt-5.4");
    let test = builder.build(&server).await?;

    let shell_args = |call_id: &str| {
        json!({
            "cmd": format!(": > {call_id}.started; while [ ! -f release ]; do sleep 0.01; done; echo {call_id}"),
            "login": false,
            "yield_time_ms": 30_000,
        })
        .to_string()
    };
    let args_one = shell_args("call-1");
    let args_two = shell_args("call-2");

    let first_response = sse(vec![
        ev_response_created("resp-1"),
        ev_function_call("call-1", "exec_command", &args_one),
        ev_function_call("call-2", "exec_command", &args_two),
        ev_completed("resp-1"),
    ]);
    let second_response = sse(vec![
        ev_assistant_message("msg-1", "done"),
        ev_completed("resp-2"),
    ]);
    let responses = mount_sse_sequence(&server, vec![first_response, second_response]).await;

    let release_commands = async {
        let overlap = wait_for_shell_starts(&test, &["call-1", "call-2"]).await;
        fs::write(test.cwd.path().join("release"), "")?;
        overlap
    };
    let (turn_result, overlap_result) =
        tokio::join!(run_turn(&test, "run exec_command twice"), release_commands);
    overlap_result?;
    turn_result?;

    for call_id in ["call-1", "call-2"] {
        let output = responses
            .function_call_output_text(call_id)
            .expect("missing exec output");
        assert!(output.contains("Process exited with code 0"), "{output}");
        assert!(output.contains(&format!("Output:\n{call_id}")), "{output}");
    }

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mixed_parallel_tools_run_in_parallel() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    // The dispatch lock is held during on_tool_start. A serial call cannot reach
    // the barrier until the other call has already timed out and released the lock.
    struct Overlap {
        barrier: Barrier,
        calls: Mutex<Vec<String>>,
    }

    impl ToolLifecycleContributor for Overlap {
        fn on_tool_start<'a>(&'a self, input: ToolStartInput<'a>) -> ToolLifecycleFuture<'a> {
            Box::pin(async move {
                if timeout(Duration::from_millis(1_600), self.barrier.wait())
                    .await
                    .is_ok()
                {
                    self.calls.lock().unwrap().push(input.call_id.to_owned());
                }
            })
        }
    }

    let server = start_mock_server().await;
    let overlap = Arc::new(Overlap {
        barrier: Barrier::new(/*n*/ 2),
        calls: Mutex::default(),
    });
    let mut extensions = ExtensionRegistryBuilder::new();
    extensions.tool_lifecycle_contributor(overlap.clone());
    let test = test_codex()
        .with_model("test-gpt-5.1-codex")
        .with_extensions(Arc::new(extensions.build()))
        .build(&server)
        .await?;
    let shell_args = json!({ "cmd": "echo mixed", "login": false, "yield_time_ms": 1_000 });
    let first_response = sse(vec![
        ev_response_created("resp-1"),
        ev_function_call("call-1", "test_sync_tool", "{}"),
        ev_exec_command_call_with_args("call-2", &shell_args),
        ev_completed("resp-1"),
    ]);
    let second_response = sse(vec![
        ev_assistant_message("msg-1", "done"),
        ev_completed("resp-2"),
    ]);
    let responses = mount_sse_sequence(&server, vec![first_response, second_response]).await;
    run_turn(&test, "mix tools").await?;
    let mut calls = overlap.calls.lock().unwrap().clone();
    calls.sort_unstable();
    assert_eq!(calls, ["call-1", "call-2"]);
    assert_eq!(
        responses.function_call_output_text("call-1").as_deref(),
        Some("ok")
    );
    let shell = responses
        .function_call_output_text("call-2")
        .expect("missing shell output");
    assert!(
        shell.contains("Process exited with code 0") && shell.contains("Output:\nmixed"),
        "{shell}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tool_results_grouped() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let test = test_codex()
        .with_model("test-gpt-5.1-codex")
        .build(&server)
        .await?;

    let shell_args = json!({"cmd": "echo 'shell output'", "yield_time_ms": 1_000});

    mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("resp-1"),
            ev_exec_command_call_with_args("call-1", &shell_args),
            ev_exec_command_call_with_args("call-2", &shell_args),
            ev_exec_command_call_with_args("call-3", &shell_args),
            ev_completed("resp-1"),
        ]),
    )
    .await;
    let tool_output_request = mount_sse_once(
        &server,
        sse(vec![
            ev_assistant_message("msg-1", "done"),
            ev_completed("resp-2"),
        ]),
    )
    .await;

    run_turn(&test, "run shell three times").await?;

    let input = tool_output_request.single_request().input();

    let order = input
        .iter()
        .filter_map(|item| {
            let kind = item["type"].as_str()?;
            matches!(kind, "function_call" | "function_call_output")
                .then(|| (kind, item["call_id"].as_str().expect("call ID")))
        })
        .collect::<Vec<_>>();
    assert_eq!(
        order,
        [
            ("function_call", "call-1"),
            ("function_call", "call-2"),
            ("function_call", "call-3"),
            ("function_call_output", "call-1"),
            ("function_call_output", "call-2"),
            ("function_call_output", "call-3"),
        ]
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shell_tools_start_before_response_completed_when_stream_delayed() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let ids = ["call-1", "call-2", "call-3", "call-4"];
    let mut calls = vec![ev_response_created("resp-1")];
    calls.extend(ids.map(|id| {
        ev_exec_command_call_with_args(
            id,
            &json!({
                "cmd": format!("echo {id} >> {id}.started"),
                "login": false,
                "yield_time_ms": 5_000,
            }),
        )
    }));
    let (release, gate) = oneshot::channel();
    let (server, completions) = start_streaming_sse_server(vec![
        vec![
            StreamingSseChunk {
                gate: None,
                body: sse(calls),
            },
            StreamingSseChunk {
                gate: Some(gate),
                body: sse(vec![ev_completed("resp-1")]),
            },
        ],
        vec![StreamingSseChunk {
            gate: None,
            body: sse(vec![
                ev_assistant_message("msg-1", "done"),
                ev_completed("resp-2"),
            ]),
        }],
    ])
    .await;
    let test = test_codex()
        .with_model("gpt-5.4")
        .build_with_streaming_server(&server)
        .await?;
    // Keep response.completed off the wire until all four commands have started.
    let finish_response = async {
        wait_for_shell_starts(&test, &ids).await?;
        release.send(()).expect("response should still be gated");
        completions
            .into_iter()
            .next()
            .expect("first response")
            .await?;
        Ok::<_, anyhow::Error>(())
    };
    tokio::try_join!(
        run_turn(&test, "stream delayed completion"),
        finish_response
    )?;
    for id in ids {
        assert_eq!(
            fs::read_to_string(test.cwd.path().join(format!("{id}.started")))?,
            format!("{id}\n")
        );
    }
    server.shutdown().await;
    Ok(())
}
