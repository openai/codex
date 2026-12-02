//! Logical backend identity, independent of a transport connection or native thread ID.
//! Reconnecting and auxiliary picker connections reuse the launch owner; a different
//! backend gets a fresh identity. These process-local IDs never appear on the wire.

use codex_protocol::ThreadId;
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) struct BackendId(uuid::Uuid);

impl Default for BackendId {
    fn default() -> Self {
        Self::new()
    }
}

impl BackendId {
    pub(crate) fn new() -> Self {
        Self(uuid::Uuid::new_v4())
    }
}

/// An address in the TUI. Only the native thread ID goes to the server.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct ThreadKey {
    pub(crate) backend_id: BackendId,
    pub(crate) thread_id: ThreadId,
}

impl BackendId {
    pub(crate) fn thread(self, thread_id: ThreadId) -> ThreadKey {
        ThreadKey {
            backend_id: self,
            thread_id,
        }
    }
}
