//! Shadow worker failures and logical board size. Count each stored copy of
//! serialized evidence, excluding SQLite metadata, indexes and search text.
use std::borrow::Cow;
use std::collections::BTreeSet;
use std::fmt;
use std::num::NonZeroU32;
use std::sync::Arc;

use crate::housekeeper::BatchInterruption;
use codex_api::ApiError;
use codex_api::TransportError;
use codex_extension_api::ExtensionMetrics;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrKind;

const DEFAULT_BOARD_LIMIT_MIB: u32 = 32;

pub(super) struct ShadowMetrics(pub(super) Arc<dyn ExtensionMetrics>);

impl ShadowMetrics {
    pub(super) fn stopped(&self, stage: &'static str, error: &anyhow::Error) {
        let (stage, reason) = if error.is::<PayloadLimit>() {
            ("payload_limit", Cow::Borrowed("payload_limit"))
        } else {
            (stage, failure_reason(error))
        };
        self.0.counter(
            "codex.guardian_v3.shadow.worker_failure",
            /*inc*/ 1,
            &[("stage", stage), ("reason", &reason)],
        );
    }
}

// Provider errors may quote evidence. Use only error kinds and numeric HTTP statuses.
fn failure_reason(error: &anyhow::Error) -> Cow<'static, str> {
    if let Some(interruption) = error.downcast_ref::<BatchInterruption>() {
        return Cow::Borrowed(match interruption {
            BatchInterruption::Timeout => "batch_timeout",
            BatchInterruption::Cancelled => "cancelled",
        });
    }
    if let Some(error) = error.downcast_ref::<CodexErr>() {
        return Cow::Borrowed(CodexErrKind::from(error).into());
    }
    if let Some(error) = error.downcast_ref::<serde_json::Error>() {
        // The bounded JSON writer reports WriteZero when it reaches its byte limit.
        return Cow::Borrowed(match error.io_error_kind() {
            Some(std::io::ErrorKind::WriteZero) => "size_limit",
            _ => "json",
        });
    }
    let Some(api_error) = error.downcast_ref::<ApiError>() else {
        return Cow::Borrowed("other");
    };
    Cow::Borrowed(match api_error {
        ApiError::ContextWindowExceeded => "context_window_exceeded",
        ApiError::Transport(TransportError::Timeout) => "transport_timeout",
        ApiError::Transport(TransportError::Http { status, .. }) | ApiError::Api { status, .. } => {
            return Cow::Owned(format!("http_{}", status.as_u16()));
        }
        ApiError::Transport(TransportError::Connection(_) | TransportError::Network(_)) => {
            "network_error"
        }
        ApiError::Transport(_) => "transport_error",
        ApiError::RateLimitExceeded { .. } | ApiError::RateLimit(_) => "rate_limit",
        ApiError::Stream(_) => "stream_error",
        ApiError::ServerOverloaded { .. } => "server_overloaded",
        _ => "api_error",
    })
}

#[derive(Debug)]
pub(super) struct PayloadLimit;

impl fmt::Display for PayloadLimit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Guardian shadow board payload limit exceeded")
    }
}

impl std::error::Error for PayloadLimit {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct BoardSize {
    channels: usize,
    posts: usize,
    payload_bytes: u64,
    limit_bytes: u64,
}

impl BoardSize {
    pub(super) fn new(limit_mib: Option<NonZeroU32>) -> Self {
        Self {
            channels: 0,
            posts: 0,
            payload_bytes: 0,
            limit_bytes: u64::from(limit_mib.map_or(DEFAULT_BOARD_LIMIT_MIB, NonZeroU32::get))
                * 1024
                * 1024,
        }
    }

    pub(super) fn check_capacity(&self, bytes: u64) -> Result<(), PayloadLimit> {
        if bytes > self.limit_bytes - self.payload_bytes {
            return Err(PayloadLimit);
        }
        Ok(())
    }

    // Preflight the entire validated batch before creating channels or appending posts.
    // The sampler can select fewer sources than were serialized.
    pub(super) fn with_batch(
        mut self,
        channels: usize,
        routes: &[Vec<String>],
        texts: &[String],
    ) -> Result<Self, PayloadLimit> {
        self.channels = channels;
        for (destinations, text) in routes.iter().zip(texts) {
            let copies = destinations.iter().collect::<BTreeSet<_>>().len();
            let bytes = (text.len() as u64).saturating_mul(copies as u64);
            self.check_capacity(bytes)?;
            self.payload_bytes += bytes;
            self.posts += copies;
        }
        Ok(self)
    }

    pub(super) fn record(&self, metrics: &ShadowMetrics) {
        let counts = &[
            1., 2., 5., 10., 20., 50., 100., 200., 500., 1000., 5000., 10000.,
        ];
        metrics.0.histogram_with_boundaries(
            "codex.guardian_v3.shadow.board.channels",
            self.channels as i64,
            counts,
            &[],
        );
        metrics.0.histogram_with_boundaries(
            "codex.guardian_v3.shadow.board.posts",
            self.posts as i64,
            counts,
            &[],
        );
        metrics.0.histogram_with_boundaries(
            "codex.guardian_v3.shadow.board.payload_bytes",
            self.payload_bytes as i64,
            &[
                1024., 4096., 16384., 65536., 262144., 1048576., 4194304., 8388608., 16777216.,
                33554432.,
            ],
            &[],
        );
    }
}

#[cfg(test)]
#[path = "shadow_metrics_tests.rs"]
mod tests;
