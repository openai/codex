#![cfg(test)]
//! Exercise fallback and the native wire protocol over real, verified TLS.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use bytes::Bytes;
use futures::SinkExt;
use futures::StreamExt;
use http::HeaderMap;
use http::HeaderValue;
use http::Request;
use http::Response;
use http::StatusCode;
use pretty_assertions::assert_eq;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite::accept_hdr_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server;

use crate::SetupError;
use crate::http2::tests::target;
use crate::http2::tests::tls_configs;
use crate::transport::Config;
use crate::transport::Mode;
use crate::transport::tests::reject_h3;
use crate::transport::tests::sockets;

fn oauth(address: std::net::SocketAddr) -> Result<Request<()>> {
    let mut headers = HeaderMap::new();
    headers.insert("x-portals-auth-mode", HeaderValue::from_static("oauth"));
    headers.insert(
        "x-portals-environment-id",
        HeaderValue::from_static("ccarenv_a"),
    );
    headers.insert("x-portals-port", HeaderValue::from_static("22"));
    target(address).request(headers, HeaderValue::from_static("Bearer fixture"))
}

async fn reject(tcp: &TcpListener, tls: &TlsAcceptor, server: &'static str) -> Result<()> {
    let stream = tls.accept(tcp.accept().await?.0).await?;
    assert_eq!(stream.get_ref().1.alpn_protocol(), Some(b"h2".as_slice()));
    let mut h2: h2::server::Connection<_, Bytes> = h2::server::handshake(stream).await?;
    let (req, mut response) = h2.accept().await.unwrap()?;
    assert_eq!(req.method(), http::Method::CONNECT);
    response.send_response(
        Response::builder()
            .status(403)
            .header("server", server)
            .body(())?,
        true,
    )?;
    let _ = h2.accept().await;
    Ok(())
}

#[tokio::test]
async fn blocked_h3_and_h2_fall_back_before_banner_and_preserve_half_close() -> Result<()> {
    timeout(Duration::from_secs(5), async {
        let (mut tls, client) = tls_configs()?;
        tls.alpn_protocols.push(b"http/1.1".to_vec());
        let (tcp, udp) = sockets().await?;
        let address = tcp.local_addr()?;
        let peer = tokio::spawn(async move {
            reject_h3(
                udp,
                tls.clone(),
                Response::builder()
                    .status(StatusCode::METHOD_NOT_ALLOWED)
                    .body(())?,
            )
            .await?;
            let accept = TlsAcceptor::from(Arc::new(tls));
            reject(&tcp, &accept, "Zscaler/6.2").await?;
            let stream = accept.accept(tcp.accept().await?.0).await?;
            assert_eq!(
                stream.get_ref().1.alpn_protocol(),
                Some(b"http/1.1".as_slice())
            );
            let mut ws = accept_hdr_async(
                stream,
                |req: &server::Request, mut res: server::Response| {
                    assert_eq!(req.uri().path(), "/v1/tcp-tunnel");
                    for (name, value) in oauth(address).unwrap().headers() {
                        assert_eq!(&req.headers()[name], value);
                    }
                    assert_eq!(req.headers()["sec-websocket-protocol"], "portals-tcp-v1");
                    res.headers_mut().insert(
                        "sec-websocket-protocol",
                        HeaderValue::from_static("portals-tcp-v1"),
                    );
                    Ok(res)
                },
            )
            .await?;
            ws.send(Message::Binary(Bytes::from_static(b"SSH-2.0-test\r\n")))
                .await?;
            ws.send(Message::Ping(Bytes::from_static(b"alive"))).await?;
            let mut data = Vec::new();
            let mut pong = false;
            while let Some(message) = ws.next().await {
                match message? {
                    Message::Binary(d) if d.is_empty() => break,
                    Message::Binary(d) => data.extend_from_slice(&d),
                    Message::Pong(d) => pong = d == b"alive"[..],
                    _ => anyhow::bail!("unexpected frame"),
                }
            }
            assert!(pong);
            assert_eq!(
                data,
                (0..=255).cycle().take(256 * 1024).collect::<Vec<u8>>()
            );
            ws.send(Message::Binary(Bytes::from_static(b"after-fin")))
                .await?;
            ws.send(Message::Binary(Bytes::new())).await?;
            ws.close(None).await?;
            Ok::<_, anyhow::Error>(())
        });
        let tunnel = Config::new(client)?
            .open(&target(address), async { oauth(address) }, Mode::Auto)
            .await?;
        let (mut local, other) = tokio::io::duplex(4096);
        let (rx, tx) = tokio::io::split(other);
        let relay = tokio::spawn(tunnel.relay(rx, tx));
        let mut banner = [0; 14];
        local.read_exact(&mut banner).await?;
        assert_eq!(&banner, b"SSH-2.0-test\r\n");
        local
            .write_all(&(0..=255).cycle().take(256 * 1024).collect::<Vec<u8>>())
            .await?;
        local.shutdown().await?;
        let mut tail = Vec::new();
        local.read_to_end(&mut tail).await?;
        assert_eq!(tail, b"after-fin");
        relay.await??;
        peer.await??;
        Ok::<_, anyhow::Error>(())
    })
    .await?
}

#[tokio::test]
async fn backend_eof_still_allows_upload() -> Result<()> {
    timeout(Duration::from_secs(5), async {
        let (mut tls, client) = tls_configs()?;
        tls.alpn_protocols = vec![b"http/1.1".to_vec()];
        let tcp = TcpListener::bind("127.0.0.1:0").await?;
        let address = tcp.local_addr()?;
        let (pong_sent, pong_received) = tokio::sync::oneshot::channel();
        let peer = tokio::spawn(async move {
            let stream = TlsAcceptor::from(Arc::new(tls))
                .accept(tcp.accept().await?.0)
                .await?;
            let mut ws =
                accept_hdr_async(stream, |_: &server::Request, mut res: server::Response| {
                    res.headers_mut().insert(
                        "sec-websocket-protocol",
                        HeaderValue::from_static("portals-tcp-v1"),
                    );
                    Ok(res)
                })
                .await?;
            ws.send(Message::Binary(Bytes::new())).await?;
            ws.send(Message::Ping(Bytes::from_static(b"alive"))).await?;
            assert_eq!(
                ws.next().await.unwrap()?,
                Message::Pong(Bytes::from_static(b"alive"))
            );
            pong_sent.send(()).unwrap();
            let mut received = Vec::new();
            loop {
                match ws.next().await.unwrap()? {
                    Message::Binary(data) if data.is_empty() => break,
                    Message::Binary(data) => received.extend_from_slice(&data),
                    _ => anyhow::bail!("unexpected frame"),
                }
            }
            ws.close(None).await?;
            assert!(matches!(ws.next().await, Some(Ok(Message::Close(_)))));
            Ok::<_, anyhow::Error>(received)
        });
        let tunnel = Config::new(client)?
            .open(&target(address), async { oauth(address) }, Mode::Websocket)
            .await?;
        let (mut local, other) = tokio::io::duplex(4096);
        let (rx, tx) = tokio::io::split(other);
        let relay = tokio::spawn(tunnel.relay(rx, tx));
        assert_eq!(local.read(&mut [0]).await?, 0);
        pong_received.await?;
        let payload = (0..=255).cycle().take(256 * 1024).collect::<Vec<u8>>();
        local.write_all(&payload).await?;
        local.shutdown().await?;
        assert_eq!(peer.await??, payload);
        relay.await??;
        Ok::<_, anyhow::Error>(())
    })
    .await?
}

#[tokio::test]
async fn gateway_forbidden_does_not_retry() -> Result<()> {
    let (mut tls, client) = tls_configs()?;
    tls.alpn_protocols.push(b"http/1.1".to_vec());
    let accept = TlsAcceptor::from(Arc::new(tls));
    let tcp = TcpListener::bind("127.0.0.1:0").await?;
    let address = tcp.local_addr()?;
    let peer = tokio::spawn(async move {
        reject(&tcp, &accept, "envoy").await?;
        assert!(
            timeout(Duration::from_millis(100), tcp.accept())
                .await
                .is_err()
        );
        Ok::<_, anyhow::Error>(())
    });
    let err = Config::new(client)?
        .open(&target(address), async { oauth(address) }, Mode::Auto)
        .await
        .err()
        .unwrap();
    assert!(matches!(
        err.downcast_ref::<SetupError>(),
        Some(SetupError::Rejected(StatusCode::FORBIDDEN))
    ));
    peer.await??;
    Ok(())
}

#[tokio::test]
async fn forced_websocket_verifies_tls_before_reading_credentials() -> Result<()> {
    let (mut untrusted, _) = tls_configs()?;
    let (_, client) = tls_configs()?;
    untrusted.alpn_protocols = vec![b"http/1.1".to_vec()];
    let tcp = TcpListener::bind("127.0.0.1:0").await?;
    let address = tcp.local_addr()?;
    let peer = tokio::spawn(async move {
        let socket = tcp.accept().await.unwrap().0;
        assert!(
            TlsAcceptor::from(Arc::new(untrusted))
                .accept(socket)
                .await
                .is_err()
        );
    });
    let result = Config::new(client)?
        .open(
            &target(address),
            async { panic!("credential read before certificate validation") },
            Mode::Websocket,
        )
        .await;
    assert!(result.is_err());
    peer.await?;
    Ok(())
}

#[tokio::test]
async fn http1_only_upgrade_does_not_follow_redirects() -> Result<()> {
    let (mut tls, client) = tls_configs()?;
    tls.alpn_protocols = vec![b"http/1.1".to_vec()];
    let tcp = TcpListener::bind("127.0.0.1:0").await?;
    let address = tcp.local_addr()?;
    let peer = tokio::spawn(async move {
        let mut stream = TlsAcceptor::from(Arc::new(tls))
            .accept(tcp.accept().await?.0)
            .await?;
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(stream.read_u8().await?);
        }
        assert!(head.starts_with(b"GET /v1/tcp-tunnel HTTP/1.1\r\n"));
        stream.write_all(format!("HTTP/1.1 302 Found\r\nLocation: wss://{address}/redirect\r\nContent-Length: 0\r\n\r\n").as_bytes()).await?;
        assert!(
            timeout(Duration::from_millis(100), tcp.accept())
                .await
                .is_err()
        );
        Ok::<_, anyhow::Error>(())
    });
    let error = timeout(
        Duration::from_secs(4),
        Config::new(client)?.open(&target(address), async { oauth(address) }, Mode::Auto),
    )
    .await?
    .err()
    .unwrap();
    assert!(matches!(
        error.downcast_ref::<SetupError>(),
        Some(SetupError::UpgradeRejected(StatusCode::FOUND))
    ));
    peer.await??;
    Ok(())
}
