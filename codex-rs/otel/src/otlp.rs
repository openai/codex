use crate::config::OtelTlsConfig;
use crate::headers_helper::HeadersHelper;
use codex_http_client::NetworkPolicy;
use codex_http_client::NetworkPolicyDenied;
use codex_utils_absolute_path::AbsolutePathBuf;
use http::Uri;
use opentelemetry_otlp::OTEL_EXPORTER_OTLP_TIMEOUT;
use opentelemetry_otlp::OTEL_EXPORTER_OTLP_TIMEOUT_DEFAULT;
use opentelemetry_otlp::WithHttpConfig;
use opentelemetry_otlp::tonic_types::transport::Certificate as TonicCertificate;
use opentelemetry_otlp::tonic_types::transport::ClientTlsConfig;
use opentelemetry_otlp::tonic_types::transport::Identity as TonicIdentity;
use reqwest::Certificate as ReqwestCertificate;
use reqwest::Identity as ReqwestIdentity;
use reqwest::header::HeaderMap;
use reqwest::header::HeaderName;
use reqwest::header::HeaderValue;
use std::env;
use std::error::Error;
use std::fs;
use std::io;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

pub(crate) fn build_header_map(headers: &std::collections::HashMap<String, String>) -> HeaderMap {
    let mut header_map = HeaderMap::new();
    for (key, value) in headers {
        if let Ok(name) = HeaderName::from_bytes(key.as_bytes())
            && let Ok(val) = HeaderValue::from_str(value)
        {
            header_map.insert(name, val);
        }
    }
    header_map
}

pub(crate) fn build_grpc_tls_config(
    endpoint: &str,
    tls_config: ClientTlsConfig,
    tls: &OtelTlsConfig,
) -> Result<ClientTlsConfig, Box<dyn Error>> {
    let uri: Uri = endpoint.parse()?;
    let host = uri.host().ok_or_else(|| {
        config_error(format!(
            "OTLP gRPC endpoint {endpoint} does not include a host"
        ))
    })?;

    let mut config = tls_config.domain_name(host.to_owned());

    if let Some(path) = tls.ca_certificate.as_ref() {
        let (pem, _) = read_bytes(path)?;
        config = config.ca_certificate(TonicCertificate::from_pem(pem));
    }

    match (&tls.client_certificate, &tls.client_private_key) {
        (Some(cert_path), Some(key_path)) => {
            let (cert_pem, _) = read_bytes(cert_path)?;
            let (key_pem, _) = read_bytes(key_path)?;
            config = config.identity(TonicIdentity::from_pem(cert_pem, key_pem));
        }
        (Some(_), None) | (None, Some(_)) => {
            return Err(config_error(
                "client_certificate and client_private_key must both be provided for mTLS",
            ));
        }
        (None, None) => {}
    }

    Ok(config)
}

/// Build a blocking HTTP client with TLS configuration for OTLP HTTP exporters.
///
/// We use `reqwest::blocking::Client` because OTEL exporters run on dedicated
/// OS threads that are not necessarily backed by tokio.
pub(crate) fn build_http_client(
    tls: &OtelTlsConfig,
    timeout_var: &str,
) -> Result<reqwest::blocking::Client, Box<dyn Error>> {
    if current_tokio_runtime_is_multi_thread() {
        tokio::task::block_in_place(|| build_http_client_inner(tls, timeout_var))
    } else if tokio::runtime::Handle::try_current().is_ok() {
        let tls = tls.clone();
        let timeout_var = timeout_var.to_string();
        std::thread::spawn(move || {
            build_http_client_inner(&tls, &timeout_var).map_err(|err| err.to_string())
        })
        .join()
        .map_err(|_| config_error("failed to join OTLP blocking HTTP client builder thread"))?
        .map_err(config_error)
    } else {
        build_http_client_inner(tls, timeout_var)
    }
}

pub(crate) fn current_tokio_runtime_is_multi_thread() -> bool {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread,
        Err(_) => false,
    }
}

fn build_http_client_inner(
    tls: &OtelTlsConfig,
    timeout_var: &str,
) -> Result<reqwest::blocking::Client, Box<dyn Error>> {
    let mut builder =
        reqwest::blocking::Client::builder().timeout(resolve_otlp_timeout(timeout_var));

    if let Some(path) = tls.ca_certificate.as_ref() {
        let (pem, location) = read_bytes(path)?;
        let certificate = ReqwestCertificate::from_pem(pem.as_slice()).map_err(|error| {
            config_error(format!(
                "failed to parse certificate {}: {error}",
                location.display()
            ))
        })?;
        builder = builder
            .tls_built_in_root_certs(false)
            .add_root_certificate(certificate);
    }

    match (&tls.client_certificate, &tls.client_private_key) {
        (Some(cert_path), Some(key_path)) => {
            let (mut cert_pem, cert_location) = read_bytes(cert_path)?;
            let (key_pem, key_location) = read_bytes(key_path)?;
            cert_pem.extend_from_slice(key_pem.as_slice());
            let identity = ReqwestIdentity::from_pem(cert_pem.as_slice()).map_err(|error| {
                config_error(format!(
                    "failed to parse client identity using {} and {}: {error}",
                    cert_location.display(),
                    key_location.display()
                ))
            })?;
            builder = builder.use_rustls_tls().identity(identity).https_only(true);
        }
        (Some(_), None) | (None, Some(_)) => {
            return Err(config_error(
                "client_certificate and client_private_key must both be provided for mTLS",
            ));
        }
        (None, None) => {}
    }

    builder
        .build()
        .map_err(|error| Box::new(error) as Box<dyn Error>)
}

pub(crate) enum HttpExporterTransport {
    PreferBlocking,
    Async,
    #[cfg(target_os = "macos")]
    MacosRustls,
}

/// Install the HTTP transport and return the outer guard, if the SDK still needs one.
pub(crate) fn configure_http_exporter<B: WithHttpConfig>(
    mut builder: B,
    factory: &codex_http_client::HttpClientFactory,
    tls: Option<&OtelTlsConfig>,
    timeout_var: &str,
    headers_helper: Option<Arc<HeadersHelper>>,
    auth: Option<Arc<crate::GatewayAuth>>,
    transport: HttpExporterTransport,
) -> Result<(B, Option<NetworkPolicy>), Box<dyn Error>> {
    let policy = factory.network_policy();
    let account_factory = if policy.is_managed() {
        // Even an unbound app-server factory can outlive an account switch while
        // its exporters drain. Keep their endpoint and credentials in this account.
        let account_policy = policy
            .clone()
            .with_account_binding(&policy.clone().for_current_account())
            .ok_or(NetworkPolicyDenied::Revoked)?;
        Some(factory.clone().with_network_policy(account_policy))
    } else {
        None
    };
    if headers_helper.is_some()
        || auth.is_some()
        || account_factory.is_some()
        || matches!(transport, HttpExporterTransport::Async)
    {
        builder = builder.with_http_client(build_async_http_client(
            account_factory.as_ref().unwrap_or(factory),
            tls,
            timeout_var,
            headers_helper,
            auth,
            transport,
        )?);
    } else if let Some(tls) = tls {
        builder = builder.with_http_client(build_http_client(tls, timeout_var)?);
    }

    // Only the managed HTTP client can enforce the live policy on each request and redirect.
    Ok((builder, account_factory.is_none().then(|| policy.clone())))
}

pub(crate) fn build_async_http_client(
    factory: &codex_http_client::HttpClientFactory,
    tls: Option<&OtelTlsConfig>,
    timeout_var: &str,
    headers_helper: Option<Arc<HeadersHelper>>,
    auth: Option<Arc<crate::GatewayAuth>>,
    transport: HttpExporterTransport,
) -> Result<crate::network_policy::RuntimeHttpClient, Box<dyn Error>> {
    let mut config = codex_http_client::HttpClientTlsConfig::default();

    if let Some(tls) = tls {
        if let Some(path) = tls.ca_certificate.as_ref() {
            let (pem, location) = read_bytes(path)?;
            config = config
                .with_root_certificate_pem(pem.as_slice())
                .map_err(|error| {
                    config_error(format!(
                        "failed to parse certificate {}: {error}",
                        location.display()
                    ))
                })?;
        }

        match (&tls.client_certificate, &tls.client_private_key) {
            (Some(cert_path), Some(key_path)) => {
                let (mut cert_pem, cert_location) = read_bytes(cert_path)?;
                let (key_pem, key_location) = read_bytes(key_path)?;
                cert_pem.extend_from_slice(key_pem.as_slice());
                config = config
                    .with_client_identity_pem(cert_pem.as_slice())
                    .map_err(|error| {
                        config_error(format!(
                            "failed to parse client identity using {} and {}: {error}",
                            cert_location.display(),
                            key_location.display()
                        ))
                    })?;
            }
            (Some(_), None) | (None, Some(_)) => {
                return Err(config_error(
                    "client_certificate and client_private_key must both be provided for mTLS",
                ));
            }
            (None, None) => {}
        }
    }

    let mut builder = codex_http_client::HttpClientBuilder::new().without_request_logging();
    if headers_helper.is_some() && auth.is_some() {
        return Err(config_error(
            "gateway OAuth cannot be combined with an OTLP headers helper",
        ));
    }
    if headers_helper.is_some() || auth.is_some() {
        // Custom credential headers must never follow a collector redirect.
        builder = builder.without_redirects();
    }
    let route = codex_http_client::ClientRouteClass::Other;
    let (client, statsig_tls_warning) = match transport {
        #[cfg(target_os = "macos")]
        HttpExporterTransport::MacosRustls => (
            builder.build_with_macos_rustls(factory, route)?,
            Some(std::sync::Once::new()),
        ),
        HttpExporterTransport::Async | HttpExporterTransport::PreferBlocking => {
            (builder.build_with_tls(factory, route, config), None)
        }
    };
    Ok(crate::network_policy::RuntimeHttpClient {
        client,
        statsig_tls_warning,
        timeout: resolve_otlp_timeout(timeout_var),
        runtime: match &headers_helper {
            Some(helper) => helper.runtime.clone(),
            None => tokio::runtime::Handle::try_current()?,
        },
        headers_helper,
        auth,
    })
}

pub(crate) fn resolve_otlp_timeout(signal_var: &str) -> Duration {
    if let Some(timeout) = read_timeout_env(signal_var) {
        return timeout;
    }
    if let Some(timeout) = read_timeout_env(OTEL_EXPORTER_OTLP_TIMEOUT) {
        return timeout;
    }
    OTEL_EXPORTER_OTLP_TIMEOUT_DEFAULT
}

fn read_timeout_env(var: &str) -> Option<Duration> {
    let value = env::var(var).ok()?;
    let parsed = value.parse::<i64>().ok()?;
    if parsed < 0 {
        return None;
    }
    Some(Duration::from_millis(parsed as u64))
}

fn read_bytes(path: &AbsolutePathBuf) -> Result<(Vec<u8>, PathBuf), Box<dyn Error>> {
    match fs::read(path) {
        Ok(bytes) => Ok((bytes, path.to_path_buf())),
        Err(error) => Err(Box::new(io::Error::new(
            error.kind(),
            format!("failed to read {}: {error}", path.display()),
        ))),
    }
}

fn config_error(message: impl Into<String>) -> Box<dyn Error> {
    Box::new(io::Error::new(ErrorKind::InvalidData, message.into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_http_client::HttpClientFactory;
    use codex_http_client::OutboundProxyPolicy;
    use pretty_assertions::assert_eq;
    use rcgen::CertifiedKey;
    use rcgen::generate_simple_self_signed;
    use std::fs;
    use tempfile::TempDir;
    use tokio::runtime::Builder;

    #[test]
    fn current_tokio_runtime_is_multi_thread_detects_runtime_flavor() {
        assert!(!current_tokio_runtime_is_multi_thread());

        let current_thread_runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current-thread runtime");
        assert_eq!(
            current_thread_runtime.block_on(async { current_tokio_runtime_is_multi_thread() }),
            false
        );

        let multi_thread_runtime = Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("multi-thread runtime");
        assert_eq!(
            multi_thread_runtime.block_on(async { current_tokio_runtime_is_multi_thread() }),
            true
        );
    }

    #[test]
    fn build_http_client_works_in_current_thread_runtime() {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current-thread runtime");

        let client = runtime.block_on(async {
            build_http_client(&OtelTlsConfig::default(), OTEL_EXPORTER_OTLP_TIMEOUT)
        });

        assert!(client.is_ok());
    }

    #[test]
    fn build_http_client_accepts_pem_client_identity() {
        let (_temp_dir, tls) = write_test_mtls_config();

        build_http_client(&tls, OTEL_EXPORTER_OTLP_TIMEOUT)
            .expect("blocking HTTP client should accept PEM client identity");
    }

    #[tokio::test]
    async fn build_async_http_client_accepts_pem_client_identity() {
        let (_temp_dir, tls) = write_test_mtls_config();

        let factory = HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault);
        build_async_http_client(
            &factory,
            Some(&tls),
            OTEL_EXPORTER_OTLP_TIMEOUT,
            /*headers_helper*/ None,
            /*auth*/ None,
            HttpExporterTransport::Async,
        )
        .expect("async HTTP client should accept PEM client identity");
    }

    fn write_test_mtls_config() -> (TempDir, OtelTlsConfig) {
        let temp_dir = tempfile::tempdir().expect("temporary TLS fixture directory");
        let CertifiedKey { cert, signing_key } =
            generate_simple_self_signed(vec!["localhost".to_string()])
                .expect("test certificate should generate");
        let certificate_path = temp_dir.path().join("client.pem");
        let private_key_path = temp_dir.path().join("client-key.pem");
        fs::write(&certificate_path, cert.pem()).expect("client certificate should write");
        fs::write(&private_key_path, signing_key.serialize_pem())
            .expect("client private key should write");

        (
            temp_dir,
            OtelTlsConfig {
                ca_certificate: Some(
                    AbsolutePathBuf::from_absolute_path(&certificate_path)
                        .expect("CA certificate path should be absolute"),
                ),
                client_certificate: Some(
                    AbsolutePathBuf::from_absolute_path(&certificate_path)
                        .expect("client certificate path should be absolute"),
                ),
                client_private_key: Some(
                    AbsolutePathBuf::from_absolute_path(&private_key_path)
                        .expect("client private key path should be absolute"),
                ),
            },
        )
    }
}
