//! Native TCP over an authenticated HTTP/1.1 WebSocket. One binary message
//! carries bytes; an empty binary message half-closes that direction.
use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use anyhow::ensure;
use bytes::Bytes;
use futures::SinkExt;
use futures::StreamExt;
use http::Request;
use http::header::SEC_WEBSOCKET_PROTOCOL;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWrite;
use tokio::io::AsyncWriteExt;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::client_async_with_config;
use tokio_tungstenite::tungstenite::Error;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

use crate::SetupError;
use crate::tcp;
use crate::transport::Tunnel;

const PROTOCOL: &str = "portals-tcp-v1";
const CHUNK: usize = 64 * 1024;
pub(super) type Socket = WebSocketStream<tcp::Stream>;

pub(super) fn native(request: &Request<()>) -> bool {
    request
        .headers()
        .get("x-portals-auth-mode")
        .is_some_and(|v| v == "oauth")
}

pub(super) async fn admit(stream: tcp::Stream, request: Request<()>) -> Result<Tunnel> {
    ensure!(native(&request), "WebSocket requires native OAuth");
    let authority = request
        .uri()
        .authority()
        .context("missing gateway authority")?;
    let mut upgrade = format!("wss://{authority}/v1/tcp-tunnel").into_client_request()?;
    upgrade.headers_mut().extend(request.into_parts().0.headers);
    upgrade.headers_mut().insert(
        SEC_WEBSOCKET_PROTOCOL,
        http::HeaderValue::from_static(PROTOCOL),
    );
    let config = WebSocketConfig::default()
        .max_message_size(Some(CHUNK))
        .max_frame_size(Some(CHUNK));
    // Handshake on the already verified socket. Never follow redirects or
    // let the WebSocket library select a different proxy or trust store.
    match client_async_with_config(upgrade, stream, Some(config)).await {
        Ok((socket, _)) => Ok(Tunnel::WebSocket(Box::new(socket))),
        Err(Error::Http(response)) => Err(SetupError::UpgradeRejected(response.status()).into()),
        Err(_) => bail!("WebSocket handshake failed"),
    }
}

pub(super) async fn relay(
    socket: Socket,
    mut input: impl AsyncRead + Unpin,
    output: impl AsyncWrite + Unpin,
) -> Result<()> {
    let (mut tx, mut rx) = socket.split();
    let upload = async {
        let mut buf = vec![0; CHUNK];
        loop {
            let n = input.read(&mut buf).await?;
            tx.send(Message::Binary(Bytes::copy_from_slice(&buf[..n])))
                .await?;
            if n == 0 {
                return Ok::<(), anyhow::Error>(());
            }
        }
    };
    let download = async {
        let mut output = Some(output);
        while let Some(message) = rx.next().await {
            match message? {
                Message::Binary(data) if data.is_empty() => {
                    // Drop the writer to signal EOF on pipes. Keep servicing ping and
                    // close frames while the other direction finishes.
                    let mut writer = output.take().context("duplicate tunnel EOF")?;
                    writer.shutdown().await?;
                }
                Message::Binary(data) => {
                    let output = output.as_mut().context("tunnel data after EOF")?;
                    output.write_all(&data).await?;
                    output.flush().await?;
                }
                // Tungstenite queues the pong and flushes on the next read.
                Message::Ping(_) | Message::Pong(_) => {}
                Message::Close(frame)
                    if output.is_none()
                        && frame.as_ref().is_none_or(|f| f.code == CloseCode::Normal) =>
                {
                    return Ok(());
                }
                Message::Text(_) | Message::Frame(_) | Message::Close(_) => {
                    bail!("unexpected tunnel message")
                }
            }
        }
        bail!("tunnel closed without EOF")
    };
    {
        tokio::pin!(upload, download);
        tokio::select! {
            biased;
            result = &mut upload => { result?; download.await?; }
            result = &mut download => { result?; bail!("tunnel closed before upload EOF") }
        }
    }
    // Reading the peer's Close queued our reply.
    tx.flush().await?;
    Ok(())
}

#[cfg(test)]
#[path = "websocket_tests.rs"]
mod tests;
