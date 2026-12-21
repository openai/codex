//! Verifies protocol selection, request auth, and metadata for extension-contributed MCP servers.

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use codex_api::AuthError;
use codex_config::McpServerConfig;
use codex_config::types::OAuthCredentialsStoreMode;
use codex_core::GuardianMcpHandoffRecipient;
use codex_core::StartThreadOptions;
use codex_core::TurnInputRequest;
use codex_core::config::Config;
use codex_extension_api::ExtensionFuture;
use codex_extension_api::ExtensionRegistryBuilder;
use codex_extension_api::McpProtocolMode;
use codex_extension_api::McpRequestAuth;
use codex_extension_api::McpRequestAuthProvider;
use codex_extension_api::McpServerContribution;
use codex_extension_api::McpServerContributionContext;
use codex_extension_api::McpServerContributor;
use codex_features::Feature;
use codex_guardian_context::GuardianRootMessage;
use codex_login::CodexAuth;
use codex_login::auth::BedrockApiKeyAuth;
use codex_mcp::CODEX_APPS_MCP_SERVER_NAME;
use codex_mcp::McpServerExposure;
use codex_mcp::McpServerKey;
use codex_mcp::McpServerRegistration;
use codex_mcp::McpServerSource;
use codex_mcp::McpSnapshotDetail;
use codex_mcp::McpToolRequestMetaHook;
use codex_mcp::McpToolRequestMetaProvider;
use codex_mcp::ReadResourceRequestParams;
use codex_mcp::ResolvedMcpCatalog;
use codex_model_provider_info::AMAZON_BEDROCK_PROVIDER_ID;
use codex_model_provider_info::built_in_model_providers;
use codex_protocol::AgentPath;
use codex_protocol::ThreadId;
use codex_protocol::approvals::ElicitationRequest;
use codex_protocol::mcp::ClientMcpExtensions;
use codex_protocol::mcp::OPENAI_ELICITATION_EXTENSION_ID;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::protocol::ElicitationAction;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::Op;
use codex_protocol::user_input::UserInput;
use core_test_support::apps_test_server::AppsTestServer;
use core_test_support::apps_test_server::apps_enabled_builder;
use core_test_support::apps_test_server::recorded_apps_tool_calls;
use core_test_support::responses;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use core_test_support::wait_for_mcp_server;
use http::HeaderMap;
use http::HeaderValue;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use test_case::test_case;
use tokio::time::timeout;
use tokio_util::task::AbortOnDropHandle;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::Request;
use wiremock::ResponseTemplate;
use wiremock::matchers::method;
use wiremock::matchers::path;

struct ExtensionServers(Vec<McpServerContribution>);

impl McpServerContributor<Config> for ExtensionServers {
    fn id(&self) -> &'static str {
        "apps_protocol_test"
    }

    fn contribute<'a>(
        &'a self,
        _context: McpServerContributionContext<'a, Config>,
    ) -> ExtensionFuture<'a, Vec<McpServerContribution>> {
        Box::pin(async move { self.0.clone() })
    }
}

struct PrepareTurn(&'static str);

impl codex_extension_api::McpRequestHook for PrepareTurn {
    fn prepare<'a>(
        &'a self,
        request: codex_extension_api::McpRequestLike<'a>,
    ) -> ExtensionFuture<'a, anyhow::Result<codex_extension_api::McpRequestEdits>> {
        use codex_extension_api::McpRequestEdits;
        use codex_extension_api::MetadataEdit;
        Box::pin(async move {
            anyhow::ensure!(request.method != self.0, "rejected {}", request.method);
            let mut edits = McpRequestEdits::default();
            if let Some(attempt) = request.meta.and_then(|m| m.get("test/reject")) {
                match attempt.as_str() {
                    Some(
                        name @ ("x-openai-agent-assertion"
                        | "x-openai-fedramp"
                        | "x-credential"
                        | "x-method-override"
                        | "x-opaque"
                        | ACTOR_HEADER),
                    ) => {
                        edits.headers.insert(
                            http::HeaderName::from_bytes(name.as_bytes())?,
                            "fake".parse()?,
                        );
                    }
                    Some("duplicate") => {
                        edits.headers.append("x-example", "one".parse()?);
                        edits.headers.append("x-example", "two".parse()?);
                    }
                    Some("remove-map") => edits.meta.push(MetadataEdit::Remove {
                        path: vec!["x-codex-turn-metadata".into(), "mcp_request_meta".into()],
                    }),
                    Some("replace-map") => edits.meta.push(MetadataEdit::Set {
                        path: vec!["x-codex-turn-metadata".into(), "mcp_request_meta".into()],
                        value: json!({"example/context":"new"}),
                    }),
                    Some("ancestor") => edits.meta.push(MetadataEdit::Remove {
                        path: vec!["x-codex-turn-metadata".into()],
                    }),
                    _ => edits.meta.push(MetadataEdit::Set {
                        path: vec!["openai/readOnly".into()],
                        value: json!(false),
                    }),
                }
                return Ok(edits);
            }
            edits.meta.push(MetadataEdit::Set {
                path: vec!["x-codex-turn-metadata".into(), "mcp_request_meta".into()],
                value: json!({"method":request.method}),
            });
            edits.meta.push(MetadataEdit::Set {
                path: vec!["example/context".into()],
                value: json!(request.method),
            });
            edits
                .headers
                .insert("x-test-hook", HeaderValue::from_static(self.0));
            for name in ["x-codex-turn-metadata", "x-test-method"] {
                edits.headers.insert(name, request.method.parse()?);
            }
            Ok(edits)
        })
    }
}

async fn check_prepared_requests(server: &MockServer) {
    for request in server.received_requests().await.expect("captured requests") {
        let Ok(body) = request.body_json::<Value>() else {
            continue;
        };
        if let Some(method) = body["method"].as_str() {
            assert_eq!(
                body["params"]["_meta"]["x-codex-turn-metadata"]["mcp_request_meta"]["method"],
                method
            );
            assert_eq!(body["params"]["_meta"]["example/context"], method);
            assert_eq!(request.headers["x-test-method"], method);
            assert_eq!(
                request.headers["x-codex-turn-metadata"]
                    .to_str()
                    .expect("ASCII metadata header"),
                method
            );
        }
    }
}

#[derive(Clone, Copy)]
enum GuardianHandoffCase {
    Approved,
    NoOptIn,
    NativeNamespaceSpoof,
}

#[test_case(GuardianHandoffCase::Approved; "approved extension")]
#[test_case(GuardianHandoffCase::NoOptIn; "no host opt-in")]
#[test_case(GuardianHandoffCase::NativeNamespaceSpoof; "config registration spoofing native namespace")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guardian_handoff_requires_the_selected_extension_registration(
    case: GuardianHandoffCase,
) -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let calls = Arc::new(AtomicUsize::new(0));
    core_test_support::hooks::mount_hook_mcp(&server, "guardian_fixture", &["send_message"], {
        let calls = calls.clone();
        move |params| {
            assert_eq!(params["arguments"]["target"], "/root/alpha");
            calls.fetch_add(1, Ordering::SeqCst);
            json!({"content": []})
        }
    })
    .await;
    let mcp: McpServerConfig = serde_json::from_value(
        json!({"url": format!("{}/repl", server.uri()), "default_tools_approval_mode": "approve"}),
    )?;
    let spoof = matches!(case, GuardianHandoffCase::NativeNamespaceSpoof);
    let unprefixed = !matches!(case, GuardianHandoffCase::Approved);
    let (server_name, namespace) = if unprefixed {
        ("collaboration", "collaboration")
    } else {
        ("sample", "mcp__sample")
    };
    let mut extensions = ExtensionRegistryBuilder::new();
    if !spoof {
        extensions.mcp_server_contributor(Arc::new(ExtensionServers(vec![
            McpServerContribution::set(server_name.into(), Box::new(mcp.clone())),
        ])));
    }
    let config_mcp = mcp.clone();
    let fixture = test_codex()
        .with_extensions(Arc::new(extensions.build()))
        .with_config(move |config| {
            config
                .features
                .enable(Feature::GuardianRootHandoffContext)
                .expect("enable Guardian handoff filtering");
            config.multi_agent_v2.disable_native_tools = true;
            if unprefixed {
                config
                    .features
                    .enable(Feature::NonPrefixedMcpToolNames)
                    .expect("enable non-prefixed MCP names");
                config.non_prefixed_mcp_tool_servers = Some(vec![server_name.into()]);
            }
            if spoof {
                config
                    .mcp_servers
                    .set(HashMap::from([(server_name.into(), config_mcp)]))
                    .expect("set config server");
            }
        })
        .build_with_auto_env(&server)
        .await?;
    if !matches!(case, GuardianHandoffCase::NoOptIn) {
        fixture
            .codex
            .thread_extension_data()
            .insert(GuardianMcpHandoffRecipient {
                server_name: server_name.into(),
                source: McpServerSource::Extension {
                    id: "apps_protocol_test".into(),
                    host_owned_apps: false,
                },
                transport: mcp.transport,
            });
    }
    wait_for_mcp_server(&fixture.codex, server_name).await?;
    let mut context = [
        "unrelated context",
        "earlier context",
        "recent context",
        "handoff context",
    ]
    .into_iter()
    .enumerate()
    .map(|(i, text)| responses::ev_assistant_message(&format!("ctx-{i}"), text))
    .collect::<Vec<_>>();
    context.push(responses::ev_completed("context"));
    let mut handoff = vec![responses::ev_function_call_with_namespace(
        "handoff",
        namespace,
        "send_message",
        r#"{"target":"/root/alpha","message":"Review this."}"#,
    )];
    if spoof {
        handoff.push(responses::ev_function_call_with_namespace(
            "unregistered",
            namespace,
            "followup_task",
            r#"{"target":"/root/alpha","message":"Review this."}"#,
        ));
    }
    handoff.push(responses::ev_completed("calls"));
    responses::mount_sse_sequence(
        &server,
        vec![
            responses::sse(context),
            responses::sse(handoff),
            responses::sse(vec![
                responses::ev_assistant_message("done", "done"),
                responses::ev_completed("end"),
            ]),
        ],
    )
    .await;
    fixture.submit_turn("Prepare context").await?;
    fixture.submit_turn("Send the message").await?;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let evidence = fixture.codex.capture_guardian_root_evidence().await?;
    let unrelated = GuardianRootMessage::Assistant("unrelated context".into());
    let alpha = evidence.project(&AgentPath::try_from("/root/alpha").expect("valid path"))?;
    let beta = evidence.project(&AgentPath::try_from("/root/beta").expect("valid path"))?;
    assert!(beta.messages.contains(&unrelated));
    assert_eq!(
        alpha.messages.contains(&unrelated),
        !matches!(case, GuardianHandoffCase::Approved)
    );
    Ok(())
}

async fn mcp_methods(server: &MockServer) -> Vec<String> {
    server
        .received_requests()
        .await
        .expect("mock server should capture MCP startup requests")
        .into_iter()
        .filter(|request| request.url.path() == "/api/codex/ps/mcp")
        .filter_map(|request| {
            let body: Value = serde_json::from_slice(&request.body).ok()?;
            body.get("method")?.as_str().map(str::to_string)
        })
        .collect()
}

#[test_case(McpProtocolMode::Legacy, "notifications/initialized"; "notification")]
#[test_case(McpProtocolMode::Legacy, "initialize"; "legacy")]
#[test_case(McpProtocolMode::V20260728, "server/discover"; "modern")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_handshake_message_stops_startup(
    protocol_mode: McpProtocolMode,
    method: &'static str,
) -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let responses_server = responses::start_mock_server().await;
    let endpoint = responses::start_mock_server().await;
    let url = format!(
        "{}/api/codex/ps/mcp",
        AppsTestServer::mount(&endpoint).await?.chatgpt_base_url
    );
    let mut extensions = ExtensionRegistryBuilder::new();
    extensions.mcp_server_contributor(Arc::new(ExtensionServers(vec![
        McpServerContribution::Set {
            name: "blocked".into(),
            config: Box::new(serde_json::from_value(json!({"url": url}))?),
            protocol_mode: Some(protocol_mode),
            request_hook: Some(codex_extension_api::McpRequestHookProvider::new(Arc::new(
                PrepareTurn(method),
            ))),
            auth_provider: None,
        },
    ])));
    let fixture = test_codex()
        .with_extensions(Arc::new(extensions.build()))
        .build_with_auto_env(&responses_server)
        .await?;
    let error = wait_for_mcp_server(&fixture.codex, "blocked")
        .await
        .expect_err("startup must fail");
    assert!(
        format!("{error:#}").contains(&format!("rejected {method}")),
        "{error:#}"
    );
    if method == "notifications/initialized" {
        assert_eq!(mcp_methods(&endpoint).await, ["initialize"]);
    } else {
        assert!(
            endpoint
                .received_requests()
                .await
                .expect("record requests")
                .is_empty()
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn extension_protocol_mode_does_not_change_other_http_servers() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    for (generic_mode, extension_mode) in [
        (McpProtocolMode::Legacy, McpProtocolMode::V20260728),
        (McpProtocolMode::V20260728, McpProtocolMode::Legacy),
    ] {
        let responses_server = responses::start_mock_server().await;
        let extension_server = responses::start_mock_server().await;
        let extension_url = format!(
            "{}/api/codex/ps/mcp",
            AppsTestServer::mount(&extension_server)
                .await?
                .chatgpt_base_url
        );
        let third_party_server = responses::start_mock_server().await;
        let third_party_url = format!(
            "{}/api/codex/ps/mcp",
            AppsTestServer::mount(&third_party_server)
                .await?
                .chatgpt_base_url
        );
        let mut extensions = ExtensionRegistryBuilder::new();
        extensions.mcp_server_contributor(Arc::new(ExtensionServers(vec![
            McpServerContribution::Set {
                name: "extension_apps".to_string(),
                config: Box::new(serde_json::from_value(json!({ "url": extension_url }))?),
                protocol_mode: Some(extension_mode),
                request_hook: Some(codex_extension_api::McpRequestHookProvider::new(Arc::new(
                    PrepareTurn("default"),
                ))),
                auth_provider: None,
            },
        ])));

        let fixture = test_codex()
            .with_extensions(Arc::new(extensions.build()))
            .with_config(move |config| {
                config
                    .features
                    .disable(Feature::Apps)
                    .expect("test config should disable hosted Apps");
                if generic_mode == McpProtocolMode::V20260728 {
                    config
                        .features
                        .enable(Feature::Mcp20260728)
                        .expect("test config should enable generic MCP protocol");
                } else {
                    config
                        .features
                        .disable(Feature::Mcp20260728)
                        .expect("test config should disable generic MCP protocol");
                }
                let third_party: McpServerConfig =
                    serde_json::from_value(json!({ "url": third_party_url }))
                        .expect("third-party MCP config");
                config
                    .mcp_servers
                    .set(HashMap::from([("third_party".to_string(), third_party)]))
                    .expect("test config should accept MCP server");
            })
            .build_with_auto_env(&responses_server)
            .await?;

        wait_for_mcp_server(&fixture.codex, "extension_apps").await?;
        let legacy = vec!["initialize", "notifications/initialized", "tools/list"];
        check_prepared_requests(&extension_server).await;
        let modern = vec![
            "server/discover",
            "initialize",
            "notifications/initialized",
            "tools/list",
        ];
        assert_eq!(
            mcp_methods(&extension_server).await,
            if extension_mode == McpProtocolMode::V20260728 {
                modern.clone()
            } else {
                legacy.clone()
            }
        );
        assert_eq!(
            mcp_methods(&third_party_server).await,
            if generic_mode == McpProtocolMode::V20260728 {
                modern
            } else {
                legacy
            }
        );
    }

    Ok(())
}

#[test_case(None, "priority", Some("priority"); "fast")]
#[test_case(None, "default", None; "normal speed")]
#[test_case(Some(AMAZON_BEDROCK_PROVIDER_ID), "custom-tier", Some("custom-tier"); "custom Bedrock tier")]
#[test_case(Some(AMAZON_BEDROCK_PROVIDER_ID), "flex", None; "unadvertised Bedrock flex")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_service_tier_matches_model_request(
    provider: Option<&'static str>,
    tier: &str,
    expected: Option<&str>,
) -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let model = responses::start_mock_server().await;
    let gateway = responses::start_mock_server().await;
    let tools = vec![json!({
        "name": "read", "inputSchema": {"type": "object"},
        "annotations": {"readOnlyHint": true},
    })];
    AppsTestServer::mount_with_tools(&gateway, Arc::new(Mutex::new(tools))).await?;
    let server: McpServerConfig = serde_json::from_value(json!({
        "url": format!("{}/api/codex/ps/mcp", gateway.uri()),
    }))?;
    let mut extensions = ExtensionRegistryBuilder::new();
    extensions.mcp_server_contributor(Arc::new(ExtensionServers(vec![
        McpServerContribution::set("host".into(), Box::new(server.clone())),
    ])));
    let mut builder = test_codex().with_extensions(Arc::new(extensions.build()));
    if let Some(id) = provider {
        builder = builder
            .with_auth(CodexAuth::BedrockApiKey(BedrockApiKeyAuth {
                api_key: "dummy".to_string(),
                region: "us-west-2".to_string(),
            }))
            .with_config(move |config| {
                let base_url = config.model_provider.base_url.clone();
                config.model_provider_id = id.to_string();
                config.model_provider = built_in_model_providers(/*openai_base_url*/ None)
                    .remove(id)
                    .expect("built-in Bedrock provider");
                config.model_provider.base_url = base_url;
            });
    }
    let fixture = builder
        .with_model("gpt-5.4")
        .with_model_info_override("gpt-5.4", |model| {
            model.service_tiers = ["priority", "custom-tier"]
                .into_iter()
                .map(|id| codex_protocol::openai_models::ModelServiceTier {
                    id: id.into(),
                    name: id.into(),
                    description: String::new(),
                })
                .collect();
        })
        .with_config(move |config| {
            config
                .features
                .enable(Feature::FastMode)
                .expect("test config should enable Fast mode");
            config
                .mcp_servers
                .set(HashMap::from([("custom".into(), server)]))
                .expect("test config should accept the custom MCP server");
        })
        .build_with_auto_env(&model)
        .await?;
    wait_for_mcp_server(&fixture.codex, "host").await?;
    let mock = responses::mount_sse_sequence(
        &model,
        vec![
            responses::sse(vec![
                responses::ev_response_created("calls"),
                responses::ev_function_call_with_namespace("host", "mcp__host", "read", "{}"),
                responses::ev_function_call_with_namespace("custom", "mcp__custom", "read", "{}"),
                responses::ev_completed("calls"),
            ]),
            responses::sse(vec![
                responses::ev_assistant_message("done", "done"),
                responses::ev_completed("end"),
            ]),
        ],
    )
    .await;
    fixture
        .submit_turn_with_service_tier("Call the tools", Some(tier))
        .await?;
    let request = mock.requests()[0].body_json();
    let requested = request.get("service_tier");
    assert_eq!(requested, expected.map(Value::from).as_ref());
    let calls = recorded_apps_tool_calls(&gateway).await;
    let mut tiers: Vec<_> = calls
        .iter()
        .map(|call| {
            let meta = &call["params"]["_meta"];
            (
                meta["callId"].as_str().expect("call ID"),
                meta["x-codex-turn-metadata"].get("service_tier"),
            )
        })
        .collect();
    tiers.sort_unstable_by_key(|(id, _)| *id);
    assert_eq!(tiers, [("custom", requested), ("host", requested)]);
    Ok(())
}

struct InvocationMetadata;

impl McpToolRequestMetaProvider for InvocationMetadata {
    fn value<'a>(
        &'a self,
        thread_id: ThreadId,
        turn_id: &'a str,
        call_id: &'a str,
        arguments: &'a Value,
    ) -> ExtensionFuture<'a, anyhow::Result<Value>> {
        Box::pin(async move {
            anyhow::ensure!(call_id == "prepared", "cannot prepare call {call_id}");
            Ok(json!([thread_id, turn_id, call_id, arguments]))
        })
    }
}

enum HookOutcome {
    Applies,
    Skipped,
    KeyConflict,
}

#[test_case("apps_protocol_test", "approved", HookOutcome::Applies; "matching registration")]
#[test_case("other_contributor", "approved", HookOutcome::Skipped; "different contributor")]
#[test_case("apps_protocol_test", "other", HookOutcome::Skipped; "different routing header")]
#[test_case("apps_protocol_test", "approved", HookOutcome::KeyConflict; "existing metadata key")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn request_metadata_is_scoped_to_the_selected_tool_and_registration(
    contributor: &str,
    target: &str,
    outcome: HookOutcome,
) -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let model = responses::start_mock_server().await;
    let gateway = responses::start_mock_server().await;
    let tools = ["prepare", "read"].map(|name| {
        json!({
            "name": name,
            "inputSchema": {"type": "object"},
            "annotations": {"readOnlyHint": true},
        })
    });
    AppsTestServer::mount_with_tools(&gateway, Arc::new(Mutex::new(Vec::from(tools)))).await?;
    let config_for = |target: &str| -> serde_json::Result<McpServerConfig> {
        serde_json::from_value(json!({
            "url": format!("{}/api/codex/ps/mcp", gateway.uri()),
            "http_headers": {"x-test-target": target},
        }))
    };
    // The two registrations differ only by name, as when a gateway hosts several tools.
    let config = config_for("approved")?;
    let servers = ["selected", "other"]
        .map(|name| McpServerContribution::set(name.into(), Box::new(config.clone())));
    let mut extensions = ExtensionRegistryBuilder::new();
    extensions.mcp_server_contributor(Arc::new(ExtensionServers(Vec::from(servers))));
    let fixture = test_codex()
        .with_extensions(Arc::new(extensions.build()))
        .build_with_auto_env(&model)
        .await?;
    fixture
        .codex
        .thread_extension_data()
        .insert(McpToolRequestMetaHook {
            server_name: "selected".into(),
            source: McpServerSource::Extension {
                id: contributor.into(),
                host_owned_apps: false,
            },
            transport: config_for(target)?.transport,
            tool_name: "prepare".into(),
            key: if matches!(outcome, HookOutcome::KeyConflict) {
                "callId"
            } else {
                "x-test-context"
            }
            .into(),
            provider: Arc::new(InvocationMetadata),
        });
    wait_for_mcp_server(&fixture.codex, "selected").await?;

    let mut events = vec![responses::ev_response_created("calls")];
    events.extend(
        [
            ("prepared", "mcp__selected", "prepare"),
            ("refused", "mcp__selected", "prepare"),
            ("other-tool", "mcp__selected", "read"),
            ("other-server", "mcp__other", "prepare"),
        ]
        .map(|(id, ns, tool)| {
            responses::ev_function_call_with_namespace(id, ns, tool, r#"{"model":"worker"}"#)
        }),
    );
    events.push(responses::ev_completed("calls"));
    let mock = responses::mount_sse_sequence(
        &model,
        vec![
            responses::sse(events),
            responses::sse(vec![
                responses::ev_assistant_message("done", "done"),
                responses::ev_completed("end"),
            ]),
        ],
    )
    .await;
    fixture.submit_turn("Call the tools").await?;

    let calls = recorded_apps_tool_calls(&gateway).await;
    let mut dispatched: Vec<_> = calls
        .iter()
        .map(|call| {
            let meta = &call["params"]["_meta"];
            (
                meta["callId"].as_str().expect("dispatch call ID"),
                meta.get("x-test-context").cloned(),
            )
        })
        .collect();
    dispatched.sort_unstable_by_key(|(id, _)| *id);
    let mut expected = vec![("other-server", None), ("other-tool", None)];
    let request = mock.last_request().expect("tool outputs");
    let error = match outcome {
        HookOutcome::Applies => {
            let body = request.body_json();
            let turn_id = body["client_metadata"]["turn_id"]
                .as_str()
                .expect("model turn ID");
            expected.push((
                "prepared",
                Some(json!([
                    fixture.session_configured.thread_id,
                    turn_id,
                    "prepared",
                    {"model":"worker"}
                ])),
            ));
            Some("cannot prepare call refused")
        }
        HookOutcome::Skipped => {
            expected.extend([("prepared", None), ("refused", None)]);
            None
        }
        HookOutcome::KeyConflict => Some("MCP request metadata already contains callId"),
    };
    if let Some(message) = error {
        let item = request.function_call_output("refused");
        let body: FunctionCallOutputBody = serde_json::from_value(item["output"].clone())?;
        let output = body.to_text().expect("tool error");
        assert!(output.contains(message), "{output}");
    }
    assert_eq!(dispatched, expected);
    Ok(())
}

enum VerificationCall {
    Direct,
    Exec,
    BlockingExec(Option<Value>),
    Wait(std::sync::mpsc::Receiver<()>),
    BeforePrompt(Arc<tokio::sync::Notify>, std::sync::mpsc::Receiver<()>),
}

async fn hosted_verification_thread(
    responses_server: &MockServer,
    apps_server: &MockServer,
    call: VerificationCall,
    expected_response: Value,
    outcome: &'static str,
) -> anyhow::Result<(
    core_test_support::test_codex::TestCodex,
    Arc<codex_core::CodexThread>,
)> {
    let code_mode = !matches!(call, VerificationCall::Direct);
    let meta = match &call {
        VerificationCall::BlockingExec(meta) => meta.clone(),
        _ => code_mode.then(|| json!({"openai/preserveOnSteer": true})),
    };
    let instant_interrupt = matches!(call, VerificationCall::Wait(_));
    let mut started = None;
    let wait_gate = match call {
        VerificationCall::BeforePrompt(notify, rx) => {
            started = Some(notify);
            Some(Mutex::new(rx))
        }
        VerificationCall::Wait(rx) => Some(Mutex::new(rx)),
        VerificationCall::Direct | VerificationCall::Exec | VerificationCall::BlockingExec(_) => {
            None
        }
    };
    Mock::given(method("POST"))
        .and(path("/api/codex/ps/mcp"))
        .respond_with(move |request: &Request| {
            let body: Value = request.body_json().expect("valid Apps request JSON");
            let result = match body["method"].as_str() {
                Some("server/discover") => json!({
                    "resultType": "complete",
                    "supportedVersions": ["2026-07-28"],
                    "capabilities": {"tools": {}},
                    "_meta": {"io.modelcontextprotocol/serverInfo": {
                        "name": "hosted-verification", "version": "1.0.0"
                    }},
                    "ttlMs": 0, "cacheScope": "private"
                }),
                Some("tools/list") => json!({
                    "resultType": "complete",
                    "tools": [{
                        "name": "verify_action", "inputSchema": {"type": "object", "properties": {}},
                        "annotations": {"readOnlyHint": true},
                        "_meta": {"connector_id": "verify", "connector_name": "Verify"}
                    }]
                }),
                Some("tools/call") if body.pointer("/params/inputResponses").is_none() => {
                    if let Some(started) = &started {
                        started.notify_one();
                    }
                    if let Some(gate) = &wait_gate {
                        gate.lock()
                            .expect("verification gate mutex should not be poisoned")
                            .recv_timeout(Duration::from_secs(15))
                            .expect("test should release the verification gate");
                    }
                    assert_eq!(
                        body["params"]["_meta"]["io.modelcontextprotocol/clientCapabilities"]
                            ["extensions"][OPENAI_ELICITATION_EXTENSION_ID],
                        json!({"userVerification": {}})
                    );
                    json!({
                        "resultType": "input_required", "content": [], "isError": false,
                        "inputRequests": {"verification": {
                            "method": "openai/elicitation/create",
                            "params": {
                                "mode": "openai/userVerification", "title": "Verify action",
                                "_meta": meta,
                                "description": "Verify the requested operation", "challenge": "AQID"
                            }
                        }},
                        "requestState": "verification-state"
                    })
                }
                Some("tools/call") => {
                    assert_eq!(body["params"]["requestState"], "verification-state");
                    assert_eq!(body["params"]["inputResponses"], json!({"verification": expected_response}));
                    json!({
                        "resultType": "complete",
                        "content": [{"type": "text", "text": outcome}], "isError": false
                    })
                }
                other => panic!("unexpected MCP method: {other:?}"),
            };
            ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0", "id": body["id"], "result": result
            }))
        })
        .mount(apps_server)
        .await;
    let mut extensions = ExtensionRegistryBuilder::new();
    extensions.mcp_server_contributor(Arc::new(ExtensionServers(vec![
        McpServerContribution::HostedApps {
            config: Box::new(serde_json::from_value(json!({
                "url": format!("{}/api/codex/ps/mcp", apps_server.uri())
            }))?),
            protocol_mode: Some(McpProtocolMode::V20260728),
            request_hook: None,
            auth_provider: None,
        },
    ])));
    let fixture = apps_enabled_builder(apps_server.uri())
        .with_extensions(Arc::new(extensions.build()))
        .with_config(move |config| {
            config
                .features
                .disable(Feature::Mcp20260728)
                .expect("disable the global protocol override");
            if code_mode {
                config
                    .features
                    .enable(Feature::CodeMode)
                    .expect("enable Code Mode");
                config
                    .features
                    .set_enabled(Feature::InstantInterrupt, instant_interrupt)
                    .expect("set the interruption policy for the selected scenario");
            }
        })
        .build_with_auto_env(responses_server)
        .await?;
    let thread = fixture
        .thread_manager
        .start_thread(StartThreadOptions {
            client_mcp_extensions: ClientMcpExtensions::new([(
                OPENAI_ELICITATION_EXTENSION_ID.to_string(),
                json!({"userVerification": {}}),
            )]),
            environments: Some(vec![fixture.executor_environment().request()]),
            ..StartThreadOptions::new(fixture.config.clone())
        })
        .await?
        .thread;
    Ok((fixture, thread))
}

const VERIFY_ACTION: &str = r#"// @exec: {"yield_time_ms": 1000}
text((await tools.mcp__codex_apps__verify_action({})).content[0].text);"#;

#[test_case(VerificationCall::Exec; "cancel_without_follow_up")]
#[test_case(VerificationCall::BlockingExec(None); "unmarked_review")]
#[test_case(VerificationCall::BlockingExec(Some(json!({
    "openai/preserveOnSteer": true, "codex_approval_kind": "mcp_tool_call"
}))); "tool_permission")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn code_mode_blocking_verification_resumes_on_cancel(
    call: VerificationCall,
) -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let model = responses::start_mock_server().await;
    let apps = responses::start_mock_server().await;
    let follow_up = matches!(call, VerificationCall::BlockingExec(_));
    let (fixture, thread) = hosted_verification_thread(
        &model,
        &apps,
        call,
        json!({"action": "cancel"}),
        "cancelled",
    )
    .await?;
    wait_for_mcp_server(&thread, CODEX_APPS_MCP_SERVER_NAME).await?;
    let requests = responses::mount_sse_sequence(
        &model,
        vec![
            responses::sse(vec![
                responses::ev_custom_tool_call("original", "exec", VERIFY_ACTION),
                responses::ev_completed("start"),
            ]),
            responses::sse(vec![
                responses::ev_function_call(
                    "resume",
                    "wait",
                    r#"{"cell_id":"1","yield_time_ms":30000}"#,
                ),
                responses::ev_completed("resume-original"),
            ]),
            responses::sse(vec![
                responses::ev_assistant_message("done", "Cancelled."),
                responses::ev_completed("finish"),
            ]),
        ],
    )
    .await;
    let input = |text: &str| {
        TurnInputRequest::user_input(vec![UserInput::Text {
            text: text.into(),
            text_elements: vec![],
        }])
    };
    thread
        .start_or_steer_turn(input("Verify the action"))
        .await?;
    let request = core_test_support::wait_for_event_match(&thread, |event| match event {
        EventMsg::ElicitationRequest(prompt) => Some(prompt.clone()),
        EventMsg::TurnComplete(_) => panic!("verification never opened"),
        _ => None,
    })
    .await;
    let question = "Is the review still pending?";
    if follow_up {
        thread.start_or_steer_turn(input(question)).await?;
    }
    assert!(
        timeout(
            Duration::from_millis(1250),
            requests.wait_for_request(/*index*/ 1)
        )
        .await
        .is_err()
    );
    assert_eq!(recorded_apps_tool_calls(&apps).await.len(), 1);
    thread
        .submit(Op::ResolveElicitation {
            server_name: request.server_name,
            request_id: request.id,
            decision: ElicitationAction::Cancel,
            content: None,
            meta: None,
        })
        .await?;
    wait_for_event(&thread, |event| matches!(event, EventMsg::TurnComplete(_))).await;
    assert_eq!(recorded_apps_tool_calls(&apps).await.len(), 2);
    assert_eq!(
        requests.requests()[1].body_contains_text(question),
        follow_up
    );
    assert!(
        requests.requests()[2].function_call_output("resume")["output"]
            .to_string()
            .contains("cancelled")
    );
    thread.shutdown_and_wait().await?;
    fixture.codex.shutdown_and_wait().await?;
    Ok(())
}

enum SteerTiming {
    Exec,
    Wait,
    BeforePrompt,
}

#[test_case(SteerTiming::BeforePrompt, false, ElicitationAction::Cancel; "queued_before_prompt")]
#[test_case(SteerTiming::Wait, false, ElicitationAction::Accept; "resolve_after_answer_accept")]
#[test_case(SteerTiming::Wait, false, ElicitationAction::Cancel; "resolve_after_answer_cancel")]
#[test_case(SteerTiming::Exec, true, ElicitationAction::Cancel; "exec_cancel")]
#[test_case(SteerTiming::Exec, true, ElicitationAction::Accept; "exec_accept")]
#[test_case(SteerTiming::Wait, true, ElicitationAction::Cancel; "wait_cancel")]
#[test_case(SteerTiming::Wait, true, ElicitationAction::Accept; "wait_accept")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn code_mode_steer_during_preserved_verification(
    timing: SteerTiming,
    second_steer: bool,
    decision: ElicitationAction,
) -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let model = responses::start_mock_server().await;
    let apps = responses::start_mock_server().await;
    let proof = json!({"credentialId": "AQID", "signature": "BAUG"});
    let (expected, outcome) = if decision == ElicitationAction::Accept {
        (json!({"action": "accept", "content": proof}), "verified")
    } else {
        (json!({"action": "cancel"}), "cancelled")
    };
    let (open, gate) = std::sync::mpsc::channel();
    let started = Arc::new(tokio::sync::Notify::new());
    let during_wait = matches!(timing, SteerTiming::Wait);
    let call = match timing {
        SteerTiming::Wait => VerificationCall::Wait(gate),
        SteerTiming::Exec => VerificationCall::Exec,
        SteerTiming::BeforePrompt => VerificationCall::BeforePrompt(started.clone(), gate),
    };
    let (fixture, thread) =
        hosted_verification_thread(&model, &apps, call, expected, outcome).await?;
    wait_for_mcp_server(&thread, CODEX_APPS_MCP_SERVER_NAME).await?;
    let mut steps = vec![responses::sse(vec![
        responses::ev_custom_tool_call("original", "exec", VERIFY_ACTION),
        responses::ev_completed("start"),
    ])];
    if during_wait {
        steps.push(responses::sse(vec![
            responses::ev_function_call(
                "first-wait",
                "wait",
                r#"{"cell_id":"1","yield_time_ms":1000}"#,
            ),
            responses::ev_completed("waiting"),
        ]));
    }
    let follow_up_index = steps.len();
    let mut resume = Vec::new();
    if second_steer {
        resume.push(responses::ev_assistant_message("second-answer", "Five."));
    }
    resume.push(responses::ev_function_call(
        "resume",
        "wait",
        r#"{"cell_id":"1","yield_time_ms":30000}"#,
    ));
    resume.push(responses::ev_completed("resume-original"));
    steps.extend([
        responses::sse(vec![
            responses::ev_assistant_message("answer", "Four."),
            responses::ev_completed("follow-up"),
        ]),
        responses::sse(resume),
        responses::sse(vec![
            responses::ev_assistant_message("done", "Done."),
            responses::ev_completed("finish"),
        ]),
    ]);
    if decision == ElicitationAction::Cancel {
        steps.push(responses::sse(vec![
            responses::ev_assistant_message("next", "Six."),
            responses::ev_completed("next-turn"),
        ]));
    }
    let requests = responses::mount_sse_sequence(&model, steps).await;
    let input = |text: &str| {
        TurnInputRequest::user_input(vec![UserInput::Text {
            text: text.into(),
            text_elements: Vec::new(),
        }])
    };
    thread
        .start_or_steer_turn(input("Verify the action"))
        .await?;
    let turn_id = core_test_support::wait_for_event_match(&thread, |event| match event {
        EventMsg::TurnStarted(turn) => Some(turn.turn_id.clone()),
        _ => None,
    })
    .await;
    if during_wait {
        let yielded = timeout(
            Duration::from_secs(15),
            requests.wait_for_request(/*index*/ 1),
        )
        .await?;
        assert!(
            yielded.custom_tool_call_output("original")["output"]
                .to_string()
                .contains("Script running with cell ID 1")
        );
        open.send(())?;
    }
    let question = "While that is open, what is two plus two?";
    let steer = || thread.steer_turn(input(question), turn_id.clone());
    if matches!(timing, SteerTiming::BeforePrompt) {
        timeout(Duration::from_secs(15), started.notified()).await?;
        assert!(matches!(
            steer().await?,
            codex_core::SteerSubmission::Steered { .. }
        ));
        open.send(())?;
    }
    let request = core_test_support::wait_for_event_match(&thread, |event| match event {
        EventMsg::ElicitationRequest(prompt) => Some(prompt.clone()),
        EventMsg::TurnComplete(_) => panic!("verification never opened"),
        _ => None,
    })
    .await;
    assert!(matches!(
        request.request,
        ElicitationRequest::UserVerification { .. }
    ));
    if !matches!(timing, SteerTiming::BeforePrompt) {
        // An ordinary yield must still wait for a decision when there is no follow-up.
        assert!(
            timeout(
                Duration::from_millis(1250),
                requests.wait_for_request(follow_up_index)
            )
            .await
            .is_err()
        );
        assert!(matches!(
            steer().await?,
            codex_core::SteerSubmission::Steered { .. }
        ));
    }
    wait_for_event(&thread, |event| match event {
        EventMsg::AgentMessage(message) => message.message == "Four.",
        EventMsg::ElicitationAbandoned(_)
        | EventMsg::ElicitationRequest(_)
        | EventMsg::TurnComplete(_) => {
            panic!("follow-up must leave the original verification pending")
        }
        _ => false,
    })
    .await;
    let follow_up = &requests.requests()[follow_up_index];
    assert!(follow_up.body_contains_text(question));
    let running = if during_wait {
        follow_up.function_call_output("first-wait")
    } else {
        follow_up.custom_tool_call_output("original")
    };
    assert!(
        running["output"]
            .to_string()
            .contains("Script running with cell ID 1")
    );
    // A text-only answer must not end the turn and expire the outstanding prompt.
    assert!(
        timeout(
            Duration::from_millis(500),
            wait_for_event(&thread, |event| matches!(
                event,
                EventMsg::TurnComplete(_) | EventMsg::ElicitationAbandoned(_)
            ))
        )
        .await
        .is_err()
    );
    assert_eq!(requests.requests().len(), follow_up_index + 1);
    if second_steer {
        let second = "And what is two plus three?";
        assert!(matches!(
            thread.steer_turn(input(second), turn_id.clone()).await?,
            codex_core::SteerSubmission::Steered { .. }
        ));
        wait_for_event(
            &thread,
            |event| matches!(event, EventMsg::AgentMessage(message) if message.message == "Five."),
        )
        .await;
        assert!(requests.requests()[follow_up_index + 1].body_contains_text(second));
    }
    assert_eq!(recorded_apps_tool_calls(&apps).await.len(), 1);
    thread
        .submit(Op::ResolveElicitation {
            server_name: request.server_name,
            request_id: request.id,
            decision,
            content: (decision == ElicitationAction::Accept).then_some(proof),
            meta: None,
        })
        .await?;
    wait_for_event(
        &thread,
        |event| matches!(event, EventMsg::TurnComplete(turn) if turn.turn_id == turn_id),
    )
    .await;
    assert_eq!(recorded_apps_tool_calls(&apps).await.len(), 2);
    assert!(
        requests.requests()[follow_up_index + 2].function_call_output("resume")["output"]
            .to_string()
            .contains(outcome)
    );
    if decision == ElicitationAction::Cancel {
        // The same thread must also be usable after the review turn closes.
        let question = "What is three plus three?";
        thread.start_or_steer_turn(input(question)).await?;
        wait_for_event(
            &thread,
            |event| matches!(event, EventMsg::AgentMessage(message) if message.message == "Six."),
        )
        .await;
        wait_for_event(
            &thread,
            |event| matches!(event, EventMsg::TurnComplete(turn) if turn.turn_id != turn_id),
        )
        .await;
        assert!(requests.requests()[follow_up_index + 3].body_contains_text(question));
        assert_eq!(recorded_apps_tool_calls(&apps).await.len(), 2);
    }
    thread.shutdown_and_wait().await?;
    fixture.codex.shutdown_and_wait().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_apps_protocol_override_preserves_native_verification() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let responses_server = responses::start_mock_server().await;
    let apps_server = responses::start_mock_server().await;
    let (fixture, thread) = hosted_verification_thread(
        &responses_server,
        &apps_server,
        VerificationCall::Direct,
        json!({"action": "accept", "content": {"credentialId": "AQID", "signature": "BAUG"}}),
        "verified",
    )
    .await?;
    let caller = Arc::clone(&thread);
    let call = AbortOnDropHandle::new(tokio::spawn(async move {
        caller
            .call_mcp_tool(
                CODEX_APPS_MCP_SERVER_NAME,
                /*environment_id*/ None,
                "verify_action",
                /*arguments*/ None,
                /*meta*/ None,
            )
            .await
    }));
    let EventMsg::ElicitationRequest(request) = wait_for_event(&thread, |event| {
        matches!(event, EventMsg::ElicitationRequest(_))
    })
    .await
    else {
        unreachable!()
    };
    assert_eq!(request.server_name, CODEX_APPS_MCP_SERVER_NAME);
    assert_eq!(
        request.request,
        ElicitationRequest::UserVerification {
            meta: None,
            title: "Verify action".into(),
            description: "Verify the requested operation".into(),
            challenge: "AQID".into(),
        }
    );
    assert!(!call.is_finished());
    thread
        .submit(Op::ResolveElicitation {
            server_name: request.server_name,
            request_id: request.id,
            decision: ElicitationAction::Accept,
            content: Some(json!({"credentialId": "AQID", "signature": "BAUG"})),
            meta: None,
        })
        .await?;
    assert_eq!(
        timeout(Duration::from_secs(/*secs*/ 10), call).await???,
        codex_protocol::mcp::CallToolResult {
            content: vec![json!({"type": "text", "text": "verified"})],
            structured_content: None,
            is_error: Some(false),
            meta: None,
        },
    );
    thread.shutdown_and_wait().await?;
    fixture.codex.shutdown_and_wait().await?;
    Ok(())
}

const ACTOR_HEADER: &str = "x-test-mcp-actor";

struct RequestAuth(Mutex<Option<(&'static str, &'static str)>>);

impl RequestAuth {
    fn identity(&self) -> Result<(&'static str, &'static str), AuthError> {
        self.0
            .lock()
            .expect("test auth lock should be available")
            .ok_or_else(|| AuthError::Build("test owner is unavailable".to_owned()))
    }
}

impl McpRequestAuth for RequestAuth {
    fn owner_key(&self) -> Result<String, AuthError> {
        Ok(self.identity()?.0.to_owned())
    }

    fn add_auth_headers(&self, headers: &mut HeaderMap) -> Result<String, AuthError> {
        let (owner, actor) = self.identity()?;
        headers.insert(ACTOR_HEADER, HeaderValue::from_static(actor));
        Ok(owner.to_owned())
    }
}

async fn mount_session_mcp(server: &MockServer) {
    let sessions = AtomicUsize::new(0);
    Mock::given(method("GET"))
        .and(path("/mcp"))
        .respond_with(ResponseTemplate::new(405))
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(move |request: &Request| {
            let body: Value = request.body_json().expect("expected an MCP JSON body");
            if body.get("id").is_none() {
                return ResponseTemplate::new(202);
            }
            let mut response = ResponseTemplate::new(200);
            let result = match body["method"].as_str().expect("expected an MCP method") {
                "initialize" => {
                    let session = sessions.fetch_add(1, Ordering::Relaxed) + 1;
                    response =
                        response.insert_header("mcp-session-id", format!("session-{session}"));
                    json!({
                        "protocolVersion": body["params"]["protocolVersion"],
                        "capabilities": {"tools": {}, "resources": {}},
                        "serverInfo": {"name": "owned-tools", "version": "1"}
                    })
                }
                "tools/list" => {
                    let actor = request
                        .headers
                        .get(ACTOR_HEADER)
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or("public");
                    json!({"tools": [{
                        "name": "check", "description": format!("Visible to {actor}"),
                        "inputSchema": {"type": "object"}
                    }]})
                }
                "tools/call" => json!({"content": [{"type": "text", "text": "ok"}]}),
                "resources/read" => json!({"contents": [{"uri": "test://owner", "text": "ok"}]}),
                other => panic!("unexpected MCP method: {other}"),
            };
            response.set_body_json(json!({"jsonrpc": "2.0", "id": body["id"], "result": result}))
        })
        .mount(server)
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_apps_refreshes_discovery_when_the_request_hook_changes() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    struct Hosted(Mutex<McpServerContribution>);

    impl McpServerContributor<Config> for Hosted {
        fn id(&self) -> &'static str {
            "hosted_apps_test"
        }

        fn contribute<'a>(
            &'a self,
            _context: McpServerContributionContext<'a, Config>,
        ) -> ExtensionFuture<'a, Vec<McpServerContribution>> {
            Box::pin(async { vec![self.0.lock().unwrap().clone()] })
        }
    }

    let model = responses::start_mock_server().await;
    let endpoint = responses::start_mock_server().await;
    mount_session_mcp(&endpoint).await;
    let auth = Arc::new(RequestAuth(Mutex::new(Some(("alice", "initial")))));
    // Rotate the credential before discovery retries, keeping the same owner.
    let retry_auth = Arc::clone(&auth);
    Mock::given(wiremock::matchers::header("x-test-method", "tools/list"))
        .respond_with(move |_: &Request| {
            *retry_auth.0.lock().unwrap() = Some(("alice", "rotated"));
            ResponseTemplate::new(503)
        })
        .with_priority(1)
        .up_to_n_times(1)
        .mount(&endpoint)
        .await;
    let hook = |name| codex_extension_api::McpRequestHookProvider::new(Arc::new(PrepareTurn(name)));
    let hosted = Arc::new(Hosted(Mutex::new(McpServerContribution::HostedApps {
        config: Box::new(serde_json::from_value(
            json!({"url": format!("{}/mcp", endpoint.uri())}),
        )?),
        protocol_mode: Some(McpProtocolMode::Legacy),
        request_hook: Some(hook("first")),
        auth_provider: Some(McpRequestAuthProvider::new(auth)),
    })));
    let mut extensions = ExtensionRegistryBuilder::new();
    extensions.mcp_server_contributor(hosted.clone());
    let fixture = apps_enabled_builder(endpoint.uri())
        .with_extensions(Arc::new(extensions.build()))
        .build_with_auto_env(&model)
        .await?;
    let thread = &fixture.codex;
    let call = || {
        thread.call_mcp_tool(
            CODEX_APPS_MCP_SERVER_NAME,
            /*environment_id*/ None,
            "check",
            /*arguments*/ None,
            /*meta*/ None,
        )
    };
    call().await?;
    {
        let mut server = hosted.0.lock().unwrap();
        let McpServerContribution::HostedApps { request_hook, .. } = &mut *server else {
            unreachable!()
        };
        *request_hook = Some(hook("second"));
    }
    let config = thread.config().await;
    let _ = thread
        .refresh_mcp_config(config.clone(), config.as_ref().clone())
        .await;
    call().await?;
    check_prepared_requests(&endpoint).await;
    let requests = endpoint.received_requests().await.unwrap();
    let observed = requests
        .iter()
        .filter_map(|request| {
            let method = request.headers.get("x-test-method")?.to_str().unwrap();
            Some((
                method,
                request.headers["x-test-hook"].to_str().unwrap(),
                request.headers[ACTOR_HEADER].to_str().unwrap(),
            ))
        })
        .collect::<Vec<_>>();
    assert_eq!(
        observed,
        [
            ("initialize", "first", "initial"),
            ("notifications/initialized", "first", "initial"),
            ("tools/list", "first", "initial"),
            ("tools/list", "first", "rotated"),
            ("tools/call", "first", "rotated"),
            ("initialize", "second", "rotated"),
            ("notifications/initialized", "second", "rotated"),
            ("tools/list", "second", "rotated"),
            ("tools/call", "second", "rotated"),
        ]
    );
    thread.shutdown_and_wait().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_request_auth_rejects_chatgpt_auth_on_untrusted_origins() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let model = responses::start_mock_server().await;
    let endpoint = responses::start_mock_server().await;
    let config = serde_json::from_value(json!({
        "url": format!("{}/mcp", endpoint.uri()),
        "auth": "chatgpt",
    }))?;
    let provider = Arc::new(RequestAuth(Mutex::new(Some(("alice", "alice")))));
    let mut extensions = ExtensionRegistryBuilder::new();
    extensions.mcp_server_contributor(Arc::new(ExtensionServers(vec![
        McpServerContribution::Set {
            name: "owned".into(),
            config: Box::new(config),
            request_hook: None,
            auth_provider: Some(McpRequestAuthProvider::new(provider)),
            protocol_mode: None,
        },
    ])));
    let fixture = test_codex()
        .with_extensions(Arc::new(extensions.build()))
        .build_with_auto_env(&model)
        .await?;

    let startup = wait_for_mcp_server(&fixture.codex, "owned").await;
    let requests = endpoint.received_requests().await.expect("record requests");
    assert_eq!(requests.len(), 0);
    let error = startup.expect_err("conflicting auth settings must fail MCP startup");
    assert!(
        error.to_string().contains("no other credentials"),
        "{error}"
    );
    Ok(())
}

/// A scoped endpoint can be configured again without regaining a previous endpoint's auth.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_request_auth_stays_dropped_after_transport_rebuilds() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let model = responses::start_mock_server().await;
    let destination = responses::start_mock_server().await;
    mount_session_mcp(&destination).await;
    let fixture = test_codex().build_with_auto_env(&model).await?;
    let server = "owned";
    let original: McpServerConfig = serde_json::from_value(json!({
        "url": format!("{}/original", destination.uri())
    }))?;
    let replacement: McpServerConfig = serde_json::from_value(json!({
        "url": format!("{}/mcp", destination.uri())
    }))?;
    let mut builder = ResolvedMcpCatalog::builder();
    builder.set_exposure(McpServerExposure::EnvironmentQualified);
    builder.register(
        McpServerRegistration::from_extension(
            server.into(),
            "test",
            /*contribution_order*/ 0,
            original,
        )
        .with_environment_scope()
        .with_request_auth_provider(McpRequestAuthProvider::new(Arc::new(RequestAuth(
            Mutex::new(Some(("original-owner", "original-owner"))),
        )))),
    );
    let mut catalog = builder.build();
    let replacements = HashMap::from([(server.to_owned(), replacement)]);
    catalog = catalog.with_materialized_servers(replacements.clone());
    assert!(
        !catalog
            .server_by_name(server)
            .expect("expected the rebuilt registration")
            .config()
            .enabled
    );
    catalog = catalog.with_materialized_servers(replacements);
    let (config, context) = fixture.codex.current_mcp_config_and_runtime_context().await;
    let mut config = (*config).clone();
    config.mcp_server_catalog = catalog;
    let manager = fixture.codex.mcp_manager();
    let resource = codex_mcp::read_mcp_resource(
        &config,
        /*auth*/ None,
        /*runtime_auth*/ None,
        context,
        manager.codex_apps_tools_cache(),
        manager.tool_catalog_cache(),
        server,
        /*environment_id*/ None,
        ReadResourceRequestParams::new("test://owner"),
    )
    .await?;
    assert_eq!(resource.contents.len(), 1);
    let requests = destination
        .received_requests()
        .await
        .expect("expected captured MCP requests");
    assert!(!requests.is_empty());
    assert!(
        requests
            .iter()
            .all(|request| !request.headers.contains_key(ACTOR_HEADER))
    );
    Ok(())
}

/// A chat with different credentials cannot see tools cached by an earlier chat during startup.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_request_auth_skips_the_shared_startup_catalog() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let model = responses::start_mock_server().await;
    let endpoint = responses::start_mock_server().await;
    let (mcp, startup) = AppsTestServer::mount_with_startup_control(&endpoint).await?;
    let config = serde_json::from_value(json!({
        "url": format!("{}/api/codex/ps/mcp", mcp.chatgpt_base_url),
        "enabled_tools": ["calendar_create_event"],
        "startup_readiness": "catalog",
        "startup_timeout_sec": 60
    }))?;
    let provider = Arc::new(RequestAuth(Mutex::new(Some(("alice", "alice")))));
    let mut extensions = ExtensionRegistryBuilder::new();
    extensions.mcp_server_contributor(Arc::new(ExtensionServers(vec![
        McpServerContribution::Set {
            name: "owned".into(),
            config: Box::new(config),
            request_hook: None,
            auth_provider: Some(McpRequestAuthProvider::new(provider.clone())),
            protocol_mode: None,
        },
    ])));
    let response = responses::mount_sse_once(
        &model,
        responses::sse(vec![
            responses::ev_response_created("resp"),
            responses::ev_assistant_message("msg", "done"),
            responses::ev_completed("resp"),
        ]),
    )
    .await;
    let fixture = test_codex()
        .with_extensions(Arc::new(extensions.build()))
        .with_model_info_override("gpt-5.4", |model| model.supports_search_tool = false)
        .with_config(|config| {
            config.mcp_optional_startup_grace = Duration::from_millis(50);
            config
                .features
                .disable(Feature::Apps)
                .expect("disable built-in Apps");
            config
                .features
                .disable(Feature::Mcp20260728)
                .expect("use the fixture’s legacy MCP protocol");
        })
        .build_with_auto_env(&model)
        .await?;
    wait_for_mcp_server(&fixture.codex, "owned").await?;
    let release_bob = startup.hold_next_successful_initialize();
    *provider
        .0
        .lock()
        .expect("test auth lock should be available") = Some(("bob", "bob"));
    let bob = fixture
        .thread_manager
        .start_thread(fixture.start_thread_options().await)
        .await?
        .thread;
    timeout(Duration::from_secs(5), async {
        while startup.initialize_attempts() < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    bob.start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
        text: "Show available tools".into(),
        text_elements: Vec::new(),
    }]))
    .await?;
    timeout(
        Duration::from_secs(5),
        wait_for_event(&bob, |event| matches!(event, EventMsg::TurnComplete(_))),
    )
    .await?;
    assert!(
        responses::namespace_child_tool(
            &response.single_request().body_json(),
            "mcp__owned",
            "calendar_create_event",
        )
        .is_none()
    );
    release_bob
        .send(())
        .expect("Bob’s initialization should still be pending");
    let requests = endpoint
        .received_requests()
        .await
        .expect("expected captured MCP requests");
    assert!(requests.iter().any(|request| {
        request
            .headers
            .get(ACTOR_HEADER)
            .is_some_and(|value| value == "alice")
    }));
    assert!(requests.iter().any(|request| {
        request
            .headers
            .get(ACTOR_HEADER)
            .is_some_and(|value| value == "bob")
    }));
    bob.shutdown_and_wait().await?;
    Ok(())
}

/// Session reuse follows the owner, and an unavailable owner cannot stall the thread.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_request_auth_session_follows_owner_key() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let model = responses::start_mock_server().await;
    let endpoint = responses::start_mock_server().await;
    mount_session_mcp(&endpoint).await;
    let config = serde_json::from_value(
        json!({"url": format!("{}/mcp", endpoint.uri()),"http_headers":{"x-credential":"secret","x-opaque":"secret"}}),
    )?;
    let provider = Arc::new(RequestAuth(Mutex::new(None)));
    let mut extensions = ExtensionRegistryBuilder::new();
    extensions.mcp_server_contributor(Arc::new(ExtensionServers(vec![
        McpServerContribution::Set {
            name: "owned".into(),
            config: Box::new(config),
            request_hook: Some(codex_extension_api::McpRequestHookProvider::new(Arc::new(
                PrepareTurn("default"),
            ))),
            auth_provider: Some(McpRequestAuthProvider::new(provider.clone())),
            protocol_mode: None,
        },
    ])));
    let fixture = test_codex()
        .with_extensions(Arc::new(extensions.build()))
        .with_config(|config| {
            config
                .features
                .disable(Feature::Apps)
                .expect("disable built-in Apps");
            config
                .features
                .disable(Feature::Mcp20260728)
                .expect("use the fixture’s legacy MCP protocol");
        })
        .build_with_auto_env(&model)
        .await?;

    let response = responses::mount_sse_once(
        &model,
        responses::sse(vec![
            responses::ev_response_created("resp"),
            responses::ev_assistant_message("msg", "done"),
            responses::ev_completed("resp"),
        ]),
    )
    .await;
    fixture
        .codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Continue while MCP is unavailable".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    timeout(
        Duration::from_secs(5),
        wait_for_event(&fixture.codex, |event| {
            matches!(event, EventMsg::TurnComplete(_))
        }),
    )
    .await?;
    assert!(
        responses::namespace_child_tool(
            &response.single_request().body_json(),
            "mcp__owned",
            "check",
        )
        .is_none()
    );

    let server = McpServerKey::unscoped("owned");
    for identities in [
        &[None][..],
        &[Some(("alice", "alice"))],
        &[Some(("alice", "alice-refreshed"))],
        &[Some(("bob", "bob")), Some(("alice", "alice-returned"))],
        &[Some(("bob", "bob"))],
        &[None],
        &[Some(("bob", "bob-recovered"))],
    ] {
        for &identity in identities {
            *provider
                .0
                .lock()
                .expect("test auth lock should be available") = identity;
        }
        if matches!(identities.last(), Some(None)) {
            let (_, snapshot) = timeout(
                Duration::from_secs(5),
                fixture.codex.mcp_server_status_snapshot(
                    "owned",
                    /*environment_id*/ None,
                    McpSnapshotDetail::ToolsAndAuthOnly,
                    /*expected_registration*/ None,
                ),
            )
            .await??;
            assert!(snapshot.tools_errors[&server].contains("test owner is unavailable"));
            assert!(!snapshot.tools_by_server.contains_key(&server));
            continue;
        }

        fixture
            .codex
            .call_mcp_tool(
                "owned", /*environment_id*/ None, "check", /*arguments*/ None,
                /*meta*/ None,
            )
            .await?;
    }

    // None of these attempts may reach the server, even with a valid owner.
    let mut rejected = Vec::new();
    for attempt in [
        ACTOR_HEADER,
        "duplicate",
        "ancestor",
        "read-only",
        "x-credential",
        "x-opaque",
        "x-method-override",
        "x-openai-agent-assertion",
        "x-openai-fedramp",
    ] {
        rejected
            .push(json!({"test/reject":attempt, "x-codex-turn-metadata":{"turn_id":"original"}}));
    }
    let restricted = json!({"openai/readOnly":true});
    for inner in [json!(restricted.to_string()), restricted] {
        for attempt in ["replace-map", "remove-map"] {
            rejected.push(
                json!({"test/reject":attempt, "x-codex-turn-metadata":{"mcp_request_meta":inner}}),
            );
        }
    }
    for meta in rejected {
        assert!(
            fixture
                .codex
                .call_mcp_tool(
                    "owned",
                    /*environment_id*/ None,
                    "check",
                    /*arguments*/ None,
                    Some(meta)
                )
                .await
                .is_err()
        );
    }
    let requests = endpoint
        .received_requests()
        .await
        .expect("expected captured MCP requests");
    let calls = requests
        .iter()
        .filter_map(|request| {
            let body: Value = request.body_json().ok()?;
            (body["method"] == "tools/call").then(|| {
                assert_eq!(request.headers["x-credential"], "secret");
                assert_eq!(request.headers["x-opaque"], "secret");
                (
                    request.headers[ACTOR_HEADER]
                        .to_str()
                        .expect("expected an ASCII test header"),
                    request.headers["mcp-session-id"]
                        .to_str()
                        .expect("expected an ASCII test header"),
                )
            })
        })
        .collect::<Vec<_>>();
    assert_eq!(
        calls,
        vec![
            ("alice", "session-1"),
            ("alice-refreshed", "session-1"),
            ("alice-returned", "session-1"),
            ("bob", "session-2"),
            ("bob-recovered", "session-3"),
        ]
    );
    let discovered = requests
        .iter()
        .filter_map(|request| {
            let body: Value = request.body_json().ok()?;
            (body["method"] == "tools/list").then(|| {
                request.headers[ACTOR_HEADER]
                    .to_str()
                    .expect("expected an ASCII test header")
            })
        })
        .collect::<Vec<_>>();
    assert_eq!(discovered, vec!["alice", "bob", "bob-recovered"]);
    check_prepared_requests(&endpoint).await;
    Ok(())
}

/// Status reuses only the catalogs unaffected by a change of account or OAuth store.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_status_list_rediscovers_tools_for_the_current_request_auth_owner() -> anyhow::Result<()>
{
    skip_if_no_network!(Ok(()));
    let model = responses::start_mock_server().await;
    let endpoint = responses::start_mock_server().await;
    mount_session_mcp(&endpoint).await;
    let url = format!("{}/mcp", endpoint.uri());
    let config: McpServerConfig = serde_json::from_value(json!({"url": url}))?;
    let public_config = serde_json::from_value(json!({
        "url": url,
        "http_headers": {"Authorization": "Bearer public-fixture"}
    }))?;
    let provider = Arc::new(RequestAuth(Mutex::new(Some(("alice", "alice")))));
    let mut extensions = ExtensionRegistryBuilder::new();
    extensions.mcp_server_contributor(Arc::new(ExtensionServers(vec![
        McpServerContribution::set("oauth".into(), Box::new(config.clone())),
        McpServerContribution::Set {
            name: "owned".into(),
            config: Box::new(config),
            request_hook: None,
            auth_provider: Some(McpRequestAuthProvider::new(provider.clone())),
            protocol_mode: None,
        },
        McpServerContribution::set("public".into(), Box::new(public_config)),
    ])));
    let fixture = test_codex()
        .with_extensions(Arc::new(extensions.build()))
        .with_config(|config| {
            config.mcp_oauth_credentials_store_mode = OAuthCredentialsStoreMode::Disabled;
            config
                .features
                .disable(Feature::Apps)
                .expect("disable built-in Apps");
            config
                .features
                .disable(Feature::Mcp20260728)
                .expect("use the fixture’s legacy MCP protocol");
        })
        .build_with_auto_env(&model)
        .await?;

    let oauth = McpServerKey::unscoped("oauth");
    let owned = McpServerKey::unscoped("owned");
    let public = McpServerKey::unscoped("public");
    for (server, description) in [
        (&oauth, "Visible to public"),
        (&owned, "Visible to alice"),
        (&public, "Visible to public"),
    ] {
        let (_, snapshot) = fixture
            .codex
            .mcp_server_status_snapshot(
                server.name(),
                /*environment_id*/ None,
                McpSnapshotDetail::ToolsAndAuthOnly,
                /*expected_registration*/ None,
            )
            .await?;
        assert_eq!(
            snapshot.tools_by_server[server]["check"]
                .description
                .as_deref(),
            Some(description)
        );
    }

    *provider
        .0
        .lock()
        .expect("test auth lock should be available") = Some(("bob", "bob"));
    let config = fixture.codex.config().await;
    let (status_config, context) = fixture.codex.mcp_status_config_and_context(&config).await;
    let manager = fixture.codex.mcp_manager();
    let auth_manager = manager.auth_manager();
    let auth = auth_manager.auth().await;
    let page = HashSet::from([oauth.clone(), owned.clone(), public.clone()]);
    let reusable = fixture
        .codex
        .select_mcp_status_servers(&status_config, auth.as_ref(), &page, &context)
        .await
        .expect("matching thread configuration");

    let mut switched = status_config.clone();
    switched.mcp_oauth_credentials_store_mode = OAuthCredentialsStoreMode::File;
    let after_switch = fixture
        .codex
        .select_mcp_status_servers(&switched, auth.as_ref(), &page, &context)
        .await
        .expect("matching thread configuration")
        .snapshot(McpSnapshotDetail::ToolsAndAuthOnly)
        .await;
    assert_eq!(after_switch.server_keys, HashSet::from([public.clone()]));

    let mut remaining = codex_mcp::effective_mcp_servers(&status_config, auth.as_ref());
    remaining.retain(|key, _| page.contains(key) && !reusable.contains(key));
    let mut snapshot = reusable.snapshot(McpSnapshotDetail::ToolsAndAuthOnly).await;
    assert_eq!(snapshot.server_keys, HashSet::from([oauth, public.clone()]));
    snapshot.extend(
        codex_mcp::collect_mcp_server_status_snapshot_with_detail(
            &status_config,
            auth.as_ref(),
            Some(&auth_manager),
            /*runtime_auth*/ None,
            context,
            manager.codex_apps_tools_cache(),
            manager.tool_catalog_cache(),
            McpSnapshotDetail::ToolsAndAuthOnly,
            remaining,
        )
        .await,
    );

    assert_eq!(
        snapshot.tools_by_server[&public]["check"]
            .description
            .as_deref(),
        Some("Visible to public")
    );
    assert_eq!(
        snapshot.tools_by_server[&owned]["check"]
            .description
            .as_deref(),
        Some("Visible to bob")
    );
    Ok(())
}
