//! Owns an in-flight classifier stream and its exclusive transport lease.
//! Normal completion reuses the lease. Dropped work delegates interruption and
//! bounded draining to the transport, which confirms whether the socket is reusable.
//! Cancellation before dispatch also returns the unused socket to the pool.
//! The lease bounds cleanup tasks with the same permits as active classifications.

use std::sync::Arc;
use std::time::Duration;

use super::ClassifierUsage;
use codex_api::ApiError;
use codex_api::ResponseEvent;
use codex_api::ResponseInterrupt;
use codex_api::ResponseStream;
use codex_extension_api::ExtensionMetrics;

use super::connection_pool::ConnectionLease;
use super::execution::record_token_usage;

pub(super) struct PendingResponse {
    response: Option<(ResponseStream, ConnectionLease)>,
    metrics: Option<Arc<dyn ExtensionMetrics>>,
    usage: Option<Arc<ClassifierUsage>>,
}

impl PendingResponse {
    pub(super) fn new(
        stream: ResponseStream,
        lease: ConnectionLease,
        metrics: Option<Arc<dyn ExtensionMetrics>>,
        usage: Option<Arc<ClassifierUsage>>,
    ) -> Self {
        Self {
            response: Some((stream, lease)),
            metrics,
            usage,
        }
    }

    pub(super) async fn next(&mut self) -> Option<Result<ResponseEvent, ApiError>> {
        let event = self.response.as_mut()?.0.rx_event.recv().await?;
        record_terminal_usage(self.metrics.as_deref(), self.usage.as_ref(), &event);
        Some(event)
    }

    pub(super) async fn reuse(mut self) {
        if let Some((_, lease)) = self.response.take() {
            lease.reuse().await;
        }
    }
}

impl Drop for PendingResponse {
    fn drop(&mut self) {
        let Some((mut stream, lease)) = self.response.take() else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        // Signal before cleanup is scheduled so the transport can skip undispatched work.
        // Completion may already be queued even if the interrupt receiver has closed.
        if let Some(interrupt) = stream.interrupt.take() {
            let _ = interrupt.send(ResponseInterrupt::Cancel {
                deadline: tokio::time::Instant::now() + Duration::from_secs(/*secs*/ 1),
            });
        } else {
            // HTTP has no interrupt handshake. Drain only events already buffered.
            stream.rx_event.close();
        }
        let metrics = self.metrics.take();
        let usage = self.usage.take();
        runtime.spawn(async move {
            while let Some(event) = stream.rx_event.recv().await {
                record_terminal_usage(metrics.as_deref(), usage.as_ref(), &event);
                if matches!(event, Ok(ResponseEvent::Completed { .. }) | Err(_)) {
                    break;
                }
            }
            // The transport retires failed streams before reporting an error. Clean EOF
            // also leaves an unused socket reusable when cancellation preceded dispatch.
            lease.reuse().await;
        });
    }
}

fn record_terminal_usage(
    metrics: Option<&dyn ExtensionMetrics>,
    recorder: Option<&Arc<ClassifierUsage>>,
    event: &Result<ResponseEvent, ApiError>,
) {
    let (response_id, usage) = match event {
        Ok(ResponseEvent::Completed {
            response_id,
            token_usage,
            ..
        }) => {
            record_token_usage(metrics, token_usage.as_ref());
            (Some(response_id), token_usage.as_ref())
        }
        Err(ApiError::ResponseIncomplete(incomplete)) => (
            incomplete.response_id.as_ref(),
            incomplete.token_usage.as_ref(),
        ),
        _ => return,
    };
    if let (Some(recorder), Some(response_id), Some(usage)) = (recorder, response_id, usage) {
        // Keep storage off the decision path. The classifier's receiver keeps
        // thread shutdown waiting until this write finishes.
        let classifier = Arc::clone(recorder);
        let response_id = response_id.clone();
        let usage = usage.clone();
        let attribution = codex_protocol::protocol::GuardianResponseAttribution {
            parent_turn_id: classifier.parent_turn_id.clone(),
            model: super::MODEL.to_owned(),
            incomplete_error: event.is_err(),
        };
        tokio::spawn(async move {
            classifier
                .thread
                .record_guardian_usage(attribution, response_id, usage)
                .await;
        });
    }
}
