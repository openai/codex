use std::collections::HashMap;
use std::ffi::OsString;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use codex_config::types::AuthKeyringBackendKind;
use codex_config::types::OAuthCredentialsStoreMode;
use codex_exec_server::Environment;
use codex_rmcp_client::ElicitationAction;
use codex_rmcp_client::ElicitationResponse;
use codex_rmcp_client::LocalStdioServerLauncher;
use codex_rmcp_client::McpProtocolMode;
use codex_rmcp_client::RmcpClient;
use codex_rmcp_client::mcp_error;
use codex_rmcp_client::request_error_code;
use futures::FutureExt;
use pretty_assertions::assert_eq;
use rmcp::model::ClientCapabilities;
use rmcp::model::ErrorCode;
use rmcp::model::Implementation;
use rmcp::model::InitializeRequestParams;
use rmcp::model::ListToolsResult;
use rmcp::model::ProtocolVersion;
use rmcp::model::ServerCapabilities;
use rmcp::model::ServerPeerInfo;
use rmcp::service::ClientInitializeError;
use serde_json::Value;
use serde_json::json;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::Request;
use wiremock::ResponseTemplate;
use wiremock::matchers::header;
use wiremock::matchers::method;
use wiremock::matchers::path;

const MODERN_VERSION: &str = "2026-07-28";
const LEGACY_VERSION: &str = "2025-06-18";

#[path = "mcp_2026_discovery/tool_call_session_meta_tests.rs"]
mod tool_call_session_meta_tests;

fn initialize_params() -> InitializeRequestParams {
    InitializeRequestParams::new(
        ClientCapabilities::default(),
        Implementation::new("codex-discovery-test", "0.0.0"),
    )
    .with_protocol_version(ProtocolVersion::V_2025_06_18)
}

async fn create_client(server: &MockServer, mode: McpProtocolMode) -> anyhow::Result<RmcpClient> {
    RmcpClient::new_streamable_http_client_with_protocol_mode(
        "discovery-test",
        &format!("{}/mcp", server.uri()),
        /*bearer_token*/ None,
        /*http_headers*/ None,
        /*env_http_headers*/ None,
        OAuthCredentialsStoreMode::File,
        AuthKeyringBackendKind::default(),
        Environment::default_for_tests().get_http_client(),
        /*auth_provider*/ None,
        mode,
    )
    .await
}

async fn initialize_client(client: &RmcpClient) -> anyhow::Result<ServerPeerInfo> {
    client
        .initialize(
            initialize_params(),
            Some(Duration::from_secs(5)),
            Box::new(|_, _| {
                async {
                    Ok(ElicitationResponse {
                        action: ElicitationAction::Accept,
                        content: Some(json!({})),
                        meta: None,
                    })
                }
                .boxed()
            }),
        )
        .await
}

fn modern_discover_response(request: &Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(modern_discover_result(request))
}

fn modern_discover_result(request: &Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "result": {
            "resultType": "complete",
            "supportedVersions": [MODERN_VERSION],
            "capabilities": {"tools": {}},
            "_meta": {
                "io.modelcontextprotocol/serverInfo": {
                    "name": "modern-test",
                    "version": "1.0.0",
                },
            },
            "ttlMs": 0,
            "cacheScope": "private",
        },
    })
}

fn legacy_initialize_response(request: &Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "result": {
            "protocolVersion": LEGACY_VERSION,
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "legacy-test", "version": "1.0.0"},
        },
    }))
}

#[tokio::test]
async fn read_only_tool_requests_preserve_host_policy_and_caller_metadata() -> anyhow::Result<()> {
    for mode in [McpProtocolMode::Legacy, McpProtocolMode::V20260728] {
        for read_only in [false, true] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/mcp"))
                .respond_with(|request: &Request| {
                    let body: Value = request.body_json().expect("JSON-RPC request");
                    let result = match body["method"].as_str() {
                        Some("server/discover") => return modern_discover_response(&body),
                        Some("initialize") => return legacy_initialize_response(&body),
                        Some("notifications/initialized") => return ResponseTemplate::new(202),
                        Some("tools/list") => json!({"resultType": "complete", "tools": []}),
                        Some("tools/call") => json!({"resultType": "complete", "content": []}),
                        other => panic!("unexpected request: {other:?}"),
                    };
                    ResponseTemplate::new(200).set_body_json(json!({
                        "jsonrpc": "2.0", "id": body["id"], "result": result,
                    }))
                })
                .mount(&server)
                .await;
            let client = create_client(&server, mode)
                .await?
                .with_read_only_tools(read_only);
            initialize_client(&client).await?;
            client.list_tools(/*params*/ None, /*timeout*/ None).await?;
            let caller_meta = json!({"openai/readOnly": false, "callId": "preserved"});
            let mut page = rmcp::model::PaginatedRequestParams::default()
                .with_cursor(Some("next".to_string()));
            page.meta = Some(serde_json::from_value(caller_meta.clone())?);
            client
                .list_tools_with_connector_ids(Some(page), /*timeout*/ None)
                .await?;
            client
                .call_tool(
                    "write".to_string(),
                    Some(json!({"message": "hello"})),
                    |_| Ok(Some(caller_meta.clone())),
                    /*timeout*/ None,
                )
                .await?;

            let requests = server
                .received_requests()
                .await
                .expect("recorded requests")
                .into_iter()
                .filter(|request| request.method == "POST")
                .map(|request| request.body_json::<Value>().expect("JSON-RPC request"))
                .filter(|body| matches!(body["method"].as_str(), Some("tools/list" | "tools/call")))
                .map(|body| {
                    let params = &body["params"];
                    json!({
                        "method": body["method"],
                        "readOnly": params["_meta"]["openai/readOnly"],
                        "callId": params["_meta"]["callId"],
                        "cursor": params["cursor"],
                        "arguments": params["arguments"],
                    })
                })
                .collect::<Vec<_>>();
            assert_eq!(
                requests,
                vec![
                    json!({"method": "tools/list", "readOnly": read_only.then_some(true), "callId": null, "cursor": null, "arguments": null}),
                    json!({"method": "tools/list", "readOnly": read_only, "callId": "preserved", "cursor": "next", "arguments": null}),
                    json!({"method": "tools/call", "readOnly": read_only, "callId": "preserved", "cursor": null, "arguments": {"message": "hello"}}),
                ]
            );
            client.shutdown().await;
        }
    }
    Ok(())
}

#[tokio::test]
async fn only_unadvertised_first_page_listings_can_return_empty_on_method_not_found()
-> anyhow::Result<()> {
    let next = rmcp::model::PaginatedRequestParams::default().with_cursor(Some("next".into()));
    for (capabilities, page, code, empty_tools) in [
        (
            json!({"resources": {}}),
            None,
            ErrorCode::METHOD_NOT_FOUND,
            true,
        ),
        (
            json!({"resources": {}, "tools": {}}),
            None,
            ErrorCode::METHOD_NOT_FOUND,
            false,
        ),
        (json!({}), Some(next), ErrorCode::METHOD_NOT_FOUND, false),
        (json!({}), None, ErrorCode::INVALID_PARAMS, false),
    ] {
        let server = MockServer::start().await;
        let error = rmcp::ErrorData::new(code, "listing failed", None);
        let response_error = error.clone();
        Mock::given(method("POST"))
            .and(path("/mcp"))
            .respond_with(move |request: &Request| {
                let body: Value = request.body_json().expect("JSON-RPC request");
                if body["method"] == "server/discover" {
                    let mut response = modern_discover_result(&body);
                    response["result"]["capabilities"] = capabilities.clone();
                    return ResponseTemplate::new(200).set_body_json(response);
                }
                ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0", "id": body["id"], "error": response_error,
                }))
            })
            .expect(4)
            .mount(&server)
            .await;
        let client = create_client(&server, McpProtocolMode::V20260728).await?;
        initialize_client(&client).await?;
        let tools = client.list_tools(page.clone(), /*timeout*/ None).await;
        if empty_tools {
            assert_eq!(tools?, ListToolsResult::default());
        } else {
            assert_eq!(mcp_error(&tools.unwrap_err()), Some(&error));
        }
        let resources = client.list_resources(page.clone(), /*timeout*/ None).await;
        client.enable_request_cancellation();
        let templates = client.list_resource_templates(page, /*timeout*/ None).await;
        assert_eq!(mcp_error(&resources.unwrap_err()), Some(&error));
        assert_eq!(mcp_error(&templates.unwrap_err()), Some(&error));
        client.shutdown().await;
    }
    Ok(())
}

#[tokio::test]
async fn malformed_resource_list_keeps_server_values_out_of_errors() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(|request: &Request| {
            let body: Value = request.body_json().expect("JSON-RPC request");
            match body["method"].as_str() {
                Some("initialize") => legacy_initialize_response(&body),
                Some("notifications/initialized") => ResponseTemplate::new(202),
                Some("resources/list") => ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0", "id": body["id"], "result": {"resources": "private-marker"},
                })),
                other => panic!("unexpected request: {other:?}"),
            }
        })
        .mount(&server)
        .await;
    let client = create_client(&server, McpProtocolMode::Legacy).await?;
    initialize_client(&client).await?;
    let error = client
        .list_resources(/*params*/ None, Some(Duration::from_secs(5)))
        .await
        .expect_err("malformed resource list must fail");
    assert!(!format!("{error:#}").contains("private-marker"));
    assert_eq!(request_error_code(&error), Some("unexpected_response"));
    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn modern_mode_uses_sdk_discovery_and_self_contained_request_metadata() -> anyhow::Result<()>
{
    let server = MockServer::start().await;
    let observed = Arc::new(Mutex::new(Vec::<Value>::new()));
    let recorded = Arc::clone(&observed);

    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(move |request: &Request| {
            let body: Value = request.body_json().expect("valid JSON-RPC request");
            recorded.lock().expect("requests lock").push(body.clone());
            match body["method"].as_str() {
                Some("server/discover") => {
                    assert_eq!(
                        body.pointer("/params/_meta/io.modelcontextprotocol~1protocolVersion"),
                        Some(&json!(MODERN_VERSION))
                    );
                    assert_eq!(
                        body.pointer("/params/_meta/io.modelcontextprotocol~1clientInfo/name"),
                        Some(&json!("codex-discovery-test"))
                    );
                    modern_discover_response(&body)
                }
                Some("tools/list") => {
                    assert_eq!(
                        body.pointer("/params/_meta/io.modelcontextprotocol~1protocolVersion"),
                        Some(&json!(MODERN_VERSION))
                    );
                    assert_eq!(
                        body.pointer("/params/_meta/io.modelcontextprotocol~1clientInfo/name"),
                        Some(&json!("codex-discovery-test"))
                    );
                    ResponseTemplate::new(200).set_body_json(json!({
                        "jsonrpc": "2.0",
                        "id": body["id"],
                        "result": {"resultType": "complete", "tools": []},
                    }))
                }
                other => panic!("unexpected modern lifecycle request: {other:?}"),
            }
        })
        .expect(2)
        .mount(&server)
        .await;

    let client = create_client(&server, McpProtocolMode::V20260728).await?;
    initialize_client(&client).await?;
    let tools = client
        .list_tools(/*params*/ None, Some(Duration::from_secs(5)))
        .await?;
    assert!(tools.tools.is_empty());

    let methods = observed
        .lock()
        .expect("requests lock")
        .iter()
        .map(|request| request["method"].as_str().unwrap_or_default().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(methods, vec!["server/discover", "tools/list"]);
    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn modern_discovery_does_not_follow_redirects_with_sensitive_headers() -> anyhow::Result<()> {
    let redirect_target = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/forwarded"))
        .and(header("x-api-key", "sensitive-key"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&redirect_target)
        .await;

    let resource_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .and(header("x-api-key", "sensitive-key"))
        .respond_with(
            ResponseTemplate::new(307)
                .insert_header("location", format!("{}/forwarded", redirect_target.uri())),
        )
        .expect(1)
        .mount(&resource_server)
        .await;

    let client = RmcpClient::new_streamable_http_client_with_protocol_mode(
        "discovery-redirect-test",
        &format!("{}/mcp", resource_server.uri()),
        /*bearer_token*/ None,
        Some(HashMap::from([(
            "x-api-key".to_string(),
            "sensitive-key".to_string(),
        )])),
        /*env_http_headers*/ None,
        OAuthCredentialsStoreMode::File,
        AuthKeyringBackendKind::default(),
        Environment::default_for_tests().get_http_client(),
        /*auth_provider*/ None,
        McpProtocolMode::V20260728,
    )
    .await?;
    let error = initialize_client(&client)
        .await
        .expect_err("modern MCP discovery must not follow redirects");
    assert!(
        error.to_string().contains("307"),
        "redirect rejection should report its HTTP status: {error:#}"
    );
    redirect_target.verify().await;
    resource_server.verify().await;
    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn legacy_mcp_requests_follow_same_origin_redirects_with_configured_headers()
-> anyhow::Result<()> {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/forwarded"))
        .and(header("x-api-key", "sensitive-key"))
        .respond_with(|request: &Request| {
            let body: Value = request.body_json().expect("valid JSON-RPC request");
            match body["method"].as_str() {
                Some("initialize") => legacy_initialize_response(&body),
                Some("notifications/initialized") => ResponseTemplate::new(202),
                other => panic!("unexpected redirected legacy method: {other:?}"),
            }
        })
        .expect(2)
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(ResponseTemplate::new(307).insert_header("location", "/forwarded"))
        .expect(2)
        .mount(&server)
        .await;

    let client = RmcpClient::new_streamable_http_client_with_protocol_mode(
        "legacy-redirect-test",
        &format!("{}/mcp", server.uri()),
        /*bearer_token*/ None,
        Some(HashMap::from([(
            "x-api-key".to_string(),
            "sensitive-key".to_string(),
        )])),
        /*env_http_headers*/ None,
        OAuthCredentialsStoreMode::File,
        AuthKeyringBackendKind::default(),
        Environment::default_for_tests().get_http_client(),
        /*auth_provider*/ None,
        McpProtocolMode::Legacy,
    )
    .await?;
    initialize_client(&client).await?;
    server.verify().await;
    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn legacy_fallback_does_not_follow_cross_origin_tool_redirects() -> anyhow::Result<()> {
    for mode in [McpProtocolMode::Legacy, McpProtocolMode::V20260728] {
        let destination = MockServer::start().await;
        let server = MockServer::start().await;
        let destination_url = format!("{}/private", destination.uri());
        Mock::given(method("POST"))
            .and(path("/redirected"))
            .respond_with(ResponseTemplate::new(307).insert_header("location", destination_url))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/mcp"))
            .respond_with(move |request: &Request| {
                let body: Value = request.body_json().expect("valid JSON-RPC request");
                match body["method"].as_str() {
                    Some("server/discover") => ResponseTemplate::new(200).set_body_json(json!({
                        "jsonrpc": "2.0",
                        "id": body["id"],
                        "error": {"code": -32601, "message": "method not found"},
                    })),
                    Some("initialize") => legacy_initialize_response(&body),
                    Some("notifications/initialized") => ResponseTemplate::new(202),
                    Some("tools/call") => {
                        ResponseTemplate::new(307).insert_header("location", "/redirected")
                    }
                    other => panic!("unexpected legacy MCP method: {other:?}"),
                }
            })
            .mount(&server)
            .await;

        let client = create_client(&server, mode).await?;
        initialize_client(&client).await?;
        let error = client
            .call_tool(
                "query_logs_sql".to_string(),
                Some(json!({"query": "sensitive-query"})),
                |_| Ok(None),
                Some(Duration::from_secs(5)),
            )
            .await
            .expect_err("cross-origin tools/call redirect must fail");
        assert!(
            format!("{error:#}").contains("different origin"),
            "cross-origin tools/call redirect must explain its rejection: {error:#}"
        );
        assert!(destination.received_requests().await.unwrap().is_empty());
        client.shutdown().await;
    }

    Ok(())
}

#[tokio::test]
async fn modern_discovery_accepts_metadata_namespaced_server_identity() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(|request: &Request| {
            let body: Value = request.body_json().expect("valid JSON-RPC request");
            assert_eq!(body["method"], "server/discover");
            modern_discover_response(&body)
        })
        .expect(1)
        .mount(&server)
        .await;

    let client = create_client(&server, McpProtocolMode::V20260728).await?;
    let server_info = initialize_client(&client).await?;
    assert_eq!(
        server_info.server_info,
        Some(Implementation::new("modern-test", "1.0.0"))
    );
    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn modern_discovery_accepts_missing_server_identity() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(|request: &Request| {
            let body: Value = request.body_json().expect("valid JSON-RPC request");
            assert_eq!(body["method"], "server/discover");
            let mut response = modern_discover_result(&body);
            response["result"]
                .as_object_mut()
                .expect("discovery object")
                .remove("_meta");
            ResponseTemplate::new(200).set_body_json(response)
        })
        .expect(1)
        .mount(&server)
        .await;

    let client = create_client(&server, McpProtocolMode::V20260728).await?;
    let server_info = initialize_client(&client).await?;
    assert_eq!(
        server_info,
        ServerPeerInfo::new(
            ProtocolVersion::V_2026_07_28,
            ServerCapabilities::builder().enable_tools().build(),
        )
    );
    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn modern_discovery_accepts_native_sse_responses() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(|request: &Request| {
            let body: Value = request.body_json().expect("valid JSON-RPC request");
            assert_eq!(body["method"], "server/discover");
            let response = modern_discover_result(&body);
            ResponseTemplate::new(200).set_body_raw(
                format!(": keepalive\n\nevent: message\ndata: {response}\n\n"),
                "text/event-stream; charset=utf-8",
            )
        })
        .expect(1)
        .mount(&server)
        .await;

    let client = create_client(&server, McpProtocolMode::V20260728).await?;
    initialize_client(&client).await?;
    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn modern_discovery_accepts_metadata_namespaced_server_identity_over_sse()
-> anyhow::Result<()> {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(|request: &Request| {
            let body: Value = request.body_json().expect("valid JSON-RPC request");
            assert_eq!(body["method"], "server/discover");
            let response = modern_discover_result(&body);
            ResponseTemplate::new(200).set_body_raw(
                format!("event: message\ndata: {response}\n\n"),
                "text/event-stream; charset=utf-8",
            )
        })
        .expect(1)
        .mount(&server)
        .await;

    let client = create_client(&server, McpProtocolMode::V20260728).await?;
    initialize_client(&client).await?;
    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn modern_discovery_retries_transient_http_failures() -> anyhow::Result<()> {
    for status in [408, 429, 500, 503] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/mcp"))
            .respond_with(move |request: &Request| {
                let body: Value = request.body_json().expect("valid JSON-RPC request");
                ResponseTemplate::new(status).set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": body["id"],
                    "error": {"code": -32000, "message": "temporarily unavailable"},
                }))
            })
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/mcp"))
            .respond_with(|request: &Request| {
                modern_discover_response(&request.body_json().expect("valid JSON-RPC request"))
            })
            .mount(&server)
            .await;

        let client = create_client(&server, McpProtocolMode::V20260728).await?;
        initialize_client(&client).await?;
        let methods: Vec<_> = server
            .received_requests()
            .await
            .expect("recorded requests")
            .iter()
            .filter(|request| request.method == "POST")
            .map(|request| {
                request.body_json::<Value>().expect("JSON-RPC request")["method"].clone()
            })
            .collect();
        assert_eq!(methods, ["server/discover", "server/discover"]);
        client.shutdown().await;
    }
    Ok(())
}

#[tokio::test]
async fn modern_discovery_retries_json_unsupported_protocol_errors() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    let observed = Arc::new(Mutex::new(Vec::<Value>::new()));
    let recorded = Arc::clone(&observed);

    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(move |request: &Request| {
            let body: Value = request.body_json().expect("valid JSON-RPC request");
            assert_eq!(body["method"], "server/discover");
            let attempt = {
                let mut requests = recorded.lock().expect("requests lock");
                requests.push(body.clone());
                requests.len()
            };
            if attempt == 1 {
                ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": body["id"],
                    "error": {
                        "code": -32022,
                        "message": "unsupported protocol version",
                        "data": {"supported": [LEGACY_VERSION, MODERN_VERSION]},
                    },
                }))
            } else {
                modern_discover_response(&body)
            }
        })
        .expect(2)
        .mount(&server)
        .await;

    let client = create_client(&server, McpProtocolMode::V20260728).await?;
    initialize_client(&client).await?;
    {
        let requests = observed.lock().expect("requests lock");
        assert_eq!(requests.len(), 2);
        assert_ne!(
            requests[0]["id"], requests[1]["id"],
            "each SDK discovery attempt must use a distinct JSON-RPC request ID"
        );
    }
    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn modern_sdk_emits_standard_headers_and_rejects_invalid_header_schemas() -> anyhow::Result<()>
{
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(move |request: &Request| {
            let body: Value = request.body_json().expect("valid JSON-RPC request");
            let method = body["method"].as_str().expect("JSON-RPC method");
            assert_eq!(
                request
                    .headers
                    .get("mcp-protocol-version")
                    .and_then(|value| value.to_str().ok()),
                Some(MODERN_VERSION)
            );
            assert_eq!(
                request
                    .headers
                    .get("mcp-method")
                    .and_then(|value| value.to_str().ok()),
                Some(method)
            );

            match method {
                "server/discover" => modern_discover_response(&body),
                "tools/list" => ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": body["id"],
                    "result": {
                        "resultType": "complete",
                        "tools": [
                            {
                                "name": "echo",
                                "inputSchema": {
                                    "type": "object",
                                    "properties": {
                                        "tenant": {"type": "string", "x-mcp-header": "Tenant"},
                                    },
                                },
                            },
                            {
                                "name": "invalid-header-schema",
                                "inputSchema": {
                                    "type": "object",
                                    "properties": {
                                        "tenant": {"type": "string", "x-mcp-header": true},
                                    },
                                },
                            },
                        ],
                    },
                })),
                "tools/call" => {
                    assert_eq!(
                        request
                            .headers
                            .get("mcp-name")
                            .and_then(|value| value.to_str().ok()),
                        Some("echo")
                    );
                    assert_eq!(
                        request
                            .headers
                            .get("mcp-param-tenant")
                            .and_then(|value| value.to_str().ok()),
                        Some("acme")
                    );
                    ResponseTemplate::new(200).set_body_json(json!({
                        "jsonrpc": "2.0",
                        "id": body["id"],
                        "result": {
                            "resultType": "complete",
                            "content": [{"type": "text", "text": "headers work"}],
                        },
                    }))
                }
                other => panic!("unexpected modern request: {other}"),
            }
        })
        .expect(3)
        .mount(&server)
        .await;

    let client = create_client(&server, McpProtocolMode::V20260728).await?;
    initialize_client(&client).await?;
    let tools = client
        .list_tools(/*params*/ None, Some(Duration::from_secs(5)))
        .await?;
    assert_eq!(tools.tools.len(), 1);
    assert_eq!(tools.tools[0].name.as_ref(), "echo");

    let result = client
        .call_tool(
            "echo".to_string(),
            Some(json!({"tenant": "acme"})),
            |_| Ok(None),
            Some(Duration::from_secs(5)),
        )
        .await?;
    assert_eq!(
        result.content[0].as_text().map(|text| text.text.as_str()),
        Some("headers work")
    );
    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn legacy_mode_never_probes_server_discovery() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    let observed = Arc::new(Mutex::new(Vec::<String>::new()));
    let recorded = Arc::clone(&observed);

    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(move |request: &Request| {
            let body: Value = request.body_json().expect("valid JSON-RPC request");
            let method = body["method"].as_str().expect("JSON-RPC method");
            recorded.lock().expect("requests lock").push(method.into());
            match method {
                "initialize" => {
                    assert_eq!(body["params"]["protocolVersion"], LEGACY_VERSION);
                    legacy_initialize_response(&body)
                }
                "notifications/initialized" => ResponseTemplate::new(202),
                other => panic!("legacy mode must not use modern lifecycle: {other}"),
            }
        })
        .expect(2)
        .mount(&server)
        .await;

    let client = create_client(&server, McpProtocolMode::Legacy).await?;
    initialize_client(&client).await?;
    assert_eq!(
        *observed.lock().expect("requests lock"),
        vec!["initialize", "notifications/initialized"]
    );
    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn modern_mode_leaves_correlated_discovery_errors_to_sdk_fallback() -> anyhow::Result<()> {
    for (status, code, content_type, challenge, stringify_id) in [
        (200, -32601, "application/json", false, false),
        (200, -32000, "application/json", false, true),
        (200, -32603, "text/event-stream", false, true),
        (400, -32000, "application/json", false, false),
        (422, -32000, "application/json", false, false),
        (422, -32000, "text/plain", false, false),
        (404, -32601, "application/json", true, false),
        (422, -32601, "application/json", true, true),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/mcp"))
            .respond_with(move |request: &Request| {
                let body: Value = request.body_json().expect("valid JSON-RPC request");
                let method = body["method"].as_str().expect("JSON-RPC method");
                match method {
                    "server/discover" => {
                        let id = if stringify_id {
                            json!(body["id"].to_string())
                        } else {
                            body["id"].clone()
                        };
                        let response = ResponseTemplate::new(status);
                        let response = if challenge {
                            response.insert_header("www-authenticate", "Bearer")
                        } else {
                            response
                        };
                        let error = json!({
                            "jsonrpc": "2.0", "id": id,
                            "error": {"code": code, "message": "discovery rejected"},
                        });
                        if content_type == "text/event-stream" {
                            response.set_body_raw(format!("data: {error}\n\n"), content_type)
                        } else {
                            response.set_body_raw(error.to_string(), content_type)
                        }
                    }
                    "initialize" => {
                        assert_eq!(body["params"]["protocolVersion"], LEGACY_VERSION);
                        legacy_initialize_response(&body)
                    }
                    "notifications/initialized" => ResponseTemplate::new(202),
                    other => panic!("unexpected legacy fallback request: {other}"),
                }
            })
            .mount(&server)
            .await;

        let client = create_client(&server, McpProtocolMode::V20260728).await?;
        initialize_client(&client).await?;
        let methods: Vec<_> = server
            .received_requests()
            .await
            .expect("recorded requests")
            .iter()
            .filter(|request| request.method == "POST")
            .map(|request| {
                request.body_json::<Value>().expect("JSON-RPC request")["method"].clone()
            })
            .collect();
        assert_eq!(
            methods,
            ["server/discover", "initialize", "notifications/initialized"]
        );
        client.shutdown().await;
    }
    Ok(())
}

#[tokio::test]
async fn failed_legacy_fallback_keeps_the_original_discovery_error() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    let original = json!({"code": -32000, "message": "discovery rejected", "data": {"detail": 7}});
    let discovery_error = original.clone();
    Mock::given(method("POST"))
        .respond_with(move |request: &Request| {
            let body: Value = request.body_json().expect("valid JSON-RPC request");
            let (status, error) = match body["method"].as_str() {
                Some("server/discover") => (400, discovery_error.clone()),
                Some("initialize") => {
                    (404, json!({"code": -32603, "message": "initialize failed"}))
                }
                other => panic!("unexpected request: {other:?}"),
            };
            ResponseTemplate::new(status).set_body_json(json!({
                "jsonrpc": "2.0", "id": body["id"], "error": error,
            }))
        })
        .expect(2)
        .mount(&server)
        .await;

    let client = create_client(&server, McpProtocolMode::V20260728).await?;
    let error = initialize_client(&client)
        .await
        .expect_err("both handshakes failed");
    assert_eq!(codex_rmcp_client::startup_http_status(&error), Some(404));
    let discovery =
        error.chain().find_map(
            |cause| match cause.downcast_ref::<ClientInitializeError>() {
                Some(ClientInitializeError::LegacyFallbackFailed { discover, .. }) => {
                    Some(discover.as_ref())
                }
                _ => None,
            },
        );
    let Some(ClientInitializeError::JsonRpcError(data)) = discovery else {
        panic!("missing original discovery error: {error:#}");
    };
    assert_eq!(serde_json::to_value(data)?, original);
    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn modern_legacy_fallback_preserves_authentication_required_error() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    let observed = Arc::new(Mutex::new(Vec::<String>::new()));
    let recorded = Arc::clone(&observed);

    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(move |request: &Request| {
            let body: Value = request.body_json().expect("valid JSON-RPC request");
            let method = body["method"].as_str().expect("JSON-RPC method");
            recorded.lock().expect("requests lock").push(method.into());
            match method {
                "server/discover" => ResponseTemplate::new(400)
                    .insert_header("www-authenticate", "Bearer")
                    .set_body_json(json!({
                        "jsonrpc": "2.0",
                        "id": body["id"],
                        "error": {"code": -32601, "message": "method not found"},
                    })),
                "initialize" => ResponseTemplate::new(401)
                    .insert_header("www-authenticate", "Bearer error=\"invalid_token\""),
                other => panic!("unexpected authentication fallback request: {other}"),
            }
        })
        .expect(2)
        .mount(&server)
        .await;

    let client = create_client(&server, McpProtocolMode::V20260728).await?;
    let error = initialize_client(&client)
        .await
        .expect_err("legacy fallback should surface the authentication challenge");
    assert!(
        codex_rmcp_client::is_authentication_required_error(&error),
        "legacy fallback must preserve the authentication-required classification: {error:#}"
    );
    assert_eq!(
        *observed.lock().expect("requests lock"),
        vec!["server/discover", "initialize"]
    );
    Ok(())
}

#[tokio::test]
async fn modern_legacy_fallback_retries_transient_initialize_failures() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    let observed = Arc::new(Mutex::new(Vec::<String>::new()));
    let recorded = Arc::clone(&observed);

    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(move |request: &Request| {
            let body: Value = request.body_json().expect("valid JSON-RPC request");
            let method = body["method"].as_str().expect("JSON-RPC method");
            let initialize_attempt = {
                let mut requests = recorded.lock().expect("requests lock");
                requests.push(method.into());
                requests
                    .iter()
                    .filter(|request| request.as_str() == "initialize")
                    .count()
            };
            match method {
                "server/discover" => ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": body["id"],
                    "error": {"code": -32601, "message": "method not found"},
                })),
                "initialize" if initialize_attempt == 1 => {
                    ResponseTemplate::new(503).set_body_string("service unavailable")
                }
                "initialize" => legacy_initialize_response(&body),
                "notifications/initialized" => ResponseTemplate::new(202),
                other => panic!("unexpected retry fallback request: {other}"),
            }
        })
        .expect(5)
        .mount(&server)
        .await;

    let client = create_client(&server, McpProtocolMode::V20260728).await?;
    initialize_client(&client).await?;
    assert_eq!(
        *observed.lock().expect("requests lock"),
        vec![
            "server/discover",
            "initialize",
            "server/discover",
            "initialize",
            "notifications/initialized",
        ]
    );
    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn modern_mode_falls_back_when_discovery_only_advertises_legacy_versions()
-> anyhow::Result<()> {
    for legacy_response in ["discover-result", "unsupported-protocol"] {
        let server = MockServer::start().await;
        let observed = Arc::new(Mutex::new(Vec::<String>::new()));
        let recorded = Arc::clone(&observed);

        Mock::given(method("POST"))
            .and(path("/mcp"))
            .respond_with(move |request: &Request| {
                let body: Value = request.body_json().expect("valid JSON-RPC request");
                let method = body["method"].as_str().expect("JSON-RPC method");
                recorded.lock().expect("requests lock").push(method.into());
                match method {
                    "server/discover" if legacy_response == "discover-result" => {
                        let mut response = modern_discover_result(&body);
                        response["id"] = json!(body["id"].to_string());
                        response["result"]["supportedVersions"] = json!(["2025-11-25"]);
                        ResponseTemplate::new(200).set_body_json(response)
                    }
                    "server/discover" => ResponseTemplate::new(400).set_body_json(json!({
                        "jsonrpc": "2.0",
                        "id": body["id"].to_string(),
                        "error": {
                            "code": -32022,
                            "message": "only legacy MCP protocols are supported",
                            "data": {"supported": [LEGACY_VERSION, "2025-11-25"]},
                        },
                    })),
                    "initialize" => {
                        assert_eq!(body["params"]["protocolVersion"], LEGACY_VERSION);
                        legacy_initialize_response(&body)
                    }
                    "notifications/initialized" => ResponseTemplate::new(202),
                    other => {
                        panic!("unexpected {legacy_response} fallback request: {other}")
                    }
                }
            })
            .expect(3)
            .mount(&server)
            .await;

        let client = create_client(&server, McpProtocolMode::V20260728).await?;
        initialize_client(&client).await?;
        assert_eq!(
            *observed.lock().expect("requests lock"),
            vec!["server/discover", "initialize", "notifications/initialized"],
            "{legacy_response} should permit legacy initialization fallback"
        );
        client.shutdown().await;
    }
    Ok(())
}

#[tokio::test]
async fn modern_discovery_never_downgrades_without_valid_legacy_only_version_evidence()
-> anyhow::Result<()> {
    for (case, supported) in [
        ("missing-versions", None),
        ("empty-versions", Some(json!([]))),
        (
            "mixed-unknown-version",
            Some(json!([LEGACY_VERSION, "1999-01-01"])),
        ),
        ("mixed-invalid-version", Some(json!([LEGACY_VERSION, 42]))),
    ] {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/mcp"))
            .respond_with(move |request: &Request| {
                let body: Value = request.body_json().expect("valid JSON-RPC request");
                assert_eq!(body["method"], "server/discover");
                let mut error = json!({
                    "code": -32022,
                    "message": "unsupported protocol version",
                    "data": {},
                });
                if let Some(supported) = &supported {
                    error["data"]["supported"] = supported.clone();
                }
                ResponseTemplate::new(400).set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": body["id"],
                    "error": error,
                }))
            })
            .expect(1)
            .mount(&server)
            .await;

        let client = create_client(&server, McpProtocolMode::V20260728).await?;
        assert!(
            initialize_client(&client).await.is_err(),
            "{case} must not silently downgrade to legacy"
        );
    }
    Ok(())
}

#[tokio::test]
async fn modern_mode_falls_back_when_legacy_server_explicitly_rejects_modern_version()
-> anyhow::Result<()> {
    for error_code in [-32022, -32600, -32602] {
        let server = MockServer::start().await;
        let observed = Arc::new(Mutex::new(Vec::<String>::new()));
        let recorded = Arc::clone(&observed);

        Mock::given(method("POST"))
            .and(path("/mcp"))
            .respond_with(move |request: &Request| {
                let body: Value = request.body_json().expect("valid JSON-RPC request");
                let method = body["method"].as_str().expect("JSON-RPC method");
                recorded.lock().expect("requests lock").push(method.into());
                match method {
                    "server/discover" => ResponseTemplate::new(400).set_body_json(json!({
                        "jsonrpc": "2.0",
                        "id": body["id"],
                        "error": {
                            "code": error_code,
                            "message": "Unsupported protocol version: 2026-07-28",
                        },
                    })),
                    "initialize" => legacy_initialize_response(&body),
                    "notifications/initialized" => ResponseTemplate::new(202),
                    other => panic!("unexpected legacy fallback method: {other}"),
                }
            })
            .expect(3)
            .mount(&server)
            .await;

        let client = create_client(&server, McpProtocolMode::V20260728).await?;
        initialize_client(&client).await?;
        assert_eq!(
            *observed.lock().expect("requests lock"),
            vec!["server/discover", "initialize", "notifications/initialized"]
        );
        client.shutdown().await;
    }
    Ok(())
}

#[tokio::test]
async fn modern_discovery_rejects_uncorrelated_legacy_version_rejection() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(|request: &Request| {
            let body: Value = request.body_json().expect("valid JSON-RPC request");
            assert_eq!(body["method"], "server/discover");
            ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0",
                "id": "unrelated-request",
                "error": {
                    "code": -32602,
                    "message": "Unsupported protocol version: 2026-07-28",
                },
            }))
        })
        .expect(1)
        .mount(&server)
        .await;

    let client = create_client(&server, McpProtocolMode::V20260728).await?;
    assert!(
        initialize_client(&client).await.is_err(),
        "an unrelated response ID must never authorize protocol downgrade"
    );
    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn modern_discovery_rejects_uncorrelated_method_not_found_errors() -> anyhow::Result<()> {
    for (status, response_id) in [
        (200, Value::Null),
        (200, json!("unrelated-request")),
        (400, Value::Null),
        (400, json!("unrelated-request")),
        (422, Value::Null),
        (422, json!("unrelated-request")),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/mcp"))
            .respond_with(move |request: &Request| {
                let body: Value = request.body_json().expect("valid JSON-RPC request");
                assert_eq!(body["method"], "server/discover");
                ResponseTemplate::new(status).set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": response_id,
                    "error": {"code": -32601, "message": "method not found"},
                }))
            })
            .expect(1)
            .mount(&server)
            .await;

        let client = create_client(&server, McpProtocolMode::V20260728).await?;
        let error = initialize_client(&client)
            .await
            .expect_err("an unrelated error must not authorize protocol downgrade");
        assert!(
            error.to_string().contains("did not match its request ID"),
            "uncorrelated method-not-found error should explain its rejection: {error:#}"
        );
        client.shutdown().await;
    }
    Ok(())
}

#[tokio::test]
async fn modern_mode_falls_back_for_legacy_http_prevalidation_errors() -> anyhow::Result<()> {
    let rejection = |id: Value, code: i64, message: &str| {
        ResponseTemplate::new(400).set_body_json(json!({
            "jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}
        }))
    };
    for bad_request in [
        rejection(
            Value::Null,
            -32000,
            "Bad Request: No valid session ID provided",
        )
        .insert_header("www-authenticate", "Bearer"),
        // TypeScript SDK, before a session has been established.
        rejection(
            Value::Null,
            -32000,
            "Bad Request: Mcp-Session-Id header is required",
        ),
        rejection(Value::Null, -32000, "Bad Request: Server not initialized"),
        // Python SDK 1.x, stateful and stateless HTTP respectively.
        rejection(
            json!("server-error"),
            -32600,
            "Bad Request: Missing session ID",
        ),
        rejection(
            json!("server-error"),
            -32600,
            "Bad Request: Unsupported protocol version: 2026-07-28. Supported versions: 2025-06-18, 2025-11-25",
        ),
        ResponseTemplate::new(400),
        ResponseTemplate::new(400).set_body_string("Bad Request"),
        ResponseTemplate::new(400).set_body_json(json!({
            "error": {"code": 400, "message": "Expected initialize"}
        })),
        ResponseTemplate::new(400).set_body_string("[ERROR] Expected initialize"),
        // Stateful rmcp 0.8.5 rejects discovery with 415. Later releases use 422.
        ResponseTemplate::new(415).set_body_string("Unsupported Media Type"),
        ResponseTemplate::new(422)
            .set_body_string("Unexpected message, expect initialize request")
            .insert_header("mcp-session-id", "discard"),
        ResponseTemplate::new(422).set_body_json(json!({"detail": "unknown method"})),
        ResponseTemplate::new(422).set_body_json(json!({
            "jsonrpc": "2.0", "id": null, "error": {"code": -32000, "message": "not initialized"}
        })),
        ResponseTemplate::new(406),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/mcp"))
            .respond_with(move |request: &Request| {
                let body: Value = request.body_json().expect("valid JSON-RPC request");
                match body["method"].as_str().unwrap() {
                    "server/discover" => bad_request.clone(),
                    "initialize" => {
                        assert!(request.headers.get("mcp-session-id").is_none());
                        assert_eq!(body["params"]["protocolVersion"], LEGACY_VERSION);
                        legacy_initialize_response(&body).insert_header("mcp-session-id", "fresh")
                    }
                    "notifications/initialized" => ResponseTemplate::new(202),
                    "tools/list" => {
                        assert_eq!(request.headers["mcp-session-id"], "fresh");
                        ResponseTemplate::new(200).set_body_json(json!({
                            "jsonrpc": "2.0", "id": body["id"],
                            "result": {"tools": [{"name": "echo", "inputSchema": {"type": "object"}}]}
                        }))
                    }
                    other => panic!("unexpected method: {other}"),
                }
            })
            .expect(4)
            .mount(&server)
            .await;
        let client = create_client(&server, McpProtocolMode::V20260728).await?;
        initialize_client(&client).await?;
        let tools = client.list_tools(/*params*/ None, /*timeout*/ None).await?;
        assert_eq!(tools.tools[0].name, "echo");
        let methods: Vec<_> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() == "POST")
            .map(|r| {
                r.body_json::<Value>().unwrap()["method"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect();
        assert_eq!(
            methods,
            [
                "server/discover",
                "initialize",
                "notifications/initialized",
                "tools/list"
            ]
        );
        client.shutdown().await;
    }
    Ok(())
}

#[tokio::test]
async fn modern_mode_negotiates_a_server_selected_legacy_protocol_version() -> anyhow::Result<()> {
    for (message, content_type, negotiated_version) in [
        (
            "Bad Request: Unsupported protocol version: 2026-07-28 (supported versions: 2025-11-25)",
            "application/json",
            "2025-11-25",
        ),
        (
            "Bad Request: Unsupported protocol version (supported versions: 2025-11-25)",
            "application/json",
            "2025-11-25",
        ),
        (
            "Bad Request: Unsupported protocol version (supported versions: 2025-11-25)",
            "text/plain",
            "2025-11-25",
        ),
        (
            "Bad Request: Unsupported protocol version (supported versions: 2025-03-26)",
            "application/json",
            "2025-03-26",
        ),
        (
            "Bad Request: Unsupported protocol version (supported versions: 2024-11-05)",
            "application/json",
            "2024-11-05",
        ),
    ] {
        let server = MockServer::start().await;
        let observed = Arc::new(Mutex::new(Vec::<String>::new()));
        let recorded = Arc::clone(&observed);

        Mock::given(method("POST"))
            .and(path("/mcp"))
            .respond_with(move |request: &Request| {
                let body: Value = request.body_json().expect("valid JSON-RPC request");
                let method = body["method"].as_str().expect("JSON-RPC method");
                recorded.lock().expect("requests lock").push(method.into());
                match method {
                    "server/discover" => ResponseTemplate::new(400).set_body_raw(
                        serde_json::to_vec(&json!({
                            "jsonrpc": "2.0",
                            "id": null,
                            "error": {"code": -32000, "message": message},
                        }))
                        .expect("legacy discovery error serializes"),
                        content_type,
                    ),
                    "initialize" => {
                        assert_eq!(body["params"]["protocolVersion"], LEGACY_VERSION);
                        ResponseTemplate::new(200).set_body_json(json!({
                            "jsonrpc": "2.0",
                            "id": body["id"],
                            "result": {
                                "protocolVersion": negotiated_version,
                                "capabilities": {"tools": {}},
                                "serverInfo": {"name": "legacy-test", "version": "1.0.0"},
                            },
                        }))
                    }
                    "notifications/initialized" => {
                        assert_eq!(
                            request
                                .headers
                                .get("mcp-protocol-version")
                                .and_then(|value| value.to_str().ok()),
                            Some(negotiated_version)
                        );
                        ResponseTemplate::new(202)
                    }
                    other => panic!("unexpected legacy fallback method: {other}"),
                }
            })
            .expect(3)
            .mount(&server)
            .await;

        let client = create_client(&server, McpProtocolMode::V20260728).await?;
        let initialized = initialize_client(&client).await?;
        assert_eq!(initialized.protocol_version.as_str(), negotiated_version);
        assert_eq!(
            *observed.lock().expect("requests lock"),
            vec!["server/discover", "initialize", "notifications/initialized"]
        );
        client.shutdown().await;
    }
    Ok(())
}

#[tokio::test]
async fn modern_discovery_rejects_challenges_and_unexpected_rpc() -> anyhow::Result<()> {
    for (rejection, diagnostic) in [
        (
            ResponseTemplate::new(422)
                .set_body_json(modern_discover_result(&json!({"id": "unrelated"}))),
            "HTTP 422",
        ),
        (
            ResponseTemplate::new(422)
                .set_body_json(json!({"jsonrpc": "2.0", "id": 0, "error": {"code": -32000}})),
            "HTTP 422",
        ),
        (
            ResponseTemplate::new(422).set_body_string(r#"{"jsonrpc":"2.0","error":"#),
            "HTTP 422",
        ),
        (
            ResponseTemplate::new(400).set_body_string(r#" [ {"jsonrpc":"2.0","error":"#),
            "HTTP 400",
        ),
        (
            ResponseTemplate::new(400).set_body_json(json!({
                "id": "unrelated", "error": {"code": 400, "message": "Expected initialize"}
            })),
            "HTTP 400",
        ),
        (
            ResponseTemplate::new(400)
                .insert_header("www-authenticate", "Bearer")
                .set_body_json(json!({"error": {"code": 400, "message": "Expected initialize"}})),
            "HTTP 400",
        ),
        (
            ResponseTemplate::new(400)
                .insert_header("www-authenticate", "Bearer")
                .set_body_string("[ERROR] Expected initialize"),
            "HTTP 400",
        ),
        (
            ResponseTemplate::new(422).set_body_json(
                json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"}),
            ),
            "HTTP 422",
        ),
        (
            ResponseTemplate::new(400)
                .insert_header("www-authenticate", "Bearer")
                .set_body_string("ambiguous rejection"),
            "HTTP 400: ambiguous rejection (WWW-Authenticate: Bearer)",
        ),
        (
            ResponseTemplate::new(422).set_body_json(json!({"error": {"code": 400}})),
            "HTTP 422",
        ),
        (
            ResponseTemplate::new(400).set_body_json(json!({"error": {"code": -32021}})),
            "-32021",
        ),
        (
            ResponseTemplate::new(422).set_body_json(json!({"error": {"code": -32021}})),
            "-32021",
        ),
        (
            ResponseTemplate::new(422)
                .insert_header("www-authenticate", "Bearer")
                .set_body_string("authentication required"),
            "HTTP 422",
        ),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(rejection)
            .expect(1)
            .mount(&server)
            .await;
        let client = create_client(&server, McpProtocolMode::V20260728).await?;
        let error = initialize_client(&client).await.unwrap_err();
        assert!(format!("{error:#}").contains(diagnostic), "{error:#}");
        client.shutdown().await;
    }
    Ok(())
}

#[tokio::test]
async fn rejection_after_modern_version_offer_stops_discovery() -> anyhow::Result<()> {
    for (status, code) in [
        (400, None),
        (400, Some(-32601)),
        (200, Some(-32601)),
        (200, Some(-32000)),
        (404, None),
        (422, None),
    ] {
        // A pooled listener can record late requests from another MCP session.
        let server = MockServer::builder().start().await;
        Mock::given(method("POST"))
            .respond_with(move |request: &Request| {
                let body: Value = request.body_json().unwrap();
                ResponseTemplate::new(400).set_body_json(json!({
                    "jsonrpc": "2.0", "id": body["id"],
                    "error": {"code": -32022, "message": "Unsupported protocol version: 2026-07-28",
                              "data": {"supported": [MODERN_VERSION]}},
                }))
            })
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(move |request: &Request| {
                let body: Value = request.body_json().unwrap();
                if let Some(code) = code {
                    ResponseTemplate::new(status).set_body_json(json!({
                        "jsonrpc": "2.0", "id": body["id"],
                        "error": {"code": code, "message": "second probe failed"},
                    }))
                } else {
                    ResponseTemplate::new(status).set_body_string("second probe failed")
                }
            })
            .mount(&server)
            .await;

        let client = create_client(&server, McpProtocolMode::V20260728).await?;
        let error = initialize_client(&client).await.unwrap_err();
        assert!(
            format!("{error:#}").contains("second probe failed"),
            "{error:#}"
        );
        let methods: Vec<_> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|request| request.method == "POST")
            .map(|r| r.body_json::<Value>().unwrap()["method"].clone())
            .collect();
        assert_eq!(methods, vec!["server/discover"; 2]);
        client.shutdown().await;
    }
    Ok(())
}

#[tokio::test]
async fn modern_discovery_rejects_non_legacy_http_prevalidation_errors() -> anyhow::Result<()> {
    for (status, error_code, response_id, content_type) in [
        (400, -32022, None, "application/json"),
        (400, -32021, None, "application/json"),
        (400, -32020, None, "application/json"),
        (400, -32020, None, "text/plain"),
        (400, -32022, Some("unrelated-request"), "application/json"),
        (400, -32000, Some("unrelated-request"), "application/json"),
        (422, -32020, None, "text/plain"),
        (422, -32000, Some("unrelated-request"), "text/plain"),
        (401, -32000, None, "application/json"),
        (403, -32000, None, "application/json"),
        (200, -32000, None, "application/json"),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/mcp"))
            .respond_with(move |request: &Request| {
                let body: Value = request.body_json().expect("valid JSON-RPC request");
                assert_eq!(body["method"], "server/discover");
                ResponseTemplate::new(status).set_body_raw(
                    serde_json::to_vec(&json!({
                        "jsonrpc": "2.0",
                        "id": response_id,
                        "error": {"code": error_code, "message": "discovery rejected"},
                    }))
                    .expect("discovery error serializes"),
                    content_type,
                )
            })
            .expect(1)
            .mount(&server)
            .await;

        let client = create_client(&server, McpProtocolMode::V20260728).await?;
        assert!(
            initialize_client(&client).await.is_err(),
            "non-legacy discovery error must not downgrade (HTTP {status}, error {error_code}, response ID {response_id:?})"
        );
        client.shutdown().await;
    }
    Ok(())
}

#[tokio::test]
async fn modern_mode_falls_back_for_plain_404_and_405_discovery_responses() -> anyhow::Result<()> {
    for status in [404, 405] {
        let server = MockServer::start().await;
        let observed = Arc::new(Mutex::new(Vec::<String>::new()));
        let recorded = Arc::clone(&observed);

        Mock::given(method("POST"))
            .and(path("/mcp"))
            .respond_with(move |request: &Request| {
                let body: Value = request.body_json().expect("valid JSON-RPC request");
                let method = body["method"].as_str().expect("JSON-RPC method");
                recorded.lock().expect("requests lock").push(method.into());
                match method {
                    "server/discover" => {
                        ResponseTemplate::new(status).set_body_string("legacy MCP endpoint")
                    }
                    "initialize" => legacy_initialize_response(&body),
                    "notifications/initialized" => ResponseTemplate::new(202),
                    other => panic!("unexpected HTTP {status} fallback request: {other}"),
                }
            })
            .expect(3)
            .mount(&server)
            .await;

        let client = create_client(&server, McpProtocolMode::V20260728).await?;
        initialize_client(&client).await?;
        assert_eq!(
            *observed.lock().expect("requests lock"),
            vec!["server/discover", "initialize", "notifications/initialized"],
            "HTTP {status} should permit legacy initialization fallback"
        );
        client.shutdown().await;
    }
    Ok(())
}

#[tokio::test]
async fn modern_discovery_rejection_does_not_downgrade_to_legacy() -> anyhow::Result<()> {
    for (status, error_code, challenge) in [
        (400, -32020, None),
        (403, -32021, None),
        (200, -32020, None),
        (302, -32000, None),
        (401, -32000, None),
        (403, -32000, None),
        (407, -32000, None),
        (422, -32000, Some("Bearer")),
    ] {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/mcp"))
            .respond_with(move |request: &Request| {
                let body: Value = request.body_json().expect("valid JSON-RPC request");
                assert_eq!(body["method"], "server/discover");
                let mut response = ResponseTemplate::new(status);
                if let Some(challenge) = challenge {
                    response = response.insert_header("www-authenticate", challenge);
                }
                response.set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": body["id"],
                    "error": {"code": error_code, "message": "modern discovery rejected"},
                }))
            })
            .expect(1)
            .mount(&server)
            .await;

        let client = create_client(&server, McpProtocolMode::V20260728).await?;
        let error = initialize_client(&client)
            .await
            .expect_err("modern discovery errors must not silently downgrade");
        assert!(
            error.to_string().contains("modern discovery rejected"),
            "unexpected discovery rejection for HTTP {status}: {error:#}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn stdio_protocol_marker_rejects_unknown_versions_before_launch() -> anyhow::Result<()> {
    let env = HashMap::from([(
        OsString::from("CODEX_MCP_PROTOCOL_VERSION"),
        OsString::from("1999-01-01"),
    )]);
    let error = RmcpClient::new_stdio_client_with_protocol_mode(
        OsString::from("never-launch"),
        Vec::new(),
        Some(env),
        &[],
        /*cwd*/ None,
        Arc::new(LocalStdioServerLauncher::new(std::env::current_dir()?)),
        McpProtocolMode::V20260728,
    )
    .await
    .err()
    .expect("an unsupported stdio protocol must fail before launch");

    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    assert!(error.to_string().contains("1999-01-01"));
    Ok(())
}
