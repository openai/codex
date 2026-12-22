//! Verify captured catalog definitions and history attachments reach outgoing model requests.

use std::collections::BTreeMap;
use std::sync::Arc;

use codex_core::config::Config;
use codex_extension_api::ExtensionRegistryBuilder;
use codex_history_notes_extension::install;
use codex_login::AuthHeaders;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_protocol::openai_models::ModelTokenBudgetConfig;
use codex_protocol::openai_models::ToolMode;
use core_test_support::context_snapshot;
use core_test_support::context_snapshot::ContextSnapshotOptions;
use core_test_support::responses;
use core_test_support::test_codex::TestCodexBuilder;
use core_test_support::test_codex::test_codex;
use http::HeaderMap;
use pretty_assertions::assert_eq;
use serde_json::json;
use wiremock::Mock;
use wiremock::ResponseTemplate;
use wiremock::matchers::body_partial_json;
use wiremock::matchers::method;
use wiremock::matchers::path;

const PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR4nGNgAAIAAAUAAXpeqz8AAAAASUVORK5CYII=";

const NATIVE_TOOLS: [(&str, &str, &[&str]); 2] = [
    (
        "history",
        "",
        &["list_windows", "list_items", "read_item", "search_contents"],
    ),
    (
        "notes",
        "   ",
        &[
            "list_files_by_prefix",
            "read_file",
            "search_contents",
            "append_to_file",
            "write_file",
        ],
    ),
];

fn harness_budget() -> ModelTokenBudgetConfig {
    ModelTokenBudgetConfig {
        enabled: true,
        use_history_notes_extension: true,
        history_notes_tools_in_code_mode: false,
        history_notes_api_version: Some("harness_v1".to_string()),
        reminder_threshold_tokens: 6_144,
        reminder_message_template: "{n_remaining} tokens remain.".into(),
        guidance_message: "Save state before resetting context.".into(),
        auto_compact_fallback_prompt: "Save important state.".into(),
        auto_compact_fallback_buffer_tokens: 16_384,
    }
}

fn hosted_history() -> TestCodexBuilder {
    let auth = CodexAuth::Headers(AuthHeaders::new(HeaderMap::new()));
    let mut extensions = ExtensionRegistryBuilder::<Config>::new();
    install(
        &mut extensions,
        AuthManager::from_auth_for_testing(auth.clone()),
    );
    test_codex()
        .with_auth(auth)
        .with_extensions(Arc::new(extensions.build()))
        .with_config(|config| {
            config.model_provider.name = "OpenAI".to_string();
        })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn history_images_reach_the_next_model_request() -> Result<(), Box<dyn std::error::Error>> {
    let server = responses::start_mock_server().await;
    Mock::given(method("POST"))
        .and(path("/v1/alpha/history/v2/read_item"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "encrypted_output": "opaque-history-text",
            "images": [
                {"data": PNG, "mime_type": "image/png", "detail": "original"},
                {"data": PNG, "mime_type": "image/png", "detail": "high"},
                {"data": PNG, "mime_type": "image/png", "detail": "auto"}
            ]
        })))
        .mount(&server)
        .await;
    let requests = responses::mount_sse_sequence(
        &server,
        vec![
            responses::sse(vec![
                responses::ev_function_call_with_namespace(
                    "read-history",
                    "history",
                    "read_item",
                    &json!({"window_id": "window", "item_id": "item"}).to_string(),
                ),
                responses::ev_completed("first-response"),
            ]),
            responses::sse(vec![
                responses::ev_assistant_message("assistant", "done"),
                responses::ev_completed("second-response"),
            ]),
        ],
    )
    .await;
    let parameters = json!({
        "type": "object", "description": "Catalog read parameters",
        "properties": {"window_id": {"type": "string"}, "item_id": {"type": "string"}},
        "required": ["window_id", "item_id"]
    });
    let catalog_parameters = parameters.clone();
    let settings = "features.token_budget = false\n\
                    tools.history = true\n\
                    tools.notes.enabled = true\n";
    let home = Arc::new(tempfile::tempdir()?);
    std::fs::write(home.path().join("config.toml"), settings)?;
    let test = hosted_history()
        .with_home(home)
        .with_model_info_override("gpt-5.5", move |model_info| {
            model_info.supports_experimental_context = true;
            let mut messages = json!({});
            for (namespace, description, names) in NATIVE_TOOLS {
                messages[namespace] = json!({"namespace_description": description});
                for name in names {
                    messages[namespace][*name] =
                        json!({"description": format!("Catalog {namespace}.{name}")});
                }
            }
            messages["history"]["read_item"]["parameters"] = json!(catalog_parameters.to_string());
            model_info.model_messages.get_or_insert_default().tools =
                Some(serde_json::from_value(messages).expect("native catalog messages"));
        })
        .build_with_auto_env(&server)
        .await?;
    test.submit_text_turn("Read the image from history.")
        .await?;
    let requests = requests.requests();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        let body = request.body_json();
        let tools = body["tools"].as_array().expect("tools");
        assert!(!tools.iter().any(|tool| tool["name"] == "new_context"));
        for (name, description, tool_names) in NATIVE_TOOLS {
            let namespace = tools
                .iter()
                .find(|tool| tool["name"] == name)
                .expect("native namespace");
            assert_eq!(namespace["description"], description);
            let tools = namespace["tools"].as_array().expect("namespace tools");
            assert_eq!(
                tools
                    .iter()
                    .map(|tool| (
                        tool["name"].as_str().unwrap(),
                        tool["description"].as_str().unwrap().to_string(),
                    ))
                    .collect::<BTreeMap<_, _>>(),
                tool_names
                    .iter()
                    .map(|tool| (*tool, format!("Catalog {name}.{tool}")))
                    .collect(),
            );
            if name == "history" {
                assert_eq!(
                    tools
                        .iter()
                        .find(|tool| tool["name"] == "read_item")
                        .unwrap()["parameters"],
                    parameters
                );
            }
        }
    }
    assert_eq!(
        requests[1].function_call_output("read-history")["output"],
        json!([
                {"type": "encrypted_content", "encrypted_content": "opaque-history-text"},
                {"type": "input_image", "image_url": format!("data:image/png;base64,{PNG}"), "detail": "original"},
                {"type": "input_image", "image_url": format!("data:image/png;base64,{PNG}"), "detail": "original"},
                {"type": "input_image", "image_url": format!("data:image/png;base64,{PNG}"), "detail": "original"}
        ])
    );
    insta::assert_snapshot!(context_snapshot::format_request_history_snapshot(
        "History/Notes catalog definitions preserve empty and whitespace namespace descriptions, and history images reach the next model request.",
        &requests,
        &ContextSnapshotOptions::default()
            .rewrite_known_segments()
            .include_request_settings(),
    ));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn code_mode_can_use_history_without_echoing_it() -> Result<(), Box<dyn std::error::Error>> {
    let server = responses::start_mock_server().await;
    let hint = "recent-note-".repeat(400);
    Mock::given(method("POST"))
        .and(path("/v1/alpha/notes/v2/thread_hint"))
        .and(wiremock::matchers::header(
            "x-codex-memento-version",
            "harness_v1",
        ))
        .and(wiremock::matchers::header("x-codex-model-slug", "gpt-5.5"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"text": hint})))
        .mount(&server)
        .await;
    let plain_arguments = |req: &wiremock::Request| {
        req.headers
            .get("x-codex-memento-version")
            .is_some_and(|v| v == "harness_v1")
            && req
                .headers
                .get("x-codex-model-slug")
                .is_some_and(|v| v == "gpt-5.5")
            && !req
                .headers
                .contains_key("x-openai-encrypted-tool-arguments")
    };
    let mut hits = Vec::new();
    for i in 1..=4 {
        let location = json!({"window_id": format!("window-{i}"), "item_id": format!("item-{i}")});
        Mock::given(method("POST"))
            .and(path("/v1/alpha/history/v2/read_item"))
            .and(plain_arguments)
            .and(body_partial_json(&location))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "content": format!("private-match-{i}")
            })))
            .expect(1)
            .mount(&server)
            .await;
        hits.push(location);
    }
    Mock::given(method("POST"))
        .and(path("/v1/alpha/history/v2/search_contents"))
        .and(plain_arguments)
        .and(body_partial_json(json!({"query": "fixture"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "results": hits, "n_returned": 4
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/alpha/notes/v2/write_file"))
        .and(plain_arguments)
        .and(body_partial_json(json!({"path": "checkpoint/"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "error": "Invalid path. Remove duplicate or trailing slashes."
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/alpha/notes/v2/write_file"))
        .and(plain_arguments)
        .and(body_partial_json(
            json!({"path": "checkpoint", "text": "private-match-2"}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"new_line_count":1})))
        .expect(1)
        .mount(&server)
        .await;
    let script = r#"
const memento = ALL_TOOLS.filter(t => /^(history|notes)__/.test(t.name));
if (memento.length !== 9) throw new Error("Missing history or notes tools");
for (const tool of memento) {
    const signature = tool.signature ?? tool.description;
    if (!signature.includes("Promise<{")) throw new Error(signature);
}
const query = "fixture";
const search = await tools.history__search_contents({query});
const items = [];
for (const {window_id, item_id} of search.results.slice(0, 4)) {
    const item = await tools.history__read_item({window_id, item_id});
    items.push(item.content);
}
try {
    await tools.notes__write_file({path:"checkpoint/", text:items[1]});
} catch (error) {
    text(String(error));
}
const saved = await tools.notes__write_file({path:"checkpoint", text:items[1]});
text("saved " + saved.new_line_count);
"#;
    let captured = responses::mount_sse_sequence(
        &server,
        vec![
            responses::sse(vec![
                responses::ev_custom_tool_call("cell", "exec", script),
                responses::ev_completed("turn1"),
            ]),
            responses::sse(vec![
                responses::ev_assistant_message("msg", "done"),
                responses::ev_completed("turn2"),
            ]),
        ],
    )
    .await;
    let test = hosted_history()
        .with_model_info_override("gpt-5.5", |model| {
            model.supports_experimental_context = true;
            // Other tools may be direct. Memento itself must only be available in JS.
            model.tool_mode = Some(ToolMode::CodeMode);
            model.model_messages.get_or_insert_default().token_budget =
                Some(ModelTokenBudgetConfig {
                    history_notes_tools_in_code_mode: true,
                    ..harness_budget()
                });
        })
        .build_with_auto_env(&server)
        .await?;
    test.submit_text_turn("Read the first four history matches and save the second to notes.")
        .await?;
    let calls = captured.requests();
    assert_eq!(calls.len(), 2);
    for (namespace, _, names) in NATIVE_TOOLS {
        for name in names {
            assert_eq!(calls[0].tool_by_name(namespace, name), None);
        }
    }
    let outputs = calls[0].inputs_of_type("function_call_output");
    let thread_hint = outputs
        .iter()
        .find(|item| item["namespace"] == "agent" && item["name"] == "thread_hint")
        .and_then(|item| item["output"].as_str())
        .ok_or("missing agent.thread_hint")?;
    assert!(thread_hint.contains(&hint));
    let output = calls[1].custom_tool_call_output("cell")["output"].to_string();
    assert!(
        output.contains("Invalid path. Remove duplicate or trailing slashes."),
        "{output}"
    );
    assert!(output.contains("saved 1"), "{output}");
    assert!(
        !calls[1].body_json()["input"]
            .to_string()
            .contains("private-match-")
    );
    insta::assert_snapshot!(context_snapshot::format_request_history_snapshot(
        "Code Mode reads four history matches, catches a rejected note write, and saves the second match at the corrected path.",
        &calls,
        &ContextSnapshotOptions::default()
            .rewrite_known_segments()
            .include_request_settings(),
    ));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tools_and_recent_notes_are_independent() -> Result<(), Box<dyn std::error::Error>> {
    check_tool_selection(/*rollover*/ true).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tool_selection_with_summaries() -> Result<(), Box<dyn std::error::Error>> {
    check_tool_selection(/*rollover*/ false).await
}

async fn check_tool_selection(rollover: bool) -> Result<(), Box<dyn std::error::Error>> {
    for (history, notes) in [(false, false), (true, false), (false, true), (true, true)] {
        for recent in ["none", "names", "content"] {
            let preload = recent != "none";
            let server = responses::start_mock_server().await;
            Mock::given(method("POST"))
                .and(path("/v1/alpha/notes/v2/thread_hint"))
                .respond_with(|request: &wiremock::Request| {
                    let text = match request.headers.get("x-codex-memento-version") {
                        Some(value) if value == "harness_v1" => {
                            "Recent notes: checkpoint (note body)"
                        }
                        None => "Recent notes: checkpoint",
                        Some(other) => panic!("unexpected version {other:?}"),
                    };
                    ResponseTemplate::new(200).set_body_json(json!({"text": text}))
                })
                .expect(u64::from(preload))
                .mount(&server)
                .await;
            let settings = format!(
                "features.token_budget = {rollover}\n\
                 [tools]\n\
                 history = {history}\n\
                 notes = {{ enabled = {notes}, recent = '{recent}' }}\n"
            );
            let home = Arc::new(tempfile::tempdir()?);
            std::fs::write(home.path().join("config.toml"), settings)?;
            let test = hosted_history()
                .with_model_info_override("gpt-5.5", |model| {
                    model.model_messages.get_or_insert_default().token_budget =
                        Some(harness_budget());
                })
                .with_home(home)
                .with_config(|config| {
                    config.model_context_window = Some(100_000);
                })
                .build_with_auto_env(&server)
                .await?;
            let mock = responses::mount_sse_once(&server, responses::sse_completed("done")).await;
            test.submit_text_turn("Inspect the checkpoint.").await?;
            let request = mock.single_request();
            let metadata = request.turn_metadata_header();
            let body = request.body_json();
            let tools = body["tools"].as_array().ok_or("missing tools")?;
            let has = |name: &str| tools.iter().any(|tool| tool["name"] == name);
            assert_eq!(
                (
                    has("history"),
                    has("notes"),
                    has("new_context"),
                    metadata["history_ingest_requested"].as_bool()
                ),
                (history, notes, rollover, history.then_some(true))
            );
            let hints = request.thread_hints();
            assert_eq!(hints.len(), usize::from(history || notes || preload));
            assert_eq!(
                hints
                    .iter()
                    .any(|hint| hint.contains("Recent notes: checkpoint")),
                preload
            );
            assert_eq!(
                hints.iter().any(|hint| hint.contains("note body")),
                recent == "content"
            );
            server.verify().await;
        }
    }
    Ok(())
}
