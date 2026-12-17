use crate::config::Config;
use codex_config::types::OtelExporterKind as Kind;
use codex_config::types::OtelHttpProtocol as Protocol;
use codex_features::Feature;
use codex_login::AuthRuntimeConfig;
use codex_login::OAuthSessionManager;
use codex_login::default_client::originator;
use codex_model_provider::GatewayAuthManager;
use codex_model_provider_info::GatewayOAuthConfig;
use codex_model_provider_info::GatewayOAuthDelivery;
use codex_otel::GatewayAuth;
use codex_otel::OtelExporter;
use codex_otel::OtelHeadersHelper;
use codex_otel::OtelHttpProtocol;
use codex_otel::OtelProvider;
use codex_otel::OtelSettings;
use codex_otel::OtelTlsConfig as OtelTlsSettings;
use once_cell::unsync::OnceCell;
use std::error::Error;
use std::io;
use std::num::NonZeroU64;
use std::sync::Arc;
use std::time::Duration;

const DEFAULT_HEADERS_HELPER_REFRESH_INTERVAL_MS: u64 = 29 * 60 * 1_000;

struct GatewayExporter<'a> {
    base_url: &'a str,
    delivery: &'a GatewayOAuthDelivery,
    session: Arc<OAuthSessionManager>,
}

impl GatewayExporter<'_> {
    fn for_signal(&self, signal: &str) -> OtelExporter {
        let endpoint = format!("{}/{signal}", self.base_url);
        OtelExporter::OtlpHttp {
            auth: Some(Arc::new(GatewayAuth {
                endpoint: endpoint.clone(),
                delivery: self.delivery.clone(),
                session: self.session.clone(),
            })),
            endpoint,
            headers: Default::default(),
            protocol: OtelHttpProtocol::Binary,
            tls: None,
        }
    }
}

fn resolve_gateway(config: &Config) -> io::Result<Option<GatewayExporter<'_>>> {
    // Only [gateway] creates this provider from a validated URL and its OAuth
    // grant. The selected inference provider can be a different approved route.
    let requirements = config.config_layer_stack.requirements();
    let gateway = requirements
        .model_providers
        .as_ref()
        .filter(|_| requirements.gateway_enrolled)
        .and_then(|providers| providers.value.get("gateway"))
        .ok_or_else(|| {
            io::Error::other("OTLP gateway export requires a managed [gateway] enrollment")
        })?;
    let base_url = gateway
        .base_url
        .as_deref()
        .ok_or_else(|| io::Error::other("OTLP gateway export requires a provider base URL"))?;
    // The app server can start with local requirements alone so an operator can
    // sign in or repair a failed discovery. Leave this signal off until a reload
    // supplies the enrolled OAuth configuration. Never fall back to another exporter.
    if gateway.gateway_oauth.is_none()
        && config
            .config_layer_stack
            .ensure_config_server_applied()
            .is_err()
    {
        return Ok(None);
    }
    let Some(GatewayOAuthConfig::OAuth(oauth)) = &gateway.gateway_oauth else {
        return Err(io::Error::other(
            "OTLP gateway export requires gateway OAuth",
        ));
    };
    if !matches!(oauth.delivery, GatewayOAuthDelivery::Header { .. }) {
        return Err(io::Error::other(
            "OTLP gateway export requires OAuth header delivery",
        ));
    }
    let session = GatewayAuthManager::shared_oauth_session(
        oauth,
        &AuthRuntimeConfig {
            codex_home: config.codex_home.to_path_buf(),
            auth_route_config: config.auth_route_config(),
        },
    )?;
    Ok(Some(GatewayExporter {
        base_url,
        delivery: &oauth.delivery,
        session,
    }))
}

/// Build an OpenTelemetry provider from the app Config.
///
/// Returns `None` when OTEL export is disabled.
pub fn build_provider(
    config: &Config,
    service_version: &str,
    service_name_override: Option<&str>,
    default_analytics_enabled: bool,
) -> Result<Option<OtelProvider>, Box<dyn Error>> {
    let gateway = OnceCell::new();
    let to_otel_exporter = |kind: &Kind, signal: &str| -> io::Result<OtelExporter> {
        Ok(match kind {
            Kind::Gateway => match gateway.get_or_try_init(|| resolve_gateway(config))? {
                Some(gateway) => gateway.for_signal(signal),
                None => OtelExporter::None,
            },
            Kind::None => OtelExporter::None,
            Kind::Statsig => OtelExporter::Statsig,
            Kind::OtlpHttp {
                endpoint,
                headers,
                protocol,
                tls,
            } => {
                let protocol = match protocol {
                    Protocol::Json => OtelHttpProtocol::Json,
                    Protocol::Binary => OtelHttpProtocol::Binary,
                };

                OtelExporter::OtlpHttp {
                    auth: None,
                    endpoint: endpoint.clone(),
                    headers: headers
                        .iter()
                        .map(|(name, value)| (name.clone(), value.as_str().to_owned()))
                        .collect(),
                    protocol,
                    tls: tls.as_ref().map(|config| OtelTlsSettings {
                        ca_certificate: config.ca_certificate.clone(),
                        client_certificate: config.client_certificate.clone(),
                        client_private_key: config.client_private_key.clone(),
                    }),
                }
            }
            Kind::OtlpGrpc {
                endpoint,
                headers,
                tls,
            } => OtelExporter::OtlpGrpc {
                endpoint: endpoint.clone(),
                headers: headers
                    .iter()
                    .map(|(name, value)| (name.clone(), value.as_str().to_owned()))
                    .collect(),
                tls: tls.as_ref().map(|config| OtelTlsSettings {
                    ca_certificate: config.ca_certificate.clone(),
                    client_certificate: config.client_certificate.clone(),
                    client_private_key: config.client_private_key.clone(),
                }),
            },
        })
    };

    let exporter = to_otel_exporter(&config.otel.exporter, "logs")?;
    let trace_exporter = to_otel_exporter(&config.otel.trace_exporter, "traces")?;
    // Analytics consent controls the built-in exporter, not explicit OTLP collectors.
    let metrics_exporter = if matches!(config.otel.metrics_exporter, Kind::Statsig)
        && !config
            .analytics_enabled
            .unwrap_or(default_analytics_enabled)
    {
        OtelExporter::None
    } else {
        to_otel_exporter(&config.otel.metrics_exporter, "metrics")?
    };

    let originator = originator();
    let service_name = service_name_override.unwrap_or(originator.value.as_str());
    let runtime_metrics = config.features.enabled(Feature::RuntimeMetrics);

    let managed_otel = config
        .config_layer_stack
        .requirements_toml()
        .otel
        .as_deref();
    let helper_targets =
        managed_otel.map(codex_config::OtelRequirementsToml::headers_helper_targets);
    let headers_helper = config
        .otel
        .headers_helper
        .as_ref()
        .map(|command| OtelHeadersHelper {
            command: command.clone(),
            codex_home: config.codex_home.to_path_buf(),
            managed: managed_otel.is_some_and(|otel| otel.headers_helper.is_some()),
            apply_to_logs: helper_targets.is_none_or(|targets| targets.logs),
            apply_to_traces: helper_targets.is_none_or(|targets| targets.traces),
            apply_to_metrics: helper_targets.is_none_or(|targets| targets.metrics),
            refresh_interval: Duration::from_millis(
                config
                    .otel
                    .headers_helper_refresh_interval_ms
                    .map_or(DEFAULT_HEADERS_HELPER_REFRESH_INTERVAL_MS, NonZeroU64::get),
            ),
        });
    OtelProvider::try_new_for_process(&OtelSettings {
        headers_helper,
        http_client_factory: config.http_client_factory(),
        service_name: service_name.to_string(),
        service_version: service_version.to_string(),
        environment: config.otel.environment.to_string(),
        exporter,
        trace_exporter,
        metrics_exporter,
        runtime_metrics,
        span_attributes: config.otel.span_attributes.clone(),
        resource_attributes: config.otel.resource_attributes.clone(),
        tracestate: config.otel.tracestate.clone(),
    })
}

pub fn record_process_start(otel: Option<&OtelProvider>, originator: &str) {
    let Some(metrics) = otel.and_then(OtelProvider::metrics) else {
        return;
    };
    let _ = codex_otel::record_process_start_once(metrics, originator);
}

pub fn install_sqlite_telemetry(otel: Option<&OtelProvider>, originator: &str) {
    let Some(metrics) = otel.and_then(OtelProvider::metrics) else {
        return;
    };
    let telemetry = codex_rollout::sqlite_telemetry_recorder(metrics.clone(), originator);
    let _ = codex_state::install_process_db_telemetry(telemetry);
}

#[cfg(test)]
#[path = "otel_init_tests.rs"]
mod tests;
