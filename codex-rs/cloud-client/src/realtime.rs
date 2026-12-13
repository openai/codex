//! Cloud voice signaling over an initialized, unsubscribed app-server WebSocket.
//! Transcript and approval events continue to arrive on the native thread attachment.

use crate::Client;
use crate::Credentials;
use crate::Error;
use crate::MAX_MESSAGE_BYTES;
use crate::REQUEST_TIMEOUT;
use codex_websocket_client::WebSocketConnection;
use codex_websocket_client::WebSocketConnector;
use futures::SinkExt;
use futures::StreamExt;
use http::HeaderValue;
use http::header::SEC_WEBSOCKET_PROTOCOL;
use serde_json::Value;
use serde_json::json;
use std::time::SystemTime;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Error as WebSocketError;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tracing::instrument::WithSubscriber;

/// Unsubscribed connection for voice control. Dropping it cannot reject pending approvals.
pub struct RealtimeConnection {
    socket: WebSocketConnection,
    server_time: SystemTime,
    received_at: Instant,
}

impl Client {
    /// Connect for realtime JSON-RPC without subscribing to the thread.
    pub async fn attach_realtime(
        &self,
        refreshed: Option<Credentials>,
    ) -> Result<RealtimeConnection, Error> {
        let credentials = refreshed.as_ref().unwrap_or(&self.credentials);
        let account = codex_http_client::CHATGPT_ACCOUNT_ID_HEADER;
        if credentials.headers.get(account) != self.credentials.headers.get(account) {
            return Err(Error::InvalidCredentials);
        }
        let mut url = self.model_catalog_url.clone();
        let loopback_http = url.scheme() == "http";
        url.set_scheme(if loopback_http { "ws" } else { "wss" })
            .map_err(|()| Error::InvalidEndpoint)?;
        url.set_path("/");
        let mut request = url
            .as_str()
            .into_client_request()
            .map_err(|_| Error::InvalidEndpoint)?;
        request.headers_mut().extend(credentials.headers.clone());
        request.headers_mut().insert(
            SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_static("codex-app-server"),
        );
        let connector = WebSocketConnector::new(&self.factory)
            .map_err(|_| Error::ClientBuild)?
            .with_tcp_nodelay();
        let config = WebSocketConfig::default().max_message_size(Some(MAX_MESSAGE_BYTES));
        let connect = async {
            if loopback_http {
                connector.connect_loopback_direct(request, config).await
            } else {
                connector.connect(request, config).await
            }
        };
        let (socket, response) = tokio::time::timeout(REQUEST_TIMEOUT, connect)
            .await
            .map_err(|_| Error::RealtimeConnect)?
            .map_err(|error| match error {
                WebSocketError::Http(response) => Error::RealtimeRejected(response.status()),
                _ => Error::RealtimeConnect,
            })?;
        let mut socket = RealtimeConnection {
            socket,
            received_at: Instant::now(),
            server_time: response
                .headers()
                .get(http::header::DATE)
                .and_then(|date| date.to_str().ok())
                .and_then(|date| httpdate::parse_http_date(date).ok())
                .ok_or(Error::RealtimeClockUnavailable)?,
        };
        tokio::time::timeout(REQUEST_TIMEOUT, async {
            let initialize = json!({
                "id": "cloud-voice-initialize",
                "method": "initialize",
                "params": {
                    "clientInfo": {"name": "codex-tui", "version": env!("CARGO_PKG_VERSION")},
                    "capabilities": {"experimentalApi": true}
                }
            });
            if socket.exchange(&initialize).await?.get("result").is_none() {
                return Err(Error::RealtimeConnect);
            }
            socket
                .send(json!({"method":"initialized"}).to_string())
                .await?;
            Ok(socket)
        })
        .await
        .map_err(|_| Error::RealtimeConnect)?
    }
}

impl RealtimeConnection {
    /// Estimate the server's clock using the upgrade response, so a machine with
    /// a skewed clock does not send already-expired (or far-future) admission deadlines.
    pub fn estimated_server_time(&self) -> SystemTime {
        self.server_time + self.received_at.elapsed()
    }

    /// Wait for the response to this request, ignoring interleaved notifications, server
    /// requests and late replies. The caller sets the deadline; a lost reply is not retry-safe.
    pub async fn exchange(&mut self, request: &Value) -> Result<Value, Error> {
        let id = request.get("id").ok_or(Error::RealtimeDisconnected)?;
        self.send(request.to_string()).await?;
        loop {
            let response: Value = serde_json::from_str(&self.recv().await?)
                .map_err(|_| Error::RealtimeDisconnected)?;
            if response.get("id") == Some(id) && response.get("method").is_none() {
                return Ok(response);
            }
        }
    }

    async fn send(&mut self, request: String) -> Result<(), Error> {
        self.socket
            .send(Message::Text(request.into()))
            .with_subscriber(tracing::Dispatch::none())
            .await
            .map_err(|_| Error::RealtimeDisconnected)
    }

    /// Receive the next JSON-RPC text frame. Safe to cancel while waiting for a message.
    pub async fn recv(&mut self) -> Result<String, Error> {
        loop {
            let frame = self
                .socket
                .next()
                .with_subscriber(tracing::Dispatch::none());
            match frame.await {
                Some(Ok(Message::Text(text))) => return Ok(text.to_string()),
                // Tungstenite queues automatic pongs and flushes them on the next read.
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                Some(Ok(Message::Close(_) | Message::Binary(_) | Message::Frame(_)))
                | Some(Err(_))
                | None => return Err(Error::RealtimeDisconnected),
            }
        }
    }
}
