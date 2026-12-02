//! Controls archive verification telemetry during a standalone remote install.

use codex_otel::OtelProvider;
use std::time::Duration;
use tracing::Dispatch;
use tracing::instrument::WithSubscriber;

use crate::archive_verification::ARCHIVE_VERIFICATION_EVENT;

pub async fn with_archive_verification_telemetry<F: Future>(
    install: F,
    telemetry: impl FnOnce(&'static str) -> Option<(OtelProvider, Option<Dispatch>)>,
) -> F::Output {
    let Some((provider, dispatch)) = telemetry(ARCHIVE_VERIFICATION_EVENT) else {
        return install.await;
    };
    let result = if let Some(dispatch) = dispatch {
        install.with_subscriber(dispatch).await
    } else {
        install.await
    };
    let _ = provider
        .shutdown_with_timeout(Duration::from_secs(/*secs*/ 2))
        .await;
    result
}
