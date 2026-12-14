//! HTTP client construction that makes outbound proxy policy explicit.
//!
//! Product traffic should normally enter through [`HttpClientFactory`] for a fixed destination or
//! [`crate::RouteAwareClientPool`] when request and redirect URLs can vary. The direct and
//! transport-default terminal methods exist only for narrow exceptional or legacy compatibility
//! paths.

use http::HeaderMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use codex_utils_rustls_provider::ensure_rustls_crypto_provider;

use crate::BuildCustomCaTransportError;
use crate::BuildRouteAwareHttpClientError;
use crate::ClientRouteClass;
use crate::HttpClient;
use crate::HttpClientFactory;
use crate::HttpClientReuseKey;
use crate::HttpClientTlsConfig;
use crate::OutboundProxyRoute;
use crate::chatgpt_cloudflare_cookies::ChatGptCookieStore;
use crate::client::HttpClientBackend;
use crate::client::RequestLogging;
use crate::client::TransportClient;
use crate::custom_ca::build_reqwest_client_with_custom_ca;
use crate::with_chatgpt_cloudflare_cookie_store;

/// Configures an [`HttpClient`] without exposing the underlying HTTP implementation.
///
/// Product traffic should prefer [`HttpClientFactory::build_client`] or finish this builder with
/// [`Self::build_respecting_outbound_proxy_policy`]. The other terminal methods deliberately
/// bypass the factory and are restricted to documented exceptional or legacy compatibility paths.
#[derive(Clone)]
pub struct HttpClientBuilder {
    http2_prior_knowledge: bool,
    http2_keep_alive: Option<(Duration, Duration)>,
    disable_pool_idle_timeout: bool,
    pub(crate) default_headers: Option<HeaderMap>,
    follow_redirects: bool,
    pub(crate) redirect_observed: Option<Arc<AtomicBool>>,
    pub(crate) connect_timeout: Option<Duration>,
    chatgpt_cloudflare_cookie_store: bool,
    chatgpt_cookie_store: Option<Arc<ChatGptCookieStore>>,
    pub(crate) request_logging: RequestLogging,
    tls_backend: TlsBackend,
    reuse_key: Option<Arc<HttpClientReuseKey>>,
    pub(crate) tls: HttpClientTlsConfig,
    #[cfg(unix)]
    pub(crate) unix_socket: Option<std::path::PathBuf>,
    #[cfg(windows)]
    windows_proxy_pipe_path: Option<std::path::PathBuf>,
}

#[derive(Clone, Default)]
enum TlsBackend {
    #[default]
    TransportDefault,
    Rustls,
    #[cfg(target_os = "macos")]
    MacosRustls(Arc<rustls::ClientConfig>),
}

impl HttpClientFactory {
    /// Builds an HTTP client for one fixed destination using the configured proxy policy.
    ///
    /// This is the preferred construction path for product traffic that uses a fixed destination.
    /// Use [`crate::RouteAwareClientPool`] instead when request or redirect URLs can vary.
    pub fn build_client(
        &self,
        request_url: &str,
        route_class: ClientRouteClass,
    ) -> Result<HttpClient, BuildRouteAwareHttpClientError> {
        HttpClientBuilder::new().build_respecting_outbound_proxy_policy(
            self,
            request_url,
            route_class,
        )
    }

    /// Builds a policy-aware client without request URL or response-header diagnostics.
    ///
    /// This has the same routing guidance as [`Self::build_client`].
    pub fn build_client_without_request_logging(
        &self,
        request_url: &str,
        route_class: ClientRouteClass,
    ) -> Result<HttpClient, BuildRouteAwareHttpClientError> {
        HttpClientBuilder::new()
            .without_request_logging()
            .build_respecting_outbound_proxy_policy(self, request_url, route_class)
    }
}

impl HttpClientBuilder {
    /// Builds a strict pooled client with explicit TLS settings and the factory's proxy policy.
    /// Route and transport construction failures are returned when sending a request.
    pub fn build_with_tls(
        mut self,
        http_client_factory: &HttpClientFactory,
        route_class: ClientRouteClass,
        tls: HttpClientTlsConfig,
    ) -> HttpClient {
        self.tls = tls;
        crate::RouteAwareClientPool::with_builder(http_client_factory.clone(), route_class, self)
            .with_tls_backend_fallback()
            .into_client()
    }

    /// Offer TLS 1.3 with Keychain validation. Configured CA bundles still take precedence
    /// when the shared client resolves the route.
    #[cfg(target_os = "macos")]
    pub fn build_with_macos_rustls(
        mut self,
        factory: &HttpClientFactory,
        route_class: ClientRouteClass,
    ) -> Result<HttpClient, rustls::Error> {
        use rustls_platform_verifier::ConfigVerifierExt;

        ensure_rustls_crypto_provider();
        let mut config = rustls::ClientConfig::with_platform_verifier()?;
        config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        self.tls_backend = TlsBackend::MacosRustls(Arc::new(config));
        // Already using rustls. A fallback retry would replace the platform verifier.
        Ok(
            crate::RouteAwareClientPool::with_builder(factory.clone(), route_class, self)
                .into_client(),
        )
    }

    /// Uses HTTP/2 for SDKs such as gRPC that require framed bidirectional bodies.
    pub fn http2_prior_knowledge(mut self) -> Self {
        // Native TLS may lack ALPN support; HTTPS HTTP/2 requires advertising h2.
        self.tls_backend = TlsBackend::Rustls;
        self.http2_prior_knowledge = true;
        self
    }

    /// Keep pooled connections reusable during long gaps between requests.
    pub fn without_pool_idle_timeout(mut self) -> Self {
        self.disable_pool_idle_timeout = true;
        self
    }

    pub fn new() -> Self {
        Self::default()
    }

    /// Pin a verified direct route even when a route-aware pool builds the client later.
    pub fn with_reuse_key(mut self, key: Arc<HttpClientReuseKey>) -> Self {
        self.reuse_key = Some(key);
        self
    }

    /// Applies every configured value unless the request sets that header explicitly.
    pub fn default_headers(mut self, headers: HeaderMap) -> Self {
        self.default_headers = Some(headers);
        self
    }

    pub fn without_redirects(mut self) -> Self {
        self.follow_redirects = false;
        self
    }

    /// Marks the supplied flag when a redirect is encountered, preserving the default policy.
    /// Use a fresh flag for each operation whose retry safety depends on its redirect history.
    pub fn with_redirect_tracking(mut self, redirect_observed: Arc<AtomicBool>) -> Self {
        self.redirect_observed = Some(redirect_observed);
        self
    }

    pub(crate) fn follows_redirects(&self) -> bool {
        self.follow_redirects
    }

    pub(crate) fn request_logging_enabled(&self) -> bool {
        self.request_logging == RequestLogging::Enabled
    }

    pub(crate) fn with_rustls_tls(mut self) -> Self {
        self.tls_backend = TlsBackend::Rustls;
        self
    }

    /// Sends HTTP/2 keepalive pings while a request stream is open.
    pub fn http2_keep_alive(mut self, interval: Duration, timeout: Duration) -> Self {
        self.http2_keep_alive = Some((interval, timeout));
        self
    }

    /// Limits only connection establishment, not the request as a whole.
    pub fn connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = Some(timeout);
        self
    }

    pub fn with_chatgpt_cloudflare_cookie_store(mut self) -> Self {
        self.chatgpt_cloudflare_cookie_store = true;
        self
    }

    /// Uses the factory's configured ChatGPT cookies without changing proxy behavior.
    pub fn with_chatgpt_cookies(mut self, http_client_factory: &HttpClientFactory) -> Self {
        self.chatgpt_cloudflare_cookie_store = true;
        self.chatgpt_cookie_store = http_client_factory.chatgpt_cookie_store();
        self
    }

    /// Suppresses request URL and response-header diagnostics.
    pub fn without_request_logging(mut self) -> Self {
        self.request_logging = RequestLogging::Disabled;
        self
    }

    /// Builds a client that honors the [`HttpClientFactory`] outbound proxy policy.
    ///
    /// This is the preferred terminal method for product traffic. The request URL is used to
    /// resolve a concrete direct or proxy route when the factory is configured with
    /// [`crate::OutboundProxyPolicy::RespectSystemProxy`].
    pub fn build_respecting_outbound_proxy_policy(
        mut self,
        http_client_factory: &HttpClientFactory,
        request_url: &str,
        route_class: ClientRouteClass,
    ) -> Result<HttpClient, BuildRouteAwareHttpClientError> {
        if http_client_factory.network_policy().is_managed()
            || http_client_factory.protects_sensitive_headers()
        {
            return Ok(crate::RouteAwareClientPool::with_builder(
                http_client_factory.clone(),
                route_class,
                self,
            )
            .into_client());
        }
        let route = http_client_factory.resolve_proxy_route(request_url);
        #[cfg(windows)]
        if crate::windows_proxy_auth::can_authenticate_route(request_url, &route) {
            return Ok(crate::RouteAwareClientPool::with_builder_and_initial_route(
                http_client_factory.clone(),
                route_class,
                self,
                route,
            )?
            .into_client());
        }
        self.chatgpt_cookie_store = http_client_factory.chatgpt_cookie_store();
        let (builder, request_logging, default_headers) = self.into_reqwest_parts();
        let inner =
            crate::outbound_proxy::build_reqwest_client_for_route(builder, route_class, &route)?;
        Ok(HttpClient::from_parts(
            inner,
            request_logging,
            default_headers,
        ))
    }

    /// Builds a client for a route that was already resolved by a route-aware caller.
    pub(crate) fn build_for_resolved_route(
        mut self,
        http_client_factory: &HttpClientFactory,
        route_class: ClientRouteClass,
        route: &OutboundProxyRoute,
    ) -> Result<TransportClient, BuildRouteAwareHttpClientError> {
        self.chatgpt_cookie_store = http_client_factory.chatgpt_cookie_store();
        let explicit_roots = self.tls.root_certificate.is_some();
        let (builder, request_logging, default_headers) = self.into_reqwest_parts();
        let inner = if explicit_roots {
            crate::outbound_proxy::configure_builder_for_resolved_route(
                builder,
                route_class,
                route,
            )?
            .build()
            .map_err(BuildRouteAwareHttpClientError::ExplicitTls)?
        } else {
            crate::outbound_proxy::build_reqwest_client_for_route(builder, route_class, route)?
        };
        Ok(TransportClient::new(
            inner,
            request_logging,
            default_headers,
        ))
    }

    #[cfg(windows)]
    pub(crate) fn with_windows_proxy_pipe(
        mut self,
        pipe: &crate::windows_proxy_auth::ProxyPipe,
    ) -> Self {
        self.windows_proxy_pipe_path = Some(pipe.path().to_owned());
        self
    }

    /// Builds a client that connects directly without using a proxy.
    ///
    /// # Exceptional use only
    ///
    /// This bypasses [`HttpClientFactory`] and is appropriate only when bypassing proxy discovery
    /// is itself required: for example, a hermetic local test fixture, a localhost callback, or
    /// sandbox traffic whose egress routing is handled separately. Ordinary outbound product
    /// traffic must use [`Self::build_respecting_outbound_proxy_policy`] or
    /// [`HttpClientFactory::build_client`].
    pub fn build_direct(mut self) -> Result<HttpClient, BuildCustomCaTransportError> {
        let request_logging = self.request_logging;
        let default_headers = self.default_headers.take().unwrap_or_default();
        build_reqwest_client_with_custom_ca(self.reqwest_builder(ProxyRouting::Direct))
            .map(|inner| HttpClient::from_parts(inner, request_logging, default_headers))
    }

    /// Builds a transport-default client while preserving the legacy custom-CA fallback.
    ///
    /// # Legacy compatibility only
    ///
    /// This preserves call sites that historically logged a custom-CA error and continued with
    /// system roots. New product traffic must propagate construction errors through
    /// [`Self::build_respecting_outbound_proxy_policy`] or [`HttpClientFactory::build_client`].
    #[deprecated(
        note = "legacy custom-CA fallback only; use HttpClientFactory::build_client or build_respecting_outbound_proxy_policy"
    )]
    pub fn build_with_transport_default_proxy_and_custom_ca_fallback(self) -> HttpClient {
        HttpClient {
            backend: HttpClientBackend::Direct(
                self.build_with_custom_ca_fallback(ProxyRouting::TransportDefault),
            ),
        }
    }

    /// Builds a direct client while preserving the legacy custom-CA fallback.
    ///
    /// # Legacy compatibility only
    ///
    /// This combines the exceptional proxy bypass described by [`Self::build_direct`] with the
    /// historical behavior of logging a custom-CA error and continuing with system roots.
    #[deprecated(
        note = "legacy custom-CA fallback only; use build_direct and propagate construction errors"
    )]
    pub fn build_direct_with_custom_ca_fallback(self) -> HttpClient {
        HttpClient {
            backend: HttpClientBackend::Direct(
                self.build_with_custom_ca_fallback(ProxyRouting::Direct),
            ),
        }
    }

    pub(crate) fn build_with_custom_ca_fallback(
        self,
        proxy_routing: ProxyRouting,
    ) -> TransportClient {
        self.build_with_custom_ca_fallback_using(proxy_routing, build_reqwest_client_with_custom_ca)
    }

    fn build_with_custom_ca_fallback_using(
        mut self,
        proxy_routing: ProxyRouting,
        build_with_custom_ca: impl FnOnce(
            reqwest::ClientBuilder,
        )
            -> Result<reqwest::Client, BuildCustomCaTransportError>,
    ) -> TransportClient {
        let request_logging = self.request_logging;
        let default_headers = self.default_headers.take().unwrap_or_default();
        let inner = match build_with_custom_ca(self.clone().reqwest_builder(proxy_routing)) {
            Ok(inner) => inner,
            Err(error) => {
                if let Some(key) = &self.reuse_key {
                    let _ = key.fallback.set(());
                }
                tracing::event!(
                    target: "codex_otel.log_only",
                    tracing::Level::WARN,
                    event.name = "codex.http_client.custom_ca_fallback",
                    "HTTP client fell back to system root certificates"
                );
                tracing::warn!(error = %error, "failed to build HTTP client with custom CA");
                self.reqwest_builder(proxy_routing)
                    .build()
                    .unwrap_or_else(|fallback_error| {
                        tracing::warn!(
                            error = %fallback_error,
                            "failed to build fallback HTTP client"
                        );
                        reqwest::Client::new()
                    })
            }
        };
        TransportClient::new(inner, request_logging, default_headers)
    }

    fn into_reqwest_parts(mut self) -> (reqwest::ClientBuilder, RequestLogging, HeaderMap) {
        let request_logging = self.request_logging;
        let default_headers = self.default_headers.take().unwrap_or_default();
        (
            self.base_reqwest_builder(),
            request_logging,
            default_headers,
        )
    }

    fn reqwest_builder(self, proxy_routing: ProxyRouting) -> reqwest::ClientBuilder {
        let builder = self.base_reqwest_builder();
        match proxy_routing {
            ProxyRouting::TransportDefault => builder,
            ProxyRouting::Direct => builder.no_proxy(),
        }
    }

    fn base_reqwest_builder(self) -> reqwest::ClientBuilder {
        let mut builder = reqwest::Client::builder();
        if self
            .reuse_key
            .as_ref()
            .is_some_and(|key| key.proxy == ProxyRouting::Direct)
        {
            builder = builder.no_proxy();
        }
        #[cfg(unix)]
        if let Some(path) = self.unix_socket {
            builder = builder.unix_socket(path);
        }
        #[cfg(windows)]
        if let Some(path) = self.windows_proxy_pipe_path {
            builder = builder.windows_named_pipe(path);
        }
        if self.disable_pool_idle_timeout {
            builder = builder.pool_idle_timeout(None);
        }
        if self.http2_prior_knowledge {
            builder = builder.http2_prior_knowledge();
        }
        if let Some((interval, timeout)) = self.http2_keep_alive {
            builder = builder
                .http2_keep_alive_interval(interval)
                .http2_keep_alive_timeout(timeout);
        }
        match self.tls_backend {
            #[cfg(target_os = "macos")]
            TlsBackend::MacosRustls(config) => {
                builder = builder.use_preconfigured_tls(Arc::unwrap_or_clone(config));
            }
            TlsBackend::TransportDefault if self.tls.client_identity.is_none() => {}
            TlsBackend::Rustls | TlsBackend::TransportDefault => {
                ensure_rustls_crypto_provider();
                builder = builder.use_rustls_tls();
            }
        }
        if let Some(certificate) = self.tls.root_certificate {
            builder = builder
                .tls_built_in_root_certs(false)
                .add_root_certificate(certificate.reqwest);
        }
        if let Some(identity) = self.tls.client_identity {
            builder = builder.identity(identity.reqwest).https_only(true);
        }
        if !self.follow_redirects {
            builder = builder.redirect(reqwest::redirect::Policy::none());
        } else if let Some(redirect_observed) = self.redirect_observed {
            builder = builder.redirect(reqwest::redirect::Policy::custom(move |attempt| {
                redirect_observed.store(/*val*/ true, Ordering::Relaxed);
                reqwest::redirect::Policy::default().redirect(attempt)
            }));
        }
        if let Some(connect_timeout) = self.connect_timeout {
            builder = builder.connect_timeout(connect_timeout);
        }
        if self.chatgpt_cloudflare_cookie_store {
            builder = match self.chatgpt_cookie_store {
                Some(store) => builder.cookie_provider(store),
                None => with_chatgpt_cloudflare_cookie_store(builder),
            };
        }
        builder
    }
}

impl Default for HttpClientBuilder {
    fn default() -> Self {
        Self {
            http2_prior_knowledge: false,
            http2_keep_alive: None,
            disable_pool_idle_timeout: false,
            default_headers: None,
            follow_redirects: true,
            redirect_observed: None,
            connect_timeout: None,
            chatgpt_cloudflare_cookie_store: false,
            chatgpt_cookie_store: None,
            request_logging: RequestLogging::Enabled,
            tls_backend: TlsBackend::TransportDefault,
            reuse_key: None,
            tls: HttpClientTlsConfig::default(),
            #[cfg(unix)]
            unix_socket: None,
            #[cfg(windows)]
            windows_proxy_pipe_path: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProxyRouting {
    TransportDefault,
    Direct,
}

#[cfg(test)]
#[path = "client_builder_tests.rs"]
mod tests;
