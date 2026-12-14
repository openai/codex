//! Gate raw OTLP SDK transports and bridge policy-aware HTTP onto a Tokio runtime.
use crate::headers_helper::HeadersHelper;
use std::sync::Arc;

use bytes::Bytes;
use codex_http_client::HttpClient;
use codex_http_client::HttpResponse;
use codex_http_client::NetworkPolicy;
use codex_model_provider_info::GatewayOAuthDelivery;
use opentelemetry_http::HttpError;
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::error::OTelSdkError;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::logs::LogBatch;
use opentelemetry_sdk::logs::LogExporter;
use opentelemetry_sdk::metrics::Temporality;
use opentelemetry_sdk::metrics::data::ResourceMetrics;
use opentelemetry_sdk::metrics::exporter::PushMetricExporter;
use opentelemetry_sdk::trace::SpanData;
use opentelemetry_sdk::trace::SpanExporter;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

#[derive(Debug)]
pub(crate) struct PolicyExporter<E> {
    pub(crate) exporter: E,
    // Managed HTTP checks the actual request URL and every redirect in the HTTP client.
    pub(crate) unsupported_sdk_policy: Option<NetworkPolicy>,
}

impl<E> PolicyExporter<E> {
    async fn run_export<F: Future<Output = OTelSdkResult>>(
        &self,
        export: impl FnOnce() -> F,
    ) -> OTelSdkResult {
        let Some(policy) = &self.unsupported_sdk_policy else {
            return export().await;
        };
        let denied = |error: codex_http_client::NetworkPolicyDenied| {
            OTelSdkError::InternalFailure(error.to_string())
        };
        let permit = policy.acquire_for_unsupported_sdk().map_err(denied)?;
        permit.run(export()).await.map_err(denied)?
    }
}

impl<E: SpanExporter> SpanExporter for PolicyExporter<E> {
    async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
        self.run_export(|| self.exporter.export(batch)).await
    }
    fn shutdown_with_timeout(&mut self, timeout: Duration) -> OTelSdkResult {
        self.exporter.shutdown_with_timeout(timeout)
    }
    fn force_flush(&mut self) -> OTelSdkResult {
        self.exporter.force_flush()
    }
    fn set_resource(&mut self, resource: &Resource) {
        self.exporter.set_resource(resource);
    }
}

impl<E: LogExporter> LogExporter for PolicyExporter<E> {
    async fn export(&self, batch: LogBatch<'_>) -> OTelSdkResult {
        self.run_export(|| self.exporter.export(batch)).await
    }
    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        self.exporter.shutdown_with_timeout(timeout)
    }
    fn set_resource(&mut self, resource: &Resource) {
        self.exporter.set_resource(resource);
    }
}

impl<E: PushMetricExporter> PushMetricExporter for PolicyExporter<E> {
    async fn export(&self, metrics: &ResourceMetrics) -> OTelSdkResult {
        self.run_export(|| self.exporter.export(metrics)).await
    }
    fn force_flush(&self) -> OTelSdkResult {
        self.exporter.force_flush()
    }
    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        self.exporter.shutdown_with_timeout(timeout)
    }
    fn temporality(&self) -> Temporality {
        self.exporter.temporality()
    }
}

/// Resolve a saved login, or refresh exactly the credential rejected by a 401.
/// Implementations must never start an interactive login from a background export.
pub trait GatewayTokenProvider: std::fmt::Debug + Send + Sync {
    fn access_token<'a>(
        &'a self,
        rejected: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = std::io::Result<String>> + Send + 'a>>;
}

/// Bind credentials to one complete, administrator-selected signal endpoint.
#[derive(Clone, Debug)]
pub struct GatewayAuth {
    pub endpoint: String,
    pub delivery: GatewayOAuthDelivery,
    pub session: Arc<dyn GatewayTokenProvider>,
}

impl GatewayAuth {
    async fn send(
        &self,
        client: &HttpClient,
        mut request: http::Request<Bytes>,
        timeout: Duration,
    ) -> Result<HttpResponse, HttpError> {
        // Check the actual SDK request, including any environment overrides,
        // before looking up a credential. Redirects are disabled in the client.
        let GatewayOAuthDelivery::Header { name, .. } = &self.delivery else {
            return Err("OTLP gateway export requires OAuth header delivery".into());
        };
        if request.uri() != self.endpoint.as_str()
            || request.headers().contains_key(name.as_str())
            || request.headers().contains_key(http::header::AUTHORIZATION)
            || request.headers().contains_key(http::header::HOST)
        {
            return Err("unexpected gateway OTLP destination or credentials".into());
        }

        // The OTLP SDK can add collector credentials from the environment.
        // Keep only the headers that describe the encoded batch on both attempts.
        let headers = request.headers_mut();
        let mut sdk_headers = std::mem::take(headers);
        for header in [http::header::CONTENT_TYPE, http::header::CONTENT_ENCODING] {
            if let Some(value) = sdk_headers.remove(&header) {
                headers.insert(header, value);
            }
        }

        let token = self
            .session
            .access_token(/*rejected*/ None)
            .await
            .map_err(|_| "no usable gateway OAuth login for OTLP")?;
        let (name, value) = self.delivery.header(&token)?;
        request.headers_mut().insert(name, value);
        let response = send_request(client, request.clone(), timeout).await?;
        if response.status() != http::StatusCode::UNAUTHORIZED {
            return Ok(response);
        }
        drop(response);

        let fresh = self
            .session
            .access_token(Some(&token))
            .await
            .map_err(|_| "gateway OAuth refresh failed for OTLP")?;
        let (name, value) = self.delivery.header(&fresh)?;
        request.headers_mut().insert(name, value);
        send_request(client, request, timeout).await
    }
}

async fn send_request(
    client: &HttpClient,
    request: http::Request<Bytes>,
    timeout: Duration,
) -> Result<HttpResponse, HttpError> {
    let (parts, body) = request.into_parts();
    Ok(client
        .request(parts.method, parts.uri.to_string())
        .version(parts.version)
        .headers(parts.headers)
        .body(body)
        .timeout(timeout)
        .send()
        .await?)
}

/// Keeps blocking SDK worker threads from performing uncancellable HTTP I/O.
#[derive(Debug)]
pub(crate) struct RuntimeHttpClient {
    pub(crate) auth: Option<Arc<GatewayAuth>>,
    pub(crate) headers_helper: Option<Arc<HeadersHelper>>,
    pub(crate) client: HttpClient,
    // Logging every failure would keep generating SQLite log-write metrics to export.
    pub(crate) statsig_tls_warning: Option<std::sync::Once>,
    pub(crate) timeout: Duration,
    pub(crate) runtime: tokio::runtime::Handle,
}

impl opentelemetry_http::HttpClient for RuntimeHttpClient {
    fn send_bytes<'client, 'request>(
        &'client self,
        mut request: http::Request<Bytes>,
    ) -> Pin<Box<dyn Future<Output = Result<http::Response<Bytes>, HttpError>> + Send + 'request>>
    where
        'client: 'request,
        Self: 'request,
    {
        Box::pin(async move {
            let client = self.client.clone();
            let timeout = self.timeout;
            let headers_helper = self.headers_helper.clone();
            let auth = self.auth.clone();
            let mut requests = tokio::task::JoinSet::new();
            requests.spawn_on(
                async move {
                    if let Some(helper) = &headers_helper {
                        // HeaderMap replaces names case-insensitively. Each export starts
                        // from the static headers, so removed helper keys do not linger.
                        request.headers_mut().extend(helper.headers().await?);
                    }
                    let response = match auth {
                        Some(auth) => auth.send(&client, request, timeout).await?,
                        None => send_request(&client, request, timeout).await?,
                    };
                    let response = response.error_for_status()?;
                    if !response.status().is_success() {
                        return Err("unexpected OTLP redirect".into());
                    }
                    let mut builder = http::Response::builder().status(response.status());
                    if let Some(headers) = builder.headers_mut() {
                        *headers = response.headers().clone();
                    }
                    Ok::<_, HttpError>(builder.body(response.bytes().await?)?)
                },
                &self.runtime,
            );
            // Dropping the SDK export future drops this set and aborts the HTTP request.
            let result = requests
                .join_next()
                .await
                .ok_or("telemetry request task disappeared")??;
            // A broken Statsig connection cannot report its own failures via metrics.
            if let Some(warning) = &self.statsig_tls_warning
                && let Err(error) = &result
                && let Some(error) = error.downcast_ref::<codex_http_client::HttpError>()
                && error.failure_class() == Some(codex_http_client::RouteFailureClass::TlsError)
                && tracing::event_enabled!(tracing::Level::WARN)
            {
                warning.call_once(|| {
                    tracing::warn!(
                        event.name = "codex.statsig.tls_error",
                        "TLS failure exporting Statsig metrics on macOS"
                    );
                });
            }
            result
        })
    }
}

#[cfg(test)]
#[path = "network_policy_tests.rs"]
mod tests;
