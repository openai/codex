//! Retire a pool that returns corrupt gRPC statuses without interrupting live streams.
//! Only a read that observed the corruption can retry on the replacement.

use crate::Credentials;
use crate::Error;
use crate::REQUEST_TIMEOUT;
use codex_http_client::ClientRouteClass;
use codex_http_client::CodexHeaderMap;
use codex_http_client::HttpClient;
use codex_http_client::HttpClientBuilder;
use codex_http_client::HttpClientFactory;
use codex_http_client::RouteAwareClientPool;
use http::HeaderMap;
use http::HeaderValue;
use http_body_util::BodyExt;
use hyper_util::client::legacy::connect::HttpInfo;
use std::borrow::Cow;
use std::hash::BuildHasher;
use std::hash::RandomState;
use std::io;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tonic::Code;
use tonic::Status;
use tonic::body::Body;
use tonic::metadata::MetadataMap;
use tower::service_fn;
use tower::util::BoxCloneSyncService;
use url::Url;

const HTTP2_KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(10);
const HTTP2_KEEP_ALIVE_TIMEOUT: Duration = Duration::from_secs(60);
pub(super) type Transport =
    BoxCloneSyncService<http::Request<Body>, http::Response<Body>, io::Error>;

/// Mutations require an explicit final status after the response message.
#[derive(Clone)]
pub(super) struct RequireTrailers;

/// Tonic reports both a malformed status and a valid UNKNOWN as code 2.
/// Keep that distinction local to one request, even when others replace the pool.
#[derive(Clone, Default)]
struct MalformedStatus(Arc<AtomicBool>);

/// Only for read-only RPCs. Both attempts share the caller's deadline and cancellation.
pub(super) async fn read_with_retry<T: Clone, R, Fut>(
    credentials: &Credentials,
    value: T,
    send: impl Fn(tonic::Request<T>) -> Fut,
) -> Result<R, Error>
where
    Fut: Future<Output = Result<tonic::Response<R>, Status>> + Send,
{
    let request = |value| {
        let mut request = tonic::Request::new(value);
        *request.metadata_mut() = MetadataMap::from_headers(credentials.headers.clone());
        request
    };
    let response = tokio::time::timeout(REQUEST_TIMEOUT, async {
        let mut first = request(value.clone());
        let malformed = MalformedStatus::default();
        first.extensions_mut().insert(malformed.clone());
        let result = send(first).await;
        if !malformed.0.load(Ordering::Relaxed) {
            return result;
        }
        send(request(value)).await
    })
    .await
    .map_err(|_| Error::Timeout)??;
    Ok(response.into_inner())
}

pub(super) struct HttpPool {
    current: Mutex<Arc<HttpClient>>,
    factory: HttpClientFactory,
    loopback: bool,
    connection_ids: RandomState,
}

// Keep the original socket and request identity even when trailers arrive
// after another RPC has replaced the pool.
struct RpcResponse {
    source: Arc<HttpClient>,
    malformed: Option<MalformedStatus>,
    connection_id: Option<u64>,
    uri: http::Uri,
    header_ids: CodexHeaderMap,
}

enum StatusBlock<'a> {
    Headers,
    Trailers(Option<&'a HeaderValue>),
}

// Require a request prefix or a Cloudflare datacenter suffix. Bare UUIDs
// and hex strings could be account IDs or credentials, even in these headers.
fn correlation_ids(headers: &HeaderMap) -> CodexHeaderMap {
    let candidates = CodexHeaderMap::from_http(headers)
        .copy_request_id_headers()
        .into_http();
    let mut ids = HeaderMap::new();
    for (name, value) in &candidates {
        let bytes = value.as_bytes();
        let valid = if name == "cf-ray" {
            bytes.split_at_checked(16).is_some_and(|(ray, suffix)| {
                ray.iter().all(u8::is_ascii_hexdigit)
                    && matches!(suffix, [b'-', b'A'..=b'Z', b'A'..=b'Z', b'A'..=b'Z'])
            })
        } else {
            bytes
                .strip_prefix(b"req_")
                .or_else(|| bytes.strip_prefix(b"req-"))
                .is_some_and(|id| id.len() == 32 && id.iter().all(u8::is_ascii_hexdigit))
        };
        if valid && !value.is_sensitive() {
            ids.entry(name).or_insert_with(|| value.clone());
        }
    }
    ids.into()
}

fn builder() -> HttpClientBuilder {
    HttpClientBuilder::new()
        .without_redirects()
        .without_request_logging()
        .http2_prior_knowledge()
        .http2_keep_alive(HTTP2_KEEP_ALIVE_INTERVAL, HTTP2_KEEP_ALIVE_TIMEOUT)
        .connect_timeout(Duration::from_secs(30))
}

fn routed(factory: &HttpClientFactory) -> RouteAwareClientPool {
    RouteAwareClientPool::with_builder(factory.clone(), ClientRouteClass::Api, builder())
}

impl HttpPool {
    pub(super) fn new(factory: &HttpClientFactory, endpoint: &Url) -> Result<Arc<Self>, Error> {
        let loopback = endpoint.scheme() == "http";
        let http = if loopback {
            // Plaintext credentials must never leave loopback through an outbound proxy.
            builder().build_direct().map_err(|_| Error::ClientBuild)?
        } else {
            routed(factory).into_client()
        };
        Ok(Arc::new(Self {
            current: Mutex::new(Arc::new(http)),
            factory: factory.clone(),
            loopback,
            connection_ids: RandomState::new(),
        }))
    }

    pub(super) fn current(&self) -> Arc<HttpClient> {
        Arc::clone(&self.current.lock().unwrap_or_else(PoisonError::into_inner))
    }

    pub(super) fn transport(self: &Arc<Self>) -> Transport {
        let pool = Arc::clone(self);
        Transport::new(service_fn(move |request| Arc::clone(&pool).send(request)))
    }

    async fn send(
        self: Arc<Self>,
        request: http::Request<Body>,
    ) -> io::Result<http::Response<Body>> {
        let http = self.current();
        let (mut parts, body) = request.into_parts();
        let mut response = http
            .request(parts.method, parts.uri.to_string())
            .version(parts.version)
            .headers(parts.headers)
            .body_stream(body.into_data_stream())
            .send()
            .await
            .map_err(|_| io::Error::other("gRPC transport failed"))?
            .into_http_response();
        let require_trailers = parts.extensions.get::<RequireTrailers>().is_some();
        if require_trailers {
            // Only the mutation decoder can see a clean EOF without a trailer frame.
            // Keep the exact source so a late EOF cannot retire a newer connection.
            response.extensions_mut().insert(Arc::clone(&http));
        }
        let reply = RpcResponse {
            source: http,
            malformed: parts.extensions.remove::<MalformedStatus>(),
            // A client-local key lets logs group requests by socket without
            // exposing either address or a stable cross-session identifier.
            connection_id: response.extensions().get::<HttpInfo>().map(|info| {
                self.connection_ids
                    .hash_one((info.local_addr(), info.remote_addr()))
            }),
            uri: parts.uri,
            header_ids: correlation_ids(response.headers()),
        };
        let headers = response.headers_mut();
        self.check_status(&reply, headers, StatusBlock::Headers);
        let initial = headers.get(Status::GRPC_STATUS).cloned();
        if initial.as_ref().is_some_and(|s| s == "0") {
            if require_trailers {
                // Preserve the header so mutate rejects this unconfirmed response.
                self.retire(&reply.source);
            } else {
                // Some reads send OK with the payload. Let tonic check any trailers
                // too, since an initial OK would mask a subsequent error.
                headers.remove(Status::GRPC_STATUS);
            }
        }
        Ok(response.map(|body| {
            Body::new(body.map_frame(move |mut frame| {
                if let Some(trailers) = frame.trailers_mut() {
                    self.check_status(&reply, trailers, StatusBlock::Trailers(initial.as_ref()));
                }
                frame
            }))
        }))
    }

    fn check_status(&self, reply: &RpcResponse, headers: &mut HeaderMap, block: StatusBlock<'_>) {
        let mut statuses = headers.get_all(Status::GRPC_STATUS).iter();
        let Some(status) = statuses.next() else {
            return;
        };
        // Tonic's status parser expects valid base64 and panics on corrupt details.
        // Its binary metadata decoder uses the same encoding but returns a Result.
        let bad_details = headers.contains_key(Status::GRPC_STATUS_DETAILS)
            && MetadataMap::from_headers(headers.clone())
                .get_bin(Status::GRPC_STATUS_DETAILS.as_str())
                .is_some_and(|value| value.to_bytes().is_err());
        // Tonic maps invalid message encoding to Unknown. Probe an explicit UNKNOWN
        // with a different code so a bad message is distinguishable from a valid one.
        let mut checked = Cow::Borrowed(&*headers);
        if status == "2" {
            checked
                .to_mut()
                .insert(Status::GRPC_STATUS, HeaderValue::from_static("0"));
        }
        let (location, initial) = match block {
            StatusBlock::Headers => ("headers", None),
            StatusBlock::Trailers(initial) => ("trailers", initial),
        };
        let status_count = 1 + statuses.count();
        let reason = if initial.is_some_and(|first| first != "0" || status != "0") {
            "conflicting_status"
        } else if bad_details {
            "invalid_details"
        } else if status_count > 1 {
            "multiple_statuses"
        } else if Status::from_header_map(&checked).is_some_and(|s| s.code() != Code::Unknown) {
            return;
        } else if matches!(status.as_bytes(), [b'0'..=b'9'] | [b'1', b'0'..=b'6']) {
            "invalid_message"
        } else {
            "invalid_status"
        };
        let status_shape = match status.as_bytes() {
            [] => "empty",
            bytes if bytes.contains(&b',') => "contains_comma",
            bytes if bytes.iter().all(u8::is_ascii_digit) => "digits",
            bytes if bytes.is_ascii() => "non_numeric",
            _ => "non_ascii",
        };
        let trailer_ids = match block {
            StatusBlock::Headers => CodexHeaderMap::default(),
            StatusBlock::Trailers(_) => correlation_ids(headers),
        };
        tracing::warn!(
            // RPC paths are static constants in this client. Never log the URL.
            rpc = reply.uri.path().rsplit('/').next(),
            location,
            reason,
            status_shape,
            status_bytes = status.as_bytes().len(),
            status_count,
            connection_id = reply.connection_id,
            header_ids = ?reply.header_ids.request_id_summary(),
            trailer_ids = ?trailer_ids.request_id_summary(),
            "malformed Cloud gRPC status"
        );
        // Tonic reads the first value. Conflicting statuses must never acknowledge a send.
        headers.insert(Status::GRPC_STATUS, HeaderValue::from_static("2"));
        headers.remove(Status::GRPC_STATUS_DETAILS);
        self.retire(&reply.source);
        if let Some(malformed) = &reply.malformed {
            // The caller polls this response inline. The flag publishes no other data.
            malformed.0.store(true, Ordering::Relaxed);
        }
    }

    pub(super) fn retire(&self, source: &Arc<HttpClient>) {
        let mut current = self.current.lock().unwrap_or_else(PoisonError::into_inner);
        if Arc::ptr_eq(&current, source) {
            // Let the next request build the transport and read CAs off the runtime thread.
            let mut pool = routed(&self.factory);
            if self.loopback {
                pool = pool.with_direct_proxy();
            }
            *current = Arc::new(pool.into_client());
        }
    }
}
