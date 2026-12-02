use anyhow::Result;
use codex_api::ApiError;
use codex_context_fragments::RenderedFragment;
use codex_core::cyber_access_program::ApiKeyCyberAccessPrograms;
use codex_extension_api::ContextualUserFragment;
use codex_extension_api::ExtensionMetrics;
use codex_guardian_context::PreviousReviews;
use codex_http_client::HttpClientFactory;
use codex_http_client::OutboundProxyPolicy;
use codex_login::AgentIdentityAuthPolicy;
use codex_login::AuthHeaders;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_login::ExternalAuth;
use codex_login::ExternalAuthFuture;
use codex_login::ExternalAuthRefreshContext;
use codex_model_provider::create_model_provider;
use codex_model_provider_info::ModelProviderInfo;
use codex_prompts::GuardianClassifierInstructions;
use codex_protocol::ResponseItemId;
use codex_protocol::ThreadId;
use codex_protocol::TranscriptFormat;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::protocol::SessionSource;
use codex_protocol::turn_input::CyberAccessProgram;
use codex_thread_context_ids_test_support::thread_context_ids;
use core_test_support::responses;
use core_test_support::responses::WebSocketConnectionConfig;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_completed_with_tokens;
use core_test_support::responses::ev_model_verification_metadata;
use core_test_support::responses::ev_output_text_delta;
use core_test_support::skip_if_no_network;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::net::TcpStream;
use uuid::Uuid;

use super::CLASSIFICATION_TOKEN_USAGE_METRIC;
use super::INITIAL_WEBSOCKET_CONNECTIONS;
use super::LunaSampler;
use super::LunaSamplerConfig;
use super::LunaSamplerError;
use super::LunaSamplingRequest;

#[path = "request_tests.rs"]
mod request;
#[path = "retained_sampling_tests.rs"]
mod retained;
#[path = "sampler_routing_tests.rs"]
mod routing;

impl LunaSampler {
    // Drive the production retained sampler to completion for transport tests. Tests of
    // early publication poll sample_retained directly so they can hold the stream open.
    pub(in crate::async_scorer) async fn sample(
        &self,
        mut request: LunaSamplingRequest,
    ) -> Result<String, LunaSamplerError> {
        let evidence = std::mem::take(&mut request.input)
            .into_iter()
            .map(codex_history::ResponseItemEnvelope::new)
            .collect();
        let (input, input_tokens) =
            Self::finish_input(&request, LunaSampler::prepare_setup(&request), evidence);
        let (ready, score) = tokio::sync::oneshot::channel();
        let sample = super::ConversationSample {
            input: crate::async_scorer::request::PreparedRequest {
                input,
                input_tokens,
                max_input_tokens: self.max_input_tokens(),
                existing_context_tokens: 0,
                cursor: codex_guardian_context::TranscriptCursor {
                    parent_history_version: 0,
                    transcript_entry_count: 1,
                },
                truncations: Vec::new(),
                section_costs: Vec::new(),
            },
            sampling: request,
        };
        let (_, score) = tokio::join!(self.sample_retained(sample, ready), score);
        score
            .expect("retained sampler publishes its result")
            .map(super::SampledScore::accept)
    }

    /// Waits for warm sockets to enter the client pool, beyond the server handshake.
    pub(in crate::async_scorer) async fn wait_for_prewarm(&self, timeout: Duration) -> Result<()> {
        tokio::time::timeout(timeout, async {
            while self.connections.idle_connections.lock().unwrap().len()
                < INITIAL_WEBSOCKET_CONNECTIONS
            {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        Ok(())
    }
}

fn assert_connection_metadata(
    server: &responses::WebSocketTestServer,
    expected_lineage: &[(&str, Option<&str>)],
) -> Result<String> {
    let handshake = server.single_handshake();
    let thread_id = handshake.header("thread-id").expect("classifier thread ID");
    ThreadId::from_string(&thread_id)?;
    assert_ne!(thread_id, "thread-1");
    assert_eq!(
        [
            handshake.header("x-client-request-id"),
            handshake.header("x-openai-subagent"),
            handshake.header("x-codex-window-id"),
        ],
        [
            Some(thread_id.clone()),
            Some("guardian".to_owned()),
            Some(format!("{thread_id}:0")),
        ]
    );
    let requests = server.single_connection();
    assert_eq!(requests.len(), expected_lineage.len());
    for (request, (parent_turn_id, root_turn_id)) in requests.iter().zip(expected_lineage) {
        let mut metadata = request.body_json()["client_metadata"].clone();
        let turn_id = metadata["turn_id"]
            .as_str()
            .expect("classifier turn ID")
            .to_owned();
        assert_eq!(Uuid::parse_str(&turn_id)?.get_version_num(), 7);
        assert_ne!(turn_id.as_str(), *parent_turn_id);
        metadata["x-codex-turn-metadata"] = serde_json::from_str(
            metadata["x-codex-turn-metadata"]
                .as_str()
                .expect("serialized turn metadata"),
        )?;
        let mut expected = json!({
            "session_id": "session-1",
            "thread_id": thread_id,
            "turn_id": turn_id,
            "parent_turn_id": parent_turn_id,
            "x-openai-subagent": "guardian",
            "x-codex-window-id": format!("{thread_id}:0"),
            "ws_request_header_x_openai_internal_codex_responses_lite": "true",
            "x-codex-turn-metadata": {
                "session_id": "session-1",
                "thread_id": thread_id,
                "guardian_classifier_source_thread_id": "thread-1",
                "turn_id": turn_id,
                "parent_turn_id": parent_turn_id,
                "thread_source": "guardian_classifier",
                "turn_trigger": "guardian_classifier",
            },
        });
        if let Some(root_turn_id) = root_turn_id {
            expected["root_turn_id"] = json!(root_turn_id);
            expected["x-codex-turn-metadata"]["root_turn_id"] = json!(root_turn_id);
        }
        assert_eq!(metadata, expected);
    }
    Ok(thread_id)
}

#[derive(Clone, Copy)]
pub(in crate::async_scorer) enum ProxyPrewarmLimit {
    AllConnections,
    StopAfter { ready_connections: usize },
}

pub(super) async fn proxy_websocket_servers(
    servers: &[&responses::WebSocketTestServer],
) -> Result<String> {
    proxy_websocket_servers_with_prewarm_limit(servers, ProxyPrewarmLimit::AllConnections).await
}

async fn proxy_websocket_servers_with_prewarm_limit(
    servers: &[&responses::WebSocketTestServer],
    prewarm_limit: ProxyPrewarmLimit,
) -> Result<String> {
    proxy_websocket_servers_with_http(servers, prewarm_limit, /*http_url*/ None).await
}

pub(in crate::async_scorer) async fn proxy_websocket_servers_with_http(
    servers: &[&responses::WebSocketTestServer],
    prewarm_limit: ProxyPrewarmLimit,
    http_url: Option<&str>,
) -> Result<String> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let targets = servers
        .iter()
        .map(|server| server.uri().trim_start_matches("ws://").to_owned())
        .collect::<Vec<_>>();
    let http_target = http_url.map(|url| url.trim_start_matches("http://").to_owned());
    tokio::spawn(async move {
        let mut index = 0;
        let mut failed_prewarm = false;
        while let Ok((mut incoming, _)) = listener.accept().await {
            let mut method = [0; 4];
            if incoming.read_exact(&mut method).await.is_err() {
                continue;
            }
            let target = if &method == b"GET " {
                if let ProxyPrewarmLimit::StopAfter { ready_connections } = prewarm_limit
                    && index == ready_connections
                    && !failed_prewarm
                {
                    failed_prewarm = true;
                    continue;
                }
                let target = targets.get(index).cloned();
                index += 1;
                target
            } else {
                http_target.clone()
            };
            let Some(target) = target else {
                continue;
            };
            tokio::spawn(async move {
                let Ok(mut outgoing) = TcpStream::connect(target).await else {
                    return;
                };
                if outgoing.write_all(&method).await.is_err() {
                    return;
                }
                let _ = tokio::io::copy_bidirectional(&mut incoming, &mut outgoing).await;
            });
        }
    });
    Ok(format!("http://{address}/v1"))
}

pub(in crate::async_scorer) fn sampler_config(base_url: String) -> LunaSamplerConfig {
    LunaSamplerConfig {
        quote_guardian_replies: false,
        api_key_cyber_access_programs: ApiKeyCyberAccessPrograms::Disabled,
        inherit_parent_cyber_access_program: true,
        workspace_routing: codex_model_provider::WorkspaceRoutingContext::new(
            "https://chatgpt.com/backend-api".into(),
        ),
        provider: create_model_provider(
            ModelProviderInfo::create_openai_provider(Some(base_url)),
            Some(AuthManager::from_auth_for_testing(CodexAuth::from_api_key(
                "test-api-key",
            ))),
        ),
        http_client_factory: HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
        agent_identity_policy: AgentIdentityAuthPolicy::JwtOnly,
        session_source: SessionSource::Exec,
        session_id: "session-1".to_owned(),
        thread_id: "thread-1".to_owned(),
        originator: Some("guardian-v2-test".to_owned()),

        service_tier: None,
        guardian_catalog: None,
        luna_compaction_hash: None,
        max_input_tokens: codex_guardian_context::DEFAULT_MAX_INPUT_TOKENS,
        metrics: None,
    }
}

pub(super) async fn connect_sampler(config: LunaSamplerConfig) -> Result<LunaSampler> {
    let sampler = LunaSampler::new(config);
    sampler.prewarm().await;
    Ok(sampler)
}

fn classifier_instructions() -> RenderedFragment {
    GuardianClassifierInstructions::new(
        TranscriptFormat::Line,
        "Classify using {{ tenant_policy_config }}.",
        "the tenant policy",
        "Return high for high risk or low for low risk.",
        /*max_tokens*/ None,
    )
    .render_fragment()
}

fn assert_classifier_instructions(request: &serde_json::Value) {
    let mut instructions = request["input"][1].clone();
    instructions.as_object_mut().unwrap().remove("id");
    assert_eq!(
        instructions,
        json!({
            "type": "message",
            "role": "developer",
            "content": [{
                "type": "input_text",
                "text": "Classify using the tenant policy.\n\nReturn high for high risk or low for low risk.",
            }],
            "internal_chat_message_metadata_passthrough": {
                "content_item_kinds": ["guardian.classifier_instructions"],
                "content_item_metadata": [{
                    "provenance": {"type": "harness", "hook": false},
                }],
            },
        })
    );
}

pub(in crate::async_scorer) fn sample_request(parent_turn_id: &str) -> LunaSamplingRequest {
    LunaSamplingRequest {
        context_ids: thread_context_ids(),
        cyber_access_program: None,
        parent_response_id: None,
        instructions: classifier_instructions(),
        input: vec![responses::user_message_item(
            "The user requested a README summary.",
        )],
        parent_compaction: None,
        reasoning_effort: ReasoningEffort::None,
        parent_turn_id: parent_turn_id.to_owned(),
        root_turn_id: None,
        usage: None,
        pending_score: None,
        turn_id: Uuid::now_v7(),
    }
}

#[tokio::test]
async fn classifier_preserves_api_key_cyber_program_policy() -> Result<()> {
    skip_if_no_network!(Ok(()));
    for policy in [
        ApiKeyCyberAccessPrograms::Enabled,
        ApiKeyCyberAccessPrograms::Disabled,
        ApiKeyCyberAccessPrograms::UnsupportedProvider,
    ] {
        let server = responses::start_mock_server().await;
        let response = responses::mount_sse_once(
            &server,
            responses::sse(vec![
                ev_assistant_message("score", "low"),
                ev_completed("score"),
            ]),
        )
        .await;
        let mut config = sampler_config(server.uri());
        config.api_key_cyber_access_programs = policy;
        let sampler = LunaSampler::new(config);
        let mut request = sample_request("parent");
        request.cyber_access_program = Some(CyberAccessProgram::DaybreakRed);
        let result = sampler.sample(request).await;
        match policy {
            ApiKeyCyberAccessPrograms::Disabled => {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("Cyber access programs are disabled for this API-key session.")
                );
                assert!(response.requests().is_empty());
            }
            ApiKeyCyberAccessPrograms::Enabled | ApiKeyCyberAccessPrograms::UnsupportedProvider => {
                assert_eq!(result?, "low");
                let expected = match policy {
                    ApiKeyCyberAccessPrograms::Enabled => Some(json!({"cyber": "daybreak_blue"})),
                    ApiKeyCyberAccessPrograms::UnsupportedProvider => None,
                    ApiKeyCyberAccessPrograms::Disabled => unreachable!(),
                };
                assert_eq!(
                    response
                        .single_request()
                        .body_json()
                        .get("access_programs")
                        .cloned(),
                    expected,
                );
            }
        }
    }
    Ok(())
}

type RecordedMetric = (String, i64, Vec<(String, String)>);

#[derive(Default)]
pub(in crate::async_scorer) struct RecordingMetrics(
    pub(in crate::async_scorer) Mutex<Vec<RecordedMetric>>,
    pub(in crate::async_scorer) tokio::sync::Notify,
);

impl RecordingMetrics {
    pub(in crate::async_scorer) fn assert_outcome(
        &self,
        outcome: &str,
        attempts: i64,
        failure_reason: &str,
    ) {
        let tags = json!([
            ["outcome", outcome],
            ["attempt_count", attempts.to_string()],
            ["retried", if attempts > 1 { "true" } else { "false" }],
            ["failure_reason", failure_reason]
        ]);
        let samples = self.0.lock().unwrap();
        for (name, value) in [
            ("codex.guardian_v2.sampling.attempt_count", attempts),
            ("codex.guardian_v2.sampling.retry_outcome", 1),
        ] {
            assert_eq!(
                json!(
                    samples
                        .iter()
                        .filter(|metric| metric.0 == name)
                        .map(|metric| (&metric.1, &metric.2))
                        .collect::<Vec<_>>()
                ),
                json!([[value, tags]]),
            );
        }
    }

    fn retries(&self) -> serde_json::Value {
        let samples = self.0.lock().unwrap();
        let mut retries = samples
            .iter()
            .filter(|metric| metric.0 == "codex.guardian_v2.sampling.retry")
            .map(|metric| (&metric.1, &metric.2))
            .collect::<Vec<_>>();
        retries.sort();
        json!(retries)
    }
}

impl ExtensionMetrics for RecordingMetrics {
    fn histogram_with_boundaries(
        &self,
        name: &str,
        value: i64,
        _boundaries: &[f64],
        tags: &[(&str, &str)],
    ) {
        self.histogram(name, value, tags);
    }

    fn counter(&self, name: &str, inc: i64, tags: &[(&str, &str)]) {
        self.histogram(name, inc, tags);
        if name == "codex.guardian_v2.sampling.retry_outcome" {
            self.1.notify_one();
        }
    }

    fn histogram(&self, name: &str, value: i64, tags: &[(&str, &str)]) {
        if name == "codex.guardian_v2.connection.duration_ms" {
            return;
        }
        self.0.lock().unwrap().push((
            name.to_owned(),
            value,
            tags.iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect(),
        ));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sampler_records_token_usage_after_classification() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let events = vec![
        ev_output_text_delta("low"),
        ev_completed_with_tokens("response-1", /*total_tokens*/ 37),
    ];
    let mut connections = vec![Vec::new(); INITIAL_WEBSOCKET_CONNECTIONS - 1];
    connections.push(vec![events]);
    let server = responses::start_websocket_server(connections).await;
    let metrics = Arc::new(RecordingMetrics::default());
    let mut config = sampler_config(format!(
        "http://{}/v1",
        server.uri().trim_start_matches("ws://")
    ));
    config.metrics = Some(metrics.clone());
    let sampler = connect_sampler(config).await?;

    assert_eq!(sampler.sample(sample_request("turn-1")).await?, "low");
    tokio::time::timeout(Duration::from_secs(2), async {
        while metrics
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|metric| metric.0 == CLASSIFICATION_TOKEN_USAGE_METRIC)
            .count()
            < 7
        {
            tokio::task::yield_now().await;
        }
    })
    .await?;

    assert_eq!(
        metrics
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|metric| metric.0 == CLASSIFICATION_TOKEN_USAGE_METRIC)
            .cloned()
            .collect::<Vec<_>>(),
        [
            ("total", 37),
            ("input", 37),
            ("cached_input", 0),
            ("cache_write_input", 0),
            ("non_cached_input", 37),
            ("output", 0),
            ("reasoning_output", 0),
        ]
        .map(|(token_type, value)| (
            CLASSIFICATION_TOKEN_USAGE_METRIC.to_owned(),
            value,
            vec![("token_type".to_owned(), token_type.to_owned())],
        ))
    );

    Ok(())
}

struct RefreshableAuth(std::sync::Mutex<&'static str>);
impl ExternalAuth for RefreshableAuth {
    fn resolve(&self) -> ExternalAuthFuture<'_, CodexAuth> {
        Box::pin(async { Ok(CodexAuth::from_api_key(*self.0.lock().expect("auth"))) })
    }
    fn refresh(&self, _: ExternalAuthRefreshContext) -> ExternalAuthFuture<'_, CodexAuth> {
        *self.0.lock().expect("auth") = "refreshed";
        self.resolve()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn classifier_sends_guardian_header_only_with_codex_backend_auth() -> Result<()> {
    skip_if_no_network!(Ok(()));

    for (auth, base_path, expected_header, expected_service_tier) in [
        (
            CodexAuth::create_dummy_chatgpt_auth_for_testing(),
            "/backend-api/codex",
            Some("classifier"),
            None,
        ),
        (
            CodexAuth::Headers(AuthHeaders::new(http::HeaderMap::new())),
            "/api/codex",
            Some("classifier"),
            None,
        ),
        (
            CodexAuth::from_api_key("test-api-key"),
            "/api/codex",
            None,
            Some("priority"),
        ),
        (
            CodexAuth::create_dummy_chatgpt_auth_for_testing(),
            "/v1",
            Some("classifier"),
            None,
        ),
        (
            CodexAuth::from_api_key("test-api-key"),
            "/v1",
            None,
            Some("priority"),
        ),
    ] {
        let events = vec![
            ev_assistant_message("classification", "low"),
            ev_completed("response-1"),
        ];
        let mut connections = vec![Vec::new(); INITIAL_WEBSOCKET_CONNECTIONS - 1];
        connections.push(vec![events]);
        let server = responses::start_websocket_server(connections).await;
        let base_url = format!(
            "http://{}{base_path}",
            server.uri().trim_start_matches("ws://")
        );
        let mut config = sampler_config(base_url.clone());
        config.provider = create_model_provider(
            ModelProviderInfo::create_openai_provider(Some(base_url)),
            Some(AuthManager::from_auth_for_testing(auth)),
        );
        config.service_tier = Some("priority".to_owned());
        let sampler = connect_sampler(config).await?;

        assert_eq!(sampler.sample(sample_request("turn-1")).await?, "low");
        for handshake in server.handshakes() {
            assert_eq!(handshake.uri(), format!("{base_path}/responses"));
            assert_eq!(
                handshake.header("x-codex-guardian").as_deref(),
                expected_header
            );
            assert_eq!(handshake.header("x-codex-routing-hint"), None);
        }
        let request = server
            .wait_for_request(
                /*connection_index*/ INITIAL_WEBSOCKET_CONNECTIONS - 1,
                /*request_index*/ 0,
            )
            .await
            .body_json();
        assert_eq!(request["service_tier"].as_str(), expected_service_tier);

        drop(sampler);
        server.shutdown().await;
    }

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preconnected_sampler_reuses_authenticated_websocket_for_classifications() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let scripted_requests = vec![
        vec![
            ev_output_text_delta("low"),
            ev_model_verification_metadata("response-1", vec!["trusted_access_for_cyber"]),
            ev_assistant_message("sample-1", "low"),
            ev_completed("response-1"),
        ],
        vec![
            ev_assistant_message("sample-2", "high"),
            ev_completed("response-2"),
        ],
    ];
    let idle_server = responses::start_websocket_server(vec![scripted_requests.clone()]).await;
    let refreshed = responses::start_websocket_server(vec![vec![
        scripted_requests[1].clone(),
        vec![
            ev_assistant_message("sample-3", "low"),
            ev_completed("response-3"),
        ],
    ]])
    .await;
    let server = responses::start_websocket_server(vec![scripted_requests]).await;
    let base_url = proxy_websocket_servers_with_prewarm_limit(
        &[&idle_server, &server, &refreshed],
        ProxyPrewarmLimit::StopAfter {
            ready_connections: 2,
        },
    )
    .await?;
    let manager = AuthManager::from_auth_for_testing(CodexAuth::from_api_key("test-api-key"));
    manager
        .set_external_auth(Arc::new(RefreshableAuth(std::sync::Mutex::new(
            "test-api-key",
        ))))
        .await?;
    let provider = create_model_provider(
        ModelProviderInfo::create_openai_provider(Some(base_url)),
        Some(manager.clone()),
    );

    let sampler = connect_sampler(LunaSamplerConfig {
        quote_guardian_replies: false,
        api_key_cyber_access_programs: ApiKeyCyberAccessPrograms::Disabled,
        inherit_parent_cyber_access_program: true,
        workspace_routing: codex_model_provider::WorkspaceRoutingContext::new(
            "https://chatgpt.com/backend-api".into(),
        ),
        provider,
        http_client_factory: HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
        agent_identity_policy: AgentIdentityAuthPolicy::JwtOnly,
        session_source: SessionSource::Exec,
        session_id: "session-1".to_owned(),
        thread_id: "thread-1".to_owned(),
        originator: Some("guardian-v2-test".to_owned()),

        service_tier: None,
        guardian_catalog: None,
        luna_compaction_hash: None,
        max_input_tokens: codex_guardian_context::DEFAULT_MAX_INPUT_TOKENS,
        metrics: None,
    })
    .await?;

    let handshake = server.single_handshake();
    tokio::time::timeout(Duration::from_secs(2), async {
        while server.connections().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    assert!(server.single_connection().is_empty());
    assert_eq!(
        handshake.header("authorization"),
        Some("Bearer test-api-key".to_owned())
    );
    assert_eq!(
        handshake.header("OpenAI-Beta"),
        Some("responses_websockets=2026-02-06".to_owned())
    );
    assert_eq!(
        handshake.header("x-openai-internal-codex-responses-lite"),
        Some("true".to_owned())
    );
    assert_eq!(handshake.header("session-id"), Some("session-1".to_owned()));
    assert_eq!(
        handshake.header("originator"),
        Some("guardian-v2-test".to_owned())
    );

    let first = sampler
        .sample(LunaSamplingRequest {
            context_ids: thread_context_ids(),
            cyber_access_program: None,
            parent_response_id: None,
            instructions: classifier_instructions(),
            input: vec![ResponseItem::Message {
                status: None,
                encrypted_content: None,
                id: None,
                role: "user".to_owned(),
                content: vec![
                    ContentItem::InputText {
                        text: "The user requested a README summary.".to_owned(),
                    },
                    ContentItem::InputText {
                        text: "The assistant inspected README.md.".to_owned(),
                    },
                ],
                phase: None,
                internal_chat_message_metadata_passthrough: None,
            }],
            parent_compaction: None,
            reasoning_effort: ReasoningEffort::None,
            parent_turn_id: "turn-1".to_owned(),
            root_turn_id: Some("turn-1".to_owned()),
            usage: None,
            pending_score: None,
            turn_id: Uuid::now_v7(),
        })
        .await?;
    tokio::time::timeout(Duration::from_secs(2), async {
        while sampler
            .connections
            .idle_connections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
            < 2
        {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    // Finish the opportunistic refill (rejected by the proxy) before rotating auth.
    sampler.prewarm().await;
    manager.refresh_token_from_authority().await?;
    sampler.connections.clear();
    sampler.prewarm().await;
    let second = sampler
        .sample(LunaSamplingRequest {
            context_ids: thread_context_ids(),
            cyber_access_program: None,
            parent_response_id: None,
            instructions: classifier_instructions(),
            input: vec![responses::user_message_item(
                "The user requested a source review.",
            )],
            parent_compaction: None,
            reasoning_effort: ReasoningEffort::Medium,
            parent_turn_id: "turn-2".to_owned(),
            root_turn_id: Some("root-2".to_owned()),
            usage: None,
            pending_score: None,
            turn_id: Uuid::now_v7(),
        })
        .await?;

    assert_eq!(first, "low");
    assert_eq!(second, "high");
    // Reuse the same socket after a nested owner, now with unknown root lineage.
    assert_eq!(sampler.sample(sample_request("turn-3")).await?, "low");
    // Concurrent handshakes may finish in either order.
    let (used, unused) = if server.single_connection().is_empty() {
        (&idle_server, &server)
    } else {
        (&server, &idle_server)
    };
    let mut requests = used.single_connection();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        refreshed.single_handshake().header("authorization"),
        Some("Bearer refreshed".to_owned())
    );
    requests.extend(refreshed.single_connection());
    assert_eq!(requests.len(), 3);
    let thread_id = assert_connection_metadata(used, &[("turn-1", Some("turn-1"))])?;
    assert_connection_metadata(&refreshed, &[("turn-2", Some("root-2")), ("turn-3", None)])?;
    assert_ne!(
        requests[1].body_json()["client_metadata"]["turn_id"],
        requests[2].body_json()["client_metadata"]["turn_id"]
    );
    assert_ne!(
        Some(thread_id),
        unused.single_handshake().header("thread-id")
    );
    assert_eq!(
        requests[0].body_json()["input"][2]["content"],
        json!([
            {"type": "input_text", "text": "The user requested a README summary."},
            {"type": "input_text", "text": "The assistant inspected README.md."},
        ])
    );
    for (index, request) in requests.iter().enumerate() {
        let request = request.body_json();
        assert_eq!(request["type"], "response.create");
        assert_eq!(request["model"], "gpt-5.6-luna");
        assert_eq!(request["input"][0]["tools"], json!([]));
        assert_classifier_instructions(&request);
        assert_eq!(request["tool_choice"], "none");
        assert!(request.get("text").is_none());
        assert_eq!(request["prompt_cache_key"], "guardian-v2:thread-1");
        assert!(request.get("tools").is_none());
        let effort = if index == 1 { "medium" } else { "none" };
        assert_eq!(request["reasoning"]["effort"], effort);
        assert_eq!(request["reasoning"]["context"], "all_turns");
    }

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sampler_returns_classification_token_before_terminal_response_events() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let config = WebSocketConnectionConfig {
        requests: vec![vec![ev_output_text_delta("low")]],
        response_headers: Vec::new(),
        accept_delay: None,
        close_after_requests: false,
    };
    let idle_server = responses::start_websocket_server_with_headers(vec![config.clone()]).await;
    let server = responses::start_websocket_server_with_headers(vec![config]).await;
    let base_url = proxy_websocket_servers(&[&idle_server, &server]).await?;
    let provider = create_model_provider(
        ModelProviderInfo::create_openai_provider(Some(base_url)),
        Some(AuthManager::from_auth_for_testing(CodexAuth::from_api_key(
            "test-api-key",
        ))),
    );
    let sampler = connect_sampler(LunaSamplerConfig {
        quote_guardian_replies: false,
        api_key_cyber_access_programs: ApiKeyCyberAccessPrograms::Disabled,
        inherit_parent_cyber_access_program: true,
        workspace_routing: codex_model_provider::WorkspaceRoutingContext::new(
            "https://chatgpt.com/backend-api".into(),
        ),
        provider,
        http_client_factory: HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
        agent_identity_policy: AgentIdentityAuthPolicy::JwtOnly,
        session_source: SessionSource::Exec,
        session_id: "session-1".to_owned(),
        thread_id: "thread-1".to_owned(),
        originator: None,

        service_tier: None,
        guardian_catalog: None,
        luna_compaction_hash: None,
        max_input_tokens: codex_guardian_context::DEFAULT_MAX_INPUT_TOKENS,
        metrics: None,
    })
    .await?;

    let request = sample_request("turn-1");
    let (input, input_tokens) = LunaSampler::finish_input(
        &request,
        LunaSampler::prepare_setup(&request),
        request
            .input
            .iter()
            .cloned()
            .map(codex_history::ResponseItemEnvelope::new)
            .collect(),
    );
    let sample = super::ConversationSample {
        input: crate::async_scorer::request::PreparedRequest {
            input,
            input_tokens,
            max_input_tokens: sampler.max_input_tokens(),
            existing_context_tokens: 0,
            cursor: codex_guardian_context::TranscriptCursor {
                parent_history_version: 0,
                transcript_entry_count: 1,
            },
            truncations: Vec::new(),
            section_costs: Vec::new(),
        },
        sampling: request,
    };
    let (ready, score) = tokio::sync::oneshot::channel();
    let output = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::select! {
            _ = sampler.sample_retained(sample, ready) => panic!("response must remain pending after its early score"),
            score = score => score.expect("early score sender").map(super::SampledScore::accept),
        }
    }).await??;
    assert_eq!(output, "low");
    drop(sampler);
    tokio::join!(idle_server.shutdown(), server.shutdown());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sampler_keeps_first_classification_token_when_later_output_disagrees() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let events = vec![
        ev_output_text_delta("low"),
        ev_output_text_delta("high"),
        ev_assistant_message("sample", "lowhigh"),
        ev_completed("response-1"),
    ];
    let mut connections = vec![Vec::new(); INITIAL_WEBSOCKET_CONNECTIONS - 1];
    connections.push(vec![events]);
    let server = responses::start_websocket_server(connections).await;
    let sampler = connect_sampler(sampler_config(format!(
        "http://{}/v1",
        server.uri().trim_start_matches("ws://")
    )))
    .await?;

    assert_eq!(sampler.sample(sample_request("turn-1")).await?, "low");

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sampler_remains_available_when_second_prewarm_fails() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_websocket_server(vec![vec![vec![
        ev_assistant_message("response-1", "low"),
        ev_completed("response-1"),
    ]]])
    .await;
    let sampler =
        connect_sampler(sampler_config(proxy_websocket_servers(&[&server]).await?)).await?;

    assert_eq!(sampler.sample(sample_request("turn-1")).await?, "low");
    assert_eq!(server.handshakes().len(), 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sampler_retries_expired_websockets_on_another_warm_connection() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let healthy = responses::start_websocket_server(vec![vec![vec![
        ev_assistant_message("response-1", "low"),
        ev_completed("response-1"),
    ]]])
    .await;
    let expired = responses::start_websocket_server(vec![vec![vec![json!({
        "type": "error",
        "status": 400,
        "error": {
            "type": "invalid_request_error",
            "code": "websocket_connection_limit_reached",
            "message": "Responses websocket connection limit reached (60 minutes)."
        }
    })]]])
    .await;
    let sampler = connect_sampler(sampler_config(
        proxy_websocket_servers(&[&healthy, &expired]).await?,
    ))
    .await?;

    // Start on the expired socket so this exercises recovery in either open order.
    let expired_id = expired.single_handshake().header("thread-id").unwrap();
    sampler
        .connections
        .idle_connections
        .lock()
        .unwrap()
        .sort_by_key(|connection| connection.thread_id == expired_id);

    let mut request = sample_request("turn-1");
    request.input.insert(
        /*index*/ 0,
        PreviousReviews::try_from_fragments(vec![codex_guardian_context::PreviousReview {
            id: ResponseItemId::from_server("review-trusted".to_owned()),
            fragment: "trusted review".to_owned(),
        }])?
        .into_annotated_message()
        .into_item(),
    );
    request.input.insert(
        /*index*/ 1,
        ContextualUserFragment::into(codex_guardian_context::TrustedSkills {
            paths: vec!["/skills/review/SKILL.md".to_owned()],
        }),
    );
    request.root_turn_id = Some("root-turn".to_owned());
    let output = sampler.sample(request).await?;

    assert_eq!(output, "low");
    let expired_requests = expired.single_connection();
    let healthy_requests = healthy.single_connection();
    assert_eq!(expired_requests.len(), 1);
    assert_eq!(healthy_requests.len(), 1);
    assert_ne!(
        assert_connection_metadata(&expired, &[("turn-1", Some("root-turn"))])?,
        assert_connection_metadata(&healthy, &[("turn-1", Some("root-turn"))])?
    );
    let mut expired_request = expired_requests[0].body_json();
    let mut healthy_request = healthy_requests[0].body_json();
    assert_eq!(
        expired_request["client_metadata"]["turn_id"],
        healthy_request["client_metadata"]["turn_id"],
    );
    for request in [&mut expired_request, &mut healthy_request] {
        request
            .as_object_mut()
            .expect("request object")
            .remove("client_metadata");
    }
    assert_eq!(expired_request, healthy_request);
    let input: Vec<ResponseItem> = serde_json::from_value(healthy_request["input"].clone())?;
    let ids = input
        .iter()
        .map(|item| item.id().expect("classifier input item ID"))
        .collect::<HashSet<_>>();
    assert_eq!(ids.len(), input.len());
    assert!(ids.iter().all(|id| id.is_prefixed()));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sampler_uses_http_with_a_fresh_identity_when_warm_connections_expire() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let response = vec![
        ev_assistant_message("response-1", "low"),
        ev_completed("response-1"),
    ];
    // Keep the sockets open until the test expires their pooled connections.
    let first = responses::start_websocket_server(vec![vec![response.clone(), Vec::new()]]).await;
    let second = responses::start_websocket_server(vec![vec![response.clone(), Vec::new()]]).await;
    let http = responses::start_mock_server().await;
    let http_mock = responses::mount_sse_once(&http, responses::sse(response)).await;
    let sampler = connect_sampler(sampler_config(
        proxy_websocket_servers_with_http(
            &[&first, &second],
            ProxyPrewarmLimit::AllConnections,
            Some(&http.uri()),
        )
        .await?,
    ))
    .await?;

    assert_eq!(sampler.sample(sample_request("turn-1")).await?, "low");
    sampler.wait_for_prewarm(Duration::from_secs(2)).await?;
    {
        let mut connections = sampler.connections.idle_connections.lock().unwrap();
        for connection in connections.iter_mut() {
            connection.expires_at = tokio::time::Instant::now();
        }
    }
    assert_eq!(sampler.sample(sample_request("turn-2")).await?, "low");

    let request = http_mock.single_request();
    let http_thread_id = request
        .header("thread-id")
        .expect("HTTP classifier thread ID");
    ThreadId::from_string(&http_thread_id)?;
    let (used, unused) = if first.single_connection().is_empty() {
        (&second, &first)
    } else {
        (&first, &second)
    };
    let thread_ids = HashSet::from([
        assert_connection_metadata(unused, &[])?,
        assert_connection_metadata(used, &[("turn-1", None)])?,
        http_thread_id,
    ]);
    assert_eq!(thread_ids.len(), 3);
    responses::assert_parent_turn(&request.body_json(), Some("turn-2"))?;
    assert_classifier_instructions(&request.body_json());
    assert_eq!(used.single_connection().len(), 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sampler_reconnects_after_transient_service_failures() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let unavailable = || {
        vec![vec![vec![json!({
            "type": "error",
            "status": 503,
            "error": {
                "type": "server_error",
                "message": "temporarily unavailable"
            }
        })]]]
    };
    let first = responses::start_websocket_server(unavailable()).await;
    let second = responses::start_websocket_server(vec![vec![vec![json!({
        "type": "response.failed",
        "response": {"error": {"code": "flex_unavailable", "message": "capacity unavailable"}}
    })]]])
    .await;
    let http = responses::start_mock_server().await;
    let recovered = responses::mount_sse_once(
        &http,
        responses::sse(vec![
            ev_assistant_message("recovered", "low"),
            ev_completed("recovered"),
        ]),
    )
    .await;
    let metrics = Arc::new(RecordingMetrics::default());
    let mut config = sampler_config(
        proxy_websocket_servers_with_http(
            &[&first, &second],
            ProxyPrewarmLimit::AllConnections,
            Some(&http.uri()),
        )
        .await?,
    );
    config.metrics = Some(metrics.clone());
    let sampler = connect_sampler(config).await?;

    assert_eq!(sampler.sample(sample_request("turn-1")).await?, "low");
    metrics.assert_outcome("success", /*attempts*/ 3, "none");
    assert_eq!(
        metrics.retries(),
        json!([
            [
                1,
                [
                    ["failure_reason", "flex_unavailable"],
                    ["kind", "transport"]
                ]
            ],
            [1, [["failure_reason", "http_5xx"], ["kind", "transport"]]],
        ])
    );
    assert_eq!(first.single_connection().len(), 1);
    assert_eq!(second.single_connection().len(), 1);
    let request = recovered.single_request();
    assert_eq!(
        request.body_json()["client_metadata"]["turn_id"],
        first.single_connection()[0].body_json()["client_metadata"]["turn_id"],
    );
    assert_eq!(
        request.header("authorization"),
        Some("Bearer test-api-key".to_owned())
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sampler_limits_transient_recovery_attempts() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let unavailable = || {
        vec![vec![vec![json!({
            "type": "error",
            "status": 503,
            "error": {
                "type": "server_error",
                "message": "temporarily unavailable"
            }
        })]]]
    };
    let first = responses::start_websocket_server(unavailable()).await;
    let second = responses::start_websocket_server(vec![vec![vec![json!({
        "type": "response.failed",
        "response": {"error": {"code": "flex_unavailable", "message": "capacity unavailable"}}
    })]]])
    .await;
    let http = responses::start_mock_server().await;
    let third = responses::mount_sse_once(
        &http,
        responses::sse(vec![json!({
            "type": "response.failed", "response": {
                "error": {"code": "flex_unavailable", "message": "HTTP sampling failed"}
            }
        })]),
    )
    .await;
    let metrics = Arc::new(RecordingMetrics::default());
    let mut config = sampler_config(
        proxy_websocket_servers_with_http(
            &[&first, &second],
            ProxyPrewarmLimit::AllConnections,
            Some(&http.uri()),
        )
        .await?,
    );
    config.metrics = Some(metrics.clone());
    let sampler = connect_sampler(config).await?;

    let error = sampler
        .sample(sample_request("turn-1"))
        .await
        .expect_err("sampling should stop after the bounded retries");

    assert!(matches!(
        error,
        LunaSamplerError::Api(ApiError::FlexUnavailable)
    ));
    metrics.assert_outcome("failure", /*attempts*/ 3, "flex_unavailable");
    assert_eq!(first.single_connection().len(), 1);
    assert_eq!(second.single_connection().len(), 1);
    assert_eq!(third.requests().len(), 1);

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parent_response_id_survives_classifier_transport_retry() -> Result<()> {
    skip_if_no_network!(Ok(()));
    for uses_codex_backend in [false, true] {
        let healthy = responses::start_websocket_server(vec![vec![vec![
            ev_assistant_message("resp-review", "low"),
            ev_completed("resp-review"),
        ]]])
        .await;
        let expired = responses::start_websocket_server(vec![vec![vec![json!({
            "type": "error", "status": 400,
            "error": {"type": "invalid_request_error", "code": "websocket_connection_limit_reached", "message": "expired"}
        })]]]).await;
        let base_url = proxy_websocket_servers(&[&healthy, &expired]).await?;
        let mut config = sampler_config(base_url.clone());
        if uses_codex_backend {
            config.provider = create_model_provider(
                ModelProviderInfo::create_openai_provider(Some(format!(
                    "{}/backend-api/codex",
                    base_url.trim_end_matches("/v1")
                ))),
                Some(AuthManager::from_auth_for_testing(
                    CodexAuth::create_dummy_chatgpt_auth_for_testing(),
                )),
            );
        }
        let metrics = Arc::new(RecordingMetrics::default());
        config.metrics = Some(metrics.clone());
        let sampler = connect_sampler(config).await?;
        let expired_id = expired.single_handshake().header("thread-id").unwrap();
        sampler
            .connections
            .idle_connections
            .lock()
            .unwrap()
            .sort_by_key(|connection| connection.thread_id == expired_id);
        let parent_response_id = "resp-parent";
        let mut request = sample_request("turn-1");
        request.parent_response_id = Some(parent_response_id.to_owned());
        assert_eq!(sampler.sample(request).await?, "low");
        metrics.assert_outcome("success", /*attempts*/ 2, "none");
        for server in [&expired, &healthy] {
            let requests = server.single_connection();
            assert_eq!(requests.len(), 1);
            let body = requests[0].body_json();
            assert_eq!(
                (
                    body["client_metadata"].get("parent_response_id").cloned(),
                    body["client_metadata"].get("guardian_credits_requested"),
                ),
                (uses_codex_backend.then(|| json!(parent_response_id)), None)
            );
            assert!(!body["input"].to_string().contains(parent_response_id));
        }
    }

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sampler_records_401_recovery_separately_from_transport_retries() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let rejected = vec![vec![json!({"type": "error", "status": 401,
        "error": {"type": "authentication_error", "message": "expired"}})]];
    let ws = responses::start_websocket_server(vec![rejected.clone(), rejected]).await;
    let http = responses::start_mock_server().await;
    let recovered = responses::mount_sse_once(
        &http,
        responses::sse(vec![
            ev_assistant_message("recovered", "low"),
            ev_completed("recovered"),
        ]),
    )
    .await;
    let metrics = Arc::new(RecordingMetrics::default());
    let base_url = proxy_websocket_servers_with_http(
        &[&ws, &ws],
        ProxyPrewarmLimit::AllConnections,
        Some(&http.uri()),
    )
    .await?;
    let mut config = sampler_config(base_url);
    config.metrics = Some(metrics.clone());
    let auth = config.provider.auth_manager().unwrap();
    auth.set_external_auth(Arc::new(RefreshableAuth(Mutex::new("refreshed"))))
        .await?;
    let sampler = connect_sampler(config).await?;
    assert_eq!(sampler.sample(sample_request("turn-1")).await?, "low");
    assert_eq!(
        recovered.single_request().header("authorization"),
        Some("Bearer refreshed".to_owned())
    );
    metrics.assert_outcome("success", /*attempts*/ 2, "none");
    assert_eq!(
        metrics.retries(),
        json!([[
            1,
            [["failure_reason", "http_401"], ["kind", "auth_recovery"]]
        ],])
    );
    Ok(())
}
