//! Checks opt-in signatures and the legacy catalog through Code Mode.

use super::super::code_mode::custom_tool_output_last_non_empty_text;
use super::super::rmcp_client::remote_aware_environment_id;
use super::super::rmcp_client::remote_aware_stdio_server_bin;
use super::*;
use anyhow::Context;
use pretty_assertions::assert_eq;

#[test_case::test_case(ToolMode::CodeModeOnly, None, true, true; "runtime_structured")]
#[test_case::test_case(ToolMode::CodeModeOnly, None, false, false; "runtime_legacy")]
#[test_case::test_case(ToolMode::CodeModeOnly, Some(true), false, true; "model_enables")]
#[test_case::test_case(ToolMode::CodeModeOnly, Some(false), true, false; "model_disables")]
#[test_case::test_case(ToolMode::CodeMode, None, false, false; "with_direct_tools")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn code_mode_all_tools_schema(
    tool_mode: ToolMode,
    model_override: Option<bool>,
    runtime_feature: bool,
    structured: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_wine_exec!(Ok(()), "requires a Windows test_stdio_server binary");
    let server = start_mock_server().await;
    let command = remote_aware_stdio_server_bin()?;
    let environment_id = remote_aware_environment_id();
    let test = test_codex()
        .with_model("gpt-5.5")
        .with_config(move |config| {
            configure_scenario_catalog(config);
            if runtime_feature {
                config
                    .features
                    .enable(Feature::CodeModeAllToolsSchema)
                    .expect("enable structured tool catalog");
            }
            config
                .mcp_servers
                .set(HashMap::from([(
                    "catalog".to_string(),
                    serde_json::from_value(json!({
                        "command": command,
                        "environment_id": environment_id,
                        "cwd": config.cwd,
                        "env": {"MCP_TEST_SERVER_INSTRUCTIONS": "Catalog tools."},
                        "enabled_tools": ["echo"],
                        "default_tools_approval_mode": "approve"
                    }))
                    .expect("MCP config"),
                )]))
                .expect("set MCP servers");
        })
        .with_model_info_override("gpt-5.5", move |model| {
            model.code_mode_all_tools_schema = model_override;
            model.tool_mode = Some(tool_mode);
            model.model_messages.as_mut().expect("model messages").tools = Some(
                serde_json::from_value(json!({
                    "functions_namespace_functions_description_prefixes": {
                        "exec_command": "Shell guidance."
                    },
                    "indirect_description_prefixes": {
                        "mcp_servers": {"catalog": "Use for catalog checks."}
                    }
                }))
                .expect("tool messages"),
            );
        })
        .build_with_auto_env(&server)
        .await?;
    wait_for_mcp_server(&test.codex, "catalog").await?;
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_custom_tool_call(
                    "catalog",
                    "exec",
                    r#"
const names = ["view_image", "apply_patch", "mcp__catalog__echo", "exec_command", "write_stdin"];
const entries = names.map(name => ALL_TOOLS.find(tool => tool.name === name));
text(JSON.stringify(entries, null, 2));
const echo = entries[2];
text({echo: (await tools[echo.name]({message: "catalog works"})).structuredContent.echo});
"#,
                ),
                ev_completed("catalog-response"),
            ]),
            sse(vec![
                ev_assistant_message("done", "Catalog inspected and echo called."),
                ev_completed("done-response"),
            ]),
        ],
    )
    .await;
    test.submit_turn("Inspect the shell, image, patch, and echo tools, then call echo.")
        .await?;
    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    let output =
        custom_tool_output_last_non_empty_text(&requests[1], "catalog").expect("catalog result");
    let result: serde_json::Value = serde_json::from_str(&output)
        .with_context(|| format!("catalog execution output: {output}"))?;
    assert_eq!(
        result,
        json!({
            "echo": "ECHOING: catalog works",
        })
    );
    let output = requests[1].custom_tool_call_output("catalog");
    let entries = output["output"]
        .as_array()
        .context("catalog output items")?
        .iter()
        .filter_map(|item| item["text"].as_str())
        .find_map(|text| serde_json::from_str::<Vec<serde_json::Value>>(text).ok())
        .context("catalog entries")?;
    let names = [
        "view_image",
        "apply_patch",
        "mcp__catalog__echo",
        "exec_command",
        "write_stdin",
    ];
    assert_eq!(entries.len(), names.len());
    for (entry, name) in entries.iter().zip(names) {
        assert_eq!(entry["name"], name);
        let description = entry["description"].as_str().context("tool description")?;
        assert_eq!(description.contains("exec tool declaration:"), !structured);
        if name == "exec_command" {
            assert!(description.starts_with("Shell guidance."));
        }
        let entry = entry.as_object().context("catalog entry")?;
        assert_eq!(entry.len(), if structured { 3 } else { 2 });
        if structured {
            let signature = entry["signature"].as_str().context("tool signature")?;
            assert!(signature.starts_with(&format!("{name}(")));
            assert!(signature.ends_with(">;"));
        }
    }
    let echo_description = entries[2]["description"]
        .as_str()
        .context("echo description")?;
    assert!(echo_description.contains("Use for catalog checks."));
    assert!(echo_description.contains("Catalog tools."));
    if structured {
        assert_eq!(
            entries[1]["signature"],
            "apply_patch(input: string): Promise<unknown>;"
        );
    }
    let body = requests[0].body_json();
    let tools = body["tools"].as_array().expect("request tools array");
    let exec = tools
        .iter()
        .find(|tool| tool["name"] == "exec")
        .expect("exec tool definition")["description"]
        .as_str()
        .expect("exec tool description");
    assert_eq!(
        exec.contains("{ name, description, signature }"),
        structured
    );
    assert_eq!(exec.contains("{ name, description }"), !structured);
    // Request snapshots hash the catalog, so show the actual parameter comments too.
    let mut limits = Vec::new();
    for (entry, name) in entries.iter().zip(names) {
        if !matches!(name, "exec_command" | "write_stdin") {
            continue;
        }
        let field = if structured {
            "signature"
        } else {
            "description"
        };
        let declaration = entry[field].as_str().context("shell declaration")?;
        if tool_mode == ToolMode::CodeMode {
            let direct = tools
                .iter()
                .find(|tool| tool["name"] == name)
                .context("direct shell tool")?;
            assert_eq!(direct["description"], declaration);
            assert_eq!(
                direct["parameters"]["properties"]["max_output_tokens"]["description"],
                "Output token budget. Defaults to 10000 tokens; larger requests may be capped by policy."
            );
        } else {
            assert!(exec.contains(declaration));
        }
        let lines = declaration.lines().collect::<Vec<_>>();
        let limit = lines
            .windows(2)
            .find(|pair| pair[1].trim_start().starts_with("max_output_tokens?"))
            .context("max_output_tokens parameter")?;
        limits.push(format!("{name}\n{}", limit.join("\n")));
    }
    insta::assert_snapshot!(
        "code_mode_shell_output_limit_description",
        limits.join("\n")
    );
    Ok(())
}
