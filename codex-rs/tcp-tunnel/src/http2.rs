//! HTTP/2 CONNECT admission and byte relay with bounded buffering and independent half-close.
use std::future::Future;
use std::future::poll_fn;
use std::pin::Pin;
use std::task::Poll;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::ensure;
use bytes::Bytes;
use http::Request;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWrite;
use tokio::io::AsyncWriteExt;

use crate::MAX_FIELD_SECTION_SIZE;
use crate::SetupError;
use crate::tcp;

const COPY_BUFFER_SIZE: usize = 64 * 1024;

pub(super) type Sender = h2::client::SendRequest<Bytes>;
pub(super) type Connection = h2::client::Connection<tcp::Stream, Bytes>;

pub(super) async fn handshake(stream: tcp::Stream) -> Result<(Sender, Connection)> {
    ensure!(
        stream.get_ref().1.alpn_protocol() == Some(b"h2"),
        "proxy did not negotiate HTTP/2"
    );
    let (sender, mut connection) = h2::client::Builder::new()
        .max_header_list_size(MAX_FIELD_SECTION_SIZE as u32)
        .max_send_buffer_size(COPY_BUFFER_SIZE)
        .initial_max_send_streams(0)
        .enable_push(/*enabled*/ false)
        .handshake(stream)
        .await?;
    // A TLS peer advertising h2 is not usable until it sends SETTINGS
    // admitting a stream. Poll the connection without sending credentials.
    poll_fn(|cx| {
        if let Poll::Ready(result) = Pin::new(&mut connection).poll(cx) {
            return Poll::Ready(Err(result
                .err()
                .map(anyhow::Error::from)
                .unwrap_or_else(|| anyhow!("HTTP/2 proxy closed during setup"))));
        }
        if connection.max_concurrent_send_streams() > 0 {
            Poll::Ready(Ok(()))
        } else {
            Poll::Pending
        }
    })
    .await?;
    Ok((sender, connection))
}

pub(super) async fn admit(
    sender: Sender,
    request: Request<()>,
) -> Result<(h2::SendStream<Bytes>, h2::RecvStream)> {
    let mut sender = sender.ready().await.map_err(|_| stream_error())?;
    let (response, mut send) = sender
        .send_request(request, /*end_of_stream*/ false)
        .map_err(|_| stream_error())?;
    let response = response.await.map_err(|_| stream_error())?;
    if !response.status().is_success() {
        send.send_reset(h2::Reason::CANCEL);
        return Err(SetupError::connect_rejection(&response).into());
    }
    Ok((send, response.into_body()))
}

pub(super) async fn bridge(
    mut read: impl AsyncRead + Unpin,
    mut write: impl AsyncWrite + Unpin,
    mut send: h2::SendStream<Bytes>,
    mut recv: h2::RecvStream,
) -> Result<()> {
    let upload = async {
        let mut buffer = vec![0; COPY_BUFFER_SIZE];
        loop {
            let count = read.read(&mut buffer).await.context("reading local TCP")?;
            if count == 0 {
                send.send_data(Bytes::new(), /*end_of_stream*/ true)
                    .map_err(|_| stream_error())?;
                return Ok::<(), anyhow::Error>(());
            }
            let mut data = Bytes::copy_from_slice(&buffer[..count]);
            send.reserve_capacity(data.len());
            while !data.is_empty() {
                let capacity = poll_fn(|cx| send.poll_capacity(cx))
                    .await
                    .context("HTTP/2 send stream closed")?
                    .map_err(|_| stream_error())?;
                let count = capacity.min(data.len());
                send.send_data(data.split_to(count), /*end_of_stream*/ false)
                    .map_err(|_| stream_error())?;
            }
        }
    };
    let download = async {
        while let Some(data) = recv.data().await {
            let data = data.map_err(|_| stream_error())?;
            write.write_all(&data).await.context("writing local TCP")?;
            write.flush().await.context("flushing local TCP")?;
            recv.flow_control()
                .release_capacity(data.len())
                .map_err(|_| stream_error())?;
        }
        write.shutdown().await.context("half-closing local TCP")?;
        Ok::<(), anyhow::Error>(())
    };
    tokio::pin!(upload, download);
    tokio::select! {
        result = &mut upload => { result?; download.await }
        result = &mut download => { result?; Ok(()) }
    }
}

fn stream_error() -> anyhow::Error {
    // Peer-supplied GOAWAY debug text must not reach diagnostics.
    anyhow!("HTTP/2 CONNECT stream failed")
}

#[cfg(test)]
#[path = "http2_tests.rs"]
pub(super) mod tests;
