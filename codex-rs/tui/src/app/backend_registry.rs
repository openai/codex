//! Tracks thread ownership, backend identity, and live request handles.
//! Disconnecting a backend drops its handle, not the identity used to label its threads.

use super::App;
use super::backend_sessions::BackendSessions;
use super::resume_preparation::BackendSettings;
use crate::AppServerTarget;
use crate::app_server_session::AppServerSession;
use crate::app_server_session::ThreadParamsMode;
use crate::backend_id::BackendId;
use crate::legacy_core::config::Config;
use codex_app_server_client::AppServerClient;
use codex_app_server_client::AppServerRequestHandle;
use codex_protocol::ThreadId;
use codex_utils_path_uri::PathConvention;
use codex_utils_path_uri::Platform;
use std::collections::HashMap;
use std::collections::HashSet;

#[derive(Default)]
pub(super) struct BackendRegistry {
    pub(super) rex_links: super::rex_links::RexLinks,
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

    pub(super) fn observe(&mut self, owner: BackendId, thread: ThreadId) -> bool {
        if *self.owners.entry(thread).or_insert(owner) != owner {
            tracing::warn!(%thread, "ignoring conflicting thread ownership");
            return false;
        }
        true
    }

    pub(super) fn connect(&mut self, session: &AppServerSession) {
        self.rex_links.backend_changed(session.backend_id());
        self.connections
            .insert(session.backend_id(), session.request_handle());
    }

    pub(super) fn disconnect(&mut self, owner: BackendId) {
        self.rex_links.backend_changed(owner);
        self.connections.remove(&owner);
    }

    pub(super) fn connected_backends(&self) -> impl Iterator<Item = BackendId> + '_ {
        self.connections.keys().copied()
    }

    pub(super) fn is_cloud(&self, owner: BackendId) -> bool {
        self.cloud_backends.contains(&owner)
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

impl App {
    /// Publish the checked connection without replacing the active conversation or its draft.
    pub(super) fn register_discovered_cloud(
        &mut self,
        backends: &mut BackendSessions,
        client: AppServerClient,
        config: Config,
    ) {
        let owner = BackendId::new();
        let session = AppServerSession::new(owner, client, ThreadParamsMode::Cloud);
        self.backend_registry.cloud_backends.insert(owner);
        self.backend_registry.connect(&session);
        backends.settings.insert(
            owner,
            BackendSettings {
                target: AppServerTarget::Cloud,
                config,
                local_settings: self.local_settings.clone(),
                runtime: Default::default(),
            },
        );
        backends.insert(session);
        backends.set_preference_key(owner, "cloud");
        if (self.agents_overview.workspace.is_open() || self.agents_overview_present())
            && let Some(handle) = self.backend_registry.request_handle(owner)
        {
            self.start_agents_overview_refresh_for_backend(owner, handle);
        }
    }
}
