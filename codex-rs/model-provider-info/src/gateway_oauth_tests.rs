use super::*;
use pretty_assertions::assert_eq;

fn provider(extra: &str) -> ModelProviderInfo {
    toml::from_str(&format!(
        r#"
base_url = "https://gateway.example.test/v1"
[gateway_oauth]
authorization_url = "https://login.example.test/authorize"
token_url = "https://login.example.test/token"
client_id = "codex"
{extra}
"#
    ))
    .unwrap()
}

#[test]
fn parses_header_and_cookie_delivery() {
    let header = provider("delivery = { kind = 'header', name = 'x-gateway-auth' }");
    assert_eq!(header.validate(), Ok(()));
    let oauth = header.gateway_oauth.unwrap();
    assert_eq!(
        oauth.gateway_sso().unwrap().delivery,
        GatewayOAuthDelivery::Header {
            name: "x-gateway-auth".into(),
            scheme: "Bearer".into(),
        }
    );
    let cookie = provider("delivery = { kind = 'cookie', name = 'gateway_session' }");
    assert_eq!(cookie.validate(), Ok(()));
    assert_eq!(
        toml::from_str::<ModelProviderInfo>(&toml::to_string(&cookie).unwrap()).unwrap(),
        cookie
    );
}

#[test]
fn named_gateway_credentials_require_unique_headers_and_one_origin() {
    let config = r#"
base_url = "https://gateway.example.test/v1"
[gateway_oauth.gateway_sso]
authorization_url = "https://login.example.test/authorize"
token_url = "https://login.example.test/token"
client_id = "codex"
delivery = { kind = "header", name = "X-Work" }
[gateway_oauth.inference]
authorization_url = "https://upstream.example.test/authorize"
token_url = "https://upstream.example.test/token"
client_id = "upstream"
delivery = { kind = "header", name = "X-Inference" }
"#;
    let mut provider: ModelProviderInfo = toml::from_str(config).unwrap();
    assert_eq!(provider.validate(), Ok(()));
    provider.model_catalog_url = Some("https://elsewhere.example.test/models".into());
    assert!(provider.validate().unwrap_err().contains("same scheme"));

    // Two names can use one grant, but must agree on how to sign in.
    let aliases = config
        .replace("upstream.example.test", "login.example.test")
        .replace("\"upstream\"", "\"codex\"");
    let mut shared: ModelProviderInfo = toml::from_str(&aliases).unwrap();
    assert_eq!(shared.validate(), Ok(()));
    shared.name = crate::GCP_PROVIDER_NAME.to_owned();
    assert!(
        shared
            .validate()
            .unwrap_err()
            .contains("built-in authentication")
    );
    let conflict: ModelProviderInfo =
        toml::from_str(&format!("{aliases}\nredirect_port = 1455")).unwrap();
    assert!(conflict.validate().unwrap_err().contains("redirect_port"));

    let collision: ModelProviderInfo =
        toml::from_str(&config.replace("X-Inference", "x-WORK")).unwrap();
    assert!(
        collision
            .validate()
            .unwrap_err()
            .contains("Multiple credentials")
    );
}

#[test]
fn a_remote_device_authorization_url_requires_https() {
    for (url, valid) in [
        ("https://login.example.test/devicecode", true),
        ("http://login.example.test/devicecode", false),
    ] {
        let config = provider(&format!(
            "device_authorization_url = '{url}'\ndelivery = {{ kind = 'header', name = 'x-gateway-auth' }}"
        ));
        assert_eq!(config.validate().is_ok(), valid, "{url}");
    }
}

#[test]
fn rejects_unsafe_endpoints_and_delivery_collisions() {
    let valid = provider("delivery = { kind = 'header', name = 'x-gateway-auth' }");
    for url in [
        "http://remote.example.test",
        "https://user:secret@gateway.example.test",
        "https://gateway.example.test/#secret",
        "file:///token",
    ] {
        let mut invalid = valid.clone();
        invalid.base_url = Some(url.into());
        assert!(invalid.validate().is_err());
        invalid = valid.clone();
        let Some(GatewayOAuthConfig::OAuth(settings)) = &mut invalid.gateway_oauth else {
            unreachable!()
        };
        settings.token_url = url.into();
        let error = invalid.validate().unwrap_err();
        assert!(!error.contains(url));
    }
    for name in [
        "HOST",
        "x-openai-actor-authorization",
        "content-length",
        "sec-websocket-key",
        "bad name",
    ] {
        let invalid = provider(&format!(
            "delivery = {{ kind = 'header', name = '{name}' }}"
        ));
        assert!(invalid.validate().is_err(), "{name}");
    }
    let mut collision = valid;
    collision.http_headers = Some(std::collections::HashMap::from([(
        "X-Gateway-Auth".into(),
        "static".into(),
    )]));
    assert!(collision.validate().is_err());
    let mut cookie = provider("delivery = { kind = 'cookie', name = 'gateway' }");
    cookie.env_http_headers = Some(std::collections::HashMap::from([(
        "COOKIE".into(),
        "COOKIE_ENV".into(),
    )]));
    assert!(cookie.validate().is_err());
}

#[test]
fn credential_export_rejects_oauth_settings() {
    for oauth in [
        "client_id = 'codex'",
        "scopes = []",
        "credentials_store = 'keyring'",
        "authorization_url = 'https://example.test/authorize'\ntoken_url = 'https://example.test/token'\nclient_id = 'codex'",
    ] {
        let config =
            format!("[gateway_oauth]\ncredential_export = {{ command = 'export-token' }}\n{oauth}");
        let error = toml::from_str::<ModelProviderInfo>(&config).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("choose one gateway credential source"),
            "{error}"
        );
    }
}

#[test]
fn gateway_bearer_requires_the_model_catalog_to_share_its_origin() {
    let other = "https://gateway.example.test:8443/catalog";
    let mut info = provider("");
    info.model_catalog_url = Some(other.into());
    assert!(
        info.validate()
            .unwrap_err()
            .contains("same scheme, host, and port as base_url")
    );

    info.model_catalog_url = Some("https://gateway.example.test:443/custom/catalog".into());
    assert_eq!(info.validate(), Ok(()));

    let mut legacy = provider("delivery = { kind = 'header', name = 'x-gateway-auth' }");
    legacy.model_catalog_url = Some(other.into());
    assert_eq!(legacy.validate(), Ok(()));
}

#[test]
fn omitted_delivery_rejects_an_existing_provider_bearer() {
    let mut info = provider("");
    assert_eq!(info.validate(), Ok(()));
    info.requires_openai_auth = true;
    assert!(
        info.validate()
            .unwrap_err()
            .contains("gateway_oauth.delivery")
    );
    info.requires_openai_auth = false;
    info.env_key = Some("PROVIDER_API_KEY".into());
    assert!(
        info.validate()
            .unwrap_err()
            .contains("gateway_oauth.delivery")
    );

    let mut explicit = provider("delivery = { kind = 'header', name = 'x-gateway-auth' }");
    explicit.env_key = info.env_key;
    assert_eq!(explicit.validate(), Ok(()));
}

#[test]
fn usage_url_follows_the_gateway_credential_origin_policy() {
    let mut info = provider("");
    info.usage_url = Some("https://gateway.example.test/v1/usage/me".into());
    assert_eq!(info.validate(), Ok(()));
    info.usage_url = Some("https://usage.example.test/v1/usage/me".into());
    assert!(info.validate().unwrap_err().contains("Set usage_url"));
    let mut custom = provider("delivery = { kind = 'header', name = 'x-gateway-auth' }");
    custom.usage_url = info.usage_url;
    assert_eq!(custom.validate(), Ok(()));
    custom.requires_openai_auth = true;
    assert_eq!(custom.validate(), Ok(()));
    custom.usage_url = Some("http://usage.example.test/insecure".into());
    assert!(
        custom
            .validate()
            .unwrap_err()
            .contains("usage_url must use HTTPS")
    );
}

#[test]
fn usage_url_rejects_builtin_providers() {
    for mut info in [
        ModelProviderInfo::create_openai_provider(/*base_url*/ None),
        ModelProviderInfo::create_gcp_provider(),
        ModelProviderInfo::create_amazon_bedrock_provider(/*aws*/ None),
        ModelProviderInfo::create_amazon_bedrock_runtime_provider(/*aws*/ None),
    ] {
        info.base_url = Some("https://gateway.example.test/v1".into());
        info.usage_url = Some("https://gateway.example.test/v1/usage/me".into());
        assert!(
            info.validate()
                .unwrap_err()
                .contains("requires a custom provider")
        );
    }
}
