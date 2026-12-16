//! Storage for one embedded launch, shared across sequential server connections.

use super::InProcessClientHandle;
use super::InProcessStartArgs;
use super::LocalStateDbStartupError;
use super::LogDbLayer;
use super::StateDbHandle;
use codex_core::config::Config;
use codex_feedback::CodexFeedback;
use codex_state::log_db;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use tracing::Subscriber;
use tracing_subscriber::Layer;
use tracing_subscriber::filter::FilterExt;
use tracing_subscriber::filter::filter_fn;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::reload;

/// A single embedded host can install the log layer before it knows whether
/// it will connect to a daemon or need to start a local server.
/// Keep the owner and its reconnects on one Tokio runtime. Dropping that
/// runtime stops the writer, so a new runtime needs a new owner.
#[derive(Default)]
pub struct EmbeddedStorage {
    log_destination: Option<(PathBuf, PathBuf)>,
    current: Option<Store>,
    set_writer: Option<Box<dyn Fn(Option<LogDbLayer>) + Send + Sync>>,
}

#[derive(Clone)]
struct Store {
    state: StateDbHandle,
    writer: Option<LogDbLayer>,
}

impl EmbeddedStorage {
    /// Install this layer only in a process dedicated to this embedded host.
    pub fn with_log_layer<S>() -> (Self, impl Layer<S>)
    where
        S: Subscriber + for<'a> LookupSpan<'a> + 'static,
    {
        let (layer, handle) = reload::Layer::new(None::<LogDbLayer>);
        let active = handle.clone();
        let storage = Self {
            log_destination: None,
            current: None,
            set_writer: Some(Box::new(move |writer| {
                let _ = handle.reload(writer);
            })),
        };
        // Reloading the writer also refreshes cached callsite interest. A remote
        // launch should not enable server tracing while this layer is empty.
        let filter = log_db::default_filter().and(filter_fn(move |meta| {
            !meta.target().starts_with("codex_tui")
                && !meta
                    .module_path()
                    .is_some_and(|path| path.starts_with("codex_tui"))
                && active.with_current(Option::is_some).unwrap_or(false)
        }));
        (storage, layer.with_filter(filter))
    }

    /// Initialize lazily on the first embedded connection. A reconnect to the
    /// same store reuses both the state runtime and its feedback flush handle.
    pub async fn start(
        &mut self,
        mut args: InProcessStartArgs,
    ) -> io::Result<InProcessClientHandle> {
        if args.state_db.is_some() || args.log_db.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "embedded server already has storage",
            ));
        }
        let (store, recovery) = self.open(&args.config, &args.feedback).await?;
        args.state_db = Some(store.state);
        args.log_db = store.writer;
        if let Some(notice) = &recovery {
            args.config_warnings.push(notice.config_warning());
        }
        let client = Box::pin(super::start(args)).await;
        match (client, recovery) {
            (Err(err), Some(notice)) => Err(io::Error::new(
                err.kind(),
                format!("{err}\n{}", notice.details),
            )),
            (result, _) => result,
        }
    }

    async fn open(
        &mut self,
        config: &Config,
        feedback: &CodexFeedback,
    ) -> io::Result<(Store, Option<crate::SqliteRecoveryNotice>)> {
        let sqlite = config.sqlite_config();
        if let Some(active) = &self.current
            && active.state.sqlite() == sqlite
        {
            return Ok((active.clone(), None));
        }

        // Detached tasks may still emit unscoped events for the old store.
        // Never route those events into another database.
        self.current = None;
        let paths = (sqlite.state_db_path(), sqlite.logs_db_path());
        if let Some(previous) = &self.log_destination
            && let Some(set_writer) = &self.set_writer
        {
            set_writer(None);
            if previous != &paths {
                self.set_writer = None;
                tracing::warn!("SQLite diagnostics suspended after embedded storage changed");
            }
        }
        let storage = Box::pin(crate::init_sqlite_state_db_with_fresh_start_on_corruption(
            config,
        ))
        .await
        .map_err(|err| {
            let path = codex_state::runtime_db_path_for_corruption_error(&err)
                .unwrap_or_else(|| sqlite.state_db_path());
            io::Error::other(LocalStateDbStartupError::new(path, err))
        })?;
        let state = storage.state_db;
        if let Some(error) = state.diagnostic_logs_error() {
            tracing::warn!(
                event.name = "diagnostic_database_unavailable",
                error,
                "diagnostic database unavailable"
            );
        }
        let writer = self.set_writer.as_ref().map(|set_writer| {
            self.log_destination = Some(paths);
            let writer = log_db::start(state.clone(), Arc::new(feedback.clone()));
            set_writer(Some(writer.clone()));
            writer
        });
        let store = Store { state, writer };
        self.current = Some(store.clone());
        Ok((store, storage.recovery_notice))
    }
}

impl Drop for EmbeddedStorage {
    fn drop(&mut self) {
        if let Some(set_writer) = &self.set_writer {
            set_writer(None);
        }
    }
}

#[cfg(test)]
#[path = "in_process_storage_tests.rs"]
mod tests;
