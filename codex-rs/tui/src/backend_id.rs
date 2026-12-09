//! Logical backend identity, independent of a transport connection or native thread ID.
//! Reconnecting and auxiliary picker connections reuse the launch owner; a different
//! backend gets a fresh identity. These process-local IDs never appear on the wire.

use codex_protocol::ThreadId;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;

pub(crate) const FOREIGN_SESSION: &str =
    "This session belongs to a different backend. Open the session picker again.";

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

/// The return address of a widget callback. The allocation identifies its lifetime, even
/// before the server assigns a thread ID. Parking the widget updates the return address
/// of callbacks that are already in flight.
#[derive(Clone, Debug, Default)]
pub(crate) struct ThreadViewId {
    pub(crate) backend_id: Option<BackendId>,
    parked: Arc<Mutex<Option<ThreadKey>>>,
}

impl ThreadViewId {
    pub(crate) fn parked_key(&self) -> Option<ThreadKey> {
        *self.parked.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn set_parked_key(&self, key: Option<ThreadKey>) {
        *self.parked.lock().unwrap_or_else(PoisonError::into_inner) = key;
    }
}

impl PartialEq for ThreadViewId {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.parked, &other.parked)
    }
}

impl Eq for ThreadViewId {}

impl BackendId {
    pub(crate) fn thread(self, thread_id: ThreadId) -> ThreadKey {
        ThreadKey {
            backend_id: self,
            thread_id,
        }
    }
}
