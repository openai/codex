//! In-process exclusion for remote bundle writers. Each server owns its gate.

use super::PluginStoreError;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;

pub struct RemoteCacheGate {
    home: PathBuf,
    permit: Arc<Semaphore>,
}

/// The calling operation and its blocking writes share one permit.
#[derive(Clone)]
pub struct RemoteCacheWriter(Arc<WriterPermit>);

struct WriterPermit {
    gate: Arc<RemoteCacheGate>,
    _permit: OwnedSemaphorePermit,
}

impl RemoteCacheWriter {
    pub fn codex_home(&self) -> &Path {
        &self.0.gate.home
    }

    /// Keep the gate and permit alive if the caller drops the join handle.
    pub fn spawn_blocking<T: Send + 'static>(
        &self,
        write: impl FnOnce(PathBuf) -> T + Send + 'static,
    ) -> tokio::task::JoinHandle<T> {
        let writer = self.clone();
        tokio::task::spawn_blocking(move || write(writer.codex_home().to_owned()))
    }
}

impl RemoteCacheGate {
    pub fn new(home: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            home,
            permit: Arc::new(Semaphore::new(/*permits*/ 1)),
        })
    }

    /// Background sync skips a busy cache without queuing another inventory fetch.
    pub fn try_acquire(self: &Arc<Self>) -> Result<Option<RemoteCacheWriter>, PluginStoreError> {
        match Arc::clone(&self.permit).try_acquire_owned() {
            Ok(permit) => Ok(Some(self.writer(permit))),
            Err(tokio::sync::TryAcquireError::NoPermits) => Ok(None),
            Err(tokio::sync::TryAcquireError::Closed) => Err(PluginStoreError::Invalid(
                "plugin writer gate closed".into(),
            )),
        }
    }

    pub async fn acquire(self: &Arc<Self>) -> Result<RemoteCacheWriter, PluginStoreError> {
        let permit = Arc::clone(&self.permit)
            .acquire_owned()
            .await
            .map_err(|_| PluginStoreError::Invalid("plugin writer gate closed".into()))?;
        Ok(self.writer(permit))
    }

    fn writer(self: &Arc<Self>, permit: OwnedSemaphorePermit) -> RemoteCacheWriter {
        RemoteCacheWriter(Arc::new(WriterPermit {
            gate: Arc::clone(self),
            _permit: permit,
        }))
    }
}
