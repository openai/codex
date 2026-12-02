//! Dial the verified gateway, respecting the system proxy and racing direct addresses through protocol readiness.
use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::ensure;
use hyper_util::client::legacy::connect::proxy::Tunnel;
use hyper_util::client::proxy::matcher::Intercept;
use hyper_util::client::proxy::matcher::Matcher;
use hyper_util::rt::TokioIo;
use rustls::pki_types::ServerName;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tower_service::Service;

use crate::ProxyTarget;
use crate::transport::Connection;
use crate::transport::Mode;

/// A direct TCP socket or a stream through the configured HTTPS proxy.
pub(super) trait GatewayIo: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> GatewayIo for T {}
pub(super) type Stream = tokio_rustls::client::TlsStream<Box<dyn GatewayIo>>;

pub(super) fn system_proxy(target: &ProxyTarget) -> Result<Option<(http::Uri, Intercept)>> {
    let uri = gateway_uri(target)?;
    Ok(Matcher::from_system()
        .intercept(&uri)
        .map(|proxy| (uri, proxy)))
}

pub(super) async fn connect(
    target: &ProxyTarget,
    tls: &rustls::ClientConfig,
    proxy: Option<(http::Uri, Intercept)>,
    mode: Mode,
) -> Result<Connection> {
    let mut tls = tls.clone();
    tls.alpn_protocols = match mode {
        Mode::Auto => vec![b"h2".to_vec(), b"http/1.1".to_vec()],
        Mode::Connect => vec![b"h2".to_vec()],
        Mode::Websocket => vec![b"http/1.1".to_vec()],
    };
    let tls = Arc::new(tls);
    if let Some((uri, proxy)) = proxy {
        return Connection::ready(connect_through_proxy(target, tls, uri, proxy).await?, mode)
            .await;
    }
    let addresses: Vec<_> = tokio::net::lookup_host((target.host.as_str(), target.port))
        .await?
        .collect();
    connect_addresses(target, tls, &addresses, mode).await
}

pub(super) async fn connect_addresses(
    target: &ProxyTarget,
    tls: Arc<rustls::ClientConfig>,
    addresses: &[SocketAddr],
    mode: Mode,
) -> Result<Connection> {
    let name = ServerName::try_from(target.host.clone())
        .map_err(|_| anyhow!("invalid proxy TLS server name"))?;
    let connector = TlsConnector::from(tls);
    let mut attempts = tokio::task::JoinSet::new();
    for &address in addresses {
        let connector = connector.clone();
        let name = name.clone();
        attempts.spawn(async move {
            let socket = TcpStream::connect(address).await?;
            socket.set_nodelay(/*nodelay*/ true)?;
            let socket: Box<dyn GatewayIo> = Box::new(socket);
            let stream = connector.connect(name, socket).await?;
            Connection::ready(stream, mode).await
        });
    }
    let mut invalid_certificate = false;
    while let Some(result) = attempts.join_next().await {
        match result {
            Ok(Ok(connection)) => return Ok(connection),
            Ok(Err(error)) => {
                invalid_certificate |= error.chain().any(|cause| {
                    matches!(
                        cause.downcast_ref::<rustls::Error>(),
                        Some(rustls::Error::InvalidCertificate(_))
                    )
                });
            }
            _ => {}
        }
    }
    if invalid_certificate {
        return Err(anyhow!("proxy certificate verification failed"));
    }
    Err(anyhow!("proxy connection failed"))
}

pub(super) fn gateway_uri(target: &ProxyTarget) -> Result<http::Uri> {
    let host = if target.host.contains(':') {
        format!("[{}]", target.host)
    } else {
        target.host.clone()
    };
    Ok(format!("https://{host}:{}/", target.port).parse()?)
}

async fn connect_through_proxy(
    target: &ProxyTarget,
    tls: Arc<rustls::ClientConfig>,
    uri: http::Uri,
    proxy: Intercept,
) -> Result<Stream> {
    ensure!(
        matches!(proxy.uri().scheme_str(), Some("http" | "https")),
        "unsupported HTTPS proxy scheme"
    );
    let mut proxy_tls = (*tls).clone();
    proxy_tls.alpn_protocols.clear();
    let connector = hyper_rustls::HttpsConnectorBuilder::new()
        .with_tls_config(proxy_tls)
        .https_or_http()
        .enable_http1()
        .build();
    let mut tunnel = Tunnel::new(proxy.uri().clone(), connector);
    if let Some(auth) = proxy.basic_auth() {
        tunnel = tunnel.with_auth(auth.clone());
    }
    let socket = TokioIo::new(tunnel.call(uri).await?);
    let name = ServerName::try_from(target.host.clone())
        .map_err(|_| anyhow!("invalid proxy TLS server name"))?;
    let socket: Box<dyn GatewayIo> = Box::new(socket);
    Ok(TlsConnector::from(tls).connect(name, socket).await?)
}
