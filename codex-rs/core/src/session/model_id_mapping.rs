//! Shares model-facing ID mappings within a session and seeds independent forks.

use std::sync::Arc;

use crate::agent::control::LocalAgentRuntime;
use anyhow::Context;
use codex_protocol::SessionId;
use codex_protocol::protocol::SessionMeta;
use codex_state::MemoryModelIdStore;
use codex_state::SessionModelIdMapping;
use codex_state::SessionModelIdStore;
use codex_thread_store::ThreadStore;

pub(super) async fn for_session(
    session_id: SessionId,
    source: Option<&SessionMeta>,
    runtime: &LocalAgentRuntime,
    thread_store: &dyn ThreadStore,
    ephemeral: bool,
) -> anyhow::Result<Arc<SessionModelIdMapping>> {
    // Any loaded worker can keep an ephemeral session's assignments alive after
    // its root unloads. Hosted resumes may know only the session ID.
    if let Ok(manager) = runtime.upgrade() {
        let threads = manager.threads.read().await;
        for thread in threads.values() {
            let mapping = &thread.session.services.model_id_mapping;
            if mapping.session_id() == session_id {
                return Ok(Arc::clone(mapping));
            }
        }
    }
    let mapping = SessionModelIdMapping::new(session_id, store(thread_store, ephemeral));
    let short_environment_ids = match source {
        Some(meta) => meta.short_environment_ids || mapping.has_stored_environment_ids().await?,
        // New roots stay on registered IDs until all model-facing surfaces support aliases.
        None => false,
    };
    let mapping = if short_environment_ids {
        mapping.with_short_environment_ids()
    } else {
        mapping
    };
    Ok(Arc::new(mapping))
}

pub(super) fn store(
    thread_store: &dyn ThreadStore,
    ephemeral: bool,
) -> anyhow::Result<Arc<dyn SessionModelIdStore>> {
    if ephemeral {
        Ok(Arc::new(MemoryModelIdStore::default()))
    } else {
        thread_store
            .model_ids()
            .context("thread store could not provide session model IDs")
    }
}
