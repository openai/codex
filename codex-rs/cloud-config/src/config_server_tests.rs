#![cfg(test)]

use super::*;
use crate::ConfigServerLoginMethod;
use crate::bundle_loader::managed_config_bundle_loader_for_service;
use crate::service::CLOUD_CONFIG_BUNDLE_TIMEOUT;
use crate::service::CloudConfigBundleService;
use codex_config::CloudConfigBundleLoader;
use codex_config::ConfigServer;
use codex_config::ConfigServerOAuth;
use codex_config::test_support::CloudConfigBundleFixture;
use codex_keyring_store::tests::MockKeyringStore;
use codex_login::test_support::transport_default_auth_route_config;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tempfile::tempdir;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::header;
use wiremock::matchers::method;
use wiremock::matchers::path;

// HTTP fixtures exercise the same service while production enforces HTTPS at construction.
fn remote_loader(url: String, codex_home: PathBuf) -> CloudConfigBundleLoader {
    let factory = transport_default_auth_route_config()
        .http_client_factory()
        .clone();
    let source = ConfigServerSource::new(url, /*oauth*/ None, codex_home.clone(), factory).unwrap();
    managed_config_bundle_loader_for_service(CloudConfigBundleService::from_source(
        source,
        codex_home,
        CLOUD_CONFIG_BUNDLE_TIMEOUT,
    ))
    .0
}

fn oauth_config(base_url: &str) -> OAuthSessionConfig {
    OAuthSessionConfig {
        authorization_url: format!("{base_url}/authorize"),
        token_url: format!("{base_url}/token"),
        device_authorization_url: None,
        client_id: "company-client".into(),
        resource: None,
        scopes: vec![],
        redirect_port: None,
        credentials_store: Default::default(),
    }
}

#[tokio::test]
async fn gateway_policy_snapshot_preserves_provider_auth_only_for_the_enrolled_root() {
    let home = tempdir().unwrap();
    let path = home.path().join("requirements.toml");
    let gateway = "[gateway]\nbase_url = 'https://gateway.example/team/'";
    let config = || {
        codex_core::config::ConfigBuilder::default()
            .codex_home(home.path().into())
            .loader_overrides(
                codex_config::LoaderOverrides::with_managed_config_path_for_tests(
                    home.path().join("managed_config.toml"),
                ),
            )
    };
    std::fs::write(
        &path,
        format!(
            r#"{gateway}
[gateway.auth]
authorization_url = "https://login.example/authorize"
token_url = "https://login.example/token"
client_id = "codex"
"#
        ),
    )
    .unwrap();
    let explicit = config().build().await.unwrap();
    let resolved = explicit
        .config_layer_stack
        .requirements_toml()
        .config_server
        .clone()
        .unwrap();

    std::fs::write(&path, gateway).unwrap();
    let mut configured = resolved.clone();
    configured.oauth = None;
    let factory = transport_default_auth_route_config();
    let loader = CloudConfigBundleLoader::new(async { Ok(Some(Default::default())) })
        .with_config_server_resolution(ConfigServerResolution {
            outbound_proxy_policy: factory.http_client_factory().outbound_proxy_policy(),
            system_proxy_fallback: false,
            resolved,
            configured,
        });
    let frozen = CloudConfigBundleLoader::from_snapshot(loader.get_snapshot().await);
    let loaded = config()
        .cloud_config_bundle(frozen.clone())
        .build()
        .await
        .unwrap();
    loaded
        .config_layer_stack
        .ensure_config_server_applied()
        .unwrap();
    assert_eq!(loaded.model_provider, explicit.model_provider);

    std::fs::write(
        path,
        "[gateway]\nbase_url = 'https://gateway.example/other'",
    )
    .unwrap();
    // The old server can also have authorized other inference providers.
    // Reject its entire policy before any of those routes become available.
    let err = config()
        .cloud_config_bundle(frozen)
        .build()
        .await
        .expect_err("policy from the previous enrollment");
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
}

#[tokio::test]
async fn a_supplied_chatgpt_token_does_not_replace_config_server_sign_in() {
    let server = MockServer::start().await;
    let home = tempdir().unwrap();
    let endpoint = format!("https://{}", server.address());
    let mut config = codex_core::config::ConfigBuilder::default()
        .codex_home(home.path().into())
        .build()
        .await
        .unwrap()
        .auth_config();
    config.chatgpt_base_url = Some(server.uri());
    let requirements = codex_config::ConfigRequirementsToml {
        config_server: Some(ConfigServer {
            base_url: format!("{endpoint}/settings"),
            oauth: Some(Box::new(ConfigServerOAuth::Explicit(oauth_config(
                &endpoint,
            )))),
        }),
        ..Default::default()
    };
    let chatgpt = codex_login::CodexAuth::from_external_chatgpt_tokens(
        "e30.e30.c2ln",
        "endor",
        /*chatgpt_plan_type*/ None,
    )
    .unwrap();
    let loader = crate::managed_config_bundle_loader_for_auth(config, &chatgpt, &requirements)
        .await
        .unwrap();
    assert_eq!(loader.config_server(), requirements.config_server.as_ref());
    let error = loader.get().await.unwrap_err();
    assert_eq!(error.code(), CloudConfigBundleLoadErrorCode::Auth);
    assert_eq!(
        error.to_string(),
        "Sign in to the configuration server to load your organization's settings"
    );
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn device_endpoint_failure_points_to_config_server_oauth() {
    let server = MockServer::start().await;
    let home = tempdir().unwrap();
    let oauth = OAuthSessionConfig {
        device_authorization_url: Some(format!("{}/missing", server.uri())),
        ..oauth_config(&server.uri())
    };
    let source = ConfigServerSource::new(
        server.uri(),
        Some(oauth),
        home.path().to_path_buf(),
        transport_default_auth_route_config()
            .http_client_factory()
            .clone(),
    )
    .unwrap();
    let service = CloudConfigBundleService::from_source(
        source,
        home.path().into(),
        CLOUD_CONFIG_BUNDLE_TIMEOUT,
    );
    let error = service
        .ensure_login(async |_| ConfigServerLoginMethod::DeviceCode {
            browser_fallback: Some(|_| panic!("unexpected browser sign-in")),
            present: |_| panic!("unexpected device code"),
        })
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Config server sign-in failed. Check config_server.oauth and the credential store."
    );
}

#[tokio::test]
async fn policy_reload_reuses_discovery_only_for_the_same_config_server() {
    let home = tempdir().unwrap();
    let mut auth = codex_core::config::Config::load_default_with_cli_overrides_for_codex_home(
        home.path().into(),
        vec![],
    )
    .await
    .unwrap()
    .auth_config();
    // Any attempt to rediscover metadata during reload will fail.
    let default = HttpClientFactory::new(codex_http_client::OutboundProxyPolicy::ReqwestDefault);
    let blocked = default
        .clone()
        .with_network_policy(codex_http_client::NetworkPolicyController::default().policy());
    auth.auth_route_config = AuthRouteConfig::from_http_client_factory(blocked);
    let base_url = "https://config.example";
    let server = |url: &str| ConfigServer {
        base_url: url.into(),
        oauth: None,
    };
    let requirements = codex_config::ConfigRequirementsToml {
        config_server: Some(server(base_url)),
        ..Default::default()
    };
    let oauth = Box::new(ConfigServerOAuth::Explicit(oauth_config(
        "https://login.example",
    )));
    let system = HttpClientFactory::new(codex_http_client::OutboundProxyPolicy::RespectSystemProxy);
    let fallback = default.clone().with_system_proxy_fallback();
    for (previous_url, discovered_oauth, factory, reuse) in [
        (base_url, Some(oauth.clone()), &default, true),
        (base_url, None, &default, true),
        ("https://other.example", None, &default, false),
        (base_url, Some(oauth), &system, false),
        (base_url, None, &fallback, false),
    ] {
        let previous = ConfigServerResolution {
            outbound_proxy_policy: factory.outbound_proxy_policy(),
            system_proxy_fallback: factory.allows_system_proxy_fallback(),
            configured: server(previous_url),
            resolved: ConfigServer {
                oauth: discovered_oauth,
                ..server(previous_url)
            },
        };
        let loader = crate::managed_config_bundle_loader_for_storage(
            auth.clone(),
            &requirements,
            /*enable_codex_api_key_env*/ false,
            Some(&previous),
        )
        .await
        .unwrap();
        assert_eq!(
            loader.config_server_resolution(),
            reuse.then_some(&previous)
        );
    }
}

#[tokio::test]
async fn policy_fetch_uses_replacement_config_server_credentials() {
    let server = MockServer::start().await;
    let resource = "https://config.example/audience";
    let resource_field = b"resource=https%3A%2F%2Fconfig.example%2Faudience";
    Mock::given(method("POST"))
        .and(path("/oauth/device"))
        .and(form_has_field(resource_field))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "device_code": "device-code",
            "user_code": "ABCD-EFGH",
            "verification_uri": "https://login.example/device",
            "expires_in": 60,
            "interval": 1,
        })))
        .expect(7)
        .mount(&server)
        .await;
    Mock::given(path("/token"))
        .and(form_has_field(b"device_code=device-code"))
        .and(form_has_field(resource_field))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "expired", "refresh_token": "revoked",
            "token_type": "Bearer", "expires_in": 1,
        })))
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    let sign_ins = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .and(path("/token"))
        .and(form_has_field(resource_field))
        .respond_with(move |request: &wiremock::Request| {
            if request
                .body
                .split(|byte| *byte == b'&')
                .any(|field| field == b"grant_type=refresh_token")
            {
                return ResponseTemplate::new(400).set_body_json(json!({"error": "invalid_grant"}));
            }
            let sign_in = sign_ins.fetch_add(1, Ordering::Relaxed);
            if sign_in == 1 {
                return ResponseTemplate::new(400).set_body_json(json!({"error": "access_denied"}));
            }
            ResponseTemplate::new(200).set_body_json(json!({
                "access_token": format!("account-{sign_in}"),
                "refresh_token": format!("refresh-{sign_in}"),
                "token_type": "Bearer", "expires_in": 3600,
            }))
        })
        .mount(&server)
        .await;
    let policies = ["never", "on-request"].map(|approval| {
        CloudConfigBundleFixture::enterprise_requirement(format!(
            "allowed_approval_policies = ['{approval}']"
        ))
        .into_bundle()
    });
    let conflicting_policy =
        CloudConfigBundleFixture::enterprise_config("forced_login_method = 'chatgpt'")
            .into_bundle();
    for (account, policy) in [
        (0, &policies[0]),
        (3, &conflicting_policy),
        (4, &policies[1]),
        (5, &policies[0]),
    ] {
        Mock::given(path("/settings/codex/config/bundle"))
            .and(header("authorization", format!("Bearer account-{account}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(policy))
            .mount(&server)
            .await;
    }
    Mock::given(path("/settings/codex/config/bundle"))
        .and(header("authorization", "Bearer account-2"))
        .respond_with(ResponseTemplate::new(403))
        .expect(1..)
        .mount(&server)
        .await;
    Mock::given(path("/settings/codex/config/bundle"))
        .and(header("authorization", "Bearer account-6"))
        .respond_with(ResponseTemplate::new(403))
        .expect(0)
        .mount(&server)
        .await;
    let home = tempdir().unwrap();
    let requirements_path = home.path().join("requirements.toml");
    std::fs::write(&requirements_path, "allowed_login_methods = ['api']").unwrap();
    let network = codex_http_client::NetworkPolicyController::default();
    assert!(network.publish(
        network.policy().revision(),
        codex_http_client::DestinationPolicy::Unrestricted,
    ));
    let factory = transport_default_auth_route_config()
        .http_client_factory()
        .clone()
        .with_network_policy(network.policy());
    let oauth = OAuthSessionConfig {
        device_authorization_url: Some(format!("{}/oauth/device", server.uri())),
        resource: Some(resource.into()),
        ..oauth_config(&server.uri())
    };
    let keyring = Arc::new(MockKeyringStore::default());
    let manager = || {
        OAuthSessionManager::new(
            oauth.clone(),
            home.path().to_path_buf(),
            &factory,
            keyring.clone(),
        )
        .unwrap()
    };
    let auth = manager().without_interactive_login();
    let source = || ConfigServerSource {
        cache_namespace: "test".into(),
        client: BackendClient::for_config_endpoint(
            format!("{}/settings", server.uri()),
            factory.clone(),
        ),
        auth: Some(manager().without_interactive_login()),
    };
    let new_service = || {
        CloudConfigBundleService::from_source(
            source(),
            home.path().to_path_buf(),
            CLOUD_CONFIG_BUNDLE_TIMEOUT,
        )
    };
    let device = || ConfigServerLoginMethod::DeviceCode {
        browser_fallback: None,
        present: |prompt| assert_eq!(prompt.user_code, "ABCD-EFGH"),
    };
    // First sign-in persists the grant even when policy is unavailable.
    new_service()
        .ensure_login(async |_| device())
        .await
        .unwrap();
    let first_grant = auth.authorization_id().await.unwrap();
    tokio::time::timeout(
        Duration::from_secs(20),
        new_service().ensure_login(async |supports_device_auth| {
            assert!(supports_device_auth);
            device()
        }),
    )
    .await
    .expect("device sign-in should complete")
    .unwrap();
    let service = new_service();
    let saved_grant = auth.authorization_id().await.unwrap();
    assert_ne!(saved_grant, first_grant);
    assert_eq!(
        service.load_startup_bundle_with_timeout().await.unwrap(),
        Some(policies[0].clone())
    );
    new_service()
        .ensure_login(async |_| {
            panic!("saved credentials should skip login method selection");
        })
        .await
        .unwrap();
    let login = async || {
        new_service()
            .login(
                device(),
                async || Ok(()),
                async |loader| loader.get().await.map_err(std::io::Error::other),
            )
            .await
    };
    for _ in 0..2 {
        assert!(login().await.is_err());
        assert_eq!(manager().authorization_id().await.unwrap(), saved_grant);
    }
    let rejected = new_service()
        .login(
            device(),
            async || Ok(()),
            async |loader| {
                let loaded = codex_core::config::ConfigBuilder::default()
                    .codex_home(home.path().to_path_buf())
                    .loader_overrides(codex_config::LoaderOverrides {
                        system_requirements_path: Some(requirements_path.clone()),
                        ignore_project_config: true,
                        ..codex_config::LoaderOverrides::without_managed_config_for_tests()
                    })
                    .cloud_config_bundle(loader)
                    .build()
                    .await?;
                assert_eq!(manager().authorization_id().await.unwrap(), saved_grant);
                loaded.validate_windows_mxc_requirement()?;
                loaded.auth_config().validate()
            },
        )
        .await;
    assert_eq!(
        rejected.unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );
    assert_eq!(manager().resolve_access_token().await.unwrap(), "account-0");
    assert_eq!(
        new_service().get_latest().await.unwrap(),
        Some(policies[0].clone())
    );
    assert!(auth.refresh_access_token("account-0").await.is_err());
    assert_eq!(login().await.unwrap(), Some(policies[1].clone()));
    let restarted = manager();
    assert_ne!(restarted.authorization_id().await.unwrap(), saved_grant);
    assert_eq!(restarted.resolve_access_token().await.unwrap(), "account-4");
    assert_eq!(
        new_service().get_latest().await.unwrap(),
        Some(policies[1].clone())
    );

    auth.login_with_browser(std::future::pending(), complete_browser_authorization)
        .await
        .unwrap();
    // The old access token is still valid, so this must detect the changed grant.
    assert_eq!(
        service.load_startup_bundle_with_timeout().await.unwrap(),
        Some(policies[0].clone())
    );
    let saved_grant = manager().authorization_id().await.unwrap();
    let denied = new_service()
        .login(
            device(),
            async || {
                assert!(network.publish(
                    network.policy().revision(),
                    codex_http_client::DestinationPolicy::Restricted {
                        allowed_hosts: Default::default(),
                    },
                ));
                Ok(())
            },
            async |loader| loader.get().await.map_err(std::io::Error::other),
        )
        .await;
    assert!(denied.is_err());
    assert_eq!(manager().authorization_id().await.unwrap(), saved_grant);
    server.verify().await;
}

fn form_has_field(field: &'static [u8]) -> impl wiremock::Match {
    move |request: &wiremock::Request| {
        request
            .body
            .split(|byte| *byte == b'&')
            .any(|pair| pair == field)
    }
}

fn complete_browser_authorization(url: &wiremock::http::Url) {
    let query = url
        .query_pairs()
        .collect::<std::collections::HashMap<_, _>>();
    let callback = format!(
        "{}?code=browser-authorization-code&state={}",
        query["redirect_uri"], query["state"]
    );
    tokio::spawn(async move {
        codex_login::auth::default_client::create_client_without_request_logging()
            .get(callback)
            .send()
            .await
            .expect("OAuth callback");
    });
}

#[tokio::test]
async fn cached_policy_is_reused_only_for_the_same_endpoint() {
    let server = MockServer::start().await;
    let home = tempdir().unwrap();
    let endpoint = format!("{}/settings", server.uri());
    let loader = || remote_loader(endpoint.clone(), home.path().to_path_buf());
    let bundle =
        CloudConfigBundleFixture::enterprise_requirement("allowed_approval_policies = ['never']")
            .into_bundle();
    Mock::given(method("GET"))
        .and(path("/settings/codex/config/bundle"))
        .respond_with(ResponseTemplate::new(/*s*/ 200).set_body_json(&bundle))
        .mount(&server)
        .await;
    let first = loader();
    assert_eq!(first.get().await.unwrap(), Some(bundle.clone()));
    drop(first);
    server.reset().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(/*s*/ 403))
        .mount(&server)
        .await;
    assert_eq!(loader().get().await.unwrap(), Some(bundle));
    let different = remote_loader(
        format!("{}/different", server.uri()),
        home.path().to_path_buf(),
    );
    assert_eq!(different.get().await.unwrap_err().status_code(), Some(403));
}
