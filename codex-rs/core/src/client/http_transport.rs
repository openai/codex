//! Scope the routing token and HTTP pool to one owner and turn. Rebuild and sign every request.

use super::CurrentClientSetup;
use codex_api::ReqwestTransport;
use codex_http_client::ClientRouteClass;
use codex_http_client::HttpClient;
use codex_http_client::HttpClientFactory;
use codex_http_client::HttpClientReuseKey;
use codex_login::AuthOwner;
use codex_login::default_client::ClientRedirectPolicy;
use codex_login::default_client::create_client_for_route_with_settings;
use codex_login::default_client::default_headers;
use codex_model_provider::ResponsesConnectionKey;
use codex_protocol::error::Result;
use std::sync::Arc;
use std::sync::OnceLock;
use tokio::sync::oneshot;

pub(crate) struct ResponsesTurnState {
    pub(super) owner: Option<AuthOwner>,
    pub(super) token: Arc<OnceLock<String>>,
    pub(super) http: ResponsesTransportCache,
}

impl ResponsesTurnState {
    pub(crate) fn new(owner: Option<AuthOwner>, token: Option<String>) -> Self {
        Self {
            owner,
            token: Arc::new(token.map(OnceLock::from).unwrap_or_default()),
            http: ResponsesTransportCache::default(),
        }
    }
}

/// Whether transport preparation could have yielded to another turn.
#[derive(PartialEq, Eq)]
pub(super) enum TransportPreparation {
    Immediate,
    Blocking,
}

/// Keep the unused cache small on turns that use WebSockets exclusively.
#[derive(Default)]
pub(super) struct ResponsesTransportCache(Option<Box<CachedTransport>>);

struct CachedTransport {
    key: TransportKey,
    client: HttpClient,
    settings: Arc<HttpClientReuseKey>,
    completed: Option<oneshot::Receiver<()>>,
}

#[derive(PartialEq, Eq)]
struct TransportKey {
    connection: ResponsesConnectionKey,
    runtime_id: Option<String>,
    redirects: ClientRedirectPolicy,
    factory: HttpClientFactory,
}

impl ResponsesTransportCache {
    /// A failed open, early EOF or cancellation leaves the receiver unsignalled.
    pub(super) fn start_request(&mut self) -> Option<oneshot::Sender<()>> {
        let cached = self.0.as_mut()?;
        let (tx, rx) = oneshot::channel();
        cached.completed = Some(rx);
        Some(tx)
    }

    pub(super) async fn for_request(
        &mut self,
        setup: &CurrentClientSetup,
    ) -> Result<(ReqwestTransport, TransportPreparation)> {
        let key = TransportKey {
            connection: ResponsesConnectionKey::new(&setup.api_provider, setup.auth_revision),
            runtime_id: setup.runtime_id.clone(),
            redirects: setup.http_redirect_policy(),
            factory: setup.http_client_factory.clone(),
        };
        let mut previous = self.0.take();
        let settings = key.factory.reuse_key().await;
        if let Some(cached) = &mut previous
            && settings.as_ref() == Some(cached.settings.as_ref())
            && cached.key == key
            && cached
                .completed
                .as_mut()
                .is_none_or(|rx| rx.try_recv().is_ok())
            && cached.client.has_default_headers(&default_headers())
        {
            let client = cached.client.clone();
            self.0 = previous;
            // On macOS even a cache hit waits for the proxy and trust checks.
            let preparation = if cfg!(target_os = "macos") {
                TransportPreparation::Blocking
            } else {
                TransportPreparation::Immediate
            };
            return Ok((ReqwestTransport::from_http_client(client), preparation));
        }

        drop(previous);
        // Proxy discovery may outlive cancellation. Keep it off the runtime
        // without holding the shared client-build permit across unrelated turns.
        let factory = key.factory.clone();
        let url = setup.api_provider.url_for_path("/responses");
        let settings = settings.map(Arc::new);
        let build_settings = settings.clone();
        let client = tokio::task::spawn_blocking(move || {
            create_client_for_route_with_settings(
                &factory,
                &url,
                ClientRouteClass::Api,
                key.redirects,
                build_settings,
            )
        })
        .await?
        .map_err(std::io::Error::from)?;
        if let Some(settings) = settings {
            self.0 = Some(Box::new(CachedTransport {
                key,
                client: client.clone(),
                settings,
                completed: None,
            }));
        }
        Ok((
            ReqwestTransport::from_http_client(client),
            TransportPreparation::Blocking,
        ))
    }
}
