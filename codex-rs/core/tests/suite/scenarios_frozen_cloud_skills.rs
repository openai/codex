//! Frozen cloud skills remain available alongside a named executor and use native skill tools.

use super::super::code_mode::custom_tool_output_last_non_empty_text;
use super::*;
use codex_core::CloudCatalogRefreshPolicy;
use codex_skills_extension::FrozenCloudSkillProvider;
use core_test_support::responses::ResponsesRequest;
use core_test_support::responses::namespace_child_tool;
use pretty_assertions::assert_eq;

fn frozen_cloud_test(discovery_v2: bool) -> Result<TestCodexBuilder> {
    let workspace = tempfile::tempdir()?;
    let path = workspace.path().join("skills.json");
    fs::write(
        &path,
        json!({"skills": [{
            "package": "skill://demo/work", "name": "demo:work",
            "description": "Inspect and explain the requested work.",
            "alias_root": "skill://demo", "main_resource": "skill://demo/work/SKILL.md",
            "resources": {
                "skill://demo/work/SKILL.md": "# Work\nInspect the inputs before explaining the result.\n",
                "skill://demo/work/guide.md": "Check both inputs."
            }
        }]})
        .to_string(),
    )?;
    let provider = FrozenCloudSkillProvider::from_file(&path)?;
    fs::remove_file(path)?;
    let mut extensions = ExtensionRegistryBuilder::<Config>::new();
    install_with_providers(
        &mut extensions,
        SkillProviders::new()
            .with_cloud_provider(Arc::new(provider))
            .with_executor_provider(Arc::new(
                ExecutorSkillProvider::new_with_restriction_product(
                    /*restriction_product*/ None,
                ),
            )),
        |config: &Config| SkillsExtensionConfig {
            include_instructions: true,
            omit_descriptions: false,
            max_context_tokens: config.skill_max_context_tokens,
            bundled_skills_enabled: false,
            cloud_skill_enabled: true,
            catalog_layout: config.skill_catalog_layout,
            catalog_deltas_enabled: config.features.enabled(Feature::SkillCatalogDeltas),
        },
    );
    Ok(test_codex()
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        // A local executor attachment would disable cloud skills.
        .with_exec_server_url("none")
        .with_extensions(Arc::new(extensions.build()))
        .with_config(move |config| {
            configure_scenario_catalog(config);
            config.cloud_skill_enabled = true;
            config
                .features
                .set_enabled(Feature::ExecutorCapabilityDiscoveryV2, discovery_v2)
                .expect("configure discovery version");
        }))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frozen_cloud_skills_with_named_executor_request_history() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let workspace = tempfile::tempdir()?;
    let server = start_mock_server().await;
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_function_call_with_namespace(
                    "list-skills",
                    "skills",
                    "list",
                    r#"{"authority":{"kind":"cloud"}}"#,
                ),
                ev_completed("listed"),
            ]),
            sse(vec![
                ev_function_call_with_namespace(
                    "read-work",
                    "skills",
                    "read",
                    r#"{"package":"c0/work","source":{"kind":"cloud"}}"#,
                ),
                ev_completed("read"),
            ]),
            sse(vec![
                ev_assistant_message("answer", "I read the frozen work instructions."),
                ev_completed("done"),
            ]),
        ],
    )
    .await;
    let test = frozen_cloud_test(/*discovery_v2*/ true)?
        .with_model("gpt-6-astra")
        .build(&server)
        .await?;
    test.codex
        .refresh_cloud_plugins(CloudCatalogRefreshPolicy::Standard)
        .await
        .expect("explicit startup discovery");
    let executor = core_test_support::exec_server::ExecServerProcess::start_with_version("0.164.0")
        .await
        .expect("executor fixture");
    test.thread_manager
        .environment_manager()
        .upsert_environment(
            "work-env".into(),
            executor.websocket_url.clone(),
            /*connect_timeout*/ None,
        )?;
    let cwd = PathUri::from_host_native_path(fs::canonicalize(workspace.path())?)?;
    test.submit_turn_with_environments(
        "List the cloud skills, then read the work skill.",
        Some(vec![TurnEnvironmentSelection {
            environment_id: "work-env".into(),
            cwd: cwd.clone(),
            workspace_roots: vec![cwd],
            selected_capability_roots: Default::default(),
            config: EnvironmentConfigState::FromThread,
        }]),
    )
    .await?;
    let requests = mock.requests();
    assert_eq!(requests.len(), 3);
    let output: serde_json::Value = serde_json::from_str(
        &mock
            .function_call_output_text("read-work")
            .expect("frozen skill read"),
    )?;
    assert_eq!(
        output,
        json!({
            "resource": "skill://demo/work/SKILL.md",
            "contents": "# Work\nInspect the inputs before explaining the result.\n",
            "installations": [{
                "package": "skill://demo/work", "resource": "skill://demo/work/SKILL.md",
            }],
            "next_cursor": null,
        })
    );
    let mut bodies = requests
        .iter()
        .map(ResponsesRequest::body_json)
        .collect::<Vec<_>>();
    // Cargo and Bazel can serialize embedded JSON in different key orders.
    // Preserve every output value while normalizing before truncation and hashing.
    for body in &mut bodies {
        for item in body["input"].as_array_mut().expect("request input") {
            if item["type"] == "function_call_output"
                && let Some(serde_json::Value::String(output)) = item.get_mut("output")
            {
                *output = context_snapshot::normalize_json_lines(output);
            }
        }
    }
    insta::assert_snapshot!(
        "frozen_cloud_skills_with_named_executor_request_history",
        context_snapshot::format_context_snapshot(
            "A cloud parent lists and reads a frozen skill alongside a named executor after the snapshot file has been removed.",
            &bodies.iter().map(SnapshotEntry::body).collect::<Vec<_>>(),
            &ContextSnapshotOptions::default().include_request_settings(),
        )
    );
    Ok(())
}

fn assert_deferred_skill_prompt(request: &ResponsesRequest) {
    let developer = request.message_input_texts("developer");
    assert!(developer.iter().any(|text| {
        text.starts_with("<tools>")
            && text
                .lines()
                .any(|line| line == "- skills" || line.starts_with("- skills:"))
    }));
    assert!(developer.iter().any(|text| text.contains("demo:work")));
}

#[test_case::test_case(ToolMode::CodeModeOnly, true, false; "catalog")]
#[test_case::test_case(ToolMode::CodeModeOnly, false, false; "catalog without search support")]
#[test_case::test_case(ToolMode::CodeModeOnly, true, true; "ranked search")]
#[test_case::test_case(ToolMode::CodeMode, true, true; "mixed mode")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deferred_skill_tools_remain_callable_in_code_mode(
    mode: ToolMode,
    supports_search: bool,
    ranked_search: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_custom_tool_call(
                    "inspect",
                    "exec",
                    r#"
const ranked = typeof tools.tool_search === "function";
const catalog = ranked ? (await tools.tool_search({query: "skills read list installations", limit: 8})).tools : ALL_TOOLS;
const skills = catalog.filter(tool => tool.name.startsWith("skills__"));
const read = tools[skills.find(tool => tool.name === "skills__read").name];
const main = await read({package: "c0/work"});
const guide = await read({package: "c0/work", source: {kind: "cloud"}, resource: "skill://demo/work/guide.md"});
text(JSON.stringify({ranked, tools: skills.map(tool => tool.name).sort(), main: main.contents, guide: guide.contents}));
"#,
                ),
                ev_completed("read"),
            ]),
            sse(vec![ev_assistant_message("answer", "Check both inputs."), ev_completed("done")]),
        ],
    )
    .await;
    let test = frozen_cloud_test(/*discovery_v2*/ true)?
        .with_config(move |config| {
            config
                .features
                .set_enabled(Feature::CodeModeToolSearch, ranked_search)
                .expect("configure Code Mode search");
        })
        .with_model_info_override("gpt-5.5", move |model| {
            model.tool_mode = Some(mode);
            model.supports_search_tool = supports_search;
            model.defer_skill_tools = Some(true);
        })
        .build_with_auto_env(&server)
        .await?;
    test.codex
        .refresh_cloud_plugins(CloudCatalogRefreshPolicy::Standard)
        .await
        .expect("explicit startup discovery");
    test.submit_turn("Read the work skill and its guide.")
        .await?;

    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    assert_deferred_skill_prompt(&requests[0]);
    let body = requests[0].body_json();
    let tools = body["tools"].as_array().expect("request tools");
    assert!(tools.iter().all(|tool| tool["name"] != "skills"));
    let exec = tools
        .iter()
        .find(|tool| tool["name"] == "exec")
        .expect("exec tool");
    let description = exec["description"].as_str().expect("exec description");
    assert!(!description.contains("skills__"));
    let output =
        custom_tool_output_last_non_empty_text(&requests[1], "inspect").expect("exec result");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&output)
            .unwrap_or_else(|err| panic!("invalid exec result ({err}): {output}")),
        json!({
            "ranked": ranked_search,
            "tools": ["skills__installations", "skills__list", "skills__read"],
            "main": "# Work\nInspect the inputs before explaining the result.\n",
            "guide": "Check both inputs."
        })
    );
    if supports_search && !ranked_search {
        insta::assert_snapshot!(
            "deferred_skill_tools_in_code_mode",
            context_snapshot::format_request_history_snapshot(
                "Code Mode discovers the skill tools in ALL_TOOLS and reads both the skill and a supporting file.",
                &requests,
                &ContextSnapshotOptions::default().include_request_settings(),
            )
        );
    }
    Ok(())
}

#[test_case::test_case(false; "legacy")]
#[test_case::test_case(true; "discovery_v2")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn skill_descriptions_and_search_are_independent(discovery_v2: bool) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let mut baseline = None;
    for (defer, short, supports_search) in [
        (None, None, true),
        (Some(false), Some(true), true),
        (Some(true), Some(false), false),
        (Some(true), None, true),
        (Some(true), Some(true), true),
    ] {
        let server = start_mock_server().await;
        let deferred = defer == Some(true) && supports_search;
        let mut replies = Vec::new();
        if deferred {
            replies.push(sse(vec![
                ev_tool_search_call(
                    "find",
                    &json!({"query":"skills read list installations", "limit":8}),
                ),
                ev_completed("search"),
            ]));
        }
        replies.push(sse(vec![ev_completed("done")]));
        let mock = mount_sse_sequence(&server, replies).await;
        let test = frozen_cloud_test(discovery_v2)?
            .with_model_info_override("gpt-5.5", move |model| {
                model.tool_mode = Some(ToolMode::Direct);
                model.supports_search_tool = supports_search;
                model.defer_skill_tools = defer;
                model.short_skill_tool_descriptions = short;
            })
            .build_with_auto_env(&server)
            .await?;
        test.codex
            .refresh_cloud_plugins(CloudCatalogRefreshPolicy::Standard)
            .await
            .expect("explicit startup discovery");
        test.submit_turn("Find the work skill.").await?;
        let requests = mock.requests();
        let body = requests[0].body_json();
        let menu = if deferred {
            assert_deferred_skill_prompt(&requests[0]);
            let tools = body["tools"].as_array().expect("request tools");
            assert!(tools.iter().all(|tool| tool["name"] != "skills"));
            assert!(tools.iter().any(|tool| tool["type"] == "tool_search"));
            requests[1].tool_search_output("find")
        } else {
            body
        };
        let original = baseline.get_or_insert_with(|| menu.clone());
        for name in ["list", "read", "installations"] {
            let spec = namespace_child_tool(&menu, "skills", name);
            assert_eq!(
                spec.is_some(),
                name != "installations" || discovery_v2,
                "skills.{name}"
            );
            let Some(spec) = spec else { continue };
            let full = namespace_child_tool(original, "skills", name).expect("baseline skill tool");
            assert_eq!(spec["parameters"], full["parameters"]);
            assert_eq!(spec["output_schema"], full["output_schema"]);
            let description = spec["description"]
                .as_str()
                .expect("skill tool description");
            let default = full["description"].as_str().expect("baseline description");
            if short == Some(true) {
                assert!(description.len() < default.len());
            } else {
                assert_eq!(description, default);
            }
        }
    }
    Ok(())
}
