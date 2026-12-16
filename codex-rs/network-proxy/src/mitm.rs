use crate::certs::ManagedMitmCa;
use crate::config::NetworkMitmCaConfig;
use crate::config::NetworkMode;
use crate::connect_policy::DialPolicy;
use crate::jwt_grant::ResolvedJwt;
use crate::mitm_hook::HookEvaluation;
use crate::mitm_hook::JwtHookBinding;
use crate::mitm_hook::MitmHookActions;
use crate::network_policy::NetworkPolicyDecider;
use crate::network_policy::NetworkPolicyRequest;
use crate::policy::normalize_host;
use crate::reasons::REASON_METHOD_NOT_ALLOWED;
use crate::reasons::REASON_MITM_HOOK_DENIED;
use crate::request_disconnect::NetworkRequestDisconnect;
use crate::responses::blocked_text_response;
use crate::responses::text_response;
use crate::runtime::HostAuthorization;
use crate::runtime::HostBlockDecision;
use crate::state::BlockedRequest;
use crate::state::BlockedRequestArgs;
use crate::state::NetworkProxyState;
use crate::upstream::UpstreamClient;
use anyhow::Context as _;
use anyhow::Result;
use anyhow::anyhow;
use codex_utils_rustls_provider::ensure_rustls_crypto_provider;
use rama_core::Layer;
use rama_core::Service;
use rama_core::bytes::Bytes;
use rama_core::error::BoxError;
use rama_core::extensions::ExtensionsMut;
use rama_core::extensions::ExtensionsRef;
use rama_core::futures::stream::Stream as FuturesStream;
use rama_core::rt::Executor;
use rama_core::service::MirrorService;
use rama_core::service::service_fn;
use rama_core::stream::Stream;
use rama_http::Body;
use rama_http::BodyDataStream;
use rama_http::HeaderMap;
use rama_http::HeaderValue;
use rama_http::Request;
use rama_http::Response;
use rama_http::StatusCode;
use rama_http::Uri;
use rama_http::header::AUTHORIZATION;
use rama_http::header::HOST;
use rama_http::headers::Connection;
use rama_http::headers::HeaderMapExt as _;
use rama_http::layer::remove_header::RemoveRequestHeaderLayer;
use rama_http::layer::remove_header::RemoveResponseHeaderLayer;
use rama_http::uri::Scheme;
use rama_http_backend::server::HttpServer;
use rama_net::address::HostWithPort;
use rama_net::proxy::ProxyTarget;
use rama_net::stream::SocketInfo;
use rama_tls_rustls::dep::rustls;
use rama_tls_rustls::server::TlsAcceptorData;
use rama_tls_rustls::server::TlsAcceptorLayer;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Context as TaskContext;
use std::task::Poll;
use std::time::Duration;
use std::time::Instant;
use tokio::sync::Semaphore;
use tracing::info;
use tracing::warn;

/// State needed to terminate a CONNECT tunnel and enforce policy on inner HTTPS requests.
pub struct MitmState {
    ca: Arc<ManagedMitmCa>,
    review_handshakes: Semaphore,
    allow_upstream_proxy: bool,
    upstream_tls_root_store: Arc<rustls::RootCertStore>,
    inspect: bool,
    max_body_bytes: usize,
}

pub(crate) struct MitmUpstreamConfig {
    pub(crate) allow_upstream_proxy: bool,
    pub(crate) external_ca: Option<NetworkMitmCaConfig>,
}

#[derive(Clone)]
struct MitmPolicyContext {
    target_host: String,
    target_port: u16,
    tunnel_authorization: HostAuthorization,
    scheme: Scheme,
    mode: NetworkMode,
    app_state: Arc<NetworkProxyState>,
}

#[derive(Clone, Debug)]
struct HopByHopAuthority;

impl MitmPolicyContext {
    async fn deny_hook(&self, method: &str, client: Option<String>) -> Response {
        let _ = self
            .app_state
            .record_blocked(BlockedRequest::new(BlockedRequestArgs {
                host: self.target_host.clone(),
                reason: REASON_MITM_HOOK_DENIED.to_string(),
                client,
                method: Some(method.to_string()),
                mode: Some(self.mode),
                protocol: self.scheme.to_string(),
                decision: None,
                source: None,
                port: Some(self.target_port),
            }))
            .await;
        warn!(
            "MITM blocked by hook policy (host={}, method={method}, mode={:?})",
            self.target_host, self.mode
        );
        blocked_text_response(REASON_MITM_HOOK_DENIED)
    }

    fn placeholders_match(&self, req: &Request, actions: &MitmHookActions) -> bool {
        if let Some(binding) = &actions.jwt {
            let authority =
                authority_header_value(&self.target_host, self.target_port, &self.scheme);
            let explicit = format!("{authority}:443");
            let matches_origin = |value: &str| {
                value.eq_ignore_ascii_case(&authority)
                    || (self.target_port == 443 && value.eq_ignore_ascii_case(&explicit))
            };
            let mut hosts = req.headers().get_all(HOST).iter();
            return self.scheme == Scheme::HTTPS
                && req.extensions().get::<HopByHopAuthority>().is_none()
                && req
                    .uri()
                    .scheme()
                    .is_none_or(|scheme| scheme == &self.scheme)
                && req
                    .uri()
                    .authority()
                    .is_none_or(|value| matches_origin(value.as_str()))
                && hosts
                    .next()
                    .is_none_or(|value| value.to_str().is_ok_and(matches_origin))
                && hosts.next().is_none()
                && binding.matches_guest(req);
        }
        actions.inject_request_headers.iter().all(|header| {
            header.placeholder.as_ref().is_none_or(|placeholder| {
                self.scheme == Scheme::HTTPS
                    && self.target_port == 443
                    && req
                        .headers()
                        .get_all(&header.name)
                        .iter()
                        .eq(std::iter::once(placeholder))
            })
        })
    }

    fn credential_destination(&self, req: &Request) -> String {
        let authority = authority_header_value(&self.target_host, self.target_port, &self.scheme);
        let path = path_and_query(req.uri());
        // Server-wide OPTIONS must not borrow authority from a narrower credential URL prefix.
        let credential_path = if path == "*" { "/" } else { &path };
        format!("{}://{authority}{credential_path}", self.scheme)
    }
}

pub(crate) struct RequestReview {
    pub(crate) decider: Arc<dyn NetworkPolicyDecider>,
    pub(crate) request: NetworkPolicyRequest,
    pub(crate) authority: HostWithPort,
}

impl std::fmt::Debug for RequestReview {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RequestReview").finish_non_exhaustive()
    }
}

#[derive(Clone)]
enum MitmDialPolicy {
    Tunnel(DialPolicy),
    PerRequest(Arc<RequestReview>),
}

#[derive(Clone)]
struct MitmRequestContext {
    dial_policy: Option<MitmDialPolicy>,
    policy: MitmPolicyContext,
    mitm: Arc<MitmState>,
    upstream: UpstreamClient,
}

/// Kept outside the transport request until the origin TLS connection is established.
pub(crate) struct PendingJwt {
    policy: MitmPolicyContext,
    guest: Request,
    binding: Arc<JwtHookBinding>,
    resolved: ResolvedJwt,
    client: Option<String>,
}

impl PendingJwt {
    pub(crate) async fn install(self, upstream: &mut Request) -> Result<(), Response> {
        let policy = &self.policy;
        let current = policy
            .app_state
            .evaluate_mitm_hook_request(
                &policy.target_host,
                &self.guest,
                &crate::mitm_hook::MitmHookOrigin {
                    scheme: policy.scheme.clone(),
                    port: policy.target_port,
                },
                &[policy.credential_destination(&self.guest)],
            )
            .await;
        if matches!(current, Ok(HookEvaluation::Matched { actions })
            if actions.jwt.as_ref().is_some_and(|active| Arc::ptr_eq(active, &self.binding)))
            && let Some(_grant) = self.binding.grant.upgrade()
            && let Some(header) = self.resolved.into_header_if_current()
        {
            upstream.headers_mut().insert(AUTHORIZATION, header);
            return Ok(());
        }
        Err(policy
            .deny_hook(self.guest.method().as_str(), self.client)
            .await)
    }
}

enum MitmPolicyDecision {
    Allow {
        hook_actions: Option<MitmHookActions>,
    },
    Block(Response),
}

const MITM_INSPECT_BODIES: bool = false;
const MITM_MAX_BODY_BYTES: usize = 4096;
const REVIEW_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
impl std::fmt::Debug for MitmState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Avoid dumping internal state (CA material, connectors, etc.) to logs.
        f.debug_struct("MitmState")
            .field("inspect", &self.inspect)
            .field("max_body_bytes", &self.max_body_bytes)
            .finish_non_exhaustive()
    }
}

impl MitmState {
    pub(crate) fn new(
        config: MitmUpstreamConfig,
        platform_roots: &crate::certs::PlatformRoots,
    ) -> Result<Self> {
        ensure_rustls_crypto_provider();

        // MITM exists when HTTPS policy depends on the inner request: limited-mode method clamps
        // and host-specific hooks both need visibility after CONNECT is established. We
        // generate a process-local CA and issue per-host leaf certs so we can terminate TLS and
        // apply policy.
        let ca = match config.external_ca.as_ref() {
            Some(ca) => ManagedMitmCa::load_from_files(ca)?,
            None => ManagedMitmCa::load_or_create()?,
        };
        let upstream_tls_root_store = crate::certs::upstream_tls_root_store_for_cert_path(
            ca.certificate_path(),
            &crate::certs::ca_env_from_process(),
            platform_roots,
        )?;

        Ok(Self {
            ca,
            review_handshakes: Semaphore::new(32),
            allow_upstream_proxy: config.allow_upstream_proxy,
            upstream_tls_root_store,
            inspect: MITM_INSPECT_BODIES,
            max_body_bytes: MITM_MAX_BODY_BYTES,
        })
    }

    fn tls_acceptor_data_for_host(&self, host: &str) -> Result<TlsAcceptorData> {
        self.ca.tls_acceptor_data_for_host(host)
    }

    pub(crate) fn inspect_enabled(&self) -> bool {
        self.inspect
    }

    pub(crate) fn max_body_bytes(&self) -> usize {
        self.max_body_bytes
    }
}

/// Proxy inner HTTP traffic, terminating TLS with a generated leaf certificate for HTTPS.
pub(crate) async fn mitm_stream<S>(stream: S, scheme: Scheme) -> Result<()>
where
    S: Stream + Unpin + ExtensionsMut,
{
    let mitm = stream
        .extensions()
        .get::<Arc<MitmState>>()
        .cloned()
        .context("missing MITM state")?;
    let app_state = stream
        .extensions()
        .get::<Arc<NetworkProxyState>>()
        .cloned()
        .context("missing app state")?;
    let target = stream
        .extensions()
        .get::<ProxyTarget>()
        .context("missing proxy target")?
        .0
        .clone();
    let target_host = normalize_host(&target.host.to_string());
    let target_port = target.port;
    let mode = stream
        .extensions()
        .get::<NetworkMode>()
        .copied()
        .unwrap_or(NetworkMode::Full);
    let review = stream.extensions().get::<Arc<RequestReview>>();
    // A policy reload must not send a reviewed request through an older proxy route.
    let upstream = if mitm.allow_upstream_proxy && review.is_none() {
        UpstreamClient::from_env_proxy_with_tls_root_store(
            app_state.clone(),
            mitm.upstream_tls_root_store.clone(),
        )
    } else {
        UpstreamClient::direct_with_tls_root_store(
            app_state.clone(),
            mitm.upstream_tls_root_store.clone(),
        )
    };
    let request_ctx = Arc::new(MitmRequestContext {
        dial_policy: if let Some(review) = review {
            Some(MitmDialPolicy::PerRequest(Arc::clone(review)))
        } else {
            stream
                .extensions()
                .get::<DialPolicy>()
                .cloned()
                .map(MitmDialPolicy::Tunnel)
        },
        policy: MitmPolicyContext {
            target_host,
            target_port,
            tunnel_authorization: DialPolicy::authorization(stream.extensions(), &target),
            scheme,
            mode,
            app_state,
        },
        mitm,
        upstream,
    });

    let executor = stream
        .extensions()
        .get::<Executor>()
        .cloned()
        .unwrap_or_default();

    let http_service = HttpServer::auto(executor).service(
        (request_ctx.policy.scheme == Scheme::HTTPS)
            .then(RemoveResponseHeaderLayer::hop_by_hop)
            .into_layer(service_fn({
                let request_ctx = request_ctx.clone();
                move |req| {
                    let request_ctx = request_ctx.clone();
                    async move { handle_mitm_request(req, request_ctx).await }
                }
            })),
    );

    if request_ctx.policy.scheme == Scheme::HTTPS {
        // Bound unapproved CONNECTs before issuing a certificate. Only the handshake
        // consumes a slot and has a deadline, not the HTTP session that follows.
        let mitm = &request_ctx.mitm;
        let slot = review
            .map(|_| mitm.review_handshakes.try_acquire())
            .transpose()
            .context("too many pending review handshakes")?;
        let acceptor = TlsAcceptorLayer::new(
            mitm.tls_acceptor_data_for_host(&request_ctx.policy.target_host)?,
        )
        .with_store_client_hello(true)
        .into_layer(MirrorService::new());
        let handshake = acceptor.serve(stream);
        let tls = if let Some(_slot) = slot {
            tokio::time::timeout(REVIEW_HANDSHAKE_TIMEOUT, handshake)
                .await
                .context("review TLS handshake timed out")?
        } else {
            handshake.await
        }
        .map_err(|err| anyhow!("MITM handshake error: {err}"))?;
        http_service.serve(tls).await
    } else {
        http_service.serve(stream).await
    }
    .map_err(|err| anyhow!("MITM serve error: {err}"))?;
    Ok(())
}

async fn handle_mitm_request(
    mut req: Request,
    request_ctx: Arc<MitmRequestContext>,
) -> Result<Response, std::convert::Infallible> {
    // Inspect the original request before stripping hop-by-hop headers or resolving the host.
    if let Some(MitmDialPolicy::PerRequest(review)) = &request_ctx.dial_policy {
        let disconnect = NetworkRequestDisconnect::default();
        let mut request = review.request.clone();
        request.method = Some(req.method().to_string());
        request.disconnect = Some(disconnect.clone());
        let state = &request_ctx.policy.app_state;
        let decision = disconnect
            .track_http_request(
                Instant::now(),
                crate::transaction::evaluate(
                    state,
                    &review.decider,
                    &request,
                    &review.authority,
                    &mut req,
                ),
            )
            .await;
        if let Err(response) =
            crate::http_proxy::enforce_https_decision(state, &request, decision).await
        {
            return Ok(response);
        }
    }
    crate::aws_sigv4::preserve_signing_headers(&mut req);
    crate::secret_substitution::preserve_body_substitution_headers(&mut req);
    // A connection-nominated header must not hide a conflicting host or turn a
    // request that presented a credential into an anonymous one.
    if let Some(connection) = req.headers().typed_get::<Connection>() {
        if connection.contains_header("host") {
            req.extensions_mut().insert(HopByHopAuthority);
        }
        if connection.contains_header("authorization") && req.headers().contains_key(AUTHORIZATION)
        {
            req.extensions_mut()
                .insert(crate::mitm_hook::StrippedAuthorization);
        }
    }
    let response = match (request_ctx.policy.scheme == Scheme::HTTPS)
        .then(RemoveRequestHeaderLayer::hop_by_hop)
        .into_layer(service_fn(move |req| {
            let request_ctx = request_ctx.clone();
            async move { forward_request(req, &request_ctx).await }
        }))
        .serve(req)
        .await
    {
        Ok(resp) => resp,
        Err(err) if crate::connect_policy::ResolvedTargetsDenied::caused(err.as_ref()) => {
            blocked_text_response(crate::reasons::REASON_POLICY_DENIED)
        }
        Err(err) => {
            warn!("MITM request handling failed: {err}");
            text_response(StatusCode::BAD_GATEWAY, "mitm upstream error")
        }
    };
    Ok(response)
}

async fn forward_request(req: Request, request_ctx: &MitmRequestContext) -> Result<Response> {
    let credential_destination = request_ctx.policy.credential_destination(&req);
    let hook_actions = match evaluate_mitm_policy(&req, &request_ctx.policy).await? {
        MitmPolicyDecision::Allow { hook_actions } => hook_actions,
        MitmPolicyDecision::Block(response) => return Ok(response),
    };

    // Select the credential from the guest's headers before injecting or stripping anything.
    let mut signing = None;
    let client = req
        .extensions()
        .get::<SocketInfo>()
        .map(|info| info.peer_addr().to_string());
    let policy = &request_ctx.policy;
    let jwt = if let Some(binding) = hook_actions
        .as_ref()
        .and_then(|actions| actions.jwt.as_ref())
    {
        let Some(grant) = binding.grant.upgrade() else {
            return Ok(policy.deny_hook(req.method().as_str(), client).await);
        };
        let Some(resolved) = grant.resolve().await else {
            return Ok(policy.deny_hook(req.method().as_str(), client).await);
        };
        // Re-evaluate the same guest fields after provider and network awaits.
        let mut guest = Request::new(Body::empty());
        *guest.method_mut() = req.method().clone();
        *guest.uri_mut() = req.uri().clone();
        *guest.headers_mut() = req.headers().clone();
        Some(PendingJwt {
            policy: policy.clone(),
            guest,
            binding: Arc::clone(binding),
            resolved,
            client: client.clone(),
        })
    } else {
        None
    };
    if let Some(signer) = hook_actions
        .as_ref()
        .and_then(|actions| actions.aws_sigv4.as_ref())
    {
        match signer.plan(&req) {
            Ok(Some(guest)) => signing = Some((signer, guest)),
            Ok(None) => {}
            Err(_) => {
                return Ok(request_ctx
                    .policy
                    .deny_hook(req.method().as_str(), client)
                    .await);
            }
        }
    }
    let target_host = request_ctx.policy.target_host.clone();
    let target_port = request_ctx.policy.target_port;
    let mitm = request_ctx.mitm.clone();

    let method = req.method().as_str().to_string();
    let path = path_and_query(req.uri());
    let log_path = path_for_log(req.uri());

    let (mut parts, body) = req.into_parts();
    let authority = authority_header_value(&target_host, target_port, &request_ctx.policy.scheme);
    parts.uri = Uri::builder()
        .scheme(request_ctx.policy.scheme.clone())
        .authority(authority.as_str())
        .path_and_query(path.as_str())
        .build()?;
    apply_request_credentials(
        &mut parts.headers,
        hook_actions.as_ref(),
        request_ctx.policy.app_state.as_ref(),
        &credential_destination,
    );
    parts
        .headers
        .insert(HOST, HeaderValue::from_str(&authority)?);

    let inspect = mitm.inspect_enabled();
    let max_body_bytes = mitm.max_body_bytes();
    let body = if inspect {
        inspect_body(
            body,
            max_body_bytes,
            RequestLogContext {
                host: authority.clone(),
                method: method.clone(),
                path: log_path.clone(),
            },
        )
    } else {
        body
    };

    let mut upstream_req = Request::from_parts(parts, body);
    if let Some(substitution) = hook_actions
        .as_ref()
        .and_then(|actions| actions.body_secret_substitution.as_ref())
    {
        let Ok(substituted) = substitution.apply(upstream_req).await else {
            return Ok(request_ctx.policy.deny_hook(&method, client).await);
        };
        upstream_req = substituted;
    }
    if let Some((signer, guest)) = signing {
        let Ok(signed) = signer.sign(upstream_req, &guest).await else {
            return Ok(request_ctx.policy.deny_hook(&method, client).await);
        };
        upstream_req = signed;
    }
    if let Some(MitmDialPolicy::Tunnel(policy)) = &request_ctx.dial_policy {
        upstream_req.extensions_mut().insert(policy.clone());
    }
    let upstream_resp = if request_ctx.policy.scheme == Scheme::HTTP {
        crate::brokered_tunnel::forward_http_request(upstream_req, &request_ctx.upstream).await?
    } else {
        request_ctx
            .upstream
            .serve_with_jwt(upstream_req, jwt)
            .await?
    };
    respond_with_inspection(
        upstream_resp,
        inspect,
        max_body_bytes,
        &method,
        &log_path,
        &authority,
    )
}

#[cfg_attr(not(test), allow(dead_code))]
async fn mitm_blocking_response(
    req: &Request,
    policy: &MitmPolicyContext,
) -> Result<Option<Response>> {
    match evaluate_mitm_policy(req, policy).await? {
        MitmPolicyDecision::Allow { .. } => Ok(None),
        MitmPolicyDecision::Block(response) => Ok(Some(response)),
    }
}

async fn evaluate_mitm_policy(
    req: &Request,
    policy: &MitmPolicyContext,
) -> Result<MitmPolicyDecision> {
    if policy.scheme == Scheme::HTTP {
        let matches_target = |authority: &rama_http::uri::Authority| {
            !authority.as_str().contains('@')
                && normalize_host(authority.host()) == policy.target_host
                && authority.port_u16().unwrap_or(80) == policy.target_port
        };
        let invalid_destination = req
            .uri()
            .scheme()
            .is_some_and(|scheme| scheme != &Scheme::HTTP)
            || req
                .uri()
                .authority()
                .is_some_and(|authority| !matches_target(authority))
            || req.headers().get_all(HOST).iter().any(|value| {
                value
                    .to_str()
                    .ok()
                    .and_then(|value| value.parse::<rama_http::uri::Authority>().ok())
                    .is_none_or(|authority| !matches_target(&authority))
            });
        if invalid_destination {
            return Ok(MitmPolicyDecision::Block(text_response(
                StatusCode::BAD_REQUEST,
                "tunnel destination mismatch",
            )));
        }
    }
    if req.method().as_str() == "CONNECT" {
        return Ok(MitmPolicyDecision::Block(text_response(
            StatusCode::METHOD_NOT_ALLOWED,
            "CONNECT not supported inside MITM",
        )));
    }

    let method = req.method().as_str().to_string();
    let log_path = path_for_log(req.uri());
    let client = req
        .extensions()
        .get::<SocketInfo>()
        .map(|info| info.peer_addr().to_string());

    if let Some(request_host) = extract_request_host(req) {
        let normalized = normalize_host(&request_host);
        if !normalized.is_empty() && normalized != policy.target_host {
            warn!(
                "MITM host mismatch (target={}, request_host={normalized})",
                policy.target_host
            );
            return Ok(MitmPolicyDecision::Block(text_response(
                StatusCode::BAD_REQUEST,
                "host mismatch",
            )));
        }
    }

    // An allowlist match at CONNECT isn't an approval. Recheck the current host
    // policy before hooks or DNS, preserving only an actual decider grant.
    let authorization = if req.extensions().contains::<DialPolicy>() {
        let target = HostWithPort::new(policy.target_host.parse()?, policy.target_port);
        DialPolicy::authorization(req.extensions(), &target)
    } else {
        policy.tunnel_authorization
    };
    if let HostBlockDecision::Blocked(reason) = policy
        .app_state
        .host_blocked_with_local_binding(
            &policy.target_host,
            policy.target_port,
            /*allow_local_binding*/ None,
            authorization,
        )
        .await?
    {
        let reason = reason.as_str();
        let _ = policy
            .app_state
            .record_blocked(BlockedRequest::new(BlockedRequestArgs {
                host: policy.target_host.clone(),
                reason: reason.to_string(),
                client: client.clone(),
                method: Some(method.clone()),
                mode: Some(policy.mode),
                protocol: policy.scheme.to_string(),
                decision: None,
                source: None,
                port: Some(policy.target_port),
            }))
            .await;
        warn!(
            "MITM blocked target after CONNECT (host={}, port={}, method={method}, reason={reason}, path={log_path})",
            policy.target_host, policy.target_port
        );
        return Ok(MitmPolicyDecision::Block(blocked_text_response(reason)));
    }

    let hook_actions = match policy
        .app_state
        .evaluate_mitm_hook_request(
            &policy.target_host,
            req,
            &crate::mitm_hook::MitmHookOrigin {
                scheme: policy.scheme.clone(),
                port: policy.target_port,
            },
            &[policy.credential_destination(req)],
        )
        .await?
    {
        HookEvaluation::Matched { actions } if policy.placeholders_match(req, &actions) => {
            Some(actions)
        }
        HookEvaluation::Matched { .. } | HookEvaluation::HookedHostNoMatch => {
            return Ok(MitmPolicyDecision::Block(
                policy.deny_hook(&method, client).await,
            ));
        }
        HookEvaluation::NoHooksForHost => None,
    };

    let opaque_http_upgrade = policy.scheme == Scheme::HTTP
        && policy.mode == NetworkMode::Limited
        && req.headers().contains_key(rama_http::header::UPGRADE);
    if !policy.mode.allows_method(&method) || opaque_http_upgrade {
        let _ = policy
            .app_state
            .record_blocked(BlockedRequest::new(BlockedRequestArgs {
                host: policy.target_host.clone(),
                reason: REASON_METHOD_NOT_ALLOWED.to_string(),
                client: client.clone(),
                method: Some(method.clone()),
                mode: Some(policy.mode),
                protocol: policy.scheme.to_string(),
                decision: None,
                source: None,
                port: Some(policy.target_port),
            }))
            .await;
        warn!(
            "MITM blocked by method policy (host={}, method={method}, path={log_path}, mode={:?}, allowed_methods=GET, HEAD, OPTIONS)",
            policy.target_host, policy.mode
        );
        return Ok(MitmPolicyDecision::Block(blocked_text_response(
            REASON_METHOD_NOT_ALLOWED,
        )));
    }

    Ok(MitmPolicyDecision::Allow { hook_actions })
}

fn apply_request_credentials(
    headers: &mut HeaderMap,
    actions: Option<&MitmHookActions>,
    app_state: &NetworkProxyState,
    credential_destination: &str,
) {
    app_state.inject_mitm_request_credentials(credential_destination, headers);
    let Some(actions) = actions else {
        return;
    };
    for header_name in &actions.strip_request_headers {
        headers.remove(header_name);
    }
    for injected_header in &actions.inject_request_headers {
        headers.insert(injected_header.name.clone(), injected_header.value.clone());
    }
}

fn respond_with_inspection(
    resp: Response,
    inspect: bool,
    max_body_bytes: usize,
    method: &str,
    log_path: &str,
    authority: &str,
) -> Result<Response> {
    if !inspect {
        return Ok(resp);
    }

    let (parts, body) = resp.into_parts();
    let body = inspect_body(
        body,
        max_body_bytes,
        ResponseLogContext {
            host: authority.to_string(),
            method: method.to_string(),
            path: log_path.to_string(),
            status: parts.status,
        },
    );
    Ok(Response::from_parts(parts, body))
}

fn inspect_body<T: BodyLoggable + Send + 'static>(
    body: Body,
    max_body_bytes: usize,
    ctx: T,
) -> Body {
    Body::from_stream(InspectStream {
        inner: Box::pin(body.into_data_stream()),
        ctx: Some(Box::new(ctx)),
        len: 0,
        max_body_bytes,
    })
}

struct InspectStream<T> {
    inner: Pin<Box<BodyDataStream>>,
    ctx: Option<Box<T>>,
    len: usize,
    max_body_bytes: usize,
}

impl<T: BodyLoggable> FuturesStream for InspectStream<T> {
    type Item = Result<Bytes, BoxError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        match this.inner.as_mut().poll_next(cx) {
            Poll::Ready(Some(Ok(bytes))) => {
                this.len = this.len.saturating_add(bytes.len());
                Poll::Ready(Some(Ok(bytes)))
            }
            Poll::Ready(Some(Err(err))) => Poll::Ready(Some(Err(err))),
            Poll::Ready(None) => {
                if let Some(ctx) = this.ctx.take() {
                    ctx.log(this.len, this.len > this.max_body_bytes);
                }
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

struct RequestLogContext {
    host: String,
    method: String,
    path: String,
}

struct ResponseLogContext {
    host: String,
    method: String,
    path: String,
    status: StatusCode,
}

trait BodyLoggable {
    fn log(self, len: usize, truncated: bool);
}

impl BodyLoggable for RequestLogContext {
    fn log(self, len: usize, truncated: bool) {
        let host = self.host;
        let method = self.method;
        let path = self.path;
        info!(
            "MITM inspected request body (host={host}, method={method}, path={path}, body_len={len}, truncated={truncated})"
        );
    }
}

impl BodyLoggable for ResponseLogContext {
    fn log(self, len: usize, truncated: bool) {
        let host = self.host;
        let method = self.method;
        let path = self.path;
        let status = self.status;
        info!(
            "MITM inspected response body (host={host}, method={method}, path={path}, status={status}, body_len={len}, truncated={truncated})"
        );
    }
}

fn extract_request_host(req: &Request) -> Option<String> {
    req.headers()
        .get(HOST)
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string)
        .or_else(|| req.uri().authority().map(|a| a.as_str().to_string()))
}

fn authority_header_value(host: &str, port: u16, scheme: &Scheme) -> String {
    // Host header / URI authority formatting.
    let default_port = if scheme == &Scheme::HTTP { 80 } else { 443 };
    if host.contains(':') {
        if port == default_port {
            format!("[{host}]")
        } else {
            format!("[{host}]:{port}")
        }
    } else if port == default_port {
        host.to_string()
    } else {
        format!("{host}:{port}")
    }
}

fn path_and_query(uri: &Uri) -> String {
    uri.path_and_query()
        .map(rama_http::uri::PathAndQuery::as_str)
        .unwrap_or("/")
        .to_string()
}

fn path_for_log(uri: &Uri) -> String {
    uri.path().to_string()
}

#[cfg(test)]
#[path = "mitm_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "mitm_forwarding_tests.rs"]
mod forwarding_tests;
