//! Serve each HTTP/2 CONNECT stream as an independent stdio connection.
//! Half-closing the request detaches the session. After response EOF,
//! the client can resume the session on a fresh stream.

use std::convert::Infallible;
use std::future::ready;

use axum::body::Body;
use hyper::Method;
use hyper::Request;
use hyper::Response;
use hyper::StatusCode;
use hyper::body::Incoming;
use hyper::server::conn::http2::Builder;
use hyper::service::service_fn;
use hyper_util::rt::TokioExecutor;
use hyper_util::rt::TokioIo;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::ConnectionProcessor;
use crate::connection::JsonRpcConnection;
use crate::telemetry::ConnectionTransport;

pub(super) async fn run(
    reader: impl AsyncRead + Unpin + Send + 'static,
    writer: impl AsyncWrite + Unpin + Send + 'static,
    processor: &ConnectionProcessor,
) -> Result<(), hyper::Error> {
    let tasks = TaskTracker::new();
    let physical_disconnect = CancellationToken::new();
    let service = service_fn(|mut request: Request<Incoming>| {
        let mut response = Response::new(Body::empty());
        if request.method() != Method::CONNECT || request.uri().host() != Some("rpc.local") {
            *response.status_mut() = StatusCode::BAD_REQUEST;
            return ready(Ok::<_, Infallible>(response));
        }
        let upgrade = hyper::upgrade::on(&mut request);
        let owner = processor.clone();
        let physical_disconnect = physical_disconnect.clone();
        tasks.spawn(async move {
            let Some(Ok(upgraded)) = physical_disconnect.run_until_cancelled(upgrade).await else {
                return;
            };
            let (reader, writer) = tokio::io::split(TokioIo::new(upgraded));
            let (connection, disconnected_tx) = JsonRpcConnection::from_stdio_with_disconnect(
                reader,
                writer,
                "stdio CONNECT".into(),
            );
            // On request EOF, run_connection detaches before it stops the stdio writer.
            let handler = owner.run_connection(connection, ConnectionTransport::Stdio);
            tokio::pin!(handler);
            tokio::select! {
                _ = &mut handler => {}
                _ = physical_disconnect.cancelled() => {
                    // A full input queue can prevent the reader from observing EOF.
                    let _ = disconnected_tx.send(true);
                    handler.await;
                }
            }
        });
        ready(Ok(response))
    });
    let outcome = Builder::new(TokioExecutor::new())
        .serve_connection(TokioIo::new(tokio::io::join(reader, writer)), service)
        .await;
    physical_disconnect.cancel();
    tasks.close();
    tasks.wait().await;
    outcome
}

#[cfg(test)]
#[path = "stdio_mux_tests.rs"]
mod tests;
