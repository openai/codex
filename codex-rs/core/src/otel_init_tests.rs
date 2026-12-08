//! Validate the binding between gateway exporters and the managed provider.

#![cfg(test)]

use codex_config::CloudConfigBundleLoader;
use codex_config::ConfigServer;
use codex_config::ConfigServerResolution;
use codex_http_client::OutboundProxyPolicy;
use codex_model_provider_info::GatewayOAuthDelivery;
use codex_otel::OtelExporter;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn gateway_export_uses_resolved_enrollment_after_provider_switch() -> std::io::Result<()> {
    let home = tempfile::tempdir()?;
    std::fs::write(
        home.path().join("requirements.toml"),
        r#"
allowed_model_providers = ["openai"]
[gateway]
base_url = "https://gateway.example/team/"
requires_openai_auth = true
[gateway.auth]
client_id = "codex"
[gateway.auth.delivery]
kind = "header"
name = "X-Gateway-Authorization"
"#,
    )?;
    std::fs::write(home.path().join("config.toml"), "model_provider = 'openai'")?;
    let builder = || {
        crate::config::ConfigBuilder::default()
            .codex_home(home.path().to_path_buf())
            .loader_overrides(
                codex_config::LoaderOverrides::with_managed_config_path_for_tests(
                    home.path().join("managed_config.toml"),
                ),
            )
    };
    let config = builder().build().await?;
    assert!(
        config
            .config_layer_stack
            .ensure_config_server_applied()
            .is_err()
    );
    assert!(super::resolve_gateway(&config)?.is_none());
    let configured = config
        .config_layer_stack
        .requirements_toml()
        .config_server
        .clone()
        .unwrap();
    let resolved: ConfigServer = toml::from_str(
        r#"
base_url = "https://gateway.example/team"
[oauth]
authorization_url = "https://login.example/authorize"
token_url = "https://login.example/token"
client_id = "codex"
"#,
    )
    .unwrap();
    let loader =
        CloudConfigBundleLoader::default().with_config_server_resolution(ConfigServerResolution {
            configured,
            resolved,
            outbound_proxy_policy: OutboundProxyPolicy::ReqwestDefault,
            system_proxy_fallback: false,
        });
    let config = builder().cloud_config_bundle(loader).build().await?;
    assert_eq!(config.model_provider_id, "openai");
    let gateway = super::resolve_gateway(&config)?.expect("resolved Gateway");
    let OtelExporter::OtlpHttp {
        endpoint,
        auth: Some(auth),
        ..
    } = gateway.for_signal("metrics")
    else {
        panic!("expected authenticated Gateway metrics");
    };
    assert_eq!(endpoint, "https://gateway.example/team/v1/metrics");
    assert_eq!(auth.endpoint, endpoint);
    assert_eq!(
        auth.delivery,
        GatewayOAuthDelivery::Header {
            name: "X-Gateway-Authorization".into(),
            scheme: "Bearer".into(),
        }
    );

    // A managed provider with the same name and URL is not an enrollment.
    std::fs::write(
        home.path().join("requirements.toml"),
        r#"
[config_server]
base_url = "https://gateway.example/team"
[model_providers.gateway]
name = "Gateway"
base_url = "https://gateway.example/team/v1"
"#,
    )?;
    let config = builder().build().await?;
    assert!(super::resolve_gateway(&config).is_err());
    Ok(())
}
