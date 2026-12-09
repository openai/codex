use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use anyhow::anyhow;
use chrono::DateTime;
use chrono::Utc;
use codex_features::CurrentTimeSource;
use codex_protocol::ThreadId;

use crate::config::CurrentTimeReminderConfig;

pub type SleepFuture<'a> = Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;

/// Identifies the tool invocation waiting on the provider's clock.
pub struct SleepRequest {
    pub thread_id: ThreadId,
    pub turn_id: String,
    pub call_id: String,
    pub duration: Duration,
}

/// Host integration boundary for reading and waiting on the current time.
pub trait TimeProvider: Send + Sync {
    /// Reads the clock without yielding or calling back into the session.
    fn current_time(&self, thread_id: ThreadId) -> Result<DateTime<Utc>>;

    /// Waits for the given duration on this provider's clock.
    ///
    /// Dropping the returned future cancels the wait.
    fn sleep(&self, request: SleepRequest) -> SleepFuture<'_>;
}

pub(crate) struct SystemTimeProvider;

impl TimeProvider for SystemTimeProvider {
    fn current_time(&self, _thread_id: ThreadId) -> Result<DateTime<Utc>> {
        Ok(Utc::now())
    }

    fn sleep(&self, request: SleepRequest) -> SleepFuture<'_> {
        Box::pin(async move {
            tokio::time::sleep(request.duration).await;
            Ok(())
        })
    }
}

pub(crate) fn resolve_time_provider(
    config: Option<&CurrentTimeReminderConfig>,
    external_provider: Option<Arc<dyn TimeProvider>>,
) -> Result<Arc<dyn TimeProvider>> {
    match config.map(|config| config.clock_source).unwrap_or_default() {
        CurrentTimeSource::System => Ok(Arc::new(SystemTimeProvider)),
        CurrentTimeSource::External => external_provider.ok_or_else(|| {
            anyhow!(
                "features.current_time_reminder.clock_source is external, but no external current-time provider is available"
            )
        }),
    }
}

#[cfg(test)]
#[path = "current_time_tests.rs"]
mod tests;
