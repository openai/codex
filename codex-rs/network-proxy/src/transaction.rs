//! Bind a decision to one held HTTP request. The reviewer never receives raw
//! headers, request targets or payloads. A grant never authorizes a tunnel.

use crate::NetworkDecision;
use crate::NetworkDecisionSource;
use crate::NetworkPolicyDecider;
use crate::NetworkPolicyRequest;
use crate::NetworkProtocol;
use crate::NetworkProxyState;
use crate::body_budget;
use crate::network_policy::BlockDecisionAuditEventArgs;
use crate::network_policy::emit_block_decision_audit_event;
use anyhow::Result;
use anyhow::ensure;
use rama_core::extensions::ExtensionsMut as _;
use rama_http::Request;
use rama_http::uri::Authority;
use rama_net::address::HostWithPort;
use sha2::Digest as _;
use sha2::Sha256;
use std::sync::Arc;
use std::time::Duration;

const MAX_BODY: usize = 16 * 1024 * 1024;

/// Fingerprints of the guest input before any host-owned transformation.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpTransaction {
    pub method: String,
    pub target_sha256: String,
    pub headers_sha256: String,
    pub body_sha256: String,
    pub body_bytes: u64,
}

impl HttpTransaction {
    /// Check limits before presenting untrusted wire data to a reviewer.
    pub fn is_valid(&self) -> bool {
        supported_method(&self.method)
            && self.body_bytes <= MAX_BODY as u64
            && [&self.target_sha256, &self.headers_sha256, &self.body_sha256]
                .iter()
                .all(|hash| {
                    hash.len() == 64
                        && hash
                            .bytes()
                            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                })
    }
}

fn supported_method(method: &str) -> bool {
    matches!(
        method,
        "GET" | "HEAD" | "POST" | "PUT" | "PATCH" | "DELETE" | "OPTIONS"
    )
}

pub(crate) async fn requires_review(
    state: &NetworkProxyState,
    decider: &Arc<dyn NetworkPolicyDecider>,
    request: &NetworkPolicyRequest,
) -> Result<bool> {
    Ok(decider.reviews_requests()
        && state
            .host_requires_review(&request.host, request.port)
            .await?)
}

pub(crate) async fn evaluate(
    state: &NetworkProxyState,
    decider: &Arc<dyn NetworkPolicyDecider>,
    request: &NetworkPolicyRequest,
    authority: &HostWithPort,
    req: &mut Request,
) -> Result<NetworkDecision> {
    let transaction = if state.method_allowed(req.method().as_str()).await?
        && !state.allow_upstream_proxy().await?
        && let Ok(Ok(transaction)) =
            tokio::time::timeout(Duration::from_secs(30), capture(req, request)).await
    {
        transaction
    } else {
        let reason = "request_not_reviewable";
        let source = NetworkDecisionSource::ModeGuard;
        emit_block_decision_audit_event(
            state,
            BlockDecisionAuditEventArgs {
                source,
                reason,
                protocol: request.protocol,
                server_address: &request.host,
                server_port: request.port,
                method: request.method.as_deref(),
                client_addr: request.client_addr.as_deref(),
            },
        );
        return Ok(NetworkDecision::deny_with_source(reason, source));
    };
    crate::network_policy::evaluate_for_transaction(
        state,
        Some(decider),
        request,
        Some((authority, req.extensions_mut())),
        Some(transaction),
    )
    .await
}

async fn capture(req: &mut Request, request: &NetworkPolicyRequest) -> Result<HttpTransaction> {
    let (scheme, default_port) = match request.protocol {
        NetworkProtocol::Http => ("http", 80),
        NetworkProtocol::HttpsConnect => ("https", 443),
        NetworkProtocol::Socks5Tcp | NetworkProtocol::Socks5Udp => anyhow::bail!("opaque tunnel"),
    };
    let matches = |a: &Authority| {
        !a.as_str().contains('@')
            && crate::normalize_host(a.host()) == request.host
            && (a.port_u16() == Some(request.port)
                || (a.as_str() == a.host() && default_port == request.port))
    };
    let uri = req.uri();
    let mut hosts = req.headers().get_all("host").iter();
    ensure!(
        uri.scheme_str().is_none_or(|s| s == scheme)
            && uri.authority().is_none_or(matches)
            && match hosts.next() {
                Some(h) => matches(&h.to_str()?.parse()?) && hosts.next().is_none(),
                None => uri.authority().is_some(),
            },
        "request origin mismatch"
    );
    let method = req.method().as_str();
    ensure!(
        supported_method(method)
            && uri.path().starts_with('/')
            && !uri.path().starts_with("//")
            && crate::authorization_path::is_safe_for_authorization(uri.path())
            && !req.headers().contains_key("upgrade")
            && !req.headers().contains_key("trailer")
            && req.headers().get("content-length").is_none_or(|length| {
                let bytes = length.as_bytes();
                bytes.len() == 1 || !bytes.starts_with(b"0")
            })
            && body_budget::supported_transfer_framing(req.headers())
            && !body_budget::is_amazon_event_stream(req.headers()),
        "unsupported request"
    );
    let method = method.to_owned();
    let target = uri.path_and_query().map_or("/", |pq| pq.as_str());
    let target_sha256 = format!("{:x}", Sha256::digest(target.as_bytes()));
    let mut headers = Sha256::new();
    let mut names: Vec<_> = req.headers().keys().collect();
    names.sort_unstable_by_key(|n| n.as_str());
    for name in names {
        for value in req.headers().get_all(name).iter() {
            for part in [name.as_str().as_bytes(), value.as_bytes()] {
                headers.update((part.len() as u64).to_be_bytes());
                headers.update(part);
            }
        }
    }
    let _lease = body_budget::reserve(req).await?;
    let (body, trailers) =
        body_budget::collect_body(std::mem::take(req.body_mut()), MAX_BODY).await?;
    ensure!(
        trailers.is_none() && body_budget::content_length_matches(req.headers(), body.len()),
        "unsupported request framing"
    );
    let transaction = HttpTransaction {
        method,
        target_sha256,
        headers_sha256: format!("{:x}", headers.finalize()),
        body_sha256: format!("{:x}", Sha256::digest(&body)),
        body_bytes: body.len() as u64,
    };
    *req.body_mut() = body.into();
    *req = body_budget::retain(std::mem::take(req));
    Ok(transaction)
}
