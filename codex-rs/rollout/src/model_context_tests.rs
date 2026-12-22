use super::*;
use crate::ReverseJsonlScanner;
use crate::ScanOutcome;
use pretty_assertions::assert_eq;
use std::io::Cursor;

fn completion(item: Value) -> Value {
    json!({
        "type": "event_msg",
        "payload": {
            "type": "item_completed",
            "thread_id": "00000000-0000-0000-0000-000000000001",
            "turn_id": "turn",
            "completed_at_ms": 1,
            "item": item
        }
    })
}

fn mcp_completion(arguments: Value) -> Value {
    completion(json!({
        "type": "McpToolCall", "id": "call", "server": "codex_apps",
        "tool": "lookup", "status": "completed", "arguments": arguments,
        "result": {"content": [], "structuredContent": {"ratio": 0.125, "arguments": [1, 2]}}
    }))
}

#[test]
fn model_context_omits_only_arguments_and_results_for_non_widget_mcp_calls() -> anyhow::Result<()> {
    let small = mcp_completion(json!({"link_id": "requested"}));
    let large = mcp_completion(json!({"rows": vec![json!({"value": "δ"}); 1024]}));
    assert!(project_mcp_completion(&large.to_string()).is_some());
    let mut large_result = small.clone();
    large_result["payload"]["item"]["result"]["structuredContent"]["arguments"] =
        json!("x".repeat(8192));

    let mut failed = large.clone();
    let call = failed["payload"]["item"].as_object_mut().unwrap();
    call["status"] = json!("failed");
    call.insert("error".into(), json!({"message": "failed"}));
    call.remove("result");

    for mut record in [small, large, large_result, failed] {
        let projected = parse_model_context_item(&record.to_string())?;
        let call = record["payload"]["item"].as_object_mut().unwrap();
        call["arguments"] = Value::Null;
        call.remove("result");
        assert_eq!(serde_json::to_value(projected)?, record);
    }
    Ok(())
}

#[test]
fn reverse_model_context_scan_checks_the_line_envelope() -> anyhow::Result<()> {
    let mut record = mcp_completion(json!({"data": "x".repeat(8192)}));
    let missing_timestamp = record.to_string();
    record["timestamp"] = json!("2025-01-03T13:00:01Z");
    let valid = record.to_string();
    record["ordinal"] = json!("invalid");
    let mut scanner = ReverseJsonlScanner::new(Cursor::new(format!(
        "{valid}\n{missing_timestamp}\n{record}\n"
    )))?;
    for _ in 0..2 {
        assert!(matches!(
            scanner.scan_next_model_context_item()?,
            Some(ScanOutcome::Rejected(_))
        ));
    }
    let Some(ScanOutcome::Parsed(item)) = scanner.scan_next_model_context_item()? else {
        anyhow::bail!("expected the valid item");
    };
    assert_eq!(
        serde_json::to_value(item)?,
        serde_json::to_value(parse_model_context_item(&valid)?)?
    );
    assert!(scanner.scan_next_model_context_item()?.is_none());
    Ok(())
}

#[test]
fn model_context_omits_only_command_output() -> anyhow::Result<()> {
    let mut record = completion(json!({
        "type": "CommandExecution", "id": "cmd", "command": ["ls"],
        "cwd": "file:///tmp", "parsed_cmd": [], "source": "agent",
        "status": "completed", "aggregated_output": "stdout", "exit_code": 0
    }));
    let projected = parse_model_context_item(&record.to_string())?;
    record["payload"]["item"]
        .as_object_mut()
        .unwrap()
        .remove("aggregated_output");
    assert_eq!(serde_json::to_value(projected)?, record);
    Ok(())
}

#[test]
fn model_context_preserves_the_requested_widget_account() -> anyhow::Result<()> {
    let mut record = mcp_completion(json!({"link_id": "requested", "data": "x".repeat(8192)}));
    let call = &mut record["payload"]["item"];
    call["mcpAppResourceUri"] = json!("ui://widget");
    call["connectorId"] = json!("app");
    call["linkId"] = json!("resolved");
    let encoded = record.to_string();
    let escaped = encoded.replace("mcpAppResourceUri", r"mcpAppResource\u0055ri");
    let call = record["payload"]["item"].as_object_mut().unwrap();
    call["arguments"] = json!({"link_id": "requested"});
    call.remove("result");
    for input in [encoded, escaped] {
        let replay = parse_model_context_item(&input)?;
        assert_eq!(serde_json::to_value(replay)?, record);
    }
    Ok(())
}

#[test]
fn model_context_rejects_missing_arguments_even_when_the_result_is_large() {
    let mut record = mcp_completion(Value::Null);
    let call = record["payload"]["item"].as_object_mut().unwrap();
    call.remove("arguments");
    call["result"]["structuredContent"] = json!("x".repeat(8192));
    let encoded = record.to_string();
    assert!(parse_model_context_item(&encoded).is_err());
}

#[test]
fn model_context_preserves_function_arguments_with_an_mcp_marker() -> anyhow::Result<()> {
    let record = json!({
        "type": "response_item",
        "payload": {
            "type": "function_call",
            "name": "McpToolCall",
            "call_id": "call",
            "arguments": "x".repeat(8192)
        }
    });
    let replay = parse_model_context_item(&record.to_string())?;
    assert_eq!(serde_json::to_value(replay)?, record);
    Ok(())
}

#[test]
fn model_context_keeps_mcp_arguments_until_completion() -> anyhow::Result<()> {
    let mut record = mcp_completion(json!({"rows": "x".repeat(8192)}));
    let event = record["payload"].as_object_mut().unwrap();
    event["type"] = json!("item_started");
    event.remove("completed_at_ms");
    event.insert("started_at_ms".into(), json!(1));
    let call = event["item"].as_object_mut().unwrap();
    call["status"] = json!("inProgress");
    call.remove("result");

    let item = parse_model_context_item(&record.to_string())?;
    assert_eq!(serde_json::to_value(item)?, record);
    Ok(())
}
