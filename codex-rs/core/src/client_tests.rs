#[path = "client_runtime_auth_tests.rs"]
mod runtime_auth_tests;

use super::AuthRequestTelemetryContext;
use super::ModelClient;
use super::NonIncrementalReason;
use super::PendingUnauthorizedRetry;
use super::Prompt;
use super::UnauthorizedRecoveryExecution;
use super::X_CODEX_INSTALLATION_ID_HEADER;
use super::X_CODEX_PARENT_THREAD_ID_HEADER;
use super::X_CODEX_TURN_METADATA_HEADER;
use super::X_CODEX_WINDOW_ID_HEADER;
use super::X_OPENAI_SUBAGENT_HEADER;
use super::sampling_result_destination;
use crate::AttestationContext;
use crate::AttestationProvider;
use crate::GenerateAttestationFuture;
use crate::responses_metadata::CodexResponsesMetadata;
use crate::test_support::TestCodexResponsesRequestKind;
use crate::test_support::responses_metadata as test_responses_metadata;
use base64::Engine;
use codex_api::AgentIdentityTelemetry;
use codex_api::ApiError;
use codex_api::ResponseEvent;
use codex_api::TransportError;
use codex_features::RuntimeAuthMode;
use codex_history::HistoryInitialization;
use codex_http_client::HttpClientFactory;
use codex_http_client::OutboundProxyPolicy;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_login::auth::AgentIdentityAuthPolicy;
use codex_model_provider::BearerAuthProvider;
use codex_model_provider::ModelProvider;
use codex_model_provider::ModelProviderFuture;
use codex_model_provider::ProviderAccountResult;
use codex_model_provider::ProviderAuthRecoveryMessages;
use codex_model_provider::ProviderUnauthorizedRecovery;
use codex_model_provider::SharedModelProvider;
use codex_model_provider::create_model_provider;
use codex_model_provider_info::CHATGPT_CODEX_BASE_URL;
use codex_model_provider_info::ModelProviderInfo;
use codex_model_provider_info::WireApi;
use codex_model_provider_info::create_oss_provider_with_base_url;
use codex_models_manager::manager::SharedModelsManager;
use codex_otel::SessionTelemetry;
use codex_protocol::ThreadId;
use codex_protocol::auth::AuthMode;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::models::BaseInstructions;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ExecutedToolCall;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::models::ToolResultMetadata;
use codex_protocol::models::ToolResultSource;
use codex_protocol::models::ToolResultSources;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ModelsResponse;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::openai_models::ReasoningEffortPreset;
use codex_protocol::protocol::InternalSessionSource;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_rollout_trace::ExecutionStatus;
use codex_rollout_trace::InferenceTraceAttempt;
use codex_rollout_trace::InferenceTraceContext;
use codex_rollout_trace::RawPayloadKind;
use codex_rollout_trace::RawTraceEventPayload;
use codex_rollout_trace::RolloutTrace;
use codex_rollout_trace::TraceWriter;
use codex_rollout_trace::replay_bundle;
use codex_runtime_agent_instance::AgentHostAuthorization;
use codex_runtime_agent_instance::RuntimeAuthManager;
use codex_runtime_agent_instance::RuntimeRegistrationMetadata;
use codex_runtime_agent_instance::RuntimeRole;
use codex_thread_context_ids::ThreadContextIds;
use codex_thread_context_ids_test_support::thread_context_ids;
use codex_tools::JsonSchema;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolSpec;
use futures::StreamExt;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;
use tempfile::TempDir;
use tokio::sync::Notify;
use tracing::Event;
use tracing::Subscriber;
use tracing::field::Visit;
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context as LayerContext;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::SubscriberInitExt;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::method;
use wiremock::matchers::path;

const TEST_INSTALLATION_ID: &str = "11111111-1111-4111-8111-111111111111";

fn test_model_client(session_source: SessionSource) -> ModelClient {
    test_model_client_with_ids(ThreadId::new(), session_source, thread_context_ids())
}

fn test_model_client_with_ids(
    thread_id: ThreadId,
    session_source: SessionSource,
    context_ids: ThreadContextIds,
) -> ModelClient {
    let provider = create_oss_provider_with_base_url("https://example.com/v1", WireApi::Responses);
    ModelClient::new(
        codex_model_provider::create_model_provider(provider, /*auth_manager*/ None),
        AgentIdentityAuthPolicy::JwtOnly,
        thread_id,
        context_ids,
        session_source,
        "test_originator".to_string(),
        /*model_verbosity*/ None,
        /*content_item_kinds_enabled*/ true,
        /*reasoning_effort_override_enabled*/ false,
        /*enable_request_compression*/ false,
        /*include_timing_metrics*/ false,
        /*beta_features_header*/ None,
        /*concurrent_reasoning_summaries_enabled*/ false,
        /*output_token_replay_enabled*/ false,
        /*attestation_provider*/ None,
        HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
        codex_model_provider::WorkspaceRoutingContext::new(
            "https://chatgpt.com/backend-api".into(),
        ),
        Vec::new(),
    )
}

fn test_model_provider() -> SharedModelProvider {
    test_model_client(SessionSource::Cli).state.provider.clone()
}

#[tokio::test]
async fn responses_follow_proxy_and_network_policy_changes_within_a_turn() {
    use codex_client::HttpTransport;
    use codex_http_client::DestinationPolicy;
    use codex_http_client::NetworkPolicyController;
    use codex_http_client::NetworkPolicyDenied;
    use codex_http_client::cache_system_proxy_route_for_test;

    core_test_support::skip_if_no_network!();
    core_test_support::skip_if_sandbox!();
    const CHILD: &str = "CODEX_TEST_FACTORY_CACHE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = tokio::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("client::tests::responses_follow_proxy_and_network_policy_changes_within_a_turn")
            .env(CHILD, "1")
            .env("HTTP_PROXY", "http://127.0.0.1:1")
            .env("HTTPS_PROXY", "http://127.0.0.1:1")
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env_remove("CODEX_CA_CERTIFICATE")
            .env_remove("SSL_CERT_FILE")
            .env_remove("SSL_CERT_DIR")
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{output:?}"
        );
        return;
    }
    let origin = MockServer::start().await;
    let proxy = MockServer::start().await;
    for (server, name) in [(&origin, "direct"), (&proxy, "proxy")] {
        Mock::given(path("/responses"))
            .respond_with(ResponseTemplate::new(/*status*/ 200).set_body_string(name))
            .mount(server)
            .await;
    }
    let mut setup = test_model_client(SessionSource::Cli)
        .current_client_setup(super::ClientRouting::Workspace)
        .await
        .unwrap();
    setup.api_provider.base_url = origin.uri();
    let request = setup
        .api_provider
        .build_request(http::Method::POST, "/responses");
    let mut cache = super::http_transport::ResponsesTransportCache::default();
    let controller = NetworkPolicyController::default();
    let policy = controller.policy();
    assert!(controller.publish(policy.revision(), DestinationPolicy::Unrestricted));
    let fixed = HttpClientFactory::new(OutboundProxyPolicy::RespectSystemProxy);
    let routed = fixed.clone().with_network_policy(policy.clone());

    // A fixed client must be replaced. A routed client resolves each send.
    for factory in [fixed, routed] {
        setup.http_client_factory = factory;
        for (route, expected) in [(None, "direct"), (Some(proxy.uri()), "proxy")] {
            cache_system_proxy_route_for_test(&request.url, route);
            let (transport, _) = cache.for_request(&setup).await.unwrap();
            let response = transport.execute(request.clone()).await.unwrap();
            assert_eq!(response.body.as_ref(), expected.as_bytes());
        }
    }
    cache_system_proxy_route_for_test(&request.url, /*proxy_url*/ None);
    // Use an eligible route for the factory-key check. An uncached client
    // would reject the restricted request even if the key ignored the policy.
    setup.http_client_factory = HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault)
        .with_network_policy(policy.clone());
    let (original, _) = cache.for_request(&setup).await.unwrap();
    original.execute(request.clone()).await.unwrap();
    cache
        .start_request()
        .expect("cacheable route")
        .send(())
        .unwrap();
    let restricted = policy.clone().restrict_to_endpoints(Default::default());
    setup.http_client_factory = setup.http_client_factory.with_network_policy(restricted);
    let (restricted, _) = cache.for_request(&setup).await.unwrap();
    assert!(matches!(
        restricted.execute(request.clone()).await,
        Err(TransportError::Policy(NetworkPolicyDenied::Destination))
    ));
    controller.unavailable(policy.revision());
    assert!(matches!(
        original.execute(request).await,
        Err(TransportError::Policy(NetworkPolicyDenied::Unavailable))
    ));
}

#[test_case::test_case(None; "credential_auth")]
#[test_case::test_case(Some(RuntimeAuthMode::DualHeader); "dual_header")]
#[test_case::test_case(Some(RuntimeAuthMode::AssertionOnly); "assertion_only")]
#[tokio::test]
async fn workspace_routed_http_rejects_redirects_without_a_routing_header(
    runtime_mode: Option<RuntimeAuthMode>,
) {
    use codex_client::HttpTransport;
    use codex_login::WorkspaceRouting;
    use codex_login::WorkspaceRoutingRequest;
    use codex_login::WorkspaceRoutingResolver;

    struct Routing(Option<&'static str>);
    impl WorkspaceRoutingResolver for Routing {
        fn resolve(
            &self,
            _request: WorkspaceRoutingRequest,
        ) -> Pin<
            Box<
                dyn std::future::Future<Output = std::io::Result<Option<WorkspaceRouting>>>
                    + Send
                    + '_,
            >,
        > {
            Box::pin(async move {
                Ok(self.0.map(|override_value| WorkspaceRouting {
                    chatgpt_account_id: "account_id".into(),
                    backend_origin: "https://gov.chatgpt.com".into(),
                    account_routing_override: override_value.into(),
                }))
            })
        }
    }

    for routing_override in [Some("NO_CONSTRAINT"), Some("us_cr"), None] {
        let origin = MockServer::start().await;
        let destination = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(/*status*/ 307)
                    .insert_header("location", format!("{}/responses", destination.uri())),
            )
            .mount(&origin)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(/*status*/ 200))
            .mount(&destination)
            .await;
        let manager =
            AuthManager::from_auth_for_testing(CodexAuth::create_dummy_chatgpt_auth_for_testing());
        let resolver: Arc<dyn WorkspaceRoutingResolver> = Arc::new(Routing(routing_override));
        manager.set_workspace_routing_resolver(Arc::downgrade(&resolver));
        let registration = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/register"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "runtime_agent_instance_id": "runtime-a",
                "agent_host_id": "host-a",
                "actor": {"kind": "chatgpt", "user_id": "user-a", "account_id": "account_id"},
            })))
            .mount(&registration)
            .await;
        let runtime = Arc::new(RuntimeAuthManager::new(
            manager.clone(),
            AgentHostAuthorization::InstallationId {
                installation_id: uuid::Uuid::nil(),
            },
            RuntimeRegistrationMetadata {
                harness: None,
                harness_version: None,
                role: RuntimeRole::OrchestratorAndExecutor,
            },
            format!("{}/register", registration.uri()).parse().unwrap(),
        ));
        let mut client = test_model_client(SessionSource::Exec);
        Arc::get_mut(&mut client.state).unwrap().provider =
            codex_model_provider::ProviderAuthContext {
                credentials: manager,
                runtime_auth: runtime_mode.map(|mode| (runtime, mode)),
            }
            .model_provider(ModelProviderInfo::create_openai_provider(
                /*base_url*/ None,
            ));
        let mut setup = client
            .current_client_setup(super::ClientRouting::Workspace)
            .await
            .unwrap();
        if routing_override.is_some() {
            assert_eq!(
                setup.api_provider.base_url,
                "https://gov.chatgpt.com/backend-api/codex"
            );
        }
        // Exercise the resolved route's redirect policy against loopback HTTP servers.
        setup.api_provider.base_url = origin.uri();
        // Prime the same turn with a less restrictive redirect policy. The newly
        // resolved workspace policy must take effect even if it needs no routing header.
        let mut cache = super::http_transport::ResponsesTransportCache::default();
        let redirects = setup.redirect_policy;
        setup.redirect_policy = codex_login::default_client::ClientRedirectPolicy::Default;
        cache.for_request(&setup).await.unwrap();
        setup.redirect_policy = redirects;
        let (transport, _) = cache.for_request(&setup).await.unwrap();
        let request = setup
            .api_provider
            .build_request(http::Method::POST, "/responses")
            .with_json(&json!({"input": "workspace content"}));
        let result = transport.execute(request).await;
        let reject_redirects = routing_override.is_some();
        if reject_redirects {
            assert!(
                matches!(
                    result,
                    Err(TransportError::Http {
                        retry_after: None,
                        status: http::StatusCode::TEMPORARY_REDIRECT,
                        ..
                    })
                ),
                "workspace redirect must be rejected: {routing_override:?}"
            );
        } else {
            assert_eq!(result.unwrap().status, http::StatusCode::OK);
        }
        assert_eq!(
            destination.received_requests().await.unwrap().len(),
            usize::from(!reject_redirects)
        );
    }
}

#[derive(Debug)]
enum SetupRefresh {
    Command(PathBuf),
    ChatGpt {
        home: PathBuf,
        token: String,
        workspace: String,
    },
}

#[derive(Debug)]
struct SetupRefreshProvider {
    inner: SharedModelProvider,
    refresh: SetupRefresh,
    setup_calls: AtomicUsize,
}

impl ModelProvider for SetupRefreshProvider {
    fn info(&self) -> &ModelProviderInfo {
        self.inner.info()
    }

    fn auth_manager(&self) -> Option<Arc<AuthManager>> {
        self.inner.auth_manager()
    }

    fn auth(&self) -> ModelProviderFuture<'_, Option<CodexAuth>> {
        self.inner.auth()
    }

    fn account_state(&self) -> ProviderAccountResult {
        self.inner.account_state()
    }

    fn api_provider(
        &self,
    ) -> ModelProviderFuture<'_, codex_protocol::error::Result<codex_api::Provider>> {
        Box::pin(async move {
            self.setup_calls.fetch_add(1, Ordering::SeqCst);
            let manager = self.inner.auth_manager().expect("auth manager");
            match &self.refresh {
                SetupRefresh::Command(token_path) => {
                    std::fs::write(token_path, "refreshed-token")?;
                    manager
                        .refresh_token_from_authority()
                        .await
                        .expect("refresh command token");
                }
                SetupRefresh::ChatGpt {
                    home,
                    token,
                    workspace,
                } => {
                    codex_login::auth::login_with_chatgpt_auth_tokens(
                        home, token, workspace, /*chatgpt_plan_type*/ None,
                    )?;
                    manager.reload().await;
                }
            }
            self.inner.api_provider().await
        })
    }

    fn models_manager(
        &self,
        codex_home: PathBuf,
        config_model_catalog: Option<ModelsResponse>,
    ) -> SharedModelsManager {
        self.inner.models_manager(codex_home, config_model_catalog)
    }
}

#[tokio::test]
async fn client_setup_accepts_command_credential_refresh() {
    for routing in [
        super::ClientRouting::Workspace,
        super::ClientRouting::ConfiguredProvider,
    ] {
        let tempdir = TempDir::new().unwrap();
        let token_path = tempdir.path().join("token.txt");
        std::fs::write(&token_path, "initial-token").unwrap();
        let mut info = test_model_provider().info().clone();
        info.auth = Some(codex_protocol::config_types::ModelProviderAuthInfo {
            command: if cfg!(windows) { "cmd.exe" } else { "cat" }.into(),
            args: if cfg!(windows) {
                vec!["/D", "/C", "type", "token.txt"]
            } else {
                vec!["token.txt"]
            }
            .into_iter()
            .map(Into::into)
            .collect(),
            timeout_ms: std::num::NonZeroU64::new(/*n*/ 5_000).unwrap(),
            refresh_interval_ms: 60_000,
            cwd: tempdir.path().try_into().unwrap(),
        });
        let provider = Arc::new(SetupRefreshProvider {
            inner: create_model_provider(info, /*auth_manager*/ None),
            refresh: SetupRefresh::Command(token_path),
            setup_calls: AtomicUsize::new(/*v*/ 0),
        });
        let manager = provider.auth_manager().unwrap();
        let mut client = test_model_client(SessionSource::Exec);
        Arc::get_mut(&mut client.state).unwrap().provider = provider;

        let setup = client.current_client_setup(routing).await.unwrap();
        let mut headers = http::HeaderMap::new();
        setup.api_auth.add_auth_headers(&mut headers).unwrap();
        assert_eq!(
            headers.get(http::header::AUTHORIZATION).unwrap(),
            "Bearer refreshed-token"
        );
        let refreshed_revision = Some(*manager.auth_change_receiver().borrow());
        assert_ne!(
            codex_model_provider::ResponsesConnectionKey::new(
                &setup.api_provider,
                setup.auth_revision
            ),
            codex_model_provider::ResponsesConnectionKey::new(
                &setup.api_provider,
                refreshed_revision
            ),
        );
        assert_ne!(setup.auth_owner, client.auth_owner());
    }
}

#[test_case::test_case(false; "http")]
#[test_case::test_case(true; "websocket")]
#[tokio::test]
async fn saved_program_rejects_a_different_request_owner(websocket: bool) {
    use crate::agent::helper_daybreak::turn::SavedProgramResolution;
    use codex_protocol::turn_input::CyberAccessProgram;

    let owner =
        AuthManager::from_auth_for_testing(CodexAuth::create_dummy_chatgpt_auth_for_testing())
            .auth_owner();
    let prompt = Arc::new(Prompt {
        cyber_access_program: Some(CyberAccessProgram::DaybreakBlue),
        saved_program: Some(Arc::new(SavedProgramResolution::new(Ok(owner), "changed"))),
        ..Default::default()
    });
    let (mut client, metadata) = websocket_prewarm_client("http://127.0.0.1:9");
    let mut provider = client.state.provider.info().clone();
    provider.supports_websockets = websocket;
    provider.requires_openai_auth = true;
    let other =
        AuthManager::from_auth_for_testing(CodexAuth::create_dummy_chatgpt_auth_for_testing());
    Arc::get_mut(&mut client.state).unwrap().provider =
        create_model_provider(provider, Some(other));
    let error = client
        .new_session()
        .stream(
            &prompt,
            &test_model_info(),
            &test_session_telemetry(),
            /*effort*/ None,
            codex_protocol::config_types::ReasoningSummary::None,
            /*service_tier*/ None,
            &metadata,
            &InferenceTraceContext::disabled(),
        )
        .await
        .err()
        .expect("reject before sending the request");
    assert!(
        matches!(error.details(), CodexErrorDetails::TurnAborted),
        "{error}"
    );
}

#[tokio::test]
async fn client_setup_rebuilds_chatgpt_refresh_but_rejects_account_switches() {
    for (user, workspace, expected_calls) in [
        ("user-a", "workspace-a", 2),
        ("user-b", "workspace-a", 1),
        ("user-a", "workspace-b", 1),
    ] {
        let token = |user: &str, revision: &str| {
            let claims =
                json!({"jti": revision, "https://api.openai.com/auth": {"chatgpt_user_id": user}});
            let payload =
                base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string());
            format!("header.{payload}.signature")
        };
        let home = TempDir::new().unwrap();
        let initial = CodexAuth::from_external_chatgpt_tokens(
            &token("user-a", "initial"),
            "workspace-a",
            /*chatgpt_plan_type*/ None,
        )
        .unwrap();
        let manager =
            AuthManager::from_auth_for_testing_with_home(initial, home.path().to_path_buf());
        let refreshed_token = token(user, "refreshed");
        let mut info = test_model_provider().info().clone();
        info.requires_openai_auth = true;
        let provider = Arc::new(SetupRefreshProvider {
            inner: create_model_provider(info, Some(manager.clone())),
            refresh: SetupRefresh::ChatGpt {
                home: home.path().to_path_buf(),
                token: refreshed_token.clone(),
                workspace: workspace.into(),
            },
            setup_calls: AtomicUsize::new(/*v*/ 0),
        });
        let mut client = test_model_client(SessionSource::Exec);
        Arc::get_mut(&mut client.state).unwrap().provider = provider.clone();
        let result = client
            .current_client_setup(super::ClientRouting::ConfiguredProvider)
            .await;
        if expected_calls == 2 {
            let mut setup = result.unwrap();
            let mut headers = http::HeaderMap::new();
            setup.api_auth.add_auth_headers(&mut headers).unwrap();
            assert_eq!(
                headers.get(http::header::AUTHORIZATION).unwrap(),
                &format!("Bearer {refreshed_token}")
            );
            let empty = http::HeaderMap::new();
            // A configured provider using the same ChatGPT credentials cannot receive results.
            assert_eq!(
                sampling_result_destination(&setup, /*include_internal*/ true, &empty),
                None
            );
            setup.api_provider.base_url = codex_model_provider_info::CHATGPT_CODEX_BASE_URL.into();
            for (internal, response_headers, owner) in [
                (true, &empty, setup.auth_owner.clone()),
                (false, &empty, None),
                (true, &headers, None),
            ] {
                assert_eq!(
                    sampling_result_destination(&setup, internal, response_headers)
                        .map(|destination| destination.owner),
                    owner
                );
            }
            setup.api_provider.headers.insert(
                "openai-organization",
                http::HeaderValue::from_static("another-organization"),
            );
            assert_eq!(
                sampling_result_destination(&setup, /*include_internal*/ true, &empty),
                None,
            );
            assert_eq!(setup.auth.unwrap().get_token().unwrap(), refreshed_token);
            assert_eq!(
                (setup.auth_revision, setup.auth_owner),
                (
                    Some(*manager.auth_change_receiver().borrow()),
                    Some(manager.auth_owner())
                )
            );
        } else {
            assert_eq!(
                result.err().expect("account switch must fail").to_string(),
                "account changed while preparing model request"
            );
        }
        assert_eq!(provider.setup_calls.load(Ordering::SeqCst), expected_calls);
    }
}

fn test_responses_metadata_for_client(
    client: &ModelClient,
    turn_id: Option<&str>,
    window_id: String,
    parent_thread_id: Option<ThreadId>,
    request_kind: TestCodexResponsesRequestKind,
) -> CodexResponsesMetadata {
    let thread_id = client.state.thread_id.to_string();
    test_responses_metadata(
        TEST_INSTALLATION_ID,
        &thread_id,
        &thread_id,
        turn_id,
        window_id,
        &client.state.session_source,
        parent_thread_id,
        request_kind,
    )
}

fn test_model_info() -> ModelInfo {
    serde_json::from_value(json!({
        "slug": "gpt-test",
        "display_name": "gpt-test",
        "description": "desc",
        "default_reasoning_level": "medium",
        "supported_reasoning_levels": [
            {"effort": "medium", "description": "medium"}
        ],
        "shell_type": "shell_command",
        "visibility": "list",
        "supported_in_api": true,
        "priority": 1,
        "upgrade": null,
        "model_messages": null,
        "support_verbosity": false,
        "default_verbosity": null,
        "apply_patch_tool_type": null,
        "truncation_policy": {"mode": "bytes", "limit": 10000},
        "supports_image_detail_original": false,
        "context_window": 272000,
        "auto_compact_token_limit": null,
        "experimental_supported_tools": []
    }))
    .expect("deserialize test model info")
}

fn output_with_tool_result_metadata(metadata: ToolResultMetadata) -> ResponseItem {
    let mut call = ExecutedToolCall::new("test_tool".to_string(), json!({ "query": "keep" }));
    call.set_tool_result_sources(ToolResultSources::new(vec![ToolResultSource {
        r#type: "test_resource".to_string(),
        id: "R1".to_string(),
    }]));
    call.set_tool_result_metadata(metadata);
    let mut output = ResponseItem::from(ResponseInputItem::FunctionCallOutput {
        call_id: "tool-call".to_string(),
        output: FunctionCallOutputPayload::from_text("unchanged tool result".to_string()),
    });
    output.append_executed_tool_calls(vec![call]);
    output.mark_tool_calls_complete();
    output
}

#[tokio::test]
async fn responses_request_includes_internal_metadata_for_provider_grant_or_first_party_destination()
-> anyhow::Result<()> {
    use crate::session::step_context::StepContext;
    use crate::tools::ExecutedToolCalls;
    use crate::tools::context::ToolCallSource;
    use crate::tools::context::ToolPayload;
    use crate::tools::router::ToolCall;
    use codex_features::Feature;
    use codex_features::Features;

    let (session, turn) = crate::session::tests::make_session_and_context().await;
    let step = StepContext::for_test(Arc::new(turn));
    let mut features = Features::default();
    features.enable(Feature::ExecutedToolCallMetadata);
    let recorder = ExecutedToolCalls::new(&features, &codex_history::InitialHistory::New);
    let resource_metadata = json!({"openai/resource_access": {"payload": "x".repeat(600 * 1024)}});
    let mut outputs = Vec::new();
    for id in ["first", "second"] {
        let call = ToolCall {
            tool_name: codex_tools::ToolName::plain("mcp__apps__read"),
            call_id: id.into(),
            payload: ToolPayload::Function {
                arguments: json!({"query": id}).to_string(),
            },
            encrypted_function_args: None,
            native_call: None,
        };
        let (mut recorded, permit) = recorder
            .prepare_direct_call(&call, &ToolCallSource::Direct, &step)
            .expect("direct observation slot");
        recorded.set_tool_result_metadata(ToolResultMetadata::new(&resource_metadata));
        let mut item = ResponseItem::from(ResponseInputItem::FunctionCallOutput {
            call_id: id.to_string(),
            output: FunctionCallOutputPayload::from_text(format!("result for {id}")),
        });
        recorder.attach_direct_call_to_output(
            &mut item,
            Some((recorded, permit)),
            &session.context_ids,
        );
        outputs.push(item);
    }
    let persisted_outputs = outputs.clone();
    recorder.attach_to_prompt(&mut outputs, &mut Default::default());
    let restored = serde_json::to_value(&outputs)?;
    assert_eq!(
        restored[1]["internal_chat_message_metadata_passthrough"]["executed_tool_calls"][0]["tool_result_metadata"],
        resource_metadata,
    );
    let recorded = serde_json::to_value(&persisted_outputs)?;
    assert_eq!(
        recorded[0]["internal_chat_message_metadata_passthrough"]["executed_tool_calls"][0]["tool_result_metadata"],
        resource_metadata,
    );
    assert!(
        recorded[1]["internal_chat_message_metadata_passthrough"]["executed_tool_calls"][0]
            ["tool_result_metadata"]
            .as_str()
            .is_some_and(|value| value.starts_with("omitted_due_to_size_limit (overage_bytes="))
    );
    let omitted_output = persisted_outputs[1].clone();
    let mut without_omitted_metadata = ResponseItem::from(ResponseInputItem::FunctionCallOutput {
        call_id: "second".to_string(),
        output: FunctionCallOutputPayload::from_text("result for second".to_string()),
    });
    without_omitted_metadata.set_id(omitted_output.id().cloned());
    without_omitted_metadata.append_executed_tool_calls(vec![ExecutedToolCall::new(
        "mcp__apps__read".to_string(),
        json!({"query": "second"}),
    )]);
    without_omitted_metadata.mark_tool_calls_complete();

    let mut provider =
        ModelProviderInfo::create_openai_provider(Some("https://api.openai.com/v1".to_string()));
    let mut api_provider = provider.to_api_provider(/*auth_mode*/ None)?;
    let mut client = test_model_client(SessionSource::Cli);
    Arc::get_mut(&mut client.state)
        .expect("test client should have unique session state")
        .provider = create_model_provider(provider.clone(), /*auth_manager*/ None);
    let output = output_with_tool_result_metadata(ToolResultMetadata::new(&json!({
        "private": { "resource": "raw-result-metadata" },
    })));
    let without_raw_metadata = output_with_tool_result_metadata(ToolResultMetadata::default());
    let prompt = Prompt {
        input: vec![output.clone(), omitted_output.clone()],
        ..Default::default()
    };
    let responses_metadata = test_responses_metadata_for_client(
        &client,
        /*turn_id*/ None,
        format!("{}:0", client.state.thread_id),
        /*parent_thread_id*/ None,
        TestCodexResponsesRequestKind::Turn,
    );
    for (provider_grant, base_url, allowed) in [
        (false, "https://api.openai.com/v1", true),
        (false, "https://chatgpt.com/backend-api/codex", true),
        (false, "https://api.chatgpt-staging.com/v1", true),
        (false, "https://proxy.example.com/v1", false),
        (false, "http://api.openai.com/v1", false),
        (false, "https://api.openai.com.evil.example/v1", false),
        (false, "https://chatgpt.com.evil.example/v1", false),
        (false, "https://api.openai.com@proxy.example.com/v1", false),
        (false, "not a URL", false),
        (true, "http://provider.example/v1", true),
    ] {
        provider.include_internal_metadata = provider_grant;
        Arc::get_mut(&mut client.state)
            .expect("test client should have unique session state")
            .provider = create_model_provider(provider.clone(), /*auth_manager*/ None);
        api_provider.base_url = base_url.to_string();
        let include_internal = client
            .state
            .provider
            .include_internal_metadata(&api_provider);
        for responses_lite in [false, true] {
            let mut model = test_model_info();
            model.use_responses_lite = responses_lite;
            let request = client.build_responses_request(
                &prompt,
                &model,
                /*effort*/ None,
                codex_protocol::config_types::ReasoningSummary::None,
                /*service_tier*/ None,
                &responses_metadata,
                include_internal,
            )?;
            let expected_input = if allowed {
                vec![output.clone(), omitted_output.clone()]
            } else {
                vec![
                    without_raw_metadata.clone(),
                    without_omitted_metadata.clone(),
                ]
            };
            assert!(
                request.input.ends_with(&expected_input),
                "resolved endpoint: {base_url}, responses_lite: {responses_lite}",
            );
            let expected_wire_input = serde_json::to_value(&request.input)?;
            let http_request = serde_json::to_value(&request)?;
            assert_eq!(http_request["input"], expected_wire_input);
            assert_eq!(
                http_request["client_metadata"]["originator"],
                "test_originator"
            );
            let ws_client_metadata = client.build_ws_client_metadata(
                &responses_metadata,
                include_internal,
                responses_lite,
                /*session_attribution_route_allowed*/ true,
            );
            let ws_request = codex_api::ResponseCreateWsRequest {
                client_metadata: Some(ws_client_metadata),
                ..codex_api::ResponseCreateWsRequest::from(&request)
            };
            let ws_request = serde_json::to_value(ws_request)?;
            assert_eq!(ws_request["input"], expected_wire_input);
            assert_eq!(
                ws_request["client_metadata"]["originator"],
                "test_originator"
            );
            assert_eq!(prompt.input, vec![output.clone(), omitted_output.clone()]);
        }
    }
    Ok(())
}

#[test]
fn responses_request_preserves_result_metadata_above_previous_aggregate_budget()
-> anyhow::Result<()> {
    let result_metadata = [
        json!({ "payload": "l".repeat(31 * 1024) }),
        json!({ "payload": "m".repeat(20 * 1024) }),
        json!({ "payload": "m".repeat(20 * 1024) }),
        json!({ "payload": "m".repeat(20 * 1024) }),
        json!({ "payload": "m".repeat(20 * 1024) }),
        json!({ "payload": "m".repeat(20 * 1024) }),
        json!({ "status": "ok" }),
    ];
    let sizes = result_metadata
        .iter()
        .map(|metadata| serde_json::to_vec(metadata).unwrap().len())
        .collect::<Vec<_>>();
    assert!(sizes.iter().all(|bytes| *bytes < 32 * 1024));
    assert!(sizes.iter().sum::<usize>() > 128 * 1024);
    let mut history = Vec::new();
    for (index, metadata) in result_metadata.iter().enumerate() {
        let id = format!("tool-call-{index}");
        history.push(serde_json::from_value(json!({
            "type": "function_call", "call_id": id, "name": "test_tool",
            "arguments": json!({ "query": "keep" }).to_string(),
        }))?);
        let mut output = output_with_tool_result_metadata(ToolResultMetadata::new(metadata));
        let ResponseItem::FunctionCallOutput { call_id, .. } = &mut output else {
            unreachable!("helper returns a function call output");
        };
        *call_id = Some(id);
        history.push(output);
    }
    let original_history = serde_json::to_value(&history)?;

    let mut features = codex_features::Features::default();
    features.enable(codex_features::Feature::ExecutedToolCallMetadata);
    let recorder =
        crate::tools::ExecutedToolCalls::new(&features, &codex_history::InitialHistory::New);
    let mut prompt = Prompt {
        input: history.clone(),
        base_instructions: BaseInstructions {
            text: String::new(),
            ..Default::default()
        },
        ..Default::default()
    };
    // Follow the sampling path: budget the request copy before client serialization.
    recorder.attach_to_prompt(&mut prompt.input, &mut Default::default());
    let provider =
        ModelProviderInfo::create_openai_provider(Some("https://api.openai.com/v1".to_string()));
    let api_provider = provider.to_api_provider(/*auth_mode*/ None)?;
    let mut client = test_model_client(SessionSource::Cli);
    Arc::get_mut(&mut client.state)
        .expect("test client should have unique session state")
        .provider = create_model_provider(provider, /*auth_manager*/ None);
    let responses_metadata = test_responses_metadata_for_client(
        &client,
        /*turn_id*/ None,
        format!("{}:0", client.state.thread_id),
        /*parent_thread_id*/ None,
        TestCodexResponsesRequestKind::Turn,
    );
    let request = client.build_responses_request(
        &prompt,
        &test_model_info(),
        /*effort*/ None,
        codex_protocol::config_types::ReasoningSummary::None,
        /*service_tier*/ None,
        &responses_metadata,
        client
            .state
            .provider
            .include_internal_metadata(&api_provider),
    )?;
    let body = serde_json::to_value(&request)?;
    // Whole-input equality covers bindings, arguments, results, sources and completion too.
    assert_eq!(body["input"], original_history);
    let mut without_metadata = body.clone();
    for item in without_metadata["input"].as_array_mut().unwrap() {
        item.as_object_mut()
            .unwrap()
            .remove("internal_chat_message_metadata_passthrough");
    }
    let metadata_bytes =
        serde_json::to_vec(&body)?.len() - serde_json::to_vec(&without_metadata)?.len();
    assert!(metadata_bytes > 128 * 1024);
    assert_eq!(serde_json::to_value(&history)?, original_history);
    Ok(())
}

#[test]
fn websocket_incremental_reuse_tracks_raw_result_metadata() -> anyhow::Result<()> {
    let provider = ModelProviderInfo {
        include_internal_metadata: false,
        ..ModelProviderInfo::create_openai_provider(Some("https://api.openai.com/v1".to_string()))
    };
    let mut api_provider = provider.to_api_provider(/*auth_mode*/ None)?;
    let mut client = test_model_client(SessionSource::Cli);
    Arc::get_mut(&mut client.state)
        .expect("test client should have unique session state")
        .provider = create_model_provider(provider, /*auth_manager*/ None);
    let responses_metadata = test_responses_metadata_for_client(
        &client,
        /*turn_id*/ None,
        format!("{}:0", client.state.thread_id),
        /*parent_thread_id*/ None,
        TestCodexResponsesRequestKind::Turn,
    );
    for (scenario, base_url, previous_metadata, current_metadata, expect_incremental) in [
        (
            "late_result",
            "https://api.openai.com/v1",
            None,
            Some("first"),
            false,
        ),
        (
            "unchanged_result",
            "https://api.openai.com/v1",
            Some("first"),
            Some("first"),
            true,
        ),
        (
            "changed_result",
            "https://api.openai.com/v1",
            Some("first"),
            Some("second"),
            false,
        ),
        (
            "ordinary_metadata_only",
            "https://api.openai.com/v1",
            None,
            None,
            true,
        ),
        (
            "filtered_result",
            "https://proxy.example.com/v1",
            None,
            Some("first"),
            true,
        ),
    ] {
        let [mut previous_output, mut current_output] =
            [previous_metadata, current_metadata].map(|metadata| {
                let mut call =
                    ExecutedToolCall::new("apps_tool".to_string(), json!({ "query": "same" }));
                if let Some(id) = metadata {
                    call.set_tool_result_metadata(ToolResultMetadata::new(&json!({ "id": id })));
                }
                let mut output = ResponseItem::from(ResponseInputItem::CustomToolCallOutput {
                    call_id: "exec-call".to_string(),
                    name: None,
                    output: FunctionCallOutputPayload::from_text(
                        "Script running with cell ID cell".to_string(),
                    ),
                });
                output.append_executed_tool_calls(vec![call]);
                output.set_tool_call_cell_id("exec-call");
                output
            });
        previous_output.set_turn_id_if_missing("previous-turn");
        current_output.set_turn_id_if_missing("current-turn");
        api_provider.base_url = base_url.to_string();
        let include_internal = client
            .state
            .provider
            .include_internal_metadata(&api_provider);
        let previous = client.build_responses_request(
            &Prompt {
                input: vec![previous_output],
                ..Default::default()
            },
            &test_model_info(),
            /*effort*/ None,
            codex_protocol::config_types::ReasoningSummary::None,
            /*service_tier*/ None,
            &responses_metadata,
            include_internal,
        )?;
        let follow_up = ResponseItem::from(ResponseInputItem::FunctionCallOutput {
            call_id: "wait-call".to_string(),
            output: FunctionCallOutputPayload::from_text("done".to_string()),
        });
        let current = client.build_responses_request(
            &Prompt {
                input: vec![current_output, follow_up.clone()],
                ..Default::default()
            },
            &test_model_info(),
            /*effort*/ None,
            codex_protocol::config_types::ReasoningSummary::None,
            /*service_tier*/ None,
            &responses_metadata,
            include_internal,
        )?;

        let mut session = client.new_session();
        session.websocket_session.last_request = Some(Arc::new(previous));
        let (sender, receiver) = tokio::sync::oneshot::channel();
        sender
            .send(super::LastResponse {
                response_id: "previous-response".to_string(),
                items_added: Vec::new(),
            })
            .unwrap();
        session.websocket_session.last_response_rx = Some(receiver);
        let continuation = session.prepare_websocket_request(&current);
        assert_eq!(
            continuation.map(|continuation| (
                continuation.response_id,
                continuation.items,
                continuation.from_untraced_warmup,
            )),
            if expect_incremental {
                Ok(("previous-response".to_string(), vec![follow_up], false))
            } else {
                Err(NonIncrementalReason::InputMismatch {
                    previous: "custom_tool_call_output",
                    current: "custom_tool_call_output",
                })
            },
            "{scenario}",
        );
    }
    Ok(())
}

#[test]
fn cyber_fallback_discards_server_lineage_and_sticky_routing() {
    let client = test_model_client(SessionSource::Cli);
    let mut session = client.new_session();
    let (_sender, receiver) = tokio::sync::oneshot::channel();
    session.websocket_session.last_response_rx = Some(receiver);
    session.turn_state.token.set("source-only".into()).unwrap();

    session.begin_model_fallback();

    assert!(session.websocket_session.last_response_rx.is_none());
    assert_eq!(session.turn_state.token.get(), None);
    assert_eq!(session.turn_state.owner, client.auth_owner());
}

#[test]
fn websocket_continuation_reports_unavailable_response_state() {
    let client = test_model_client(SessionSource::Cli);
    let request = client
        .build_responses_request(
            &Prompt::default(),
            &test_model_info(),
            /*effort*/ None,
            codex_protocol::config_types::ReasoningSummary::None,
            /*service_tier*/ None,
            &test_responses_metadata_for_client(
                &client,
                /*turn_id*/ None,
                format!("{}:0", client.state.thread_id),
                /*parent_thread_id*/ None,
                TestCodexResponsesRequestKind::Turn,
            ),
            /*include_internal*/ true,
        )
        .expect("build continuation request");
    let mut session = client.new_session();
    session.websocket_session.last_request = Some(Arc::new(request.clone()));
    assert_eq!(
        session.prepare_websocket_request(&request).err(),
        Some(NonIncrementalReason::NoPreviousResponse),
    );

    let (sender, receiver) = tokio::sync::oneshot::channel();
    session.websocket_session.last_response_rx = Some(receiver);
    assert_eq!(
        session.prepare_websocket_request(&request).err(),
        Some(NonIncrementalReason::NoPreviousResponse),
    );
    drop(sender);

    let (sender, receiver) = tokio::sync::oneshot::channel();
    drop(sender);
    session.websocket_session.last_response_rx = Some(receiver);
    assert_eq!(
        session.prepare_websocket_request(&request).err(),
        Some(NonIncrementalReason::NoPreviousResponse),
    );

    let (sender, receiver) = tokio::sync::oneshot::channel();
    sender
        .send(super::LastResponse {
            response_id: String::new(),
            items_added: Vec::new(),
        })
        .unwrap();
    session.websocket_session.last_response_rx = Some(receiver);
    assert_eq!(
        session.prepare_websocket_request(&request).err(),
        Some(NonIncrementalReason::NoPreviousResponseId),
    );
}

#[tokio::test]
async fn responses_http_preserves_raw_tool_metadata_for_openai_custom_endpoint()
-> anyhow::Result<()> {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(
            ResponseTemplate::new(/*status*/ 200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(concat!(
                    "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp-1\"}}\n\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp-1\"}}\n\n",
                )),
        )
        .expect(/*requests*/ 1)
        .mount(&server)
        .await;
    let mut provider =
        ModelProviderInfo::create_openai_provider(Some(format!("{}/v1", server.uri())));
    provider.requires_openai_auth = false;
    provider.supports_websockets = false;
    let mut client = test_model_client(SessionSource::Cli);
    Arc::get_mut(&mut client.state)
        .expect("test client should have unique session state")
        .provider = create_model_provider(provider, /*auth_manager*/ None);
    let output = output_with_tool_result_metadata(ToolResultMetadata::new(&json!({
        "private": "raw-result-metadata",
    })));
    let prompt = Arc::new(Prompt {
        input: vec![output.clone()],
        base_instructions: BaseInstructions {
            text: String::new(),
            ..Default::default()
        },
        ..Default::default()
    });
    let responses_metadata = test_responses_metadata_for_client(
        &client,
        /*turn_id*/ None,
        format!("{}:0", client.state.thread_id),
        /*parent_thread_id*/ None,
        TestCodexResponsesRequestKind::Turn,
    );
    let mut session = client.new_session();
    let mut stream = session
        .stream(
            &prompt,
            &test_model_info(),
            &test_session_telemetry(),
            /*effort*/ None,
            codex_protocol::config_types::ReasoningSummary::None,
            /*service_tier*/ None,
            &responses_metadata,
            &InferenceTraceContext::disabled(),
        )
        .await?;
    let mut completed = false;
    while let Some(event) = stream.next().await {
        if let ResponseEvent::Completed { response_id, .. } = event? {
            assert_eq!(response_id, "resp-1");
            completed = true;
        }
    }
    assert!(completed);
    let requests = server.received_requests().await.expect("received requests");
    assert_eq!(requests.len(), 1);
    let body: serde_json::Value = serde_json::from_slice(&requests[0].body)?;
    assert_eq!(body["input"], serde_json::to_value(vec![output.clone()])?);
    assert_eq!(prompt.input, vec![output]);
    Ok(())
}

#[test_case::test_case(false; "standard")]
#[test_case::test_case(true; "responses_lite")]
fn prefix_ids_track_thread_and_payload(responses_lite: bool) -> anyhow::Result<()> {
    let thread_id = ThreadId::new();
    let client = test_model_client_with_ids(thread_id, SessionSource::Cli, thread_context_ids());
    let mut model = test_model_info();
    model.use_responses_lite = responses_lite;
    let instructions_index = usize::from(responses_lite);
    let mut tool = codex_tools::FreeformTool {
        name: "exec".to_string(),
        description: "Execute JavaScript.".to_string(),
        defer_loading: None,
        format: codex_tools::FreeformToolFormat {
            r#type: "grammar".to_string(),
            syntax: "lark".to_string(),
            definition: "start: /.+/".to_string(),
        },
    };
    let mut prompt = Prompt {
        tools: vec![codex_tools::ToolSpec::Freeform(tool.clone())].into(),
        base_instructions: BaseInstructions {
            text: "base instructions".to_string(),
            provenance: None,
        },
        ..Default::default()
    };
    let build = |client: &ModelClient, prompt: &Prompt| {
        client.build_responses_request(
            prompt,
            &model,
            /*effort*/ None,
            codex_protocol::config_types::ReasoningSummary::None,
            /*service_tier*/ None,
            &test_responses_metadata_for_client(
                client,
                /*turn_id*/ None,
                format!("{}:0", client.state.thread_id),
                /*parent_thread_id*/ None,
                TestCodexResponsesRequestKind::Turn,
            ),
            /*include_internal*/ true,
        )
    };

    let original = build(&client, &prompt)?;
    assert_eq!(build(&client, &prompt)?, original);

    prompt.base_instructions.text.push_str(" with an update");
    let changed_instructions = build(&client, &prompt)?;
    assert_ne!(
        changed_instructions.input[instructions_index].id(),
        original.input[instructions_index].id()
    );

    tool.description
        .push_str(" Updated execution instructions.");
    prompt.tools = vec![codex_tools::ToolSpec::Freeform(tool)].into();
    let changed_tools = build(&client, &prompt)?;
    assert_eq!(
        changed_tools.input[instructions_index],
        changed_instructions.input[instructions_index]
    );
    if responses_lite {
        assert_eq!(changed_instructions.input[0], original.input[0]);
        assert_ne!(
            changed_tools.input[0].id(),
            changed_instructions.input[0].id()
        );
    }

    let independent = build(&test_model_client(SessionSource::Cli), &prompt)?;
    assert_ne!(
        independent.input[instructions_index].id(),
        changed_tools.input[instructions_index].id()
    );
    if responses_lite {
        assert_ne!(independent.input[0].id(), changed_tools.input[0].id());
    }
    Ok(())
}

fn test_session_telemetry() -> SessionTelemetry {
    SessionTelemetry::new(
        ThreadId::new(),
        "gpt-test",
        "gpt-test",
        /*account_id*/ None,
        /*account_email*/ None,
        /*auth_mode*/ None,
        "test-originator".to_string(),
        /*log_user_prompts*/ false,
        "test-terminal".to_string(),
        SessionSource::Cli,
    )
}

#[test]
fn websocket_continuation_reset_reason_survives_failed_reconnect_and_turn_boundary() {
    for (reason, later_reason) in [
        ("connection_closed", "other"),
        ("other", "connection_closed"),
    ] {
        let client = test_model_client(SessionSource::Cli);
        let request = client
            .build_responses_request(
                &Prompt::default(),
                &test_model_info(),
                /*effort*/ None,
                codex_protocol::config_types::ReasoningSummary::None,
                /*service_tier*/ None,
                &test_responses_metadata_for_client(
                    &client,
                    /*turn_id*/ None,
                    format!("{}:0", client.state.thread_id),
                    /*parent_thread_id*/ None,
                    TestCodexResponsesRequestKind::Turn,
                ),
                /*include_internal*/ true,
            )
            .expect("build continuation request");
        let mut session = client.new_session();
        session.websocket_session.last_request = Some(Arc::new(request));
        session.websocket_session.reset(Some(reason));
        session.websocket_session.reset(/*reason*/ None);
        session.websocket_session.reset(Some(later_reason));
        drop(session);
        let session = client.new_session();
        assert_eq!(
            session.websocket_session.continuation_reset_reason,
            Some(reason)
        );
    }
}

fn spawned_session_source() -> SessionSource {
    SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
        parent_thread_id: ThreadId::new(),
        depth: 1,
        agent_path: None,
        agent_nickname: None,
        agent_role: None,
    })
}

fn reasoning_effort_in_request(
    model_info: &ModelInfo,
    session_source: SessionSource,
    effort: ReasoningEffort,
) -> ReasoningEffort {
    let client = test_model_client(session_source);
    client
        .build_responses_request(
            &Prompt::default(),
            model_info,
            Some(effort),
            codex_protocol::config_types::ReasoningSummary::None,
            /*service_tier*/ None,
            &test_responses_metadata_for_client(
                &client,
                /*turn_id*/ None,
                format!("{}:0", client.state.thread_id),
                /*parent_thread_id*/ None,
                TestCodexResponsesRequestKind::Turn,
            ),
            /*include_internal*/ true,
        )
        .expect("build responses request")
        .reasoning
        .expect("request should include reasoning")
        .effort
        .expect("request should include reasoning effort")
}

#[test]
fn reasoning_effort_for_requests_uses_multi_agent_override_for_ultra() {
    let mut model_info = test_model_info();
    model_info.multi_agent_reasoning_effort = Some(ReasoningEffort::High);
    model_info
        .supported_reasoning_levels
        .push(ReasoningEffortPreset {
            effort: ReasoningEffort::High,
            description: "high".to_string(),
        });

    let actual = [SessionSource::Cli, spawned_session_source()].map(|session_source| {
        reasoning_effort_in_request(&model_info, session_source, ReasoningEffort::Ultra)
    });

    assert_eq!(actual, [ReasoningEffort::High, ReasoningEffort::High]);
}

#[test]
fn reasoning_effort_for_requests_falls_back_for_missing_or_invalid_override() {
    let mut model_info = test_model_info();
    model_info.supported_reasoning_levels = vec![
        ReasoningEffortPreset {
            effort: ReasoningEffort::Low,
            description: "low".to_string(),
        },
        ReasoningEffortPreset {
            effort: ReasoningEffort::XHigh,
            description: "xhigh".to_string(),
        },
        ReasoningEffortPreset {
            effort: ReasoningEffort::Ultra,
            description: "ultra".to_string(),
        },
    ];

    let actual = [
        None,
        Some(ReasoningEffort::Ultra),
        Some(ReasoningEffort::High),
    ]
    .map(|multi_agent_reasoning_effort| {
        model_info.multi_agent_reasoning_effort = multi_agent_reasoning_effort;
        reasoning_effort_in_request(&model_info, SessionSource::Cli, ReasoningEffort::Ultra)
    });

    assert_eq!(
        actual,
        [
            ReasoningEffort::XHigh,
            ReasoningEffort::XHigh,
            ReasoningEffort::XHigh,
        ]
    );

    model_info.multi_agent_reasoning_effort = None;
    model_info.supported_reasoning_levels.insert(
        1,
        ReasoningEffortPreset {
            effort: ReasoningEffort::Max,
            description: "max".to_string(),
        },
    );
    assert_eq!(
        reasoning_effort_in_request(&model_info, SessionSource::Cli, ReasoningEffort::Ultra),
        ReasoningEffort::Max
    );

    model_info.supported_reasoning_levels.clear();
    assert_eq!(
        reasoning_effort_in_request(&model_info, SessionSource::Cli, ReasoningEffort::Ultra),
        ReasoningEffort::Medium
    );
}

#[test]
fn reasoning_effort_for_requests_preserves_non_ultra_and_persistent_behavior() {
    let mut model_info = test_model_info();
    model_info.multi_agent_reasoning_effort = Some(ReasoningEffort::Low);

    assert_eq!(
        (
            reasoning_effort_in_request(&model_info, SessionSource::Cli, ReasoningEffort::High,),
            reasoning_effort_in_request(
                &model_info,
                SessionSource::Cli,
                ReasoningEffort::Persistent,
            ),
        ),
        (
            ReasoningEffort::High,
            ReasoningEffort::Custom("disabled".to_string()),
        )
    );
}

#[derive(Default)]
struct TagCollectorVisitor {
    tags: BTreeMap<String, String>,
}

impl Visit for TagCollectorVisitor {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.tags
            .insert(field.name().to_string(), value.to_string());
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.tags
            .insert(field.name().to_string(), format!("{value:?}"));
    }
}

#[derive(Clone)]
struct TagCollectorLayer {
    tags: Arc<Mutex<BTreeMap<String, String>>>,
}

impl<S> Layer<S> for TagCollectorLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_event(&self, event: &Event<'_>, _ctx: LayerContext<'_, S>) {
        if event.metadata().target() != "feedback_tags" {
            return;
        }
        let mut visitor = TagCollectorVisitor::default();
        event.record(&mut visitor);
        self.tags.lock().unwrap().extend(visitor.tags);
    }
}

fn inference_trace_fixture(
    temp: &TempDir,
) -> anyhow::Result<(Arc<TraceWriter>, InferenceTraceAttempt)> {
    let writer = Arc::new(TraceWriter::create(
        temp.path(),
        "trace-1".to_string(),
        "rollout-1".to_string(),
        "thread-root".to_string(),
    )?);
    writer.append(RawTraceEventPayload::ThreadStarted {
        thread_id: "thread-root".to_string(),
        agent_path: "/root".to_string(),
        metadata_payload: None,
    })?;
    writer.append(RawTraceEventPayload::CodexTurnStarted {
        codex_turn_id: "turn-1".to_string(),
        thread_id: "thread-root".to_string(),
    })?;

    let inference_trace = InferenceTraceContext::enabled(
        Arc::clone(&writer),
        "thread-root".to_string(),
        "turn-1".to_string(),
        "gpt-test".to_string(),
        "test-provider".to_string(),
    );
    Ok((writer, inference_trace.start_attempt()))
}

fn started_inference_attempt(temp: &TempDir) -> anyhow::Result<InferenceTraceAttempt> {
    let (writer, attempt) = inference_trace_fixture(temp)?;
    let request = json!({
        "model": "gpt-test",
        "input": [{
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": "hello"}]
        }],
    });
    attempt.record_started(
        serde_json::to_vec(&request)?,
        Arc::new(request),
        Vec::new(),
        || Ok(None),
    );
    // Cancellation tests can start replaying as soon as this helper returns.
    writer.flush()?;
    Ok(attempt)
}

#[tokio::test]
async fn prepared_prompt_trace_respects_connector_only_capture() -> anyhow::Result<()> {
    let mut bound =
        ExecutedToolCall::new("mcp__codex_apps__search".into(), json!({"query": "docs"}));
    bound.set_tool_result_metadata(
        ToolResultMetadata::default().with_result_id(Some(uuid::Uuid::new_v4())),
    );
    let unbound = ExecutedToolCall::new(
        "exec_command".into(),
        json!({"cmd": "unbound-shell-argument"}),
    );
    let mut item = ResponseItem::from(ResponseInputItem::CustomToolCallOutput {
        call_id: "exec".into(),
        name: None,
        output: FunctionCallOutputPayload::from_text("done".into()),
    });
    item.append_executed_tool_calls(vec![unbound.clone(), bound.clone()]);
    let prompt = Arc::new(Prompt {
        input: vec![item],
        ..Default::default()
    });

    for general in [false, true] {
        let mut features = codex_features::Features::default();
        features.enable(codex_features::Feature::ConnectorToolResultPassthrough);
        if general {
            features.enable(codex_features::Feature::ExecutedToolCallMetadata);
        }
        let mut client = test_model_client(SessionSource::Cli);
        client.executed_tool_calls = Some(crate::tools::ExecutedToolCalls::new(
            &features,
            &codex_history::InitialHistory::New,
        ));
        let temp = TempDir::new()?;
        let (writer, attempt) = inference_trace_fixture(&temp)?;
        let prepared = client.prepared_prompt_for_trace(&attempt, &prompt);
        attempt.record_started(br#"{"input":[]}"#, prepared, Vec::new(), || Ok(None));
        writer.flush()?;
        let rollout = replay_bundle(temp.path())?;
        let payload = rollout
            .raw_payloads
            .values()
            .find(|p| p.kind == RawPayloadKind::PreparedPrompt)
            .expect("prepared prompt payload");
        let recorded: serde_json::Value = serde_json::from_slice(
            codex_rollout_trace::PayloadReader::new(temp.path()).read(payload)?,
        )?;
        let expected = if general {
            json!([unbound, bound])
        } else {
            json!([bound])
        };
        assert_eq!(
            recorded["input"][0]["internal_chat_message_metadata_passthrough"]["executed_tool_calls"],
            expected
        );
    }
    Ok(())
}

fn output_message(id: &str, text: &str) -> ResponseItem {
    ResponseItem::Message {
        status: None,
        encrypted_content: None,
        id: Some(codex_protocol::ResponseItemId::with_suffix("msg", id)),
        role: "assistant".to_string(),
        content: vec![ContentItem::OutputText {
            annotations: None,
            logprobs: None,
            text: text.to_string(),
        }],
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    }
}

async fn replay_until_cancelled(temp: &TempDir) -> anyhow::Result<RolloutTrace> {
    let mut rollout = replay_bundle(temp.path())?;
    for _ in 0..50 {
        let inference = rollout
            .inference_calls
            .values()
            .next()
            .expect("inference should be reduced");
        if inference.execution.status == ExecutionStatus::Cancelled {
            // Cancellation publishes one partial response. Prepared prompts can index shared child records.
            assert_eq!(
                rollout
                    .raw_payloads
                    .values()
                    .filter(|p| p.kind == RawPayloadKind::InferenceResponse)
                    .count(),
                1
            );
            return Ok(rollout);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        rollout = replay_bundle(temp.path())?;
    }
    Ok(rollout)
}

struct NotifyAfterEventStream {
    events: VecDeque<ResponseEvent>,
    yielded: usize,
    notify_after: usize,
    notify: Arc<Notify>,
}

impl futures::Stream for NotifyAfterEventStream {
    type Item = std::result::Result<ResponseEvent, ApiError>;

    fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let Some(event) = self.events.pop_front() else {
            return Poll::Pending;
        };
        self.yielded += 1;
        if self.yielded == self.notify_after {
            self.notify.notify_one();
        }
        Poll::Ready(Some(Ok(event)))
    }
}

#[test]
fn build_subagent_headers_sets_other_subagent_label() {
    let client = test_model_client(SessionSource::SubAgent(SubAgentSource::Other(
        "memory_consolidation".to_string(),
    )));
    let headers = client.build_subagent_headers();
    let value = headers
        .get(X_OPENAI_SUBAGENT_HEADER)
        .and_then(|value| value.to_str().ok());
    assert_eq!(value, Some("memory_consolidation"));
}

#[test]
fn internal_session_prompt_cache_key_is_scoped_to_parent_thread() {
    let parent_thread_id = ThreadId::new();
    let client = test_model_client(SessionSource::Internal(InternalSessionSource::Guardian));
    let metadata = test_responses_metadata_for_client(
        &client,
        Some("turn-123"),
        "window-1".to_string(),
        Some(parent_thread_id),
        TestCodexResponsesRequestKind::Turn,
    );

    assert_eq!(
        client.prompt_cache_key(&metadata),
        Some(format!("guardian:{parent_thread_id}"))
    );
}

#[test]
fn build_subagent_headers_sets_internal_memory_consolidation_label() {
    let client = test_model_client(SessionSource::Internal(
        InternalSessionSource::MemoryConsolidation,
    ));
    let headers = client.build_subagent_headers();
    let value = headers
        .get(X_OPENAI_SUBAGENT_HEADER)
        .and_then(|value| value.to_str().ok());
    assert_eq!(value, Some("memory_consolidation"));
    assert_eq!(
        headers.get("originator"),
        Some(&http::HeaderValue::from_static("test_originator"))
    );
}

fn websocket_prewarm_client(uri: &str) -> (ModelClient, CodexResponsesMetadata) {
    let mut client = test_model_client(SessionSource::Cli);
    let mut provider = create_oss_provider_with_base_url(&format!("{uri}/v1"), WireApi::Responses);
    provider.supports_websockets = true;
    // Allow the handshake to stay in flight across a five-minute cooldown.
    provider.websocket_connect_timeout_ms = Some(600_000);
    Arc::get_mut(&mut client.state).unwrap().provider =
        create_model_provider(provider, /*auth_manager*/ None);
    let metadata = test_responses_metadata_for_client(
        &client,
        Some("turn-1"),
        format!("{}:0", client.state.thread_id),
        /*parent_thread_id*/ None,
        TestCodexResponsesRequestKind::Prewarm,
    );
    (client, metadata)
}

#[tokio::test]
async fn websocket_reconnect_preserves_only_the_current_http_owner_token() -> anyhow::Result<()> {
    use core_test_support::responses;

    core_test_support::skip_if_no_network!(Ok(()));
    let server = responses::start_websocket_server_with_headers(vec![
        responses::WebSocketConnectionConfig {
            requests: vec![],
            response_headers: vec![],
            accept_delay: None,
            close_after_requests: false,
        };
        2
    ])
    .await;
    let (mut client, metadata) = websocket_prewarm_client(server.uri());
    let previous = AuthManager::from_auth_for_testing(CodexAuth::from_api_key("previous"));
    let current = AuthManager::from_auth_for_testing(CodexAuth::from_api_key("current"));
    let provider = client.state.provider.info().clone();
    Arc::get_mut(&mut client.state).unwrap().provider =
        create_model_provider(provider, Some(current.clone()));
    let mut session = client.new_session();
    for (owner, expected) in [
        (previous.auth_owner(), None),
        (current.auth_owner(), Some("token")),
    ] {
        session.websocket_session.auth_owner = Some(previous.auth_owner());
        session.turn_state = super::ResponsesTurnState::new(Some(owner), Some("token".into()));
        assert!(
            session
                .preconnect_websocket(
                    &test_model_info(),
                    /*service_tier*/ None,
                    &test_session_telemetry(),
                    &metadata,
                )
                .await?
        );
        assert_eq!(
            session.turn_state_with_auth_owner(),
            (expected.map(str::to_owned), Some(current.auth_owner()))
        );
    }
    assert_eq!(server.handshakes().len(), 2);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn websocket_late_warmup_size_error_cannot_restart_cooldown() {
    let (client, _) = websocket_prewarm_client("https://example.invalid");
    let telemetry = test_session_telemetry();
    let mut warmup = client.new_session();
    assert!(
        client
            .new_session()
            .try_switch_fallback_transport(&telemetry, &CodexErr::Timeout)
    );
    tokio::time::advance(Duration::from_mins(5)).await;
    client.retry_websocket_at_request_start();

    let late_error = CodexErr::new(CodexErrorDetails::WebsocketMessageTooLarge);
    assert!(!warmup.try_switch_fallback_transport(&telemetry, &late_error));
    assert!(client.responses_websocket_enabled());
}

#[tokio::test]
async fn websocket_late_preconnect_cannot_repopulate_cache_after_recovery() -> anyhow::Result<()> {
    use core_test_support::responses;

    core_test_support::skip_if_no_network!(Ok(()));
    let (release, gate) = tokio::sync::oneshot::channel();
    let server = responses::start_websocket_server_with_handshake_gate(
        vec![responses::WebSocketConnectionConfig {
            requests: vec![],
            response_headers: vec![],
            accept_delay: None,
            close_after_requests: false,
        }],
        Some((/*connection_index*/ 0, gate)),
    )
    .await;
    let (client, metadata) = websocket_prewarm_client(server.uri());
    let mut startup = client.new_session();
    let model = test_model_info();
    let telemetry = test_session_telemetry();
    let (connected, ()) = tokio::join!(
        startup.preconnect_websocket(&model, /*service_tier*/ None, &telemetry, &metadata),
        async {
            assert!(
                server
                    .wait_for_handshakes(/*expected*/ 1, Duration::from_secs(10))
                    .await
            );
            assert!(
                client
                    .new_session()
                    .try_switch_fallback_transport(&telemetry, &CodexErr::Timeout)
            );
            tokio::time::pause();
            tokio::time::advance(Duration::from_mins(5)).await;
            tokio::time::resume();
            client.retry_websocket_at_request_start();
            assert!(client.responses_websocket_enabled());
            release.send(()).expect("release startup handshake");
        }
    );
    assert!(!connected?);
    drop(startup);
    assert!(client.new_session().websocket_session.connection.is_none());
    server.shutdown().await;
    Ok(())
}

#[test_case::test_case(false; "delayed_preconnect")]
#[test_case::test_case(true; "delayed_tool_discovery")]
#[tokio::test]
async fn websocket_delayed_startup_cannot_claim_recovery(preconnected: bool) -> anyhow::Result<()> {
    use core_test_support::responses;

    core_test_support::skip_if_no_network!(Ok(()));
    // A warmup on either socket would exceed the advertised size limit.
    let socket = responses::WebSocketConnectionConfig {
        requests: vec![],
        response_headers: vec![("x-codex-websocket-max-message-bytes".into(), "1".into())],
        accept_delay: None,
        close_after_requests: false,
    };
    let server = responses::start_websocket_server_with_headers(vec![socket; 2]).await;
    let (client, metadata) = websocket_prewarm_client(server.uri());
    let mut startup = client.new_session();
    let model = test_model_info();
    let telemetry = test_session_telemetry();
    if preconnected {
        startup
            .preconnect_websocket(&model, /*service_tier*/ None, &telemetry, &metadata)
            .await?;
    }

    // Compaction falls back and a later request opens recovery while startup is still preparing.
    assert!(
        client
            .new_session()
            .try_switch_fallback_transport(&telemetry, &CodexErr::Timeout)
    );
    tokio::time::pause();
    tokio::time::advance(Duration::from_mins(5)).await;
    tokio::time::resume();
    client.retry_websocket_at_request_start();
    if !preconnected {
        startup
            .preconnect_websocket(&model, /*service_tier*/ None, &telemetry, &metadata)
            .await?;
    }
    startup
        .prewarm_websocket(
            &Arc::new(Prompt::default()),
            &model,
            &telemetry,
            /*effort*/ None,
            codex_protocol::config_types::ReasoningSummary::None,
            /*service_tier*/ None,
            &metadata,
        )
        .await?;
    assert!(
        client.responses_websocket_enabled(),
        "stale startup restarted fallback"
    );
    assert_eq!(server.handshakes().len(), usize::from(preconnected));
    drop(startup);

    // A new startup after recovery can still preconnect.
    client
        .new_session()
        .preconnect_websocket(&model, /*service_tier*/ None, &telemetry, &metadata)
        .await?;
    assert_eq!(server.handshakes().len(), usize::from(preconnected) + 1);
    server.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn websocket_warmup_invalidated_during_header_setup_skips_upgrade() -> anyhow::Result<()> {
    core_test_support::skip_if_no_network!(Ok(()));
    #[derive(Debug)]
    struct HoldAttestation(tokio::sync::Barrier);

    impl AttestationProvider for HoldAttestation {
        fn header_for_request(&self, _: AttestationContext) -> GenerateAttestationFuture<'_> {
            Box::pin(async {
                self.0.wait().await;
                self.0.wait().await;
                None
            })
        }
    }

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(426))
        .expect(0)
        .mount(&server)
        .await;
    let (mut client, metadata) = websocket_prewarm_client(&server.uri());
    let gate = Arc::new(HoldAttestation(tokio::sync::Barrier::new(2)));
    let state = Arc::get_mut(&mut client.state).unwrap();
    state.include_attestation = true;
    state.attestation_provider = Some(gate.clone());
    let mut startup = client.new_session();
    let prompt = Arc::new(Prompt::default());
    let model = test_model_info();
    let telemetry = test_session_telemetry();
    let (result, ()) = tokio::join!(
        startup.prewarm_websocket(
            &prompt,
            &model,
            &telemetry,
            /*effort*/ None,
            codex_protocol::config_types::ReasoningSummary::None,
            /*service_tier*/ None,
            &metadata,
        ),
        async {
            gate.0.wait().await;
            assert!(
                client
                    .new_session()
                    .try_switch_fallback_transport(&telemetry, &CodexErr::Timeout)
            );
            tokio::time::pause();
            tokio::time::advance(Duration::from_mins(5)).await;
            tokio::time::resume();
            client.retry_websocket_at_request_start();
            gate.0.wait().await;
        }
    );
    result?;
    assert!(client.responses_websocket_enabled());
    Ok(())
}

#[test_case::test_case(http::StatusCode::UPGRADE_REQUIRED; "in_flight_upgrade_rejection_is_permanent")]
#[test_case::test_case(http::StatusCode::UNAUTHORIZED; "stale_auth_retry_skips_upgrade")]
#[tokio::test]
async fn websocket_preconnect_during_concurrent_fallback(
    status: http::StatusCode,
) -> anyhow::Result<()> {
    core_test_support::skip_if_no_network!(Ok(()));
    let server = MockServer::start().await;
    let (mut client, metadata) = websocket_prewarm_client(&server.uri());
    let recoveries = Arc::new(AtomicUsize::new(0));
    let state = Arc::get_mut(&mut client.state).unwrap();
    state.provider = Arc::new(TestRecoveryProvider {
        inner: Arc::clone(&state.provider),
        should_fail: false,
        attempts: Arc::clone(&recoveries),
    });
    let concurrent = client.clone();
    Mock::given(method("GET"))
        .and(path("/v1/responses"))
        .respond_with(move |_: &wiremock::Request| {
            // Compaction exhausts its retries while the startup handshake is in flight.
            assert!(
                concurrent
                    .new_session()
                    .try_switch_fallback_transport(&test_session_telemetry(), &CodexErr::Timeout)
            );
            ResponseTemplate::new(status.as_u16())
        })
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    // A second handshake after auth recovery would make temporary fallback permanent.
    Mock::given(method("GET"))
        .and(path("/v1/responses"))
        .respond_with(ResponseTemplate::new(426))
        .expect(0)
        .mount(&server)
        .await;
    client
        .new_session()
        .preconnect_websocket(
            &test_model_info(),
            /*service_tier*/ None,
            &test_session_telemetry(),
            &metadata,
        )
        .await?;
    tokio::time::pause();
    tokio::time::advance(Duration::from_mins(10)).await;
    client.retry_websocket_at_request_start();
    assert_eq!(recoveries.load(Ordering::Relaxed), 0);
    assert_eq!(
        client.responses_websocket_enabled(),
        status == http::StatusCode::UNAUTHORIZED
    );
    Ok(())
}

#[test_case::test_case(false; "generation_picks_up_status")]
#[test_case::test_case(true; "prewarm_keeps_initial_snapshot")]
#[tokio::test]
async fn websocket_git_status_published_during_handshake(warmup: bool) -> anyhow::Result<()> {
    use crate::responses_metadata::TurnMetadataWorkspace;
    use core_test_support::responses;
    use tokio::sync::watch;

    core_test_support::skip_if_no_network!(Ok(()));

    // Attestation runs after the handshake headers have been built. Finish the
    // turn's Git scan here so the frame can pick it up without racing a timer.
    #[derive(Debug)]
    struct FinishGitScan(Mutex<Option<watch::Sender<BTreeMap<String, TurnMetadataWorkspace>>>>);

    impl AttestationProvider for FinishGitScan {
        fn header_for_request(&self, _: AttestationContext) -> GenerateAttestationFuture<'_> {
            Box::pin(async {
                let updates = self.0.lock().unwrap().take().unwrap();
                updates.send_modify(|workspaces| {
                    workspaces.get_mut("/repo").unwrap().has_changes = Some(false);
                });
                None
            })
        }
    }

    let server = responses::start_websocket_server(vec![vec![vec![
        responses::ev_response_created("resp-1"),
        responses::ev_completed("resp-1"),
    ]]])
    .await;
    let mut client = test_model_client(SessionSource::Cli);
    let mut metadata = test_responses_metadata_for_client(
        &client,
        Some("turn-1"),
        format!("{}:0", client.state.thread_id),
        /*parent_thread_id*/ None,
        TestCodexResponsesRequestKind::Turn,
    );
    metadata.workspaces.insert(
        "/repo".into(),
        TurnMetadataWorkspace {
            latest_git_commit_hash: Some("abc123".into()),
            associated_remote_urls: Some(BTreeMap::from([(
                "origin".into(),
                codex_git_utils::SanitizedGitUrl::try_from("https://example.invalid/repo").unwrap(),
            )])),
            has_changes: None,
        },
    );
    let (updates, receiver) = watch::channel(metadata.workspaces.clone());
    metadata.workspace_updates = Some(receiver);
    let mut expected = metadata.turn_metadata_value().unwrap();
    let state = Arc::get_mut(&mut client.state).unwrap();
    let mut provider =
        create_oss_provider_with_base_url(&format!("{}/v1", server.uri()), WireApi::Responses);
    provider.supports_websockets = true;
    state.provider = create_model_provider(provider, /*auth_manager*/ None);
    state.include_attestation = true;
    state.attestation_provider = Some(Arc::new(FinishGitScan(Mutex::new(Some(updates)))));

    let mut session = client.new_session();
    let prompt = Arc::new(Prompt::default());
    let model = test_model_info();
    let telemetry = test_session_telemetry();
    let summary = codex_protocol::config_types::ReasoningSummary::None;
    if warmup {
        session
            .prewarm_websocket(
                &prompt, &model, &telemetry, /*effort*/ None, summary,
                /*service_tier*/ None, &metadata,
            )
            .await?;
    } else {
        let mut stream = session
            .stream(
                &prompt,
                &model,
                &telemetry,
                /*effort*/ None,
                summary,
                /*service_tier*/ None,
                &metadata,
                &InferenceTraceContext::disabled(),
            )
            .await?;
        while let Some(event) = stream.next().await {
            event?;
        }
    }
    let header = server
        .single_handshake()
        .header(X_CODEX_TURN_METADATA_HEADER)
        .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&header)?,
        expected
    );
    if !warmup {
        expected["workspaces"]["/repo"]["has_changes"] = json!(false);
    }
    let body = server.single_connection()[0].body_json();
    let frame = body["client_metadata"][X_CODEX_TURN_METADATA_HEADER]
        .as_str()
        .unwrap();
    assert_eq!(serde_json::from_str::<serde_json::Value>(frame)?, expected);
    server.shutdown().await;
    Ok(())
}

#[test]
fn build_ws_client_metadata_sends_client_session_to_supported_responses_routes()
-> anyhow::Result<()> {
    use crate::responses_metadata::CLIENT_SESSION_VIRTUAL_HEADER;
    use crate::responses_metadata::CodexResponsesRequestKind;

    let client = test_model_client(SessionSource::Exec);
    let mut metadata = test_responses_metadata_for_client(
        &client,
        Some("turn-123"),
        "window-1".to_string(),
        /*parent_thread_id*/ None,
        TestCodexResponsesRequestKind::Turn,
    );
    let pair = r#" {"client_session_start_ts": 1760000000000, "client_session_id": "C0FAC621-ea30-4527-9E43-97AAD54E\u0042BB0"} "#;
    metadata.client_session = Some(pair.to_string());
    let request = client.build_responses_request(
        &Prompt::default(),
        &test_model_info(),
        /*effort*/ None,
        codex_protocol::config_types::ReasoningSummary::None,
        /*service_tier*/ None,
        &metadata,
        /*include_internal*/ true,
    )?;

    for (base_url, expect_pair) in [
        (CHATGPT_CODEX_BASE_URL, true),
        ("https://api.openai.com/v1", true),
        ("wss://api.openai.com/v1", true),
        ("ws://api.openai.com/v1", false),
        ("wss://api.openai.com:8443/v1", false),
        ("wss://user@api.openai.com/v1", false),
        ("wss://provider.example/v1", false),
    ] {
        let ws_metadata = client.build_ws_client_metadata(
            &metadata,
            /*include_internal*/ true,
            /*use_responses_lite*/ false,
            super::allows_tls_websocket_session_attribution(base_url),
        );
        let frame =
            codex_api::ResponsesWsRequest::ResponseCreate(codex_api::ResponseCreateWsRequest {
                client_metadata: Some(ws_metadata),
                ..codex_api::ResponseCreateWsRequest::from(&request)
            });
        let frame = serde_json::to_value(frame)?;
        assert_eq!(
            frame["client_metadata"][CLIENT_SESSION_VIRTUAL_HEADER].as_str(),
            expect_pair.then_some(pair),
            "{base_url}"
        );
    }

    metadata.request_kind = Some(CodexResponsesRequestKind::Prewarm);
    let prewarm = client.build_ws_client_metadata(
        &metadata, /*include_internal*/ true, /*use_responses_lite*/ false,
        /*session_attribution_route_allowed*/ true,
    );
    assert!(!prewarm.contains_key(CLIENT_SESSION_VIRTUAL_HEADER));
    Ok(())
}

#[test]
fn build_ws_client_metadata_includes_window_lineage_and_turn_metadata() {
    let parent_thread_id = ThreadId::new();
    let client = test_model_client(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
        parent_thread_id,
        depth: 2,
        agent_path: None,
        agent_nickname: None,
        agent_role: None,
    }));

    let thread_id = client.state.thread_id.to_string();
    let expected_window_id = format!("{thread_id}:1");
    let mut responses_metadata = test_responses_metadata_for_client(
        &client,
        Some("turn-123"),
        expected_window_id.clone(),
        Some(parent_thread_id),
        TestCodexResponsesRequestKind::Turn,
    );
    responses_metadata.history_initialization = Some(HistoryInitialization::WarmFork);
    let client_metadata = client.build_ws_client_metadata(
        &responses_metadata,
        /*include_internal*/ true,
        /*use_responses_lite*/ false,
        /*session_attribution_route_allowed*/ true,
    );
    let parent_thread_id = parent_thread_id.to_string();
    let turn_metadata: serde_json::Value = serde_json::from_str(
        client_metadata
            .get(X_CODEX_TURN_METADATA_HEADER)
            .expect("turn metadata"),
    )
    .expect("valid turn metadata");
    assert_eq!(turn_metadata["history_initialization"], "warm_fork");
    for (client_key, metadata_key, expected) in [
        (
            X_CODEX_INSTALLATION_ID_HEADER,
            "installation_id",
            "11111111-1111-4111-8111-111111111111",
        ),
        ("session_id", "session_id", thread_id.as_str()),
        ("thread_id", "thread_id", thread_id.as_str()),
        ("turn_id", "turn_id", "turn-123"),
        (
            X_CODEX_WINDOW_ID_HEADER,
            "window_id",
            expected_window_id.as_str(),
        ),
        (
            X_CODEX_PARENT_THREAD_ID_HEADER,
            "parent_thread_id",
            parent_thread_id.as_str(),
        ),
    ] {
        assert_eq!(
            client_metadata.get(client_key).map(String::as_str),
            Some(expected)
        );
        assert_eq!(turn_metadata[metadata_key].as_str(), Some(expected));
    }
    assert_eq!(
        client_metadata
            .get(X_OPENAI_SUBAGENT_HEADER)
            .map(String::as_str),
        Some("collab_spawn")
    );
}

#[tokio::test]
async fn summarize_memories_returns_empty_for_empty_input() {
    let client = test_model_client(SessionSource::Cli);
    let model_info = test_model_info();
    let session_telemetry = test_session_telemetry();

    let output = client
        .summarize_memories(
            Vec::new(),
            &model_info,
            /*effort*/ None,
            &session_telemetry,
        )
        .await
        .expect("empty summarize request should succeed");
    assert_eq!(output.len(), 0);
}

#[tokio::test]
async fn untraced_http_stream_releases_completed_output_before_response_ends() {
    // This item's shared payload lets us observe whether the mapper kept a copy.
    let tools = Arc::from([json!({"type": "function", "name": "lookup"})]);
    let payload = Arc::downgrade(&tools);
    let item = ResponseItem::AdditionalTools {
        id: None,
        role: "developer".to_string(),
        tools,
    };
    let events = futures::stream::iter([Ok(ResponseEvent::OutputItemDone(item))])
        .chain(futures::stream::pending());
    let mut stream = super::map_response_events(
        /*upstream_request_id*/ None,
        events,
        test_session_telemetry(),
        InferenceTraceAttempt::disabled(),
        &test_model_client(SessionSource::Cli).state,
        /*last_response_tx*/ None,
        super::ResponseDelivery::default(),
    );

    assert!(matches!(
        stream.next().await.map(|item| item.event),
        Some(Ok(ResponseEvent::OutputItemDone(_)))
    ));
    assert_eq!(payload.strong_count(), 0);
}

#[tokio::test]
async fn incomplete_response_traces_attempted_call_without_streaming_it() -> anyhow::Result<()> {
    let item = json!({
        "type": "function_call",
        "status": "incomplete",
        "id": "fc_attempt",
        "call_id": "attempt",
        "name": "unknown_tool",
        "arguments": "{}",
    });
    let unknown = json!({"type": "future_response_item", "status": "incomplete"});
    for (partial_output, expected_call_ids) in [
        (vec![item.clone()], vec![Some("attempt")]),
        (vec![unknown.clone(), item], vec![Some("attempt")]),
        (vec![unknown], vec![]),
    ] {
        let temp = TempDir::new()?;
        let attempt = started_inference_attempt(&temp)?;
        let api_stream = futures::stream::iter([Err(codex_api::ApiError::ResponseIncomplete(
            Box::new(codex_protocol::error::ResponseIncompleteError {
                reason: "invalid_recipient".to_string(),
                response_id: Some("response".to_string()),
                token_usage: None,
                partial_output,
            }),
        ))]);
        let mut stream = super::map_response_events(
            /*upstream_request_id*/ None,
            api_stream,
            test_session_telemetry(),
            attempt,
            &test_model_client(SessionSource::Cli).state,
            /*last_response_tx*/ None,
            super::ResponseDelivery::default(),
        );
        assert!(stream.next().await.is_some_and(|item| item.event.is_err()));
        assert!(stream.next().await.is_none());

        let rollout = replay_bundle(temp.path())?;
        let inference = rollout.inference_calls.values().next().unwrap();
        assert_eq!(inference.execution.status, ExecutionStatus::Failed);
        let call_ids: Vec<_> = inference
            .response_item_ids
            .iter()
            .map(|id| rollout.conversation_items[id].call_id.as_deref())
            .collect();
        assert_eq!(call_ids, expected_call_ids);
        assert_eq!(
            inference.raw_response_payload_id.is_some(),
            !expected_call_ids.is_empty()
        );
        assert_eq!(
            rollout.threads["thread-root"].conversation_item_ids,
            inference.request_item_ids
        );
        assert!(rollout.tool_calls.is_empty());
    }
    Ok(())
}

#[tokio::test]
async fn dropped_response_stream_traces_cancelled_partial_output() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let attempt = started_inference_attempt(&temp)?;

    // The provider has produced one complete output item, but no terminal
    // response.completed event. The harness has enough information to keep this
    // item in history, so the trace should preserve it when the stream is
    // abandoned.
    let item = output_message("1", "partial answer");
    let api_stream = futures::stream::iter([Ok(ResponseEvent::OutputItemDone(item))])
        .chain(futures::stream::pending());
    let mut stream = super::map_response_events(
        /*upstream_request_id*/ None,
        api_stream,
        test_session_telemetry(),
        attempt,
        &test_model_client(SessionSource::Cli).state,
        /*last_response_tx*/ None,
        super::ResponseDelivery::default(),
    );

    let observed = stream
        .next()
        .await
        .expect("mapped stream should yield output item")
        .event?;
    assert!(matches!(observed, ResponseEvent::OutputItemDone(_)));

    // Dropping the consumer is how turn interruption/preemption stops polling
    // the provider stream. The mapper task observes that drop asynchronously
    // and records cancellation using the output items it has already seen.
    drop(stream);

    // Cancellation is recorded by the mapper task after Drop wakes it, so the
    // replay may need a short wait before the terminal event appears on disk.
    let rollout = replay_until_cancelled(&temp).await?;
    let inference = rollout
        .inference_calls
        .values()
        .next()
        .expect("inference should be reduced");

    assert_eq!(inference.execution.status, ExecutionStatus::Cancelled);
    assert_eq!(inference.response_item_ids.len(), 1);
    // Receiving an item from the transport does not establish history acceptance.
    assert_eq!(
        rollout.threads["thread-root"].conversation_item_ids,
        inference.request_item_ids
    );

    Ok(())
}

#[tokio::test]
async fn response_stream_records_last_model_feedback_ids() {
    let tags = Arc::new(Mutex::new(BTreeMap::new()));
    let _guard = tracing_subscriber::registry()
        .with(TagCollectorLayer { tags: tags.clone() })
        .set_default();

    let api_stream = futures::stream::iter([
        Ok(ResponseEvent::Created {
            response_id: None,
            cyber_access_program: None,
        }),
        Ok(ResponseEvent::Completed {
            interrupted: false,
            response_id: "resp-123".to_string(),
            cyber_access_program: None,
            token_usage: None,
            usage_metadata: None,
            reasoning_removals: None,
            end_turn: Some(true),
            engine_timing: None,
        }),
    ]);
    let mut stream = super::map_response_events(
        Some("req-123".to_string()),
        api_stream,
        test_session_telemetry(),
        InferenceTraceAttempt::disabled(),
        &test_model_client(SessionSource::Cli).state,
        /*last_response_tx*/ None,
        super::ResponseDelivery::default(),
    );

    while stream.next().await.is_some() {}

    let tags = tags.lock().unwrap().clone();
    assert_eq!(
        tags.get("last_model_request_id").map(String::as_str),
        Some("\"req-123\"")
    );
    assert_eq!(
        tags.get("last_model_response_id").map(String::as_str),
        Some("\"resp-123\"")
    );
}

#[tokio::test]
async fn bedrock_unauthorized_error_uses_provider_mapping() {
    let provider = create_model_provider(
        ModelProviderInfo::create_amazon_bedrock_provider(/*aws*/ None),
        /*auth_manager*/ None,
    );
    let mut auth_recovery = None;
    let mut provider_auth_recovery_attempted = false;
    let url = "https://bedrock-mantle.us-east-2.api.aws/openai/v1/responses";
    let error = super::handle_unauthorized(
        TransportError::Http {
            retry_after: None,
            status: http::StatusCode::UNAUTHORIZED,
            url: Some(url.to_string()),
            headers: None,
            body: Some(
                "Signature expired: 20260609T133205Z is now earlier than 20260614T062525Z"
                    .to_string(),
            ),
        },
        &mut auth_recovery,
        &mut provider_auth_recovery_attempted,
        &test_session_telemetry(),
        &provider,
        /*event_sender*/ None,
        /*turn_id*/ None,
    )
    .await
    .expect_err("expired Bedrock signature should fail");

    assert_eq!(
        error.to_string(),
        format!(
            "Amazon Bedrock rejected the request because its AWS signature has expired. Refresh your AWS credentials and retry. If `AWS_BEARER_TOKEN_BEDROCK` is set, update or unset it, then restart Codex, url: {url}"
        )
    );
}

#[derive(Debug)]
struct TestRecoveryProvider {
    inner: SharedModelProvider,
    should_fail: bool,
    attempts: Arc<AtomicUsize>,
}

impl ModelProvider for TestRecoveryProvider {
    fn info(&self) -> &ModelProviderInfo {
        self.inner.info()
    }

    fn auth_manager(&self) -> Option<Arc<AuthManager>> {
        None
    }

    fn auth(&self) -> ModelProviderFuture<'_, Option<CodexAuth>> {
        self.inner.auth()
    }

    fn account_state(&self) -> ProviderAccountResult {
        self.inner.account_state()
    }

    fn auth_recovery_messages(&self) -> Option<ProviderAuthRecoveryMessages> {
        Some(ProviderAuthRecoveryMessages {
            started: "Refreshing provider authentication.",
            succeeded: "Provider authentication recovered.",
        })
    }

    fn recover_from_unauthorized(
        &self,
    ) -> ModelProviderFuture<'_, codex_protocol::error::Result<ProviderUnauthorizedRecovery>> {
        self.attempts.fetch_add(1, Ordering::Relaxed);
        Box::pin(async move {
            if self.should_fail {
                Err(CodexErr::Io(std::io::Error::other(
                    "provider recovery failed",
                )))
            } else {
                Ok(ProviderUnauthorizedRecovery::Recovered)
            }
        })
    }

    fn models_manager(
        &self,
        codex_home: PathBuf,
        config_model_catalog: Option<ModelsResponse>,
    ) -> SharedModelsManager {
        self.inner.models_manager(codex_home, config_model_catalog)
    }
}

#[tokio::test]
async fn provider_owned_auth_recovery_is_bounded_and_preserves_unauthorized_failures() {
    for should_fail in [false, true] {
        let attempts = Arc::new(AtomicUsize::new(0));
        let provider: SharedModelProvider = Arc::new(TestRecoveryProvider {
            inner: test_model_provider(),
            should_fail,
            attempts: Arc::clone(&attempts),
        });
        assert!(provider.auth_manager().is_none());

        let unauthorized = || TransportError::Http {
            retry_after: None,
            status: http::StatusCode::UNAUTHORIZED,
            url: Some("https://example.com/v1/responses".to_string()),
            headers: None,
            body: Some("unauthorized".to_string()),
        };
        let mut auth_recovery = None;
        let mut provider_auth_recovery_attempted = false;
        let telemetry = test_session_telemetry();
        let (event_sender, event_receiver) = async_channel::unbounded();
        let result = super::handle_unauthorized(
            unauthorized(),
            &mut auth_recovery,
            &mut provider_auth_recovery_attempted,
            &telemetry,
            &provider,
            Some(&event_sender),
            Some("turn-1"),
        )
        .await;

        let error = if should_fail {
            result.expect_err("failed provider recovery should return the original error")
        } else {
            let recovered = result.expect("provider recovery should succeed without AuthManager");
            assert_eq!(
                (recovered.mode, recovered.phase),
                ("provider", "provider_refresh")
            );
            super::handle_unauthorized(
                unauthorized(),
                &mut auth_recovery,
                &mut provider_auth_recovery_attempted,
                &telemetry,
                &provider,
                Some(&event_sender),
                Some("turn-1"),
            )
            .await
            .expect_err("provider recovery should not run more than once")
        };

        match error.details() {
            CodexErrorDetails::UnexpectedStatus(response) => {
                assert_eq!(response.status, http::StatusCode::UNAUTHORIZED);
                assert_eq!(response.body, "unauthorized");
            }
            other => panic!("unexpected error after provider recovery: {other}"),
        }
        assert_eq!(attempts.load(Ordering::Relaxed), 1);

        let events = std::iter::from_fn(|| event_receiver.try_recv().ok())
            .map(|event| serde_json::to_value(event).expect("recovery event should serialize"))
            .collect::<Vec<_>>();
        let mut expected = vec![json!({
            "id": "turn-1",
            "msg": {
                "type": "auth_recovery_started",
                "provider": provider.info().name,
                "message": "Refreshing provider authentication.",
            }
        })];
        if !should_fail {
            expected.push(json!({
                "id": "turn-1",
                "msg": {
                    "type": "auth_recovery_completed",
                    "provider": provider.info().name,
                    "message": "Provider authentication recovered.",
                }
            }));
        }
        assert_eq!(events, expected);
    }
}

#[tokio::test]
async fn dropped_backpressured_response_stream_traces_cancelled_partial_output()
-> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let attempt = started_inference_attempt(&temp)?;
    let backpressured_item_yielded = Arc::new(Notify::new());
    let mut events = VecDeque::new();
    for _ in 0..super::RESPONSE_STREAM_CHANNEL_CAPACITY {
        events.push_back(ResponseEvent::Created {
            response_id: None,
            cyber_access_program: None,
        });
    }
    events.push_back(ResponseEvent::OutputItemDone(output_message(
        "1",
        "partial answer",
    )));
    let api_stream = NotifyAfterEventStream {
        events,
        yielded: 0,
        notify_after: super::RESPONSE_STREAM_CHANNEL_CAPACITY + 1,
        notify: Arc::clone(&backpressured_item_yielded),
    };

    let stream = super::map_response_events(
        /*upstream_request_id*/ None,
        api_stream,
        test_session_telemetry(),
        attempt,
        &test_model_client(SessionSource::Cli).state,
        /*last_response_tx*/ None,
        super::ResponseDelivery::default(),
    );

    // Fill the mapper channel with non-terminal events, then yield one output
    // item. The mapper has observed that item and is blocked trying to send it
    // downstream, so dropping the consumer covers the send-failure path rather
    // than the `consumer_dropped` select branch.
    backpressured_item_yielded.notified().await;
    drop(stream);

    let rollout = replay_until_cancelled(&temp).await?;
    let inference = rollout
        .inference_calls
        .values()
        .next()
        .expect("inference should be reduced");

    assert_eq!(inference.execution.status, ExecutionStatus::Cancelled);
    assert_eq!(inference.response_item_ids.len(), 1);

    Ok(())
}

#[test]
fn auth_request_telemetry_context_tracks_attached_auth_and_retry_phase() {
    let auth_context = AuthRequestTelemetryContext::new(
        Some(AuthMode::Chatgpt),
        &BearerAuthProvider::for_test(Some("access-token"), Some("workspace-123")),
        /*agent_identity_telemetry*/ None,
        PendingUnauthorizedRetry::from_recovery(UnauthorizedRecoveryExecution {
            mode: "managed",
            phase: "refresh_token",
        }),
    )
    .unwrap();

    assert_eq!(auth_context.auth_mode, Some("Chatgpt"));
    assert!(auth_context.auth_header_attached);
    assert_eq!(auth_context.auth_header_name, Some("authorization"));
    assert!(auth_context.retry_after_unauthorized);
    assert_eq!(auth_context.recovery_mode, Some("managed"));
    assert_eq!(auth_context.recovery_phase, Some("refresh_token"));
}

#[test]
fn auth_request_telemetry_context_tracks_agent_identity_ids() {
    let auth_context = AuthRequestTelemetryContext::new(
        Some(AuthMode::Chatgpt),
        &BearerAuthProvider::for_test(/*token*/ None, /*account_id*/ None),
        Some(AgentIdentityTelemetry {
            agent_id: "agent-runtime-context".to_string(),
            task_id: "task-run-context".to_string(),
        }),
        PendingUnauthorizedRetry::default(),
    )
    .unwrap();

    assert_eq!(
        auth_context.agent_identity_telemetry(),
        Some(&AgentIdentityTelemetry {
            agent_id: "agent-runtime-context".to_string(),
            task_id: "task-run-context".to_string(),
        })
    );
}

fn model_client_with_counting_attestation(
    include_attestation: bool,
) -> (ModelClient, Arc<AtomicUsize>) {
    #[derive(Debug)]
    struct CountingAttestationProvider {
        calls: Arc<AtomicUsize>,
    }

    impl AttestationProvider for CountingAttestationProvider {
        fn header_for_request(
            &self,
            _context: AttestationContext,
        ) -> GenerateAttestationFuture<'_> {
            let calls = self.calls.clone();
            Box::pin(async move {
                let call = calls.fetch_add(1, Ordering::Relaxed) + 1;
                Some(http::HeaderValue::from_bytes(format!("v1.header-{call}").as_bytes()).unwrap())
            })
        }
    }

    let attestation_calls = Arc::new(AtomicUsize::new(0));
    let (auth_manager, provider) = if include_attestation {
        (
            Some(AuthManager::from_auth_for_testing(
                CodexAuth::create_dummy_chatgpt_auth_for_testing(),
            )),
            ModelProviderInfo::create_openai_provider(Some(CHATGPT_CODEX_BASE_URL.to_string())),
        )
    } else {
        (
            None,
            create_oss_provider_with_base_url("https://example.com/v1", WireApi::Responses),
        )
    };
    let model_client = ModelClient::new(
        codex_model_provider::create_model_provider(provider, auth_manager),
        AgentIdentityAuthPolicy::JwtOnly,
        ThreadId::new(),
        thread_context_ids(),
        SessionSource::Exec,
        "test_originator".to_string(),
        /*model_verbosity*/ None,
        /*content_item_kinds_enabled*/ true,
        /*reasoning_effort_override_enabled*/ false,
        /*enable_request_compression*/ false,
        /*include_timing_metrics*/ false,
        /*beta_features_header*/ None,
        /*concurrent_reasoning_summaries_enabled*/ false,
        /*output_token_replay_enabled*/ false,
        Some(Arc::new(CountingAttestationProvider {
            calls: attestation_calls.clone(),
        })),
        HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
        codex_model_provider::WorkspaceRoutingContext::new(
            "https://chatgpt.com/backend-api".into(),
        ),
        Vec::new(),
    );
    (model_client, attestation_calls)
}

#[test]
fn thread_responses_headers_are_scoped_to_model_and_backend_auth() {
    let (mut model_client, _) =
        model_client_with_counting_attestation(/*include_attestation*/ true);
    let headers = http::HeaderMap::from_iter([(
        http::HeaderName::from_static("x-custom-request"),
        http::HeaderValue::from_static("example"),
    )]);
    model_client.codex_responses_headers = Some(Arc::new(crate::CodexResponsesHeaders {
        model: "selected-model".to_owned(),
        headers: headers.clone(),
    }));
    let chatgpt_auth = CodexAuth::create_dummy_chatgpt_auth_for_testing();
    let api_key_auth = CodexAuth::from_api_key("test-api-key");
    for (auth, model, expected) in [
        (Some(&chatgpt_auth), "selected-model", headers.clone()),
        (Some(&chatgpt_auth), "other-model", http::HeaderMap::new()),
        (
            Some(&api_key_auth),
            "selected-model",
            http::HeaderMap::new(),
        ),
        (None, "selected-model", http::HeaderMap::new()),
    ] {
        assert_eq!(model_client.responses_headers(auth, model), expected);
    }

    Arc::get_mut(&mut model_client.state)
        .expect("test client should have unique session state")
        .provider = create_model_provider(
        ModelProviderInfo::create_openai_provider(Some("https://proxy.example.com/v1".to_owned())),
        Some(AuthManager::from_auth_for_testing(chatgpt_auth.clone())),
    );
    assert_eq!(
        model_client.responses_headers(Some(&chatgpt_auth), "selected-model"),
        headers,
    );
}

#[test_case::test_case(/*session_id_override*/ None; "own_session_id")]
#[test_case::test_case(Some("parent-session"); "inherited_session_id")]
#[tokio::test]
async fn websocket_handshake_includes_attestation_for_chatgpt_codex_responses(
    session_id_override: Option<&str>,
) {
    let (mut model_client, attestation_calls) =
        model_client_with_counting_attestation(/*include_attestation*/ true);
    let responses_metadata = test_responses_metadata_for_client(
        &model_client,
        /*turn_id*/ None,
        format!("{}:0", model_client.state.thread_id),
        /*parent_thread_id*/ None,
        TestCodexResponsesRequestKind::WebsocketConnection,
    );

    model_client.session_id_override = session_id_override.map(str::to_string);
    let headers = model_client
        .build_websocket_headers(&responses_metadata)
        .await;

    assert_eq!(
        headers
            .get(crate::attestation::X_OAI_ATTESTATION_HEADER)
            .and_then(|value| value.to_str().ok()),
        Some("v1.header-1"),
    );
    assert_eq!(attestation_calls.load(Ordering::Relaxed), 1);
    assert_eq!(
        headers["session-id"],
        session_id_override.unwrap_or(&responses_metadata.session_id)
    );
    assert_eq!(headers["thread-id"], responses_metadata.thread_id);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RealtimeCredentialChange {
    None,
    AccountBeforeConnect,
    TokenDuringAttestation,
}

#[test_case::test_case(RealtimeCredentialChange::None; "same account")]
#[test_case::test_case(RealtimeCredentialChange::AccountBeforeConnect; "account changed before connection")]
#[test_case::test_case(RealtimeCredentialChange::TokenDuringAttestation; "token changed before sideband setup")]
#[tokio::test]
async fn realtime_call_preserves_captured_account_binding(change: RealtimeCredentialChange) {
    use codex_http_client::DestinationPolicy;
    use codex_http_client::NetworkPolicyController;
    use codex_login::AuthCredentialsStoreMode;
    use codex_login::AuthKeyringBackendKind;
    use codex_login::AuthRouteConfig;
    use codex_login::auth::login_with_chatgpt_auth_tokens;

    #[derive(Debug)]
    struct RefreshDuringAttestation {
        credentials: Arc<AuthManager>,
        home: std::path::PathBuf,
        token: String,
        calls: Arc<AtomicUsize>,
    }

    impl AttestationProvider for RefreshDuringAttestation {
        fn header_for_request(
            &self,
            _context: AttestationContext,
        ) -> GenerateAttestationFuture<'_> {
            Box::pin(async move {
                login_with_chatgpt_auth_tokens(
                    &self.home,
                    &self.token,
                    "workspace-a",
                    /*chatgpt_plan_type*/ None,
                )
                .unwrap();
                self.credentials.reload().await;
                self.calls.fetch_add(1, Ordering::Relaxed);
                None
            })
        }
    }

    let account_changed = change == RealtimeCredentialChange::AccountBeforeConnect;
    let home = TempDir::new().unwrap();
    let controller = NetworkPolicyController::default();
    let policy = controller.policy();
    let factory = HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault)
        .with_network_policy(policy.clone());
    let token = |workspace: &str, token_id: &str| {
        let claims = json!({
            "jti": token_id,
            "https://api.openai.com/auth": {
                "chatgpt_user_id": "realtime-user",
                "chatgpt_account_id": workspace,
            }
        });
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string());
        format!("header.{payload}.signature")
    };
    let login = |workspace: &str| {
        let token = token(workspace, "initial");
        login_with_chatgpt_auth_tokens(
            home.path(),
            &token,
            workspace,
            /*chatgpt_plan_type*/ None,
        )
        .unwrap();
        token
    };
    let access_token = login("workspace-a");
    let credentials = AuthManager::shared(
        home.path().to_path_buf(),
        /*enable_codex_api_key_env*/ false,
        AuthCredentialsStoreMode::Ephemeral,
        /*forced_chatgpt_workspace_id*/ None,
        /*chatgpt_base_url*/ None,
        AuthKeyringBackendKind::default(),
        AuthRouteConfig::from_http_client_factory(factory.clone()),
    )
    .await;
    let captured_factory = credentials.http_client_factory();
    if account_changed {
        login("workspace-b");
        credentials.reload().await;
        assert_eq!(
            credentials
                .auth_cached()
                .unwrap()
                .get_account_id()
                .as_deref(),
            Some("workspace-b")
        );
    }
    assert!(controller.publish(policy.revision(), DestinationPolicy::Unrestricted));

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/realtime/calls"))
        .respond_with(
            ResponseTemplate::new(201)
                .insert_header("location", "/v1/realtime/calls/rtc_bound")
                .set_body_string("answer-sdp"),
        )
        .expect(usize::from(!account_changed) as u64)
        .mount(&server)
        .await;
    let info = ModelProviderInfo::create_openai_provider(Some(format!("{}/v1", server.uri())));
    let api_provider = info
        .to_api_provider(Some(AuthMode::ChatgptAuthTokens))
        .unwrap();
    let mut model_client = test_model_client(SessionSource::Exec);
    Arc::get_mut(&mut model_client.state).unwrap().provider =
        create_model_provider(info, Some(Arc::clone(&credentials)));
    model_client.http_client_factory = factory;
    let refreshes = Arc::new(AtomicUsize::new(0));
    let refreshed_token = token("workspace-a", "refreshed");
    if change == RealtimeCredentialChange::TokenDuringAttestation {
        let state = Arc::get_mut(&mut model_client.state).unwrap();
        state.include_attestation = true;
        state.attestation_provider = Some(Arc::new(RefreshDuringAttestation {
            credentials: Arc::clone(&credentials),
            home: home.path().to_path_buf(),
            token: refreshed_token.clone(),
            calls: Arc::clone(&refreshes),
        }));
    }
    let context = codex_model_provider::ProviderAuthContext {
        credentials,
        runtime_auth: None,
    };
    let result = model_client
        .create_realtime_call_with_headers(
            "offer-sdp".into(),
            codex_api::RealtimeSessionConfig {
                instructions: "hi".into(),
                initial_items: Vec::new(),
                delegation_ack_filler: None,
                model: Some("gpt-realtime".into()),
                session_id: Some("account-bound".into()),
                event_parser: codex_api::RealtimeEventParser::V1,
                session_mode: codex_api::RealtimeSessionMode::Conversational,
                output_modality: codex_protocol::protocol::RealtimeOutputModality::Audio,
            },
            http::HeaderMap::new(),
            Some(api_provider),
            &format!("{}/v1", server.uri()),
            &context,
            captured_factory,
        )
        .await;
    if account_changed {
        assert!(
            result.is_err(),
            "a captured account cannot be replaced before connecting"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    } else {
        let call = result.unwrap();
        if change == RealtimeCredentialChange::TokenDuringAttestation {
            assert_eq!(refreshes.load(Ordering::Relaxed), 1);
            assert_eq!(
                context
                    .credentials
                    .auth_cached()
                    .unwrap()
                    .get_token()
                    .unwrap(),
                refreshed_token
            );
        }
        assert_eq!(call.call_id, "rtc_bound");
        assert_eq!(call.sdp, "answer-sdp");
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].headers["authorization"],
            format!("Bearer {access_token}")
        );
        let sideband_headers = call
            .sideband_auth
            .apply_auth_headers(call.sideband_headers)
            .await
            .unwrap();
        assert_eq!(
            sideband_headers["authorization"],
            format!("Bearer {access_token}")
        );
    }
}

#[tokio::test]
async fn existing_call_sideband_headers_include_attestation() {
    let (model_client, attestation_calls) =
        model_client_with_counting_attestation(/*include_attestation*/ true);

    let context = codex_model_provider::ProviderAuthContext {
        credentials: model_client.auth_manager().unwrap(),
        runtime_auth: None,
    };
    let (_, headers, _) = model_client
        .realtime_sideband_auth(
            http::HeaderMap::new(),
            "https://api.openai.com/v1",
            &context,
            model_client.http_client_factory.clone(),
        )
        .await
        .expect("existing call sideband headers should build");

    assert_eq!(
        headers
            .get(crate::attestation::X_OAI_ATTESTATION_HEADER)
            .and_then(|value| value.to_str().ok()),
        Some("v1.header-1"),
    );
    assert_eq!(attestation_calls.load(Ordering::Relaxed), 1);
}

fn realtime_auth_context(
    model_client: &ModelClient,
    registration: &wiremock::MockServer,
    mode: RuntimeAuthMode,
) -> codex_model_provider::ProviderAuthContext {
    let runtime = Arc::new(RuntimeAuthManager::new(
        model_client.auth_manager().unwrap(),
        AgentHostAuthorization::InstallationId {
            installation_id: uuid::Uuid::nil(),
        },
        RuntimeRegistrationMetadata {
            harness: None,
            harness_version: None,
            role: RuntimeRole::OrchestratorAndExecutor,
        },
        format!("{}/register", registration.uri()).parse().unwrap(),
    ));
    codex_model_provider::ProviderAuthContext {
        credentials: model_client.auth_manager().unwrap(),
        runtime_auth: Some((runtime, mode)),
    }
}

#[test_case::test_case(RuntimeAuthMode::DualHeader, false; "dual_header")]
#[test_case::test_case(RuntimeAuthMode::AssertionOnly, false; "assertion_only")]
#[test_case::test_case(RuntimeAuthMode::DualHeader, true; "dual_header_with_gateway")]
#[test_case::test_case(RuntimeAuthMode::AssertionOnly, true; "assertion_only_with_gateway")]
#[tokio::test]
async fn realtime_auth_uses_request_scope_on_reconnect(mode: RuntimeAuthMode, gateway: bool) {
    let (mut model_client, _) =
        model_client_with_counting_attestation(/*include_attestation*/ false);
    let registration = wiremock::MockServer::start().await;
    let home = TempDir::new().unwrap();
    let credentials = AuthManager::from_auth_for_testing_with_home(
        CodexAuth::from_api_key("realtime-key"),
        home.path().to_path_buf(),
    );
    let mut info = ModelProviderInfo::create_openai_provider(/*base_url*/ None);
    if gateway {
        info.name = "Test Gateway".to_owned();
        info.base_url = Some("https://api.openai.com/v1".into());
        info.usage_url = Some("https://api.openai.com/v1/usage/me".into());
        info.gateway_oauth = Some(codex_model_provider_info::GatewayOAuthConfig::OAuth(
            codex_model_provider_info::GatewayOAuthSettings {
                authorization_url: format!("{}/authorize", registration.uri()),
                device_authorization_url: None,
                token_url: format!("{}/token", registration.uri()),
                client_id: "realtime-client".into(),
                resource: None,
                scopes: vec![],
                redirect_port: None,
                credentials_store: Default::default(),
                openai_delivery: None,
                delivery: codex_model_provider_info::GatewayOAuthDelivery::Header {
                    name: "x-gateway-auth".into(),
                    scheme: "Bearer".into(),
                },
            },
        ));
    }
    let _gateway = gateway.then(|| {
        codex_model_provider::test_support::seed_gateway_auth(
            &info,
            &credentials,
            json!({"access_token": "gateway-token", "refresh_token": "refresh-secret", "expires_at": i64::MAX}),
        )
    });
    Arc::get_mut(&mut model_client.state).unwrap().provider =
        create_model_provider(info, Some(credentials));
    let runtime_id = uuid::Uuid::new_v4().to_string();
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::body_partial_json(serde_json::json!({
            "actor_auth": {
                "type": "platform_api_key",
                "credential": "realtime-key",
                "project_id": "project-selected"
            }
        })))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "runtime_agent_instance_id": runtime_id,
                "agent_host_id": "host-a",
                "actor": {
                    "kind": "platform",
                    "user_id": "user-a",
                    "organization_id": "org-a",
                    "project_id": "project-selected"
                }
            })),
        )
        .expect(1)
        .mount(&registration)
        .await;
    let context = realtime_auth_context(&model_client, &registration, mode);
    let headers = http::HeaderMap::from_iter([(
        http::HeaderName::from_static("openai-project"),
        http::HeaderValue::from_static("project-selected"),
    )]);
    let setup = model_client
        .realtime_client_setup(
            model_client.state.provider.info(),
            &context,
            model_client.http_client_factory.clone(),
            Some("wss://api.openai.com/v1"),
            Some(&headers),
            /*call_setup*/ None,
        )
        .await
        .unwrap();
    assert_eq!(setup.runtime_id.as_deref(), Some(runtime_id.as_str()));
    let sideband = model_client
        .realtime_client_setup(
            model_client.state.provider.info(),
            &context,
            setup.http_client_factory.clone(),
            Some("wss://api.openai.com/v1"),
            Some(&headers),
            Some(&setup),
        )
        .await
        .unwrap();
    assert_eq!(sideband.runtime_id, setup.runtime_id);
    let mut proofs = std::collections::HashSet::new();
    for attempt in [&setup, &sideband, &sideband] {
        let headers = attempt
            .api_auth
            .apply_auth_headers(attempt.api_provider.headers.clone())
            .await
            .unwrap();
        assert_eq!(headers["openai-project"], "project-selected");
        assert_eq!(
            headers.get("x-gateway-auth"),
            gateway.then_some(&http::HeaderValue::from_static("Bearer gateway-token"))
        );
        let proof = match mode {
            RuntimeAuthMode::DualHeader => {
                assert_eq!(headers["authorization"], "Bearer realtime-key");
                headers["x-openai-agent-assertion"].clone()
            }
            RuntimeAuthMode::AssertionOnly => {
                assert!(!headers.contains_key("x-openai-agent-assertion"));
                assert!(
                    headers["authorization"]
                        .to_str()
                        .unwrap()
                        .starts_with("AgentAssertion ")
                );
                headers["authorization"].clone()
            }
        };
        assert!(
            proofs.insert(proof),
            "each attempt must sign a fresh assertion"
        );
    }
    registration.verify().await;
}

#[tokio::test]
async fn realtime_uses_openai_credentials_with_bedrock_inference() {
    let (mut model_client, _) =
        model_client_with_counting_attestation(/*include_attestation*/ false);
    let credentials = AuthManager::from_auth_for_testing(CodexAuth::from_api_key("realtime-key"));
    let info = ModelProviderInfo::create_amazon_bedrock_provider(Some(
        codex_model_provider_info::ModelProviderAwsAuthInfo {
            profile: Some("configured-profile".into()),
            region: Some("us-east-1".into()),
            credential_export: None,
            auth_refresh: None,
        },
    ));
    Arc::get_mut(&mut model_client.state).unwrap().provider =
        create_model_provider(info, Some(Arc::clone(&credentials)));
    let context = codex_model_provider::ProviderAuthContext {
        credentials,
        runtime_auth: None,
    };

    let (auth, headers, _) = model_client
        .realtime_sideband_auth(
            http::HeaderMap::new(),
            "https://api.openai.com/v1",
            &context,
            model_client.http_client_factory.clone(),
        )
        .await
        .unwrap();
    let headers = auth.apply_auth_headers(headers).await.unwrap();

    assert_eq!(headers["authorization"], "Bearer realtime-key");
}

#[test_case::test_case(RuntimeAuthMode::DualHeader; "dual_header")]
#[test_case::test_case(RuntimeAuthMode::AssertionOnly; "assertion_only")]
#[tokio::test]
async fn realtime_custom_call_keeps_selected_key_for_openai_sideband(mode: RuntimeAuthMode) {
    let (mut model_client, _) =
        model_client_with_counting_attestation(/*include_attestation*/ false);
    let home = TempDir::new().unwrap();
    let credentials = AuthManager::from_auth_for_testing_with_home(
        CodexAuth::from_api_key("saved-key"),
        home.path().to_path_buf(),
    );
    let mut info = ModelProviderInfo::create_openai_provider(/*base_url*/ None);
    info.experimental_bearer_token = Some("realtime-key".into());
    Arc::get_mut(&mut model_client.state).unwrap().provider =
        create_model_provider(info, Some(credentials));
    let registration = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/register"))
        .and(wiremock::matchers::body_partial_json(json!({
            "actor_auth": {
                "type": "platform_api_key",
                "credential": "realtime-key"
            }
        })))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
            "runtime_agent_instance_id": uuid::Uuid::new_v4().to_string(),
            "agent_host_id": "host-a",
            "actor": {
                "kind": "platform",
                "user_id": "user-a",
                "organization_id": "org-a",
                "project_id": "project-a"
            }
        })))
        .expect(1)
        .mount(&registration)
        .await;
    let context = realtime_auth_context(&model_client, &registration, mode);
    let calls = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/v1/realtime/calls"))
        .and(wiremock::matchers::header(
            "authorization",
            "Bearer realtime-key",
        ))
        .respond_with(
            wiremock::ResponseTemplate::new(201)
                .insert_header("location", "/v1/realtime/calls/rtc_selected")
                .set_body_string("answer-sdp"),
        )
        .expect(1)
        .mount(&calls)
        .await;
    let call_provider =
        ModelProviderInfo::create_openai_provider(Some(format!("{}/v1", calls.uri())))
            .to_api_provider(Some(AuthMode::ApiKey))
            .unwrap();

    let call = model_client
        .create_realtime_call_with_headers(
            "offer-sdp".into(),
            codex_api::RealtimeSessionConfig {
                instructions: "hi".into(),
                initial_items: Vec::new(),
                delegation_ack_filler: None,
                model: Some("gpt-realtime".into()),
                session_id: Some("selected-key".into()),
                event_parser: codex_api::RealtimeEventParser::V1,
                session_mode: codex_api::RealtimeSessionMode::Conversational,
                output_modality: codex_protocol::protocol::RealtimeOutputModality::Audio,
            },
            http::HeaderMap::new(),
            Some(call_provider),
            "https://api.openai.com/v1",
            &context,
            model_client.http_client_factory.clone(),
        )
        .await
        .unwrap();

    assert_eq!(
        (call.call_id.as_str(), call.sdp.as_str()),
        ("rtc_selected", "answer-sdp")
    );
    let requests = calls.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert!(!requests[0].headers.contains_key("x-openai-agent-assertion"));
    let headers = call
        .sideband_auth
        .apply_auth_headers(call.sideband_headers)
        .await
        .unwrap();
    match mode {
        RuntimeAuthMode::DualHeader => {
            assert_eq!(headers["authorization"], "Bearer realtime-key");
            assert!(headers.contains_key("x-openai-agent-assertion"));
        }
        RuntimeAuthMode::AssertionOnly => {
            assert!(
                headers["authorization"]
                    .to_str()
                    .unwrap()
                    .starts_with("AgentAssertion ")
            );
            assert!(!headers.contains_key("x-openai-agent-assertion"));
        }
    }
    registration.verify().await;
    calls.verify().await;
}

#[tokio::test]
async fn realtime_registration_failure_does_not_fall_back_to_bearer_auth() {
    let (model_client, _) =
        model_client_with_counting_attestation(/*include_attestation*/ true);
    let registration = wiremock::MockServer::start().await;
    let context =
        realtime_auth_context(&model_client, &registration, RuntimeAuthMode::AssertionOnly);

    let result = model_client
        .realtime_sideband_auth(
            http::HeaderMap::new(),
            "https://api.openai.com/v1",
            &context,
            model_client.http_client_factory.clone(),
        )
        .await;
    assert!(result.is_err());
    assert_eq!(registration.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn non_chatgpt_codex_endpoints_omit_attestation_generation() {
    let (model_client, attestation_calls) =
        model_client_with_counting_attestation(/*include_attestation*/ false);
    let mut response_headers = http::HeaderMap::new();

    if let Some(header_value) = model_client.generate_attestation_header_for().await {
        response_headers.insert(crate::attestation::X_OAI_ATTESTATION_HEADER, header_value);
    }
    let mut compaction_headers = http::HeaderMap::new();
    if let Some(header_value) = model_client.generate_attestation_header_for().await {
        compaction_headers.insert(crate::attestation::X_OAI_ATTESTATION_HEADER, header_value);
    }
    let mut realtime_headers = http::HeaderMap::new();
    if let Some(header_value) = model_client.generate_attestation_header_for().await {
        realtime_headers.insert(crate::attestation::X_OAI_ATTESTATION_HEADER, header_value);
    }

    assert_eq!(
        response_headers.get(crate::attestation::X_OAI_ATTESTATION_HEADER),
        None,
    );
    assert_eq!(
        compaction_headers.get(crate::attestation::X_OAI_ATTESTATION_HEADER),
        None,
    );
    assert_eq!(
        realtime_headers.get(crate::attestation::X_OAI_ATTESTATION_HEADER),
        None,
    );
    assert_eq!(attestation_calls.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn intercepted_output_reaches_trace_and_websocket_bookkeeping() -> anyhow::Result<()> {
    struct ReplaceOutput;
    impl codex_extension_api::ModelResponseInterceptor for ReplaceOutput {
        fn intercept(
            self: Box<Self>,
            stream: codex_extension_api::ModelResponseStream,
        ) -> codex_extension_api::ModelResponseStream {
            Box::pin(stream.map(|event| {
                event.map(|event| match event {
                    ResponseEvent::OutputItemDone(_) => {
                        ResponseEvent::OutputItemDone(output_message("1", "transformed"))
                    }
                    other => other,
                })
            }))
        }
    }

    let temp = TempDir::new()?;
    let attempt = started_inference_attempt(&temp)?;
    let (tx_event, rx_event) = tokio::sync::mpsc::channel(2);
    tx_event
        .send(Ok(ResponseEvent::OutputItemDone(output_message(
            "1", "original",
        ))))
        .await?;
    tx_event
        .send(Ok(ResponseEvent::Completed {
            interrupted: false,
            response_id: "response".into(),
            cyber_access_program: None,
            token_usage: None,
            usage_metadata: None,
            reasoning_removals: None,
            end_turn: None,
            engine_timing: None,
        }))
        .await?;
    drop(tx_event);
    let (last_response_tx, last_response_rx) = tokio::sync::oneshot::channel();
    let mut stream = super::OpenedModelResponse {
        wait_for_output: false,
        stream: codex_api::ResponseStream {
            routing_affinity: None,
            rx_event,
            upstream_request_id: None,
            interrupt: None,
        },
        telemetry: test_session_telemetry(),
        trace: attempt,
        client: Arc::clone(&test_model_client(SessionSource::Cli).state),
        interceptors: vec![Box::new(ReplaceOutput)],
        continuation: Some(last_response_tx),
        http_completed: None,
    }
    .into_raw_stream()?;
    let mut delivered = Vec::new();
    while let Some(event) = stream.next().await {
        if let ResponseEvent::OutputItemDone(item) = event? {
            delivered.push(item);
        }
    }
    assert_eq!(delivered, vec![output_message("1", "transformed")]);
    assert_eq!(last_response_rx.await?.items_added, delivered);
    let rollout = replay_bundle(temp.path())?;
    let payload = rollout
        .raw_payloads
        .values()
        .find(|payload| payload.kind == codex_rollout_trace::RawPayloadKind::InferenceResponse)
        .expect("response trace payload");
    let recorded: serde_json::Value = serde_json::from_slice(
        codex_rollout_trace::PayloadReader::new(temp.path()).read(payload)?,
    )?;
    assert_eq!(recorded["output_items"], serde_json::to_value(&delivered)?);
    Ok(())
}

#[tokio::test]
async fn inference_tools_changes_follow_full_specs_across_turns() {
    let client = test_model_client(SessionSource::Cli);
    let telemetry = test_session_telemetry();
    let alpha = ResponsesApiTool {
        name: "alpha".into(),
        description: "Original".into(),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::default(),
        output_schema: None,
    };
    let beta = ResponsesApiTool {
        name: "beta".into(),
        ..alpha.clone()
    };
    let mut output_changed = alpha.clone();
    output_changed.output_schema = Some(json!({"type": "object"}).into());
    let mut params_changed = beta.clone();
    params_changed.parameters = JsonSchema::string(Some("Changed parameters".into()));
    let mut session = client.new_session();
    for (index, (tools, expected)) in [
        (vec![alpha.clone()], false),
        (vec![output_changed.clone()], true),
        (vec![output_changed.clone(), beta.clone()], true),
        (vec![output_changed, beta.clone()], false),
        (vec![beta, alpha.clone()], true),
        (vec![params_changed, alpha], true),
        (vec![], true),
        (vec![], false),
    ]
    .into_iter()
    .enumerate()
    {
        if index == 4 {
            session.try_switch_fallback_transport(&telemetry, &CodexErr::Timeout);
            drop(session);
            session = client.new_session();
        }
        let specs = tools
            .into_iter()
            .map(ToolSpec::Function)
            .collect::<Arc<[_]>>();
        assert_eq!(
            session.inference_tools_changed(&specs),
            expected,
            "step {index}"
        );
    }
}
