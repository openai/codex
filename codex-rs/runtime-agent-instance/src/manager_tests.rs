//! Exercise shared bootstrap against HTTP and the existing external credential-provider boundary.

use super::*;
use base64::Engine;
use codex_api::AuthError;
use codex_features::RuntimeAuthMode;
use codex_http_client::DestinationPolicy;
use codex_http_client::HttpClientFactory;
use codex_http_client::NetworkPolicyController;
use codex_http_client::NetworkPolicyDenied;
use codex_http_client::OutboundProxyPolicy;
use codex_login::AuthCredentialsStoreMode;
use codex_login::AuthKeyringBackendKind;
use codex_login::AuthRouteConfig;
use codex_login::ExternalAuth;
use codex_login::ExternalAuthFuture;
use codex_login::ExternalAuthRefreshContext;
use http::HeaderMap;
use http::HeaderValue;
use http::Method;
use http::header::AUTHORIZATION;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use std::sync::RwLock;
use std::time::Duration;
use tokio::sync::Notify;
use uuid::Uuid;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::Request;
use wiremock::ResponseTemplate;
use wiremock::matchers::body_partial_json;
use wiremock::matchers::method;

struct Credentials {
    available: std::sync::atomic::AtomicBool,
    current: RwLock<CodexAuth>,
    refreshed: CodexAuth,
}

impl ExternalAuth for Credentials {
    fn resolve(&self) -> ExternalAuthFuture<'_, CodexAuth> {
        Box::pin(async {
            if !self.available.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(std::io::Error::other("credential source unavailable"));
            }
            Ok(self.current.read().unwrap().clone())
        })
    }

    fn refresh(&self, _: ExternalAuthRefreshContext) -> ExternalAuthFuture<'_, CodexAuth> {
        Box::pin(async {
            *self.current.write().unwrap() = self.refreshed.clone();
            Ok(self.refreshed.clone())
        })
    }
}

async fn setup(
    server: &MockServer,
    initial: CodexAuth,
    refreshed: CodexAuth,
) -> (Arc<RuntimeAuthManager>, Arc<Credentials>, Arc<AuthManager>) {
    let credentials = AuthManager::from_auth_for_testing(initial.clone());
    let source = Arc::new(Credentials {
        available: std::sync::atomic::AtomicBool::new(true),
        current: RwLock::new(initial),
        refreshed,
    });
    credentials.set_external_auth(source.clone()).await.unwrap();
    let manager = RuntimeAuthManager::new(
        credentials.clone(),
        AgentHostAuthorization::InstallationId {
            installation_id: Uuid::nil(),
        },
        RuntimeRegistrationMetadata {
            harness: Some("codex".into()),
            harness_version: None,
            role: RuntimeRole::OrchestratorAndExecutor,
        },
        format!("{}/agent/register", server.uri()).parse().unwrap(),
    );
    (Arc::new(manager), source, credentials)
}

fn registered(request: &Request) -> ResponseTemplate {
    let body: Value = request.body_json().unwrap();
    let actor = if body["actor_auth"]["type"] == "oauth" {
        json!({"kind": "chatgpt", "user_id": "user-a", "account_id": "workspace-a"})
    } else {
        json!({"kind": "platform", "user_id": "user-a",
            "organization_id": body["actor_auth"]["organization_id"].as_str().unwrap_or("org-a"),
            "project_id": body["actor_auth"]["project_id"].as_str().unwrap_or("project-a")})
    };
    ResponseTemplate::new(200).set_body_json(json!({
        "runtime_agent_instance_id": request.headers["idempotency-key"].to_str().unwrap(),
        "agent_host_id": "host-a", "actor": actor,
    }))
}

fn oauth(session: Option<&str>, token: &str) -> CodexAuth {
    let claims = json!({
        "iss": "https://auth.openai.com/", "session_id": session, "jti": token,
        "https://api.openai.com/auth": {"user_id": "user-a", "chatgpt_account_id": "workspace-a"},
    });
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string());
    CodexAuth::from_external_chatgpt_tokens(
        &format!("header.{payload}.signature"),
        "workspace-a",
        /*chatgpt_plan_type*/ None,
    )
    .unwrap()
}

#[tokio::test]
async fn codex_registration_sends_the_default_or_requested_role() {
    let credentials = AuthManager::from_auth_for_testing(oauth(Some("session-a"), "token"));
    let base_url = "https://chatgpt.com/backend-api";
    let installation_id = Uuid::new_v4();
    let id = installation_id.to_string();
    let default = RuntimeAuthManager::for_codex(Arc::clone(&credentials), base_url, &id);
    let executor =
        RuntimeAuthManager::for_codex_with_role(credentials, base_url, &id, RuntimeRole::Executor);
    for (mut manager, role) in [(default, "orchestrator"), (executor, "executor")] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(body_partial_json(json!({"metadata": {"role": role}})))
            .respond_with(registered)
            .expect(1)
            .mount(&server)
            .await;
        Arc::get_mut(&mut manager.login).unwrap().registration = RegistrationTarget::Explicit {
            host: AgentHostAuthorization::InstallationId { installation_id },
            url: format!("{}/agent/register", server.uri()).parse().unwrap(),
        };
        manager.auth().await.unwrap();
    }
}

#[tokio::test]
async fn legacy_login_requires_sign_in_for_runtime_auth() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(registered)
        .mount(&server)
        .await;
    let home = tempfile::tempdir().unwrap();
    let claims = json!({
        "exp": 4102444800_u64,
        "session_id": "session-a",
        "iss": "https://auth.openai.com",
        "https://api.openai.com/auth": {
            "chatgpt_user_id": "user-a", "chatgpt_account_id": "workspace-a",
        },
    });
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string());
    let token = format!("e30.{payload}.c2ln");
    let stored: codex_login::AuthDotJson = serde_json::from_value(json!({
        "auth_mode": "agentIdentity",
        "agent_identity": {
            "agent_runtime_id": "legacy-runtime",
            "agent_private_key": codex_agent_identity::generate_agent_key_material()
                .unwrap().private_key_pkcs8_base64,
            "account_id": "workspace-a", "chatgpt_user_id": "user-a", "plan_type": "pro",
            "chatgpt_account_is_fedramp": false, "task_id": "legacy-task",
        },
        "tokens": {
            "id_token": token, "access_token": token,
            "refresh_token": "refresh", "account_id": "workspace-a",
        },
        "last_refresh": "2099-01-01T00:00:00Z",
    }))
    .unwrap();
    codex_login::save_auth(
        home.path(),
        &stored,
        AuthCredentialsStoreMode::File,
        AuthKeyringBackendKind::Direct,
    )
    .unwrap();
    let credentials = AuthManager::shared(
        home.path().to_path_buf(),
        /*enable_codex_api_key_env*/ false,
        AuthCredentialsStoreMode::File,
        /*forced_chatgpt_workspace_id*/ None,
        /*chatgpt_base_url*/ None,
        AuthKeyringBackendKind::Direct,
        codex_login::test_support::transport_default_auth_route_config(),
    )
    .await;
    let legacy = credentials.auth_cached().unwrap();
    assert!(matches!(&legacy, CodexAuth::AgentIdentity(_)));
    let runtime = RuntimeAuthManager::new(
        credentials.clone(),
        AgentHostAuthorization::InstallationId {
            installation_id: Uuid::nil(),
        },
        RuntimeRegistrationMetadata {
            harness: Some("codex".into()),
            harness_version: None,
            role: RuntimeRole::OrchestratorAndExecutor,
        },
        format!("{}/agent/register", server.uri()).parse().unwrap(),
    );
    assert!(matches!(
        runtime.auth().await.unwrap_err(),
        RuntimeAuthError::Unsupported
    ));
    assert!(matches!(
        runtime
            .auth_for(&legacy, &PlatformResourceSelection::default())
            .await
            .unwrap_err(),
        RuntimeAuthError::Unsupported,
    ));

    codex_login::login_with_api_key(
        home.path(),
        "replacement-key",
        AuthCredentialsStoreMode::File,
        AuthKeyringBackendKind::Direct,
    )
    .unwrap();
    credentials.reload().await;
    assert_eq!(
        runtime.auth().await.unwrap().auth().api_key(),
        Some("replacement-key")
    );
}

#[tokio::test]
async fn concurrent_requests_share_registration_and_replacement_preserves_in_flight_auth() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(registered)
        .mount(&server)
        .await;
    let initial = CodexAuth::from_api_key("key-a");
    let (manager, source, _) = setup(&server, initial.clone(), initial).await;
    assert!(manager.auth().await.is_err());
    let (first, second) = tokio::join!(manager.auth(), manager.auth());
    let first = first.unwrap();
    let second = second.unwrap();
    assert!(Arc::ptr_eq(first.runtime(), second.runtime()));
    *source.current.write().unwrap() = CodexAuth::from_api_key("key-b");
    let replacement = manager.auth().await.unwrap();
    assert_ne!(first.runtime().id(), replacement.runtime().id());
    assert_eq!(first.auth().get_token().unwrap(), "key-a");
    assert!(!format!("{first:?}").contains("key-a"));
    assert_eq!(replacement.auth().get_token().unwrap(), "key-b");
    assert_eq!(
        first
            .clone()
            .into_auth_provider(RuntimeAuthMode::DualHeader)
            .apply_auth_headers(HeaderMap::new())
            .await
            .unwrap()["authorization"],
        "Bearer key-a"
    );
    assert_eq!(
        replacement
            .clone()
            .into_auth_provider(RuntimeAuthMode::DualHeader)
            .apply_auth_headers(HeaderMap::new())
            .await
            .unwrap()["authorization"],
        "Bearer key-b"
    );
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].body, requests[1].body);
    assert_eq!(
        requests[0].headers["idempotency-key"],
        requests[1].headers["idempotency-key"]
    );
    assert_ne!(
        requests[1].body_json::<Value>().unwrap()["public_key"],
        requests[2].body_json::<Value>().unwrap()["public_key"]
    );
}

#[tokio::test]
async fn projects_share_one_runtime_and_organization_changes_replace_it() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(registered)
        .expect(3)
        .mount(&server)
        .await;
    let initial = CodexAuth::from_api_key("key-a");
    let (manager, _, _) = setup(&server, initial.clone(), initial).await;
    let mut selection = PlatformResourceSelection {
        organization_id: Some("org-a".into()),
        project_id: Some("project-a".into()),
    };
    let first = manager.auth_with_selection(&selection).await.unwrap();
    for project in [Some("project-b"), None, Some("project-a")] {
        selection.project_id = project.map(str::to_owned);
        let next = manager.auth_with_selection(&selection).await.unwrap();
        assert!(Arc::ptr_eq(first.runtime(), next.runtime()));
        let captured = manager.auth_for(first.auth(), &selection).await.unwrap();
        assert!(Arc::ptr_eq(first.runtime(), captured.runtime()));
    }
    selection.organization_id = Some("org-b".into());
    let other_org = manager.auth_with_selection(&selection).await.unwrap();
    assert_ne!(first.runtime().id(), other_org.runtime().id());
    selection.organization_id = Some("org-a".into());
    let replacement = manager.auth_with_selection(&selection).await.unwrap();
    assert_ne!(first.runtime().id(), replacement.runtime().id());
    assert_ne!(other_org.runtime().id(), replacement.runtime().id());
    server.verify().await;
}

#[tokio::test]
async fn failed_registration_does_not_poison_another_project_or_reuse_its_idempotency_key() {
    for status in [403, 503] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(body_partial_json(
                json!({"actor_auth": {"project_id": "denied"}}),
            ))
            .respond_with(ResponseTemplate::new(status))
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(registered)
            .expect(1)
            .mount(&server)
            .await;
        let initial = CodexAuth::from_api_key("key-a");
        let (manager, _, _) = setup(&server, initial.clone(), initial).await;
        let mut selection = PlatformResourceSelection {
            organization_id: Some("org-a".into()),
            project_id: Some("denied".into()),
        };
        for _ in 0..2 {
            assert!(manager.auth_with_selection(&selection).await.is_err());
        }
        let failed = server.received_requests().await.unwrap();
        assert_eq!(failed.len(), if status == 403 { 1 } else { 2 });
        if status == 503 {
            assert_eq!(failed[0].body, failed[1].body);
            assert_eq!(
                failed[0].headers["idempotency-key"],
                failed[1].headers["idempotency-key"]
            );
        }

        selection.project_id = Some("allowed".into());
        let ready = manager.auth_with_selection(&selection).await.unwrap();
        assert_ne!(
            ready.runtime().id(),
            failed[0].headers["idempotency-key"].to_str().unwrap()
        );
        selection.project_id = Some("denied".into());
        let reused = manager.auth_with_selection(&selection).await.unwrap();
        assert!(Arc::ptr_eq(ready.runtime(), reused.runtime()));
        server.verify().await;
    }
}

#[tokio::test]
async fn policy_recovery_preserves_pending_registration() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(registered)
        .mount(&server)
        .await;
    let controller = NetworkPolicyController::default();
    let policy = controller.policy();
    let home = tempfile::tempdir().unwrap();
    let credentials = Arc::new(
        AuthManager::new(
            home.path().to_path_buf(),
            /*enable_codex_api_key_env*/ false,
            AuthCredentialsStoreMode::Ephemeral,
            /*forced_chatgpt_workspace_id*/ None,
            /*chatgpt_base_url*/ None,
            AuthKeyringBackendKind::Direct,
            AuthRouteConfig::from_http_client_factory(
                HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault)
                    .with_network_policy(policy.clone()),
            ),
        )
        .await,
    );
    let auth = CodexAuth::from_api_key("key-a");
    credentials
        .set_external_auth(Arc::new(Credentials {
            available: std::sync::atomic::AtomicBool::new(true),
            current: RwLock::new(auth.clone()),
            refreshed: auth,
        }))
        .await
        .unwrap();
    assert!(controller.publish(policy.revision(), DestinationPolicy::Unrestricted));
    let manager = Arc::new(RuntimeAuthManager::new(
        credentials,
        AgentHostAuthorization::InstallationId {
            installation_id: Uuid::nil(),
        },
        RuntimeRegistrationMetadata {
            harness: Some("codex".into()),
            harness_version: None,
            role: RuntimeRole::OrchestratorAndExecutor,
        },
        format!("{}/agent/register", server.uri()).parse().unwrap(),
    ));
    assert!(matches!(
        manager.auth().await.map_err(AuthError::from),
        Err(AuthError::Transient(_))
    ));

    policy.invalidate();
    assert!(matches!(
        manager.auth().await.map_err(AuthError::from),
        Err(AuthError::Policy(NetworkPolicyDenied::Unavailable))
    ));
    assert_eq!(server.received_requests().await.unwrap().len(), 1);

    assert!(controller.publish(policy.revision(), DestinationPolicy::Unrestricted));
    let selected = manager.auth().await.unwrap();
    let headers = selected
        .clone()
        .into_auth_provider(RuntimeAuthMode::DualHeader)
        .apply_auth_headers(HeaderMap::new())
        .await
        .unwrap();
    assert_eq!(headers["authorization"], "Bearer key-a");
    assert!(headers.contains_key("x-openai-agent-assertion"));
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].body, requests[1].body);
    assert_eq!(
        requests[0].headers["idempotency-key"],
        requests[1].headers["idempotency-key"]
    );
    assert_eq!(
        selected.runtime().id(),
        requests[1].headers["idempotency-key"].to_str().unwrap()
    );
}

#[tokio::test]
async fn bootstrap_refresh_reuses_known_sources_but_replaces_sessionless_initialization() {
    for session in [Some("login-a"), None] {
        let server = MockServer::start().await;
        let initial = oauth(session, "old");
        Mock::given(method("POST"))
            .and(body_partial_json(
                json!({"actor_auth": {"credential": initial.get_token().unwrap()}}),
            ))
            .respond_with(ResponseTemplate::new(401))
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(registered)
            .mount(&server)
            .await;
        let (manager, source, _) =
            setup(&server, initial, oauth(Some("login-a"), "refreshed")).await;
        let first = manager.auth().await.unwrap();
        *source.current.write().unwrap() = oauth(Some("login-a"), "next-token");
        let next = manager.auth().await.unwrap();
        assert!(Arc::ptr_eq(first.runtime(), next.runtime()));
        assert_ne!(
            first.auth().get_token().unwrap(),
            next.auth().get_token().unwrap()
        );
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[0].headers["idempotency-key"] == requests[1].headers["idempotency-key"],
            session.is_some()
        );
        assert_eq!(
            requests[0].body_json::<Value>().unwrap()["public_key"]
                == requests[1].body_json::<Value>().unwrap()["public_key"],
            session.is_some()
        );
    }
}

#[tokio::test]
async fn recovery_is_bounded_and_revocation_cannot_trigger_reregistration() {
    for status in [401, 403] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(status))
            .mount(&server)
            .await;
        let (manager, _, _) = setup(
            &server,
            oauth(Some("login-a"), "old"),
            oauth(Some("login-a"), "refreshed"),
        )
        .await;
        assert!(
            matches!(manager.auth().await, Err(RuntimeAuthError::Registration(RegistrationError::Rejected { status: actual, .. })) if actual.as_u16() == status)
        );
        if status == 403 {
            assert!(manager.auth().await.is_err());
        }
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            if status == 401 { 2 } else { 1 }
        );
    }
}

#[tokio::test]
async fn a_late_registration_cannot_publish_the_previous_actor() {
    let server = MockServer::start().await;
    let received = Arc::new(Notify::new());
    let signal = received.clone();
    Mock::given(method("POST"))
        .respond_with(move |request: &Request| {
            signal.notify_one();
            registered(request).set_delay(Duration::from_secs(1))
        })
        .mount(&server)
        .await;
    let initial = CodexAuth::from_api_key("key-a");
    let (manager, source, credentials) = setup(&server, initial.clone(), initial).await;
    let task_manager = manager.clone();
    let attempt = tokio::spawn(async move { task_manager.auth().await });
    received.notified().await;
    *source.current.write().unwrap() = CodexAuth::from_api_key("key-b");
    credentials.auth().await.unwrap();
    assert!(matches!(
        attempt.await.unwrap(),
        Err(RuntimeAuthError::Changed)
    ));
    let current = manager.auth().await.unwrap();
    assert_eq!(current.auth().get_token().unwrap(), "key-b");
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    assert_ne!(
        requests[0].headers["idempotency-key"],
        requests[1].headers["idempotency-key"]
    );
}

#[tokio::test]
async fn request_auth_replaces_stale_headers_and_signs_each_attempt() {
    for mode in [RuntimeAuthMode::DualHeader, RuntimeAuthMode::AssertionOnly] {
        for initial in [
            CodexAuth::from_api_key("key-a"),
            oauth(Some("login-a"), "token-a"),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(registered)
                .mount(&server)
                .await;
            let (manager, _, _) = setup(&server, initial.clone(), initial.clone()).await;
            let selected = manager.auth().await.unwrap();
            let provider = selected.clone().into_auth_provider(mode);
            assert!(
                codex_api::auth_header_telemetry(provider.as_ref())
                    .unwrap()
                    .attached
            );
            let mut previous_assertion = None;
            for _ in 0..2 {
                let mut request = codex_http_client::Request::new(
                    Method::POST,
                    format!("{}/responses", server.uri()),
                );
                request
                    .headers
                    .insert("openai-project", HeaderValue::from_static("project-a"));
                let mut sync_headers = request.headers.clone();
                provider.add_auth_headers(&mut sync_headers).unwrap();
                for name in [
                    "authorization",
                    "x-openai-agent-assertion",
                    "chatgpt-account-id",
                    "x-openai-fedramp",
                ] {
                    request
                        .headers
                        .insert(name, HeaderValue::from_static("stale"));
                }
                for mut headers in [
                    sync_headers,
                    provider.apply_auth(request).await.unwrap().headers,
                ] {
                    let mut expected = HeaderMap::new();
                    expected.insert("openai-project", HeaderValue::from_static("project-a"));
                    if initial.is_chatgpt_auth() {
                        expected.insert(
                            "chatgpt-account-id",
                            HeaderValue::from_static("workspace-a"),
                        );
                    }
                    let assertion = match mode {
                        RuntimeAuthMode::DualHeader => {
                            let bearer = headers.remove(AUTHORIZATION).unwrap();
                            assert!(bearer.is_sensitive());
                            assert_eq!(bearer, format!("Bearer {}", initial.get_token().unwrap()));
                            headers.remove("x-openai-agent-assertion").unwrap()
                        }
                        RuntimeAuthMode::AssertionOnly => headers.remove(AUTHORIZATION).unwrap(),
                    };
                    assert!(assertion.is_sensitive());
                    assert_eq!(headers, expected);
                    assert_ne!(previous_assertion.as_ref(), Some(&assertion));
                    let assertion_text = assertion.to_str().unwrap();
                    let assertion_text = match mode {
                        RuntimeAuthMode::DualHeader => assertion_text,
                        RuntimeAuthMode::AssertionOnly => {
                            assertion_text.strip_prefix("AgentAssertion ").unwrap()
                        }
                    };
                    let segments: Vec<_> = assertion_text.split('.').collect();
                    let claims: Value = serde_json::from_slice(
                        &base64::engine::general_purpose::URL_SAFE_NO_PAD
                            .decode(segments[2])
                            .unwrap(),
                    )
                    .unwrap();
                    assert_eq!(claims["runtime_agent_instance"], selected.runtime().id());
                    previous_assertion = Some(assertion);
                }
            }
            assert_eq!(server.received_requests().await.unwrap().len(), 1);
        }
    }
}

#[tokio::test]
async fn new_request_uses_refreshed_credentials_without_replacing_the_runtime() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(registered)
        .mount(&server)
        .await;
    let initial = oauth(Some("login-a"), "old");
    let (manager, source, _) = setup(&server, initial.clone(), initial).await;
    let runtime = manager.auth().await.unwrap();
    let provider = runtime
        .clone()
        .into_auth_provider(RuntimeAuthMode::DualHeader);
    let first = provider.apply_auth_headers(HeaderMap::new()).await.unwrap();
    let refreshed = oauth(Some("login-a"), "new");
    *source.current.write().unwrap() = refreshed.clone();
    let next_runtime = manager.auth().await.unwrap();
    let next = next_runtime
        .clone()
        .into_auth_provider(RuntimeAuthMode::DualHeader)
        .apply_auth_headers(HeaderMap::new())
        .await
        .unwrap();
    assert_eq!(
        next[AUTHORIZATION],
        format!("Bearer {}", refreshed.get_token().unwrap())
    );
    assert_ne!(first[AUTHORIZATION], next[AUTHORIZATION]);
    assert_eq!(
        provider.apply_auth_headers(HeaderMap::new()).await.unwrap()[AUTHORIZATION],
        first[AUTHORIZATION]
    );
    assert!(Arc::ptr_eq(runtime.runtime(), next_runtime.runtime()));
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn registration_failure_reports_retryability() {
    for status in [403, 404, 429, 503] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(status))
            .mount(&server)
            .await;
        let initial = CodexAuth::from_api_key("key-a");
        let (manager, _, _) = setup(&server, initial.clone(), initial).await;
        let error = AuthError::from(manager.auth().await.unwrap_err());
        assert_eq!(
            matches!(error, AuthError::Transient(_)),
            status == 429 || status == 503
        );
    }
}

#[tokio::test]
async fn captured_request_auth_allows_refresh_but_rejects_source_replacement() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(registered)
        .mount(&server)
        .await;
    let initial = oauth(Some("login-a"), "old");
    let refreshed = oauth(Some("login-a"), "new");
    let (manager, source, _) = setup(&server, initial.clone(), refreshed.clone()).await;
    let runtime = manager.auth().await.unwrap().runtime().id().to_string();
    *source.current.write().unwrap() = refreshed.clone();
    let selected = manager
        .auth_for(&initial, &PlatformResourceSelection::default())
        .await
        .unwrap();
    let source_generation = selected.change_state().source_generation;
    let request_auth = selected.into_auth_provider(RuntimeAuthMode::DualHeader);
    let headers = request_auth
        .apply_auth_headers(HeaderMap::new())
        .await
        .unwrap();
    assert_eq!(
        headers[AUTHORIZATION],
        format!("Bearer {}", refreshed.get_token().unwrap())
    );
    let proof = headers["x-openai-agent-assertion"].to_str().unwrap();
    let payload: Value = serde_json::from_slice(
        &base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(proof.split('.').nth(2).unwrap())
            .unwrap(),
    )
    .unwrap();
    assert_eq!(payload["runtime_agent_instance"], runtime);
    *source.current.write().unwrap() = oauth(Some("another-login"), "replacement");
    assert!(matches!(
        manager
            .auth_for_source(source_generation, &PlatformResourceSelection::default())
            .await,
        Err(RuntimeAuthError::Changed)
    ));
    assert!(
        manager
            .auth_for(&initial, &PlatformResourceSelection::default())
            .await
            .is_err()
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn file_upload_runtime_auth_signs_control_requests_but_not_blob_uploads() {
    use wiremock::matchers::path;
    for mode in [RuntimeAuthMode::DualHeader, RuntimeAuthMode::AssertionOnly] {
        let server = MockServer::start().await;
        let blob = MockServer::start().await;
        Mock::given(path("/agent/register"))
            .respond_with(registered)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(path("/files"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "file_id": "file-a", "upload_url": blob.uri(),
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(path("/files/file-a/uploaded"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status": "retry"})))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(path("/files/file-a/uploaded"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success", "download_url": blob.uri(), "file_name": "hello.txt", "file_size_bytes": 5,
            }))).expect(1).mount(&server).await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&blob)
            .await;
        let initial = CodexAuth::from_api_key("key-a");
        let (manager, _, _) = setup(&server, initial.clone(), initial).await;
        let provider = manager.auth().await.unwrap().into_auth_provider(mode);
        let pool =
            codex_http_client::RouteAwareClientPool::new_without_redirects_or_request_logging(
                HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
                codex_http_client::ClientRouteClass::Api,
            );
        let uploaded = codex_api::upload_openai_file(
            &server.uri(),
            provider.as_ref(),
            &pool,
            "hello.txt".into(),
            /*file_size_bytes*/ 5,
            || async {
                Ok(futures::stream::iter([Ok::<_, std::io::Error>(
                    bytes::Bytes::from_static(b"hello"),
                )]))
            },
            /*hosted_upload*/ None,
        )
        .await
        .unwrap();
        assert_eq!(uploaded.uri, "sediment://file-a");
        let requests = server.received_requests().await.unwrap();
        let mut proofs = std::collections::HashSet::new();
        for request in requests
            .iter()
            .filter(|r| r.url.path().starts_with("/files"))
        {
            let authorization = request.headers[AUTHORIZATION].to_str().unwrap();
            let proof = match mode {
                RuntimeAuthMode::DualHeader => {
                    assert_eq!(authorization, "Bearer key-a");
                    request.headers["x-openai-agent-assertion"]
                        .to_str()
                        .unwrap()
                }
                RuntimeAuthMode::AssertionOnly => {
                    assert!(!request.headers.contains_key("x-openai-agent-assertion"));
                    authorization.strip_prefix("AgentAssertion ").unwrap()
                }
            };
            assert!(proofs.insert(proof));
        }
        assert_eq!(proofs.len(), 3);
        let blobs = blob.received_requests().await.unwrap();
        assert_eq!(blobs.len(), 1);
        assert!(!blobs[0].headers.contains_key(AUTHORIZATION));
        assert!(!blobs[0].headers.contains_key("x-openai-agent-assertion"));
        assert_eq!(blobs[0].body, b"hello");
    }
}

#[tokio::test]
async fn source_outage_preserves_registered_pending_and_denied_runtimes() {
    for status in [200, 403, 503] {
        let server = MockServer::start().await;
        let initial = oauth(Some("login-a"), "initial");
        let initial_token = initial.get_token().unwrap();
        let attempts = std::sync::atomic::AtomicUsize::new(0);
        Mock::given(method("POST"))
            .respond_with(move |request: &Request| {
                let attempt = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let body: Value = request.body_json().unwrap();
                if (status == 403 && body["actor_auth"]["credential"] == initial_token)
                    || (status == 503 && attempt == 0)
                {
                    ResponseTemplate::new(status)
                } else {
                    registered(request)
                }
            })
            .mount(&server)
            .await;
        let (manager, source, credentials) = setup(&server, initial.clone(), initial).await;
        let first = manager.auth().await;
        assert_eq!(first.is_ok(), status == 200);
        let initial_source = *credentials.auth_change_state_receiver().borrow();
        source
            .available
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let cached = manager.auth().await;
        assert_eq!(cached.is_ok(), status != 403);
        assert_eq!(
            initial_source,
            *credentials.auth_change_state_receiver().borrow()
        );
        let attempts_before_replacement = if status == 503 { 2 } else { 1 };
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            attempts_before_replacement
        );
        source
            .available
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let recovered = manager.auth().await;
        assert_eq!(recovered.is_ok(), status != 403);
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), attempts_before_replacement);
        if let Ok(cached) = cached {
            assert_eq!(
                cached.runtime().id(),
                recovered.as_ref().unwrap().runtime().id()
            );
        }
        if status == 200 {
            assert_eq!(
                first.unwrap().runtime().id(),
                recovered.unwrap().runtime().id()
            );
        }
        if status == 503 {
            assert_eq!(
                requests[0].headers["idempotency-key"],
                requests[1].headers["idempotency-key"]
            );
            assert_eq!(requests[0].body, requests[1].body);
        }
        // Actual source replacement still retires the old key, including a denied registration.
        *source.current.write().unwrap() = oauth(Some("login-b"), "replacement");
        assert!(manager.auth().await.is_ok());
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), attempts_before_replacement + 1);
        assert_ne!(
            requests[0].headers["idempotency-key"],
            requests.last().unwrap().headers["idempotency-key"]
        );
    }
}

#[tokio::test]
async fn explicit_keys_reuse_their_owner_without_borrowing_a_command_source() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(registered)
        .mount(&server)
        .await;
    let (root, _, _) = setup(
        &server,
        CodexAuth::from_api_key("ambient"),
        CodexAuth::from_api_key("ambient"),
    )
    .await;
    let command_credentials =
        AuthManager::from_auth_for_testing(CodexAuth::from_api_key("shared-key"));
    let command = Arc::new(Credentials {
        available: std::sync::atomic::AtomicBool::new(true),
        current: RwLock::new(CodexAuth::from_api_key("shared-key")),
        refreshed: CodexAuth::from_api_key("shared-key"),
    });
    command_credentials
        .set_external_auth(command.clone())
        .await
        .unwrap();
    let context = command_credentials.runtime_config();
    let command_runtime = root.bind(Arc::clone(&command_credentials));
    let original_command = command_runtime.auth().await.unwrap();
    command
        .available
        .store(false, std::sync::atomic::Ordering::SeqCst);

    let explicit = root
        .bind_api_key("shared-key", &context)
        .auth()
        .await
        .unwrap();
    assert_eq!(explicit.auth().api_key(), Some("shared-key"));
    assert_ne!(explicit.runtime().id(), original_command.runtime().id());
    let explicit_id = explicit.runtime().id().to_string();
    drop(explicit);
    let reused = root
        .bind_api_key("shared-key", &context)
        .auth()
        .await
        .unwrap();
    assert_eq!(reused.runtime().id(), explicit_id);
    assert_eq!(
        command_runtime.auth().await.unwrap().runtime().id(),
        original_command.runtime().id()
    );

    command
        .available
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let recovered = root.bind(command_credentials).auth().await.unwrap();
    assert_eq!(recovered.runtime().id(), original_command.runtime().id());
    *command.current.write().unwrap() = CodexAuth::from_api_key("replacement");
    assert_ne!(
        command_runtime.auth().await.unwrap().runtime().id(),
        original_command.runtime().id()
    );
    assert_eq!(
        root.bind_api_key("shared-key", &context)
            .auth()
            .await
            .unwrap()
            .runtime()
            .id(),
        explicit_id
    );
    assert_ne!(
        root.bind_api_key("other-key", &context)
            .auth()
            .await
            .unwrap()
            .runtime()
            .id(),
        explicit_id
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 4);
}

#[tokio::test]
async fn explicit_key_stays_independent_when_matching_saved_login_changes() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(registered)
        .expect(2)
        .mount(&server)
        .await;
    let home = tempfile::tempdir().unwrap();
    let credentials = AuthManager::from_auth_for_testing_with_home(
        CodexAuth::from_api_key("shared-key"),
        home.path().to_path_buf(),
    );
    let manager = Arc::new(RuntimeAuthManager::new(
        credentials.clone(),
        AgentHostAuthorization::InstallationId {
            installation_id: Uuid::nil(),
        },
        RuntimeRegistrationMetadata {
            harness: None,
            harness_version: None,
            role: RuntimeRole::Orchestrator,
        },
        format!("{}/agent/register", server.uri()).parse().unwrap(),
    ));
    let explicit = manager.bind_api_key("shared-key", &credentials.runtime_config());
    let initial = explicit.auth().await.unwrap();
    codex_login::login_with_api_key(
        home.path(),
        "replacement",
        AuthCredentialsStoreMode::File,
        AuthKeyringBackendKind::Direct,
    )
    .unwrap();
    credentials.reload().await;

    let selected = explicit.auth().await.unwrap();
    assert_eq!(selected.auth().api_key(), Some("shared-key"));
    assert_eq!(selected.runtime().id(), initial.runtime().id());
    assert_eq!(
        manager.auth().await.unwrap().auth().api_key(),
        Some("replacement")
    );
    assert_eq!(
        manager
            .bind_api_key("shared-key", &credentials.runtime_config())
            .auth()
            .await
            .unwrap()
            .runtime()
            .id(),
        initial.runtime().id(),
    );
    server.verify().await;
}
