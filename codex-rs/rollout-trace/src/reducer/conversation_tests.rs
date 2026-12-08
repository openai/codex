use pretty_assertions::assert_eq;
use serde_json::json;
use tempfile::TempDir;

use crate::model::AgentMessageMetadata;
use crate::model::ConversationBody;
use crate::model::ConversationChannel;
use crate::model::ConversationItemKind;
use crate::model::ConversationPart;
use crate::model::ConversationRole;
use crate::model::ExecutionStatus;
use crate::model::ProducerRef;
use crate::model::RolloutStatus;
use crate::model::ToolCallId;
use crate::model::ToolCallKind;
use crate::model::ToolCallSummary;
use crate::payload::RawPayloadKind;
use crate::raw_event::RawToolCallRequester;
use crate::raw_event::RawTraceEventPayload;
use crate::reducer::test_support::ROOT_THREAD_ID;
use crate::reducer::test_support::append_inference_completion;
use crate::reducer::test_support::append_inference_request;
use crate::reducer::test_support::append_inference_start;
use crate::reducer::test_support::create_started_writer;
use crate::reducer::test_support::expect_replay_error;
use crate::reducer::test_support::generic_summary;
use crate::reducer::test_support::message;
use crate::reducer::test_support::start_thread;
use crate::reducer::test_support::start_turn;
use crate::reducer::test_support::trace_context;
use crate::replay_bundle;

/// Linking after streaming dispatch preserves the order of subsequent sightings.
#[test]
fn tool_links_keep_sighting_order_when_dispatch_precedes_response() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let writer = create_started_writer(&temp)?;
    start_turn(&writer, "turn-1")?;
    append_inference_request(&writer, ROOT_THREAD_ID, "turn-1", "inf-1", vec![])?;
    // Streaming dispatch can precede the terminal response event.
    for id in ["a", "b"] {
        writer.append_with_context(
            trace_context("turn-1"),
            RawTraceEventPayload::ToolCallStarted {
                tool_call_id: id.into(),
                model_visible_call_id: Some(format!("visible-{id}")),
                code_mode_runtime_tool_id: None,
                requester: RawToolCallRequester::Model,
                kind: ToolCallKind::ExecCommand,
                summary: generic_summary("exec_command"),
                invocation_payload: None,
            },
        )?;
    }
    let item = |id: &str| {
        json!({
            "type": "function_call",
            "name": "exec_command",
            "call_id": format!("visible-{id}"),
            "arguments": "{}",
        })
    };
    let response = writer.write_json_payload(
        RawPayloadKind::InferenceResponse,
        &json!({"response_id": "resp-1", "output_items": [item("a"), item("b")]}),
    )?;
    append_inference_completion(&writer, "inf-1", "resp-1", response)?;
    // Each item already points to its producer during response reconciliation.
    // Only subsequent sightings can link the installed response. Make the order
    // observable: a shortcut that trusts producers alone returns [a, b].
    append_inference_request(
        &writer,
        ROOT_THREAD_ID,
        "turn-1",
        "inf-2",
        vec![item("b"), item("a")],
    )?;
    drop(writer);
    let rollout = replay_bundle(temp.path())?;
    assert_eq!(
        rollout.inference_calls["inf-1"].tool_call_ids_started_by_response,
        vec![ToolCallId::from("b"), ToolCallId::from("a")]
    );
    Ok(())
}

#[test]
fn request_snapshots_reuse_history_across_reload_without_deduping_new_identical_items()
-> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let writer = create_started_writer(&temp)?;
    start_turn(&writer, "turn-1")?;

    let first_request = writer.write_json_payload(
        RawPayloadKind::InferenceRequest,
        &json!({
            "input": [message("user", "ok")]
        }),
    )?;
    append_inference_start(&writer, "inference-1", "turn-1", first_request)?;

    // Reload reopens the same logical thread, retaining its original start and history.
    let before_reload = replay_bundle(temp.path())?;
    writer.append(RawTraceEventPayload::ThreadEnded {
        thread_id: "thread-root".to_string(),
        status: RolloutStatus::Completed,
    })?;
    writer.append(RawTraceEventPayload::ThreadResumed {
        thread_id: "thread-root".to_string(),
    })?;
    assert_eq!(replay_bundle(temp.path())?.threads, before_reload.threads);
    start_turn(&writer, "turn-2")?;

    let second_request = writer.write_json_payload(
        RawPayloadKind::InferenceRequest,
        &json!({
            "input": [
                message("user", "ok"),
                message("assistant", "ack"),
                message("user", "ok")
            ]
        }),
    )?;
    append_inference_start(&writer, "inference-2", "turn-2", second_request)?;

    // Moving identical items left must not reuse the first match twice.
    for (id, input) in [
        (
            "inference-3",
            vec![
                message("assistant", "ack"),
                message("user", "ok"),
                message("user", "ok"),
            ],
        ),
        (
            "inference-4",
            vec![message("user", "ok"), message("user", "ok")],
        ),
    ] {
        let request = writer
            .write_json_payload(RawPayloadKind::InferenceRequest, &json!({"input": input}))?;
        append_inference_start(&writer, id, "turn-2", request)?;
    }

    let rollout = replay_bundle(temp.path())?;
    let first = &rollout.inference_calls["inference-1"].request_item_ids;
    let second = &rollout.inference_calls["inference-2"].request_item_ids;

    assert_eq!(first.len(), 1);
    assert_eq!(second.len(), 3);
    assert_eq!(second[0], first[0]);
    assert_ne!(second[2], first[0]);
    assert_eq!(
        rollout.inference_calls["inference-3"].request_item_ids,
        vec![second[1].clone(), second[0].clone(), second[2].clone()]
    );
    assert_eq!(
        rollout.inference_calls["inference-4"].request_item_ids,
        vec![second[0].clone(), second[2].clone()]
    );
    assert_eq!(rollout.conversation_items.len(), 3);
    assert_eq!(
        rollout.threads["thread-root"].conversation_item_ids,
        *second
    );

    Ok(())
}

#[test]
fn resume_from_an_earlier_trace_is_unsupported() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let writer = create_started_writer(&temp)?;
    writer.append(RawTraceEventPayload::ThreadResumed {
        thread_id: "previous-trace-child".to_string(),
    })?;
    expect_replay_error(
        &temp,
        "resuming threads from an earlier trace is not supported",
    )
}

#[test]
fn repeated_image_output_matches_content_instead_of_payload_location() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let writer = create_started_writer(&temp)?;
    start_turn(&writer, "turn-1")?;
    let mut output = json!({
        "type": "function_call_output",
        "id": "image-output",
        "call_id": "call-image",
        "output": [
            {"type": "input_text", "text": "Image:"},
            {"type": "input_image", "image_url": "data:image/png;base64,first"}
        ]
    });
    let empty_output = json!({
        "type": "function_call_output",
        "call_id": "call-empty",
        "output": []
    });
    for inference_id in ["inference-1", "inference-2"] {
        let request = writer.write_json_payload(
            RawPayloadKind::InferenceRequest,
            &json!({"input": [output.clone(), empty_output.clone()]}),
        )?;
        append_inference_start(&writer, inference_id, "turn-1", request)?;
    }

    let rollout = replay_bundle(temp.path())?;
    assert_eq!(
        rollout.inference_calls["inference-1"].request_item_ids,
        rollout.inference_calls["inference-2"].request_item_ids,
    );
    assert_eq!(rollout.conversation_items.len(), 2);

    // A changed rendering gets its own item without overwriting the earlier image.
    output["output"][1]["image_url"] = json!("data:image/png;base64,second");
    let request = writer.write_json_payload(
        RawPayloadKind::InferenceRequest,
        &json!({"input": [output]}),
    )?;
    append_inference_start(&writer, "inference-3", "turn-1", request)?;
    let updated = replay_bundle(temp.path())?;
    let original_id = &rollout.inference_calls["inference-1"].request_item_ids[0];
    assert_eq!(
        updated.conversation_items[original_id],
        rollout.conversation_items[original_id]
    );
    assert_ne!(
        &updated.inference_calls["inference-3"].request_item_ids[0],
        original_id
    );
    assert_eq!(updated.conversation_items.len(), 3);
    Ok(())
}

#[test]
fn response_outputs_require_harness_acceptance() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let writer = create_started_writer(&temp)?;
    start_turn(&writer, "turn-1")?;

    let request = writer.write_json_payload(
        RawPayloadKind::InferenceRequest,
        &json!({
            "input": [message("user", "run tests")]
        }),
    )?;
    append_inference_start(&writer, "inference-1", "turn-1", request)?;

    let response = writer.write_json_payload(
        RawPayloadKind::InferenceResponse,
        &json!({
            "response_id": "resp-1",
            "output_items": [
                {
                    "type": "message",
                    "id": "msg-observed",
                    "role": "assistant",
                    "phase": "partial_answer",
                    "content": [{"type": "output_text", "text": "first tests passed"}]
                },
                {
                    "type": "message",
                    "id": "msg-accepted",
                    "role": "assistant",
                    "phase": "final_answer",
                    "content": [{"type": "output_text", "text": "tests passed"}]
                }
            ]
        }),
    )?;
    append_inference_completion(&writer, "inference-1", "resp-1", response)?;

    let observed = replay_bundle(temp.path())?;
    assert_eq!(
        observed.threads["thread-root"].conversation_item_ids,
        observed.inference_calls["inference-1"].request_item_ids,
    );
    writer.append_with_context(
        trace_context("turn-1"),
        RawTraceEventPayload::HistoryItemAccepted {
            internal_chat_message_metadata_passthrough: None,
            source_tool_call_id: None,
            item_id: "msg-accepted".into(),
            agent_message_payload: None,
            tool_output_payload: None,
        },
    )?;

    let rollout = replay_bundle(temp.path())?;
    let inference = &rollout.inference_calls["inference-1"];
    let mut expected_thread_items = inference.request_item_ids.clone();
    expected_thread_items.push(inference.response_item_ids[1].clone());

    assert_eq!(
        inference
            .response_item_ids
            .iter()
            .map(|id| {
                let item = &rollout.conversation_items[id];
                (item.channel.clone(), item.body.parts.clone())
            })
            .collect::<Vec<_>>(),
        vec![
            (
                Some(ConversationChannel::Final),
                vec![ConversationPart::Text {
                    text: "first tests passed".into(),
                }]
            ),
            (
                Some(ConversationChannel::Final),
                vec![ConversationPart::Text {
                    text: "tests passed".into(),
                }]
            ),
        ],
    );
    assert_eq!(
        rollout.threads["thread-root"].conversation_item_ids,
        expected_thread_items,
    );

    Ok(())
}

#[test]
fn agent_messages_preserve_routing_and_content() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let writer = create_started_writer(&temp)?;
    start_turn(&writer, "turn-1")?;

    let request = writer.write_json_payload(
        RawPayloadKind::InferenceRequest,
        &json!({
            "input": [
                {
                    "type": "agent_message",
                    "author": "/root/worker",
                    "recipient": "/root",
                    "content": [{"type": "input_text", "text": "done"}]
                },
                {
                    "type": "agent_message",
                    "author": "/root",
                    "recipient": "/root/worker",
                    "content": [{
                        "type": "encrypted_content",
                        "encrypted_content": "encrypted-task"
                    }]
                }
            ]
        }),
    )?;
    append_inference_start(&writer, "inference-1", "turn-1", request)?;

    let rollout = replay_bundle(temp.path())?;
    let actual = rollout.inference_calls["inference-1"]
        .request_item_ids
        .iter()
        .map(|item_id| {
            let item = &rollout.conversation_items[item_id];
            (
                item.role.clone(),
                item.channel.clone(),
                item.kind.clone(),
                item.agent_message.clone(),
                item.body.clone(),
            )
        })
        .collect::<Vec<_>>();

    assert_eq!(
        actual,
        vec![
            (
                ConversationRole::Assistant,
                Some(ConversationChannel::Analysis),
                ConversationItemKind::Message,
                Some(AgentMessageMetadata {
                    author: "/root/worker".to_string(),
                    recipient: "/root".to_string(),
                }),
                ConversationBody {
                    parts: vec![ConversationPart::Text {
                        text: "done".to_string(),
                    }],
                },
            ),
            (
                ConversationRole::Assistant,
                Some(ConversationChannel::Analysis),
                ConversationItemKind::Message,
                Some(AgentMessageMetadata {
                    author: "/root".to_string(),
                    recipient: "/root/worker".to_string(),
                }),
                ConversationBody {
                    parts: vec![ConversationPart::Encoded {
                        label: "encrypted_content".to_string(),
                        value: "encrypted-task".to_string(),
                    }],
                },
            ),
        ]
    );

    Ok(())
}

#[test]
fn later_full_request_reuses_prior_json_tool_call_by_position() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let writer = create_started_writer(&temp)?;
    start_turn(&writer, "turn-1")?;
    // The display summary's byte limit falls inside a three-byte character.
    let arguments = json!({"cmd": "界".repeat(100)}).to_string();

    let request = writer.write_json_payload(
        RawPayloadKind::InferenceRequest,
        &json!({
            "input": [message("user", "run tests")]
        }),
    )?;
    append_inference_start(&writer, "inference-1", "turn-1", request)?;

    let response = writer.write_json_payload(
        RawPayloadKind::InferenceResponse,
        &json!({
            "response_id": "resp-1",
            "output_items": [{
                "type": "function_call",
                "name": "shell",
                "arguments": arguments,
                "call_id": "call-1"
            }]
        }),
    )?;
    let response_payload_id = response.raw_payload_id.clone();
    append_inference_completion(&writer, "inference-1", "resp-1", response)?;
    start_turn(&writer, "turn-2")?;

    let next_request = writer.write_json_payload(
        RawPayloadKind::InferenceRequest,
        &json!({
            "input": [
                message("user", "run tests"),
                {
                    "type": "function_call",
                    "name": "shell",
                    "arguments": arguments,
                    "call_id": "call-1"
                }
            ]
        }),
    )?;
    append_inference_start(&writer, "inference-2", "turn-2", next_request)?;

    let rollout = replay_bundle(temp.path())?;
    let first = &rollout.inference_calls["inference-1"];
    let second = &rollout.inference_calls["inference-2"];

    assert_eq!(
        second.request_item_ids,
        vec![
            first.request_item_ids[0].clone(),
            first.response_item_ids[0].clone(),
        ],
    );
    assert_eq!(rollout.conversation_items.len(), 2);
    assert_eq!(
        rollout.conversation_items[&first.response_item_ids[0]].body,
        ConversationBody {
            parts: vec![ConversationPart::Json {
                summary: format!("{{\"cmd\":\"{}...", "界".repeat(77)),
                raw_payload_id: response_payload_id,
            }],
        },
    );

    Ok(())
}

#[test]
fn request_reuses_prior_tool_search_call_with_internal_metadata() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let writer = create_started_writer(&temp)?;
    start_turn(&writer, "turn-1")?;

    let request = writer.write_json_payload(
        RawPayloadKind::InferenceRequest,
        &json!({
            "input": [message("user", "search")]
        }),
    )?;
    append_inference_start(&writer, "inference-1", "turn-1", request)?;

    let response = writer.write_json_payload(
        RawPayloadKind::InferenceResponse,
        &json!({
            "response_id": "resp-1",
            "output_items": [{
                "type": "tool_search_call",
                "status": "completed",
                "call_id": "call-search",
                "arguments": {
                    "query": "spawn subagent launch manage agents report result",
                    "limit": 10
                },
                "execution": "client"
            }]
        }),
    )?;
    append_inference_completion(&writer, "inference-1", "resp-1", response)?;
    start_turn(&writer, "turn-2")?;

    let next_request = writer.write_json_payload(
        RawPayloadKind::InferenceRequest,
        &json!({
            "input": [
                message("user", "search"),
                {
                    "type": "tool_search_call",
                    "status": "completed",
                    "call_id": "call-search",
                    "arguments": {
                        "query": "spawn subagent launch manage agents report result",
                        "limit": 10
                    },
                    "execution": "client",
                    "internal_chat_message_metadata_passthrough": {
                        "turn_id": "turn-1"
                    }
                }
            ]
        }),
    )?;
    append_inference_start(&writer, "inference-2", "turn-2", next_request)?;

    let rollout = replay_bundle(temp.path())?;
    let first = &rollout.inference_calls["inference-1"];
    let second = &rollout.inference_calls["inference-2"];

    assert_eq!(
        second.request_item_ids,
        vec![
            first.request_item_ids[0].clone(),
            first.response_item_ids[0].clone(),
        ],
    );
    assert_eq!(rollout.conversation_items.len(), 2);

    Ok(())
}

#[test]
fn request_reuses_prior_tool_outputs_with_internal_metadata() -> anyhow::Result<()> {
    for item_type in ["tool_search_output", "mcp_tool_call_output"] {
        let temp = TempDir::new()?;
        let writer = create_started_writer(&temp)?;
        start_turn(&writer, "turn-1")?;

        let output = json!({
            "type": item_type,
            "status": "completed",
            "call_id": "call-search",
            "execution": "client",
            "tools": [{
                "name": "search",
                "internal_chat_message_metadata_passthrough": "model-visible"
            }]
        });
        let first_request = writer.write_json_payload(
            RawPayloadKind::InferenceRequest,
            &json!({
                "input": [message("user", "search"), output.clone()]
            }),
        )?;
        let first_request_payload_id = first_request.raw_payload_id.clone();
        append_inference_start(&writer, "inference-1", "turn-1", first_request)?;
        start_turn(&writer, "turn-2")?;

        let mut replayed_output = output.clone();
        replayed_output["internal_chat_message_metadata_passthrough"] = json!({
            "turn_id": "turn-1"
        });
        let next_request = writer.write_json_payload(
            RawPayloadKind::InferenceRequest,
            &json!({
                "input": [message("user", "search"), replayed_output]
            }),
        )?;
        append_inference_start(&writer, "inference-2", "turn-2", next_request)?;

        let rollout = replay_bundle(temp.path())?;
        let first = &rollout.inference_calls["inference-1"];
        let second = &rollout.inference_calls["inference-2"];

        assert_eq!(second.request_item_ids, first.request_item_ids);
        assert_eq!(
            rollout.conversation_items[&first.request_item_ids[1]].body,
            ConversationBody {
                parts: vec![ConversationPart::Json {
                    summary: serde_json::to_string(&output)?,
                    raw_payload_id: first_request_payload_id,
                }],
            },
        );
        assert_eq!(rollout.conversation_items.len(), 2);
    }

    Ok(())
}

#[test]
fn tool_search_outputs_keep_the_evidence_for_each_version() -> anyhow::Result<()> {
    let long_text = "prefix".repeat(340);
    let a = json!(format!("{long_text}A"));
    let b = json!(format!("{long_text}B"));
    let null = json!(null);
    for body_cap in [512, 8192] {
        let (root, writer) = crate::writer::capture_tests::limited_trace(body_cap, 128 << 10)?;
        start_thread(&writer, ROOT_THREAD_ID, "/root")?;
        let mut requests = Vec::new();
        for (index, (first, second)) in [
            (&a, &null),
            (&b, &null),
            (&b, &null),
            (&null, &b),
            (&null, &null),
        ]
        .into_iter()
        .enumerate()
        {
            let turn = format!("turn-{index}");
            start_turn(&writer, &turn)?;
            let mut output = json!({"type": "tool_search_output", "call_id": "search", "tools": [
                {"name": "one", "text": first}, {"name": "two", "text": second}
            ]});
            if index == 2 {
                output["internal_chat_message_metadata_passthrough"] = json!({"text": a});
            }
            let request = writer
                .write_json_payload(RawPayloadKind::InferenceRequest, &json!({"input":[output]}))?;
            assert_eq!(
                request.is_complete(),
                body_cap > long_text.len() || index == 4
            );
            requests.push(request.raw_payload_id.clone());
            append_inference_start(&writer, &format!("inference-{index}"), &turn, request)?;
        }
        drop(writer);
        let rollout = replay_bundle(root.path())?;
        // A changed value or a moved missing slot gets its own evidence. An exact repeat
        // reuses the first sighting, and genuine JSON nulls form a distinct observation.
        for (index, source) in [0, 1, 1, 3, 4].into_iter().enumerate() {
            let item_id =
                &rollout.inference_calls[&format!("inference-{index}")].request_item_ids[0];
            let [ConversationPart::Json { raw_payload_id, .. }] =
                rollout.conversation_items[item_id].body.parts.as_slice()
            else {
                panic!("expected JSON tool-search output");
            };
            assert_eq!(raw_payload_id, &requests[source]);
        }
        assert_eq!(rollout.conversation_items.len(), 4);
    }
    Ok(())
}

#[test]
fn tool_output_versions_preserve_different_nested_metadata() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let writer = create_started_writer(&temp)?;
    start_turn(&writer, "turn-1")?;

    let request = writer.write_json_payload(
        RawPayloadKind::InferenceRequest,
        &json!({
            "input": [{
                "type": "tool_search_output",
                "status": "completed",
                "call_id": "call-search",
                "execution": "client",
                "tools": [{
                    "name": "search",
                    "internal_chat_message_metadata_passthrough": "first"
                }]
            }]
        }),
    )?;
    append_inference_start(&writer, "inference-1", "turn-1", request)?;
    start_turn(&writer, "turn-2")?;

    let conflicting_request = writer.write_json_payload(
        RawPayloadKind::InferenceRequest,
        &json!({
            "input": [{
                "type": "tool_search_output",
                "status": "completed",
                "call_id": "call-search",
                "execution": "client",
                "tools": [{
                    "name": "search",
                    "internal_chat_message_metadata_passthrough": "different"
                }],
                "internal_chat_message_metadata_passthrough": {
                    "turn_id": "turn-1"
                }
            }]
        }),
    )?;
    append_inference_start(&writer, "inference-2", "turn-2", conflicting_request)?;

    let rollout = replay_bundle(temp.path())?;
    let first = &rollout.inference_calls["inference-1"].request_item_ids[0];
    let second = &rollout.inference_calls["inference-2"].request_item_ids[0];
    assert_ne!(first, second);
    assert_ne!(
        rollout.conversation_items[first].body,
        rollout.conversation_items[second].body
    );
    Ok(())
}

#[test]
fn incremental_request_carries_prior_request_and_response_items_forward() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let writer = create_started_writer(&temp)?;
    start_turn(&writer, "turn-1")?;

    let request = writer.write_json_payload(
        RawPayloadKind::InferenceRequest,
        &json!({
            "input": [message("user", "run tests")]
        }),
    )?;
    append_inference_start(&writer, "inference-1", "turn-1", request)?;

    let response = writer.write_json_payload(
        RawPayloadKind::InferenceResponse,
        &json!({
            "response_id": "resp-1",
            "token_usage": {
                "input_tokens": 10,
                "cached_input_tokens": 1,
                "cache_write_input_tokens": 3,
                "output_tokens": 5,
                "reasoning_output_tokens": 2,
                "total_tokens": 15
            },
            "output_items": [
                {
                    "type": "function_call",
                    "name": "shell",
                    "arguments": "{\"cmd\":\"cargo test\"}",
                    "call_id": "call-1"
                }
            ]
        }),
    )?;
    append_inference_completion(&writer, "inference-1", "resp-1", response)?;
    start_turn(&writer, "turn-2")?;

    let incremental_request = writer.write_json_payload(
        RawPayloadKind::InferenceRequest,
        &json!({
            "type": "response.create",
            "previous_response_id": "resp-1",
            "input": [
                {
                    "type": "function_call_output",
                    "call_id": "call-1",
                    "output": "tests passed"
                }
            ]
        }),
    )?;
    append_inference_start(&writer, "inference-2", "turn-2", incremental_request)?;

    let rollout = replay_bundle(temp.path())?;
    let first = &rollout.inference_calls["inference-1"];
    let second = &rollout.inference_calls["inference-2"];

    assert_eq!(first.response_item_ids.len(), 1);
    assert_eq!(
        second.request_item_ids,
        vec![
            first.request_item_ids[0].clone(),
            first.response_item_ids[0].clone(),
            rollout.threads["thread-root"].conversation_item_ids[2].clone(),
        ],
    );
    assert_eq!(
        rollout.threads["thread-root"].conversation_item_ids,
        second.request_item_ids,
    );
    assert_eq!(
        first.usage.as_ref().map(|usage| usage.input_tokens),
        Some(10),
    );
    assert_eq!(
        first
            .usage
            .as_ref()
            .map(|usage| usage.cache_write_input_tokens),
        Some(3),
    );

    Ok(())
}

/// Duplicate provider IDs preserve the existing selection order until a late event removes one.
#[test]
fn incremental_request_uses_first_inference_that_still_has_the_response_id() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let writer = create_started_writer(&temp)?;
    start_turn(&writer, "turn-1")?;

    // Deliberately observe the lexically first inference second.
    for id in ["inf-z", "inf-a"] {
        append_inference_request(&writer, ROOT_THREAD_ID, "turn-1", id, vec![])?;
        let response = writer.write_json_payload(
            RawPayloadKind::InferenceResponse,
            &json!({
                "response_id": "shared",
                "output_items": [{
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": id}],
                }],
            }),
        )?;
        append_inference_completion(&writer, id, "shared", response)?;
    }
    let continuation = writer.write_json_payload(
        RawPayloadKind::InferenceRequest,
        &json!({"previous_response_id": "shared", "input": []}),
    )?;
    append_inference_start(&writer, "next-before", "turn-1", continuation.clone())?;
    writer.append(RawTraceEventPayload::InferenceCancelled {
        inference_call_id: "inf-a".into(),
        upstream_request_id: None,
        reason: "late cancellation".into(),
        partial_response_payload: None,
    })?;
    append_inference_start(&writer, "next-after", "turn-1", continuation)?;

    let calls = replay_bundle(temp.path())?.inference_calls;
    assert_eq!(calls["inf-a"].response_item_ids.len(), 1);
    assert_eq!(calls["inf-z"].response_item_ids.len(), 1);
    assert_eq!(
        calls["next-before"].request_item_ids,
        calls["inf-a"].response_item_ids
    );
    assert_eq!(
        calls["next-after"].request_item_ids,
        calls["inf-z"].response_item_ids
    );
    Ok(())
}

#[test]
fn full_request_snapshot_can_reorder_existing_items_and_insert_summary() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let writer = create_started_writer(&temp)?;
    start_turn(&writer, "turn-1")?;

    let request = writer.write_json_payload(
        RawPayloadKind::InferenceRequest,
        &json!({
            "input": [
                message("developer", "follow the repo rules"),
                message("user", "count files")
            ]
        }),
    )?;
    append_inference_start(&writer, "inference-1", "turn-1", request)?;
    start_turn(&writer, "turn-2")?;

    let compacted_request = writer.write_json_payload(
        RawPayloadKind::InferenceRequest,
        &json!({
            "input": [
                message("user", "count files"),
                message("user", "summary from a compacted prior attempt"),
                message("developer", "follow the repo rules")
            ]
        }),
    )?;
    append_inference_start(&writer, "inference-2", "turn-2", compacted_request)?;

    let rollout = replay_bundle(temp.path())?;
    let first = &rollout.inference_calls["inference-1"].request_item_ids;
    let second = &rollout.inference_calls["inference-2"].request_item_ids;

    assert_eq!(second[0], first[1]);
    assert_eq!(second[2], first[0]);
    assert_ne!(second[1], first[0]);
    assert_ne!(second[1], first[1]);
    assert_eq!(rollout.conversation_items.len(), 3);

    Ok(())
}

#[test]
fn reasoning_body_preserves_text_summary_and_encoded_content() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let writer = create_started_writer(&temp)?;
    start_turn(&writer, "turn-1")?;

    let request = writer.write_json_payload(
        RawPayloadKind::InferenceRequest,
        &json!({
            "input": [message("user", "think visibly")]
        }),
    )?;
    append_inference_start(&writer, "inference-1", "turn-1", request)?;

    let response = writer.write_json_payload(
        RawPayloadKind::InferenceResponse,
        &json!({
            "response_id": "resp-1",
            "output_items": [{
                "type": "reasoning",
                "content": [{"type": "reasoning_text", "text": "raw reasoning"}],
                "summary": [{"type": "summary_text", "text": "brief summary"}],
                "encrypted_content": "encoded-reasoning"
            }]
        }),
    )?;
    append_inference_completion(&writer, "inference-1", "resp-1", response)?;

    let rollout = replay_bundle(temp.path())?;
    let reasoning_item_id = &rollout.inference_calls["inference-1"].response_item_ids[0];

    assert_eq!(
        rollout.conversation_items[reasoning_item_id].body.parts,
        vec![
            ConversationPart::Text {
                text: "raw reasoning".to_string(),
            },
            ConversationPart::Summary {
                text: "brief summary".to_string(),
            },
            ConversationPart::Encoded {
                label: "encrypted_content".to_string(),
                value: "encoded-reasoning".to_string(),
            },
        ],
    );

    Ok(())
}

#[test]
fn encrypted_reasoning_reuses_response_item_in_later_request() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let writer = create_started_writer(&temp)?;
    start_turn(&writer, "turn-1")?;

    let user = message("user", "count files");
    let function_call = json!({
        "type": "function_call",
        "name": "shell",
        "arguments": "{\"cmd\":\"find . -maxdepth 1 -type f | wc -l\"}",
        "call_id": "call-1"
    });
    let encrypted_reasoning = json!({
        "type": "reasoning",
        "summary": [],
        "encrypted_content": "encoded-reasoning"
    });
    let readable_reasoning = json!({
        "type": "reasoning",
        "content": [{"type": "text", "text": "need count"}],
        "summary": [],
        "encrypted_content": "encoded-reasoning"
    });

    let request = writer.write_json_payload(
        RawPayloadKind::InferenceRequest,
        &json!({
            "input": [user]
        }),
    )?;
    append_inference_start(&writer, "inference-1", "turn-1", request)?;

    let response = writer.write_json_payload(
        RawPayloadKind::InferenceResponse,
        &json!({
            "response_id": "resp-1",
            "output_items": [
                readable_reasoning,
                function_call
            ]
        }),
    )?;
    append_inference_completion(&writer, "inference-1", "resp-1", response)?;
    start_turn(&writer, "turn-2")?;

    let followup = writer.write_json_payload(
        RawPayloadKind::InferenceRequest,
        &json!({
            "input": [
                user,
                encrypted_reasoning,
                function_call,
                {
                    "type": "function_call_output",
                    "call_id": "call-1",
                    "output": "31\n"
                }
            ]
        }),
    )?;
    append_inference_start(&writer, "inference-2", "turn-2", followup)?;

    let rollout = replay_bundle(temp.path())?;
    let first = &rollout.inference_calls["inference-1"];
    let second = &rollout.inference_calls["inference-2"];
    let output_item_id = rollout.threads["thread-root"].conversation_item_ids[3].clone();

    assert_eq!(
        second.request_item_ids,
        vec![
            first.request_item_ids[0].clone(),
            first.response_item_ids[0].clone(),
            first.response_item_ids[1].clone(),
            output_item_id,
        ],
    );
    assert_eq!(
        rollout.conversation_items[&first.response_item_ids[0]]
            .body
            .parts,
        vec![
            ConversationPart::Text {
                text: "need count".to_string(),
            },
            ConversationPart::Encoded {
                label: "encrypted_content".to_string(),
                value: "encoded-reasoning".to_string(),
            },
        ],
    );
    assert_eq!(rollout.conversation_items.len(), 4);
    assert_eq!(
        rollout.threads["thread-root"].conversation_item_ids,
        second.request_item_ids,
    );

    Ok(())
}

#[test]
fn encrypted_reasoning_upgrades_when_later_sighting_has_more_readable_body() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let writer = create_started_writer(&temp)?;
    start_turn(&writer, "turn-1")?;

    let user = message("user", "count files");
    // Both sightings carry the same encrypted identity, but each has a
    // different kind of readable evidence. The reducer should keep both
    // observations because text and summary are complementary.
    let text_only_reasoning = json!({
        "type": "reasoning",
        "content": [{"type": "text", "text": "need count"}],
        "summary": [],
        "encrypted_content": "encoded-reasoning"
    });
    let summary_only_reasoning = json!({
        "type": "reasoning",
        "summary": [{"type": "summary_text", "text": "counting files"}],
        "encrypted_content": "encoded-reasoning"
    });

    let first_request = writer.write_json_payload(
        RawPayloadKind::InferenceRequest,
        &json!({
            "input": [user, text_only_reasoning]
        }),
    )?;
    append_inference_start(&writer, "inference-1", "turn-1", first_request)?;
    start_turn(&writer, "turn-2")?;

    let second_request = writer.write_json_payload(
        RawPayloadKind::InferenceRequest,
        &json!({
            "input": [user, summary_only_reasoning]
        }),
    )?;
    append_inference_start(&writer, "inference-2", "turn-2", second_request)?;

    let rollout = replay_bundle(temp.path())?;
    let first = &rollout.inference_calls["inference-1"];
    let second = &rollout.inference_calls["inference-2"];
    let reasoning_item_id = &first.request_item_ids[1];

    // The reducer should keep one conversation item and merge the missing
    // readable kind without treating the second sighting as a conflict.
    assert_eq!(&second.request_item_ids[1], reasoning_item_id);
    assert_eq!(
        rollout.conversation_items[reasoning_item_id].body.parts,
        vec![
            ConversationPart::Text {
                text: "need count".to_string(),
            },
            ConversationPart::Summary {
                text: "counting files".to_string(),
            },
            ConversationPart::Encoded {
                label: "encrypted_content".to_string(),
                value: "encoded-reasoning".to_string(),
            },
        ],
    );
    assert_eq!(rollout.conversation_items.len(), 2);

    Ok(())
}

#[test]
fn same_encrypted_reasoning_with_different_text_reuses_first_readable_body() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let writer = create_started_writer(&temp)?;
    start_turn(&writer, "turn-1")?;

    let user = message("user", "count files");
    let request = writer.write_json_payload(
        RawPayloadKind::InferenceRequest,
        &json!({
            "input": [user]
        }),
    )?;
    append_inference_start(&writer, "inference-1", "turn-1", request)?;

    // The response is the first readable observation for this encrypted
    // reasoning blob, so it is the body later conflicting sightings must not
    // overwrite.
    let response = writer.write_json_payload(
        RawPayloadKind::InferenceResponse,
        &json!({
            "response_id": "resp-1",
            "output_items": [{
                "type": "reasoning",
                "content": [{"type": "text", "text": "first text"}],
                "summary": [],
                "encrypted_content": "encoded-reasoning"
            }]
        }),
    )?;
    append_inference_completion(&writer, "inference-1", "resp-1", response)?;
    start_turn(&writer, "turn-2")?;

    let conflicting_request = writer.write_json_payload(
        RawPayloadKind::InferenceRequest,
        &json!({
            "input": [
                user,
                {
                    "type": "reasoning",
                    "content": [{"type": "text", "text": "different text"}],
                    "summary": [],
                    "encrypted_content": "encoded-reasoning"
                }
            ]
        }),
    )?;
    append_inference_start(&writer, "inference-2", "turn-2", conflicting_request)?;

    let rollout = replay_bundle(temp.path())?;
    let first = &rollout.inference_calls["inference-1"];
    let second = &rollout.inference_calls["inference-2"];
    let reasoning_item_id = &first.response_item_ids[0];

    // Same encrypted identity still reuses the response item, but conflicting
    // readable text is not a safe upgrade.
    assert_eq!(
        second.request_item_ids,
        vec![first.request_item_ids[0].clone(), reasoning_item_id.clone(),],
    );
    assert_eq!(
        rollout.conversation_items[reasoning_item_id].body.parts,
        vec![
            ConversationPart::Text {
                text: "first text".to_string(),
            },
            ConversationPart::Encoded {
                label: "encrypted_content".to_string(),
                value: "encoded-reasoning".to_string(),
            },
        ],
    );
    assert_eq!(rollout.conversation_items.len(), 2);

    Ok(())
}

#[test]
fn model_visible_call_id_reuse_with_different_content_is_reducer_error() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let writer = create_started_writer(&temp)?;
    start_turn(&writer, "turn-1")?;

    let request = writer.write_json_payload(
        RawPayloadKind::InferenceRequest,
        &json!({
            "input": [{
                "type": "function_call",
                "name": "shell",
                "arguments": "{\"cmd\":\"cargo test\"}",
                "call_id": "call-1"
            }]
        }),
    )?;
    append_inference_start(&writer, "inference-1", "turn-1", request)?;
    start_turn(&writer, "turn-2")?;

    let conflicting_request = writer.write_json_payload(
        RawPayloadKind::InferenceRequest,
        &json!({
            "input": [{
                "type": "function_call",
                "name": "shell",
                "arguments": "{\"cmd\":\"cargo check\"}",
                "call_id": "call-1"
            }]
        }),
    )?;
    append_inference_start(&writer, "inference-2", "turn-2", conflicting_request)?;

    expect_replay_error(
        &temp,
        "model-visible call id call-1 was reused with different content",
    )
}

#[test]
fn unsupported_model_item_is_reducer_error() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let writer = create_started_writer(&temp)?;
    start_turn(&writer, "turn-1")?;

    let request = writer.write_json_payload(
        RawPayloadKind::InferenceRequest,
        &json!({
            "input": [
                {
                    "type": "new_unhandled_model_item",
                    "payload": "must not be silently skipped"
                }
            ]
        }),
    )?;
    append_inference_start(&writer, "inference-1", "turn-1", request)?;

    expect_replay_error(
        &temp,
        "unsupported model item type new_unhandled_model_item",
    )
}

#[test]
fn additional_tools_are_excluded_from_request_conversation() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let writer = create_started_writer(&temp)?;
    start_turn(&writer, "turn-1")?;

    let request = writer.write_json_payload(
        RawPayloadKind::InferenceRequest,
        &json!({
            "input": [
                {
                    "type": "additional_tools",
                    "role": "developer",
                    "tools": [{
                        "type": "function",
                        "name": "lookup",
                        "parameters": {"type": "object", "properties": {}}
                    }]
                },
                message("user", "find it")
            ]
        }),
    )?;
    append_inference_start(&writer, "inference-1", "turn-1", request)?;

    let rollout = replay_bundle(temp.path())?;
    let request_item_ids = &rollout.inference_calls["inference-1"].request_item_ids;

    assert_eq!(request_item_ids.len(), 1);
    assert_eq!(rollout.conversation_items.len(), 1);
    assert_eq!(
        rollout.conversation_items[&request_item_ids[0]].body,
        ConversationBody {
            parts: vec![ConversationPart::Text {
                text: "find it".to_string(),
            }],
        }
    );

    Ok(())
}

#[test]
fn missing_request_input_is_reducer_error() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let writer = create_started_writer(&temp)?;
    start_turn(&writer, "turn-1")?;

    let request = writer.write_json_payload(
        RawPayloadKind::InferenceRequest,
        &json!({
            "model": "gpt-test"
        }),
    )?;
    append_inference_start(&writer, "inference-1", "turn-1", request)?;

    expect_replay_error(&temp, "did not contain input")
}

#[test]
fn unknown_previous_response_id_is_reducer_error() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let writer = create_started_writer(&temp)?;
    start_turn(&writer, "turn-1")?;

    let request = writer.write_json_payload(
        RawPayloadKind::InferenceRequest,
        &json!({
            "previous_response_id": "resp-missing",
            "input": [message("user", "still here")]
        }),
    )?;
    append_inference_start(&writer, "inference-1", "turn-1", request)?;

    expect_replay_error(&temp, "unknown previous_response_id resp-missing")
}

#[test]
fn compaction_boundary_repeats_prefix_and_reuses_replacement_items() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let writer = create_started_writer(&temp)?;
    start_turn(&writer, "turn-1")?;

    let developer = message("developer", "follow repo rules");
    let user = message("user", "count files");
    let output = json!({
        "type": "function_call_output",
        "id": "output-1",
        "call_id": "call-1",
        "output": "full tool output"
    });
    let request = writer.write_json_payload(
        RawPayloadKind::InferenceRequest,
        &json!({
            "input": [developer, user, output]
        }),
    )?;
    append_inference_start(&writer, "inference-1", "turn-1", request)?;

    // Compaction trims tool results without changing their Responses item or call IDs.
    let mut trimmed_output = output;
    trimmed_output["output"] =
        json!("Output exceeded the available model context and was truncated");
    let summary = message("user", "summary from compacted history");
    let compaction_summary = json!({
        "type": "compaction",
        "encrypted_content": "encrypted-summary",
    });
    let checkpoint = writer.write_json_payload(
        RawPayloadKind::CompactionCheckpoint,
        &json!({
            "input_history": [developer, user, trimmed_output],
            "replacement_history": [user, summary, compaction_summary, trimmed_output]
        }),
    )?;
    writer.append_with_context(
        trace_context("turn-1"),
        RawTraceEventPayload::CompactionInstalled {
            compaction_id: "compaction-1".to_string(),
            checkpoint_payload: checkpoint,
        },
    )?;

    start_turn(&writer, "turn-2")?;
    let post_compaction_request = writer.write_json_payload(
        RawPayloadKind::InferenceRequest,
        &json!({
            "input": [developer, user, summary, compaction_summary, trimmed_output]
        }),
    )?;
    append_inference_start(&writer, "inference-2", "turn-2", post_compaction_request)?;

    let rollout = replay_bundle(temp.path())?;
    let first = &rollout.inference_calls["inference-1"];
    let second = &rollout.inference_calls["inference-2"];
    let compaction = &rollout.compactions["compaction-1"];

    assert_eq!(compaction.input_item_ids[..2], first.request_item_ids[..2]);
    assert_ne!(compaction.input_item_ids[2], first.request_item_ids[2]);
    assert_eq!(second.request_item_ids.len(), 5);
    assert_eq!(
        &second.request_item_ids[1..],
        compaction.replacement_item_ids.as_slice()
    );
    let marker = &rollout.conversation_items[&compaction.marker_item_id];
    assert_eq!(marker.kind, ConversationItemKind::CompactionMarker);
    assert_eq!(marker.body.parts, Vec::<ConversationPart>::new());
    assert_eq!(
        marker.produced_by,
        vec![ProducerRef::Compaction {
            compaction_id: "compaction-1".to_string()
        }],
    );
    assert_ne!(second.request_item_ids[0], first.request_item_ids[0]);
    assert_ne!(
        compaction.replacement_item_ids[0],
        first.request_item_ids[1]
    );
    assert_eq!(
        rollout.conversation_items[&compaction.replacement_item_ids[0]].produced_by,
        vec![ProducerRef::Compaction {
            compaction_id: "compaction-1".to_string()
        }],
    );
    assert_eq!(
        rollout.conversation_items[&compaction.replacement_item_ids[1]].produced_by,
        vec![ProducerRef::Compaction {
            compaction_id: "compaction-1".to_string()
        }],
    );
    assert_eq!(
        rollout.conversation_items[&compaction.replacement_item_ids[2]].channel,
        Some(ConversationChannel::Summary),
    );
    assert_eq!(
        rollout.conversation_items[&compaction.replacement_item_ids[2]].kind,
        ConversationItemKind::Message,
    );
    assert_eq!(
        rollout.conversation_items[&compaction.replacement_item_ids[2]]
            .body
            .parts,
        vec![ConversationPart::Encoded {
            label: "encrypted_content".to_string(),
            value: "encrypted-summary".to_string(),
        }],
    );
    assert_eq!(
        rollout.conversation_items[&first.request_item_ids[2]]
            .body
            .parts,
        vec![ConversationPart::Text {
            text: "full tool output".to_string(),
        }],
    );
    assert_eq!(
        rollout.conversation_items[&second.request_item_ids[4]]
            .body
            .parts,
        vec![ConversationPart::Text {
            text: "Output exceeded the available model context and was truncated".to_string(),
        }],
    );

    Ok(())
}

#[test]
fn context_compaction_boundary_repeats_prefix_and_reuses_replacement_items() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let writer = create_started_writer(&temp)?;
    start_turn(&writer, "turn-1")?;

    let developer = message("developer", "follow repo rules");
    let user = message("user", "count files");
    let request = writer.write_json_payload(
        RawPayloadKind::InferenceRequest,
        &json!({
            "input": [developer, user]
        }),
    )?;
    append_inference_start(&writer, "inference-1", "turn-1", request)?;

    let summary = message("user", "summary from compacted history");
    let compaction_summary = json!({
        "type": "context_compaction",
        "encrypted_content": "encrypted-summary",
    });
    let checkpoint = writer.write_json_payload(
        RawPayloadKind::CompactionCheckpoint,
        &json!({
            "input_history": [developer, user],
            "replacement_history": [user, summary, compaction_summary]
        }),
    )?;
    writer.append_with_context(
        trace_context("turn-1"),
        RawTraceEventPayload::CompactionInstalled {
            compaction_id: "compaction-1".to_string(),
            checkpoint_payload: checkpoint,
        },
    )?;

    start_turn(&writer, "turn-2")?;
    let post_compaction_request = writer.write_json_payload(
        RawPayloadKind::InferenceRequest,
        &json!({
            "input": [developer, user, summary, compaction_summary]
        }),
    )?;
    append_inference_start(&writer, "inference-2", "turn-2", post_compaction_request)?;

    let rollout = replay_bundle(temp.path())?;
    let compaction = &rollout.compactions["compaction-1"];

    assert_eq!(
        rollout.conversation_items[&compaction.replacement_item_ids[2]].channel,
        Some(ConversationChannel::Summary),
    );
    assert_eq!(
        rollout.conversation_items[&compaction.replacement_item_ids[2]].kind,
        ConversationItemKind::Message,
    );
    assert_eq!(
        rollout.conversation_items[&compaction.replacement_item_ids[2]]
            .body
            .parts,
        vec![ConversationPart::Encoded {
            label: "encrypted_content".to_string(),
            value: "encrypted-summary".to_string(),
        }],
    );

    Ok(())
}

#[test]
fn late_tool_start_links_model_call_and_output_versions_in_order() -> anyhow::Result<()> {
    late_tool_start_with_image_limit(/*body_limit*/ 2048)
}

#[test]
fn missing_image_preserves_message_order_and_late_tool_links() -> anyhow::Result<()> {
    late_tool_start_with_image_limit(/*body_limit*/ 512)
}

fn late_tool_start_with_image_limit(body_limit: usize) -> anyhow::Result<()> {
    let (temp, writer) =
        crate::writer::capture_tests::limited_trace(body_limit, /*bundle*/ 64 << 10)?;
    start_thread(&writer, ROOT_THREAD_ID, "/root")?;
    start_turn(&writer, "turn-1")?;

    // Cross the 9/10 item-ID boundary; one photo may be missing, but its message
    // and every subsequent request, tool and output retain their original positions.
    let mut input = vec![message("user", "run tests"); 6];
    input.push(
        json!({"type":"message", "id":"photo", "role":"user", "content":[
        {"type":"input_text","text":"before"},
        {"type":"input_image","image_url":format!("data:image/png;base64,{}", "x".repeat(1024))},
        {"type":"input_text","text":"after"}]}),
    );
    let request =
        writer.write_json_payload(RawPayloadKind::InferenceRequest, &json!({"input":input}))?;
    append_inference_start(&writer, "inference-1", "turn-1", request)?;

    let response = writer.write_json_payload(
        RawPayloadKind::InferenceResponse,
        &json!({
            "response_id": "resp-1",
            "output_items": [{
                "type": "function_call",
                "name": "exec_command",
                "arguments": "{\"cmd\":\"cargo test\"}",
                "call_id": "call-1"
            }]
        }),
    )?;
    append_inference_completion(&writer, "inference-1", "resp-1", response)?;
    start_turn(&writer, "turn-2")?;
    let followup = writer.write_json_payload(
        RawPayloadKind::InferenceRequest,
        &json!({
            "previous_response_id": "resp-1",
            "input": [{
                "type": "function_call_output",
                "call_id": "call-1",
                "output": "tests passed"
            }, {
                "type": "function_call_output",
                "call_id": "call-1",
                "output": "trimmed output"
            }]
        }),
    )?;
    append_inference_start(&writer, "inference-2", "turn-2", followup)?;

    // Buffered dispatch events may arrive after inference has recorded the outputs.
    writer.append_with_context(
        trace_context("turn-1"),
        RawTraceEventPayload::ToolCallStarted {
            tool_call_id: "tool-1".into(),
            model_visible_call_id: Some("call-1".to_string()),
            code_mode_runtime_tool_id: None,
            requester: crate::raw_event::RawToolCallRequester::Model,
            kind: ToolCallKind::ExecCommand,
            summary: ToolCallSummary::Generic {
                label: "exec_command".to_string(),
                input_preview: Some("cargo test".to_string()),
                output_preview: None,
            },
            invocation_payload: None,
        },
    )?;
    let runtime = writer.write_json_payload(
        RawPayloadKind::ToolRuntimeEvent,
        &json!({"command": ["cargo", "test"], "cwd": "/repo"}),
    )?;
    writer.append_with_context(
        trace_context("turn-1"),
        RawTraceEventPayload::ToolCallRuntimeStarted {
            kind: ToolCallKind::ExecCommand,
            tool_call_id: "tool-1".into(),
            runtime_payload: runtime,
        },
    )?;

    writer.append_with_context(
        trace_context("turn-1"),
        RawTraceEventPayload::ToolCallEnded {
            tool_call_id: "tool-1".into(),
            status: ExecutionStatus::Completed,
            result_payload: None,
        },
    )?;

    drop(writer);
    let rollout = replay_bundle(temp.path())?;
    let first_inference = &rollout.inference_calls["inference-1"];
    let second_inference = &rollout.inference_calls["inference-2"];
    let tool_call = &rollout.tool_calls["tool-1"];
    let photo = &rollout.conversation_items[&first_inference.request_item_ids[6]];
    assert_eq!(photo.responses_item_id.as_deref(), Some("photo"));
    let [
        ConversationPart::Text { text: before },
        ConversationPart::PayloadRef { raw_payload_id, .. },
        ConversationPart::Text { text: after },
    ] = photo.body.parts.as_slice()
    else {
        panic!("expected an image between its two text parts");
    };
    assert_eq!((before.as_str(), after.as_str()), ("before", "after"));
    assert_eq!(
        rollout.raw_payloads[raw_payload_id].is_complete(),
        body_limit >= 1024
    );
    assert_eq!(
        second_inference.request_item_ids[..7],
        first_inference.request_item_ids
    );
    let output_item_ids = &second_inference.request_item_ids[8..];

    assert_eq!(
        first_inference.tool_call_ids_started_by_response,
        vec![crate::ToolCallId::from("tool-1")],
    );
    assert_eq!(
        tool_call.model_visible_call_item_ids,
        first_inference.response_item_ids,
    );
    assert_eq!(tool_call.model_visible_output_item_ids, output_item_ids,);
    assert_eq!(
        rollout.terminal_operations["terminal_operation:1"].model_observations[0].output_item_ids,
        output_item_ids,
    );
    for output_item_id in output_item_ids {
        assert_eq!(
            rollout.conversation_items[output_item_id].produced_by,
            vec![ProducerRef::Tool {
                tool_call_id: "tool-1".into(),
            }],
        );
    }

    Ok(())
}

#[test]
fn inference_start_rejects_unknown_codex_turn() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let writer = create_started_writer(&temp)?;

    let request = writer.write_json_payload(
        RawPayloadKind::InferenceRequest,
        &json!({
            "input": [message("user", "hello")]
        }),
    )?;
    append_inference_start(&writer, "inference-1", "turn-missing", request)?;

    expect_replay_error(&temp, "referenced unknown codex turn turn-missing")
}
