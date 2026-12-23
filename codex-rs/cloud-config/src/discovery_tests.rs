#![cfg(test)]

//! Tests config-server OAuth discovery, client settings, and routing.

use super::DISCOVERY_TIMEOUT;
use super::resolve_config_server;
use super::resolve_oauth;
use crate::config_server_bundle_loader;
use codex_config::CloudConfigBundleLoadErrorCode;
use codex_config::ConfigServer;
use codex_config::ConfigServerOAuth;
use codex_config::OAuthDiscoveryOverrides;
use codex_config::RequirementSource;
use codex_config::RequirementsLayerEntry;
use codex_config::compose_requirements;
use codex_login::AuthRouteConfig;
use codex_login::OAuthSessionConfig;
use codex_login::test_support::transport_default_auth_route_config;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use std::io;
use std::net::TcpListener;
use std::time::Duration;
use tempfile::tempdir;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::path;

fn metadata(issuer: &str) -> Value {
    json!({
        "issuer": issuer,
        "authorization_endpoint": "https://login.example/authorize",
        "token_endpoint": "https://login.example/token",
        "scopes_supported": ["openid", "profile"],
    })
}

fn client_id_only() -> ConfigServerOAuth {
    ConfigServerOAuth::Discover(OAuthDiscoveryOverrides {
        client_id: Some("codex".into()),
        ..Default::default()
    })
}

#[tokio::test]
async fn preserves_explicit_codex_client_id_and_optional_device_endpoint() {
    let server = MockServer::start().await;
    for device_url in [None, Some("https://login.example/device")] {
        server.reset().await;
        Mock::given(path("/"))
            .respond_with(
                ResponseTemplate::new(401)
                    .insert_header("WWW-Authenticate", "Bearer scope=\"read\""),
            )
            .mount(&server)
            .await;
        let mut metadata = metadata(&server.uri());
        if let Some(device_url) = device_url {
            metadata["device_authorization_endpoint"] = json!(device_url);
        }
        Mock::given(path("/.well-known/oauth-authorization-server"))
            .respond_with(ResponseTemplate::new(200).set_body_json(metadata))
            .expect(1)
            .mount(&server)
            .await;
        assert_eq!(
            resolve_oauth(
                &server.uri(),
                &transport_default_auth_route_config(),
                Some(&client_id_only())
            )
            .await
            .unwrap(),
            Some(OAuthSessionConfig {
                authorization_url: "https://login.example/authorize".into(),
                token_url: "https://login.example/token".into(),
                device_authorization_url: device_url.map(str::to_owned),
                client_id: "codex".into(),
                resource: None,
                scopes: Vec::new(),
                redirect_port: None,
                credentials_store: Default::default(),
            })
        );
    }
}

#[tokio::test]
async fn discovers_resource_scopes_only_when_omitted() {
    let server = MockServer::start().await;
    let routes = transport_default_auth_route_config();
    let overrides = OAuthDiscoveryOverrides {
        client_id: Some("company-client".into()),
        scopes: Some(vec!["read".into(), "offline_access".into()]),
        redirect_port: Some(14567),
        resource: Some("api://gateway".into()),
        ..Default::default()
    };
    let configured = ConfigServerOAuth::Discover(overrides.clone());
    // Configured OAuth never silently becomes anonymous.
    let error = resolve_oauth(&server.uri(), &routes, Some(&configured))
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("authorization_url and token_url")
    );

    Mock::given(path("/.well-known/oauth-protected-resource"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "resource": server.uri(),
            "scopes_supported": ["read", "admin"],
        })))
        .mount(&server)
        .await;
    Mock::given(path("/.well-known/oauth-authorization-server"))
        .respond_with(ResponseTemplate::new(200).set_body_json(metadata(&server.uri())))
        .mount(&server)
        .await;
    let scopes_only = ConfigServerOAuth::Discover(OAuthDiscoveryOverrides {
        scopes: Some(vec!["read".into()]),
        ..Default::default()
    });
    for missing_id in [None, Some(&scopes_only)] {
        let error = resolve_oauth(&server.uri(), &routes, missing_id)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("gateway.auth.client_id"));
        assert!(error.to_string().contains("config_server.oauth.client_id"));
    }
    let session = resolve_oauth(&server.uri(), &routes, Some(&configured))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(session.client_id, overrides.client_id.unwrap());
    assert_eq!(session.scopes, overrides.scopes.unwrap());
    assert_eq!(session.redirect_port, overrides.redirect_port);
    assert_eq!(session.resource, overrides.resource);

    for (table, auth) in [("gateway", "auth"), ("config_server", "oauth")] {
        for (setting, expected) in [("", vec!["read", "admin"]), ("scopes = []", vec![])] {
            let requirements = compose_requirements([RequirementsLayerEntry::from_toml(
                RequirementSource::MdmManagedPreferences {
                    domain: "com.openai.codex".into(),
                    key: "requirements".into(),
                },
                format!(
                    r#"[{table}]
base_url = "https://gateway.example"
[{table}.{auth}]
client_id = "codex"
{setting}"#
                ),
            )])
            .unwrap()
            .unwrap();
            let configured = requirements.config_server.unwrap().value;
            let session = resolve_oauth(&server.uri(), &routes, configured.oauth.as_deref())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(session.scopes, expected);
        }
    }
}

#[tokio::test]
async fn rejects_invalid_device_endpoint() {
    let server = MockServer::start().await;
    let mut metadata = metadata(&server.uri());
    metadata["device_authorization_endpoint"] = json!(["secret"]);
    Mock::given(path("/.well-known/oauth-authorization-server"))
        .respond_with(ResponseTemplate::new(200).set_body_json(metadata))
        .expect(1)
        .mount(&server)
        .await;
    let error = resolve_oauth(
        &server.uri(),
        &transport_default_auth_route_config(),
        Some(&client_id_only()),
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "OAuth discovery device endpoint is invalid"
    );
}

#[tokio::test]
async fn bundle_load_reports_discovery_timeout() {
    let server = MockServer::start().await;
    Mock::given(path("/.well-known/oauth-authorization-server"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(metadata(&server.uri()))
                .set_delay(DISCOVERY_TIMEOUT + Duration::from_secs(1)),
        )
        .expect(1)
        .mount(&server)
        .await;
    let home = tempdir().unwrap();
    let loader = config_server_bundle_loader(
        ConfigServer {
            base_url: server.uri(),
            oauth: None,
        },
        home.path().to_path_buf(),
        &transport_default_auth_route_config(),
        /*previous*/ None,
    )
    .await;
    let error = loader.get().await.unwrap_err();
    assert_eq!(error.code(), CloudConfigBundleLoadErrorCode::Timeout);
}

#[tokio::test]
async fn preserves_explicit_oauth_without_discovery() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let routes = transport_default_auth_route_config();
    let explicit_oauth = OAuthSessionConfig {
        authorization_url: String::from("https://login.example/authorize"),
        token_url: String::from("https://login.example/token"),
        device_authorization_url: None,
        client_id: String::from("existing-client"),
        resource: Some(String::from("existing-resource")),
        scopes: vec![String::from("existing-scope")],
        redirect_port: Some(1455),
        credentials_store: Default::default(),
    };

    let config = ConfigServer {
        base_url: format!("https://{address}"),
        oauth: Some(Box::new(ConfigServerOAuth::Explicit(explicit_oauth))),
    };
    assert_eq!(
        resolve_config_server(&config, &routes, /*previous*/ None)
            .await
            .unwrap()
            .resolved,
        config
    );
    let home = tempfile::tempdir().unwrap();
    crate::anonymous_config_server_bundle_loader(&config, home.path().into(), &routes)
        .await
        .expect_err("Git must refuse explicit OAuth without fetching anonymous policy");
    assert_eq!(
        listener
            .accept()
            .expect_err("OAuth discovery should be skipped")
            .kind(),
        io::ErrorKind::WouldBlock
    );
}

#[tokio::test]
async fn discovery_obeys_local_network_policy_without_requiring_fetched_policy() {
    let server = MockServer::start().await;
    let allowed = transport_default_auth_route_config()
        .http_client_factory()
        .clone();
    let blocked = allowed
        .clone()
        .with_network_policy(codex_http_client::NetworkPolicyController::default().policy());
    let routes = AuthRouteConfig::from_http_client_factory(blocked.clone())
        .with_local_bootstrap_factory(allowed.clone());
    Mock::given(path("/.well-known/oauth-authorization-server"))
        .respond_with(ResponseTemplate::new(200).set_body_json(metadata(&server.uri())))
        .expect(1)
        .mount(&server)
        .await;
    assert!(
        resolve_oauth(&server.uri(), &routes, Some(&client_id_only()))
            .await
            .unwrap()
            .is_some()
    );

    server.reset().await;
    let routes =
        AuthRouteConfig::from_http_client_factory(allowed).with_local_bootstrap_factory(blocked);
    assert!(
        resolve_oauth(&server.uri(), &routes, Some(&client_id_only()))
            .await
            .is_err()
    );
    assert!(server.received_requests().await.unwrap().is_empty());
}
