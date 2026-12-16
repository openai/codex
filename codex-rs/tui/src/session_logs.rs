//! Persist only TUI events and spans, even when an embedded server shares the subscriber.
//! File I/O runs on a bounded worker so a stalled shared mount cannot block the UI.

use codex_state::log_db;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Weak;
use std::sync::mpsc;
use std::time::Duration;
use tracing::Subscriber;
use tracing_subscriber::Layer;
use tracing_subscriber::filter::filter_fn;
use tracing_subscriber::fmt::format::DefaultVisitor;
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::registry::LookupSpan;

mod files;
pub(crate) use files::LogSource;
pub(crate) use files::create_log_root;
pub(crate) use files::recent_logs;

pub(crate) fn start<S>(root: PathBuf) -> (impl Layer<S> + use<S>, LogGuard)
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    let (sender, receiver) = mpsc::sync_channel(256);
    let (done, finished) = mpsc::channel();
    let _ = std::thread::Builder::new()
        .name("tui-logs".into())
        .spawn(move || {
            let _ = files::run(&root, receiver);
            let _ = done.send(());
        });
    let sender = Arc::new(sender);
    let queue = Arc::downgrade(&sender);
    let targets = log_db::default_filter();
    let layer = tracing_subscriber::fmt::layer()
        .fmt_fields(file_fields)
        .with_writer(move || Queue(queue.clone()))
        .with_ansi(false)
        .with_target(false)
        .with_filter(filter_fn(move |meta| {
            // A custom target alone does not establish where the event originated.
            let is_tui = |path: &str| path == "codex_tui" || path.starts_with("codex_tui::");
            meta.module_path().is_some_and(is_tui)
                && is_tui(meta.target())
                && targets.would_enable(meta.target(), meta.level())
        }));
    let guard = LogGuard {
        sender: Some(sender),
        finished,
    };
    (layer, guard)
}

// tracing-subscriber keys span fields by formatter type. A distinct factory
// keeps span.record() from appending twice to the feedback layer's fields.
fn file_fields(writer: Writer<'_>) -> DefaultVisitor<'_> {
    DefaultVisitor::new(writer, /*is_empty*/ true)
}

struct Queue(Weak<mpsc::SyncSender<Vec<u8>>>);

impl io::Write for Queue {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() <= 64 * 1024
            && let Some(sender) = self.0.upgrade()
        {
            let _ = sender.try_send(bytes.to_vec());
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) struct LogGuard {
    sender: Option<Arc<mpsc::SyncSender<Vec<u8>>>>,
    finished: mpsc::Receiver<()>,
}

impl Drop for LogGuard {
    fn drop(&mut self) {
        // The global subscriber can outlive the TUI. Allow a bounded drain on exit.
        drop(self.sender.take());
        let _ = self.finished.recv_timeout(Duration::from_millis(200));
    }
}

#[cfg(test)]
#[path = "session_logs_tests.rs"]
mod tests;
