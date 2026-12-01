//! Tracks thread ownership, backend identity, and live request handles.
//! Disconnecting a backend drops its handle, not the identity used to label its threads.

use crate::app_server_session::AppServerSession;
use crate::app_server_session::AppServerStartedThread;
use crate::backend_id::BackendId;
use codex_app_server_client::AppServerRequestHandle;
use codex_protocol::ThreadId;
use codex_utils_path_uri::PathConvention;
use codex_utils_path_uri::Platform;
use std::collections::HashMap;
use std::collections::HashSet;

#[derive(Default)]
pub(super) struct BackendRegistry {
    owners: HashMap<ThreadId, BackendId>,
    cloud_backends: HashSet<BackendId>,
    connections: HashMap<BackendId, AppServerRequestHandle>,
}

impl BackendRegistry {
    pub(super) fn new(cloud_backends: HashSet<BackendId>) -> Self {
        Self {
            cloud_backends,
            ..Self::default()
        }
    }

    pub(super) fn thread_label_style(
        &self,
        owner: BackendId,
    ) -> crate::thread_label::ThreadLabelStyle {
        crate::thread_label::ThreadLabelStyle::from_is_cloud(self.cloud_backends.contains(&owner))
    }

    pub(super) fn owner(&self, thread: ThreadId) -> Option<BackendId> {
        self.owners.get(&thread).copied()
    }

    pub(super) fn register_started(
        &mut self,
        owner: BackendId,
        started: &AppServerStartedThread,
    ) -> color_eyre::Result<()> {
        color_eyre::eyre::ensure!(
            self.observe(owner, started.session.thread_id),
            "conversation belongs to a different backend"
        );
        Ok(())
    }

    pub(super) fn observe(&mut self, owner: BackendId, thread: ThreadId) -> bool {
        if *self.owners.entry(thread).or_insert(owner) != owner {
            tracing::warn!(%thread, "ignoring conflicting thread ownership");
            return false;
        }
        true
    }

    pub(super) fn connect(&mut self, session: &AppServerSession) {
        self.connections
            .insert(session.backend_id(), session.request_handle());
    }

    pub(super) fn disconnect(&mut self, owner: BackendId) {
        self.connections.remove(&owner);
    }

    pub(super) fn connected_backends(&self) -> impl Iterator<Item = BackendId> + '_ {
        self.connections.keys().copied()
    }

    pub(super) fn connected_cloud_owner(&self) -> Option<BackendId> {
        self.connections.iter().find_map(|(&owner, handle)| {
            matches!(handle, AppServerRequestHandle::Cloud(_)).then_some(owner)
        })
    }

    pub(super) fn thread_path_convention(&self, thread_id: ThreadId) -> Option<PathConvention> {
        let handle = self.connections.get(&self.owner(thread_id)?)?;
        Platform::from_platform_os(handle.platform_os()).path_convention()
    }

    pub(super) fn request_handle(&self, owner: BackendId) -> Option<AppServerRequestHandle> {
        self.connections.get(&owner).cloned()
    }
}
