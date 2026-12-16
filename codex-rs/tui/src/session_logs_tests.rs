#![cfg(test)]

use super::*;
use codex_feedback::CodexFeedback;
use pretty_assertions::assert_eq;
use tracing_subscriber::layer::SubscriberExt;

#[test]
fn memory_and_file_logs_filter_events_and_spans_independently() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let feedback = CodexFeedback::new();
    let (files, mut guard) = start(root.path().to_owned());
    let subscriber = tracing_subscriber::registry()
        .with(feedback.logger_layer())
        .with(files);
    tracing::subscriber::with_default(subscriber, || {
        tracing::debug!(target: "codex_tui::streaming::controller", "shared");
        tracing::trace!(target: "codex_tui::markdown_stream", "raw response");
        tracing::debug!(target: "codex_tui::chatwidget::protocol_requests", "raw diff");
        tracing::warn!(target: "codex_mcp::rmcp_client", "server error");
        tracing::warn!(target: "codex_tui_other", "unrelated crate");
        let server = tracing::info_span!(target: "codex_core", "server", body = "provider body");
        let _server = server.enter();
        let span = tracing::trace_span!(target: "codex_tui::streaming::controller", "private", data = "hidden");
        let _entered = span.enter();
        let shared = tracing::info_span!("request", client = tracing::field::Empty);
        shared.record("client", "test-client");
        shared.in_scope(|| tracing::info!("child event"));
    });
    // Wait for the actual drain instead of the production shutdown deadline.
    drop(guard.sender.take());
    guard.finished.recv().unwrap();
    let memory = feedback
        .snapshot(/*session_id*/ None)
        .log_attachment(/*logs_override*/ None);
    let memory = String::from_utf8(memory.buffer).unwrap();
    let file = root.path().join("tui").read_dir()?.next().unwrap()?;
    let disk = std::fs::read_to_string(file.path())?;
    for log in [&memory, &disk] {
        assert_eq!(log.matches("test-client").count(), 1);
        assert!(log.contains("shared"), "{log}");
        assert!(log.contains("raw response"), "{log}");
        assert!(log.contains("raw diff"), "{log}");
        assert!(log.contains("child event"), "{log}");
    }
    for private in ["server error", "unrelated crate", "provider body", "hidden"] {
        assert!(memory.contains(private), "{memory}");
        assert!(!disk.contains(private), "{disk}");
    }
    Ok(())
}
