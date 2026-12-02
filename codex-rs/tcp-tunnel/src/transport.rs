//! Select an admitted tunnel before reading SSH bytes. QUIC gets a short head start.
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use bytes::Bytes;
use http::Request;
use quinn::crypto::rustls::QuicClientConfig;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;

use crate::PROXY_CONNECT_TIMEOUT;
use crate::ProxyConnection;
use crate::ProxyTarget;
use crate::SetupError;
use crate::http2;
use crate::tcp;
use crate::websocket;

#[derive(Debug, Clone, Copy, Default, clap::ValueEnum)]
pub(super) enum Mode {
    #[default]
    Auto,
    Connect,
    Websocket,
}

const QUIC_HEAD_START: Duration = Duration::from_millis(250);

#[derive(Clone)]
pub(super) struct Config {
    quic: quinn::ClientConfig,
    tls: rustls::ClientConfig,
}

impl Config {
    pub(super) fn new(mut tls: rustls::ClientConfig) -> Result<Self> {
        tls.enable_early_data = false;
        tls.alpn_protocols = vec![b"h3".to_vec()];
        let mut quic = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls.clone())?));
        let mut transport = quinn::TransportConfig::default();
        transport.enable_segmentation_offload(!cfg!(target_os = "linux"));
        transport.max_idle_timeout(Some(Duration::from_secs(30).try_into()?));
        transport.keep_alive_interval(Some(Duration::from_secs(10)));
        quic.transport_config(Arc::new(transport));
        Ok(Self { quic, tls })
    }

    /// The request future is polled only after a gateway has passed TLS verification.
    pub(super) async fn open(
        &self,
        target: &ProxyTarget,
        request: impl Future<Output = Result<Request<()>>>,
        mode: Mode,
    ) -> Result<Tunnel> {
        tokio::time::timeout(PROXY_CONNECT_TIMEOUT, async {
            let proxy = tcp::system_proxy(target)?;
            let dial = |mode| tcp::connect(target, &self.tls, proxy.clone(), mode);
            if matches!(mode, Mode::Websocket) {
                return dial(mode).await?.admit(request.await?).await;
            }
            let admit = async |connection: Connection, request: Request<()>| {
                // The TCP attempt owns the sole WebSocket retry. A blocked H3
                // CONNECT leaves that attempt in the race.
                let retry = (matches!(mode, Mode::Auto)
                    && matches!(connection, Connection::Http2(..)))
                .then(|| request.clone());
                match connection.admit(request).await {
                    Err(error)
                        if matches!(
                            error.downcast_ref::<SetupError>(),
                            Some(SetupError::ConnectBlocked(_))
                        ) =>
                    {
                        let Some(request) = retry else {
                            return Err(error);
                        };
                        dial(Mode::Websocket).await?.admit(request).await
                    }
                    result => result,
                }
            };
            let tcp = async {
                if proxy.is_none() {
                    tokio::time::sleep(QUIC_HEAD_START).await;
                }
                dial(mode).await
            };
            if proxy.is_some() {
                return admit(tcp.await?, request.await?).await;
            }
            let quic = async {
                ProxyConnection::connect(target, &self.quic)
                    .await
                    .map(|p| Connection::Http3(Box::new(p)))
            };
            tokio::pin!(quic, tcp);
            tokio::select! {
                biased;
                first = &mut quic => finish_setup(first, tcp, request, admit, mode).await,
                first = &mut tcp => finish_setup(first, quic, request, admit, mode).await,
            }
        })
        .await
        .context(SetupError::Timeout)?
    }
}

async fn finish_setup(
    first: Result<Connection>,
    other: impl Future<Output = Result<Connection>>,
    request: impl Future<Output = Result<Request<()>>>,
    admit: impl AsyncFn(Connection, Request<()>) -> Result<Tunnel>,
    mode: Mode,
) -> Result<Tunnel> {
    let first = match first {
        Ok(connection) => connection,
        Err(_) => return admit(other.await?, request.await?).await,
    };
    let request = request.await?;
    let preferred = admit(first, request.clone());
    let alternate = async { admit(other.await?, request).await };
    tokio::pin!(preferred, alternate);
    tokio::select! {
        biased;
        result = &mut preferred => complete_or_try_other(result, alternate, mode).await,
        result = &mut alternate => complete_or_try_other(result, preferred, mode).await,
    }
}

async fn complete_or_try_other(
    result: Result<Tunnel>,
    other: impl Future<Output = Result<Tunnel>>,
    mode: Mode,
) -> Result<Tunnel> {
    match result {
        Ok(tunnel) => Ok(tunnel),
        Err(error)
            if error.downcast_ref::<SetupError>().is_some_and(|c| match c {
                SetupError::Rejected(_) | SetupError::UpgradeRejected(_) => true,
                SetupError::ConnectBlocked(_) => !matches!(mode, Mode::Auto),
                SetupError::Timeout => false,
            }) =>
        {
            Err(error)
        }
        Err(_) => other.await,
    }
}

pub(super) enum Connection {
    Http3(Box<ProxyConnection>),
    Http2(http2::Sender, Box<http2::Connection>),
    WebSocket(Box<tcp::Stream>),
}

pub(super) enum Tunnel {
    WebSocket(Box<websocket::Socket>),
    Http3(Box<(ProxyConnection, crate::H3Stream)>),
    Http2 {
        connection: Box<http2::Connection>,
        send: h2::SendStream<Bytes>,
        recv: h2::RecvStream,
    },
}

impl Connection {
    pub(super) async fn ready(stream: tcp::Stream, mode: Mode) -> Result<Self> {
        match stream.get_ref().1.alpn_protocol() {
            Some(b"h2") => {
                let (sender, connection) = http2::handshake(stream).await?;
                Ok(Self::Http2(sender, Box::new(connection)))
            }
            Some(b"http/1.1") | None if !matches!(mode, Mode::Connect) => {
                Ok(Self::WebSocket(Box::new(stream)))
            }
            _ => Err(anyhow!("unsupported gateway ALPN")),
        }
    }

    pub(super) async fn admit(self, request: Request<()>) -> Result<Tunnel> {
        match self {
            Self::WebSocket(stream) => websocket::admit(*stream, request).await,
            Self::Http3(mut proxy) => {
                let admit = async {
                    let mut stream = proxy
                        .sender
                        .send_request(request)
                        .await
                        .context("sending CONNECT")?;
                    crate::check_h3_response(&mut stream).await?;
                    Ok::<_, anyhow::Error>(stream)
                };
                let stream = tokio::select! {
                    result = admit => result?,
                    _ = proxy.connection.wait_idle() => return Err(anyhow!("HTTP/3 proxy transport closed")),
                };
                Ok(Tunnel::Http3(Box::new((*proxy, stream))))
            }
            Self::Http2(sender, mut connection) => {
                let (send, recv) = tokio::select! {
                    result = http2::admit(sender, request) => result?,
                    _ = &mut *connection => return Err(anyhow!("HTTP/2 proxy transport closed")),
                };
                Ok(Tunnel::Http2 {
                    connection,
                    send,
                    recv,
                })
            }
        }
    }
}

impl Tunnel {
    pub(super) async fn relay(
        self,
        input: impl AsyncRead + Unpin,
        output: impl AsyncWrite + Unpin,
    ) -> Result<()> {
        match self {
            Self::WebSocket(socket) => websocket::relay(*socket, input, output).await,
            Self::Http3(tunnel) => {
                let (mut proxy, stream) = *tunnel;
                let forward = crate::bridge_h3_stream(input, output, stream);
                tokio::pin!(forward);
                tokio::select! {
                    result = &mut forward => result,
                    _ = proxy.connection.wait_idle() => forward.await,
                }
            }
            Self::Http2 {
                mut connection,
                send,
                recv,
            } => {
                let result = {
                    let forward = http2::bridge(input, output, send, recv);
                    tokio::pin!(forward);
                    tokio::select! {
                        result = &mut forward => result,
                        result = &mut *connection => {
                            result.map_err(|_| anyhow!("HTTP/2 proxy transport closed"))?;
                            return forward.await;
                        },
                    }
                };
                result?;
                connection
                    .await
                    .map_err(|_| anyhow!("HTTP/2 proxy transport closed"))
            }
        }
    }
}

#[cfg(test)]
#[path = "transport_tests.rs"]
pub(crate) mod tests;
