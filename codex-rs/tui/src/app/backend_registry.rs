//! Tracks thread ownership, backend identity, live request handles and Cloud account skills.
//! Disconnecting a backend drops its handle, not the identity used to label its threads.

use super::App;
use super::backend_sessions::BackendSessions;
use super::resume_preparation::BackendSettings;
use crate::AppServerTarget;
use crate::app_event::AppEvent;
use crate::app_server_session::AppServerSession;
use crate::app_server_session::ThreadParamsMode;
use crate::backend_id::BackendId;
use crate::bottom_pane::CloudSkillList;
use crate::legacy_core::config::Config;
use codex_app_server_client::AppServerClient;
use codex_app_server_client::AppServerRequestHandle;
use codex_core_plugins::remote::AccountSkillCatalog;
use codex_protocol::ThreadId;
use codex_utils_path_uri::PathConvention;
use codex_utils_path_uri::Platform;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use uuid::Uuid;

#[derive(Default)]
pub(super) struct BackendRegistry {
    owners: HashMap<ThreadId, BackendId>,
    cloud_backends: HashSet<BackendId>,
    connections: HashMap<BackendId, AppServerRequestHandle>,
    cloud_skills: HashMap<BackendId, CloudAccountSkills>,
    /// Only the registry owns this login. Resetting it revokes pending results and reads.
    pub(super) cloud_task_epoch: Arc<()>,
    pub(super) cloud_task_routing: Arc<AtomicBool>,
}

/// Lives until the connection loses access. A refresh may overlap a usable list,
/// including a successfully loaded empty list.
#[derive(Default)]
struct CloudAccountSkills {
    catalog: AccountSkillCatalog,
    rows: CloudSkillList,
    complete: bool,
    pending: Option<Uuid>,
    checking: Option<Uuid>,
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
        self.connections
            .insert(session.backend_id(), session.request_handle());
        self.cloud_task_routing
            .store(self.connected_cloud_owner().is_some(), Ordering::Relaxed);
    }

    pub(super) fn disconnect(&mut self, owner: BackendId) {
        self.connections.remove(&owner);
        self.cloud_task_routing
            .store(self.connected_cloud_owner().is_some(), Ordering::Relaxed);
    }

    pub(super) fn connected_backends(&self) -> impl Iterator<Item = BackendId> + '_ {
        self.connections.keys().copied()
    }

    pub(super) fn cloud_skills_ready(&self, owner: BackendId) -> bool {
        self.cloud_skills
            .get(&owner)
            .is_some_and(|state| state.complete)
    }

    pub(super) fn skill_lookup(&self, owner: BackendId) -> Option<Uuid> {
        self.cloud_skills.get(&owner)?.pending
    }

    pub(super) fn begin_skill_lookup(&mut self, owner: BackendId) -> Option<Uuid> {
        if self.skill_lookup(owner).is_some() {
            return None;
        }
        let id = Uuid::new_v4();
        self.cloud_skills.entry(owner).or_default().pending = Some(id);
        Some(id)
    }

    fn cloud_access_is_current(&self, owner: BackendId) -> bool {
        matches!(self.connections.get(&owner), Some(AppServerRequestHandle::Cloud(handle))
            if handle.model_catalog_is_current())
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
    pub(super) fn preload_cloud_account_skills(&mut self, server: &AppServerSession) {
        if !self
            .backend_registry
            .cloud_skills_ready(server.backend_id())
        {
            self.refresh_cloud_account_skills(server);
        }
    }

    // Starts and manual resumes can succeed with a stale login.
    pub(super) async fn revalidate_cloud_account_skills(&mut self, server: &AppServerSession) {
        if let AppServerRequestHandle::Cloud(handle) = server.request_handle() {
            self.check_cloud_login(server.backend_id(), async move {
                handle.preview_login_is_current().await
            })
            .await;
        }
    }

    pub(super) async fn check_cloud_login(
        &mut self,
        backend: BackendId,
        check: impl Future<Output = bool> + Send + 'static,
    ) {
        let Some(state) = self.backend_registry.cloud_skills.get_mut(&backend) else {
            return;
        };
        if state.checking.is_some() {
            return;
        }
        let mut check = Box::pin(check);
        if let Ok(current) =
            tokio::time::timeout(crate::tui::TARGET_FRAME_INTERVAL, &mut check).await
        {
            if !current {
                self.cloud_account_access_lost(backend);
            }
            return;
        }
        // A slow credential read hides suggestions without retiring the catalog or its lookup.
        let check_id = Uuid::new_v4();
        state.checking = Some(check_id);
        self.publish_cloud_account_skills(backend);
        let tx = self.backend_completion_sender(backend);
        tokio::spawn(async move {
            let limit = std::time::Duration::from_secs(15);
            let current = tokio::time::timeout(limit, check).await.unwrap_or(false);
            tx.send(AppEvent::CloudAccountLoginChecked {
                backend,
                check_id,
                current,
            });
        });
    }

    pub(super) fn finish_cloud_login_check(&mut self, owner: BackendId, id: Uuid, current: bool) {
        if let Some(state) = self.backend_registry.cloud_skills.get_mut(&owner)
            && state.checking == Some(id)
        {
            state.checking = None;
            if current && self.backend_registry.cloud_access_is_current(owner) {
                self.publish_cloud_account_skills(owner);
            } else {
                self.cloud_account_access_lost(owner);
            }
        }
    }

    pub(super) fn discard_revoked_cloud_skills(&mut self, owner: BackendId) {
        if self.backend_registry.cloud_skills.contains_key(&owner)
            && !self.backend_registry.cloud_access_is_current(owner)
        {
            self.cloud_account_access_lost(owner);
        }
    }

    pub(super) fn bind_cloud_account_skills(&mut self, owner: BackendId) {
        self.discard_revoked_cloud_skills(owner);
        let skills = self.visible_cloud_skills(owner);
        self.chat_widget.set_cloud_account_skills(skills);
    }

    fn visible_cloud_skills(&self, owner: BackendId) -> CloudSkillList {
        self.backend_registry
            .cloud_skills
            .get(&owner)
            .filter(|state| state.checking.is_none())
            .map(|state| state.rows.clone())
            .unwrap_or_default()
    }

    pub(super) fn cloud_connection_lost(&mut self, owner: BackendId) {
        self.retire_cloud_state(owner, |backend| backend == owner);
    }

    pub(super) fn cloud_account_access_lost(&mut self, owner: BackendId) {
        // Local and Cloud sessions share the saved login. Either can report a change.
        self.retire_cloud_state(owner, |_| true);
    }

    /// Retire affected previews before updating editors so late reads no longer match.
    fn retire_cloud_state(&mut self, owner: BackendId, retire_files: impl Fn(BackendId) -> bool) {
        for pane in self.threads.sidebars.values_mut() {
            for doc in pane
                .documents
                .values_mut()
                .filter(|doc| doc.is_cloud_file() && retire_files(doc.backend))
            {
                doc.connection_replaced();
            }
        }
        if self.backend_registry.connected_cloud_owner().is_some() {
            self.backend_registry.cloud_task_epoch = Default::default();
            for (_, view) in self
                .thread_views
                .iter_including_voice_mut(&mut self.background_voice)
            {
                view.chat_widget.on_task_search_result(
                    /*query*/ None,
                    /*cloud*/ true,
                    Vec::new(),
                );
            }
        }
        if self.backend_registry.cloud_skills.remove(&owner).is_some() {
            self.publish_cloud_account_skills(owner);
        }
    }

    pub(super) fn invalidate_cloud_account_skills(&mut self, owner: BackendId) {
        if let Some(state) = self.backend_registry.cloud_skills.get_mut(&owner) {
            *state = CloudAccountSkills {
                checking: state.checking,
                ..Default::default()
            };
            self.publish_cloud_account_skills(owner);
        }
    }

    pub(super) fn finish_cloud_account_skills(
        &mut self,
        owner: BackendId,
        request_id: Uuid,
        result: Result<AccountSkillCatalog, String>,
    ) {
        let current = self.backend_registry.cloud_access_is_current(owner);
        let Some(state) = self.backend_registry.cloud_skills.get_mut(&owner) else {
            return;
        };
        if state.pending != Some(request_id) {
            return;
        }
        if !current {
            return self.cloud_account_access_lost(owner);
        }
        state.pending = None;
        match result {
            Ok(update) => {
                state.complete = update.is_complete();
                let skills = CloudSkillList::from(state.catalog.update(update));
                if state.rows != skills {
                    state.rows = skills;
                    self.publish_cloud_account_skills(owner);
                }
            }
            Err(error) => {
                self.invalidate_cloud_account_skills(owner);
                tracing::warn!("{error}");
            }
        }
    }

    /// A reply can arrive after the initiating editor was parked or evicted, even while
    /// another backend has focus. Only editors on the owning connection may see its rows.
    fn publish_cloud_account_skills(&mut self, owner: BackendId) {
        let skills = self.visible_cloud_skills(owner);
        let selected = self.selected_backend_id();
        for (key, widget) in self.displayed_backend_editors(owner) {
            if key.map_or(selected, |key| key.backend_id) == owner {
                widget.set_cloud_account_skills(skills.clone());
            }
        }
    }

    /// Publish the checked connection without replacing the active conversation or its draft.
    pub(super) fn register_discovered_cloud(
        &mut self,
        backends: &mut BackendSessions,
        owner: BackendId,
        client: AppServerClient,
        config: Config,
    ) {
        let session = AppServerSession::new(owner, client, ThreadParamsMode::Cloud);
        if let Some(slot) = backends.slot(owner) {
            // Keep thread ownership and local choices, but retire the revoked Cloud handles.
            self.disconnect_backend(owner);
            self.cancel_agents_overview_refresh(owner);
            self.agents_overview.cloud_rows.reset();
            let old = std::mem::replace(backends.session_at_mut(slot), session);
            backends.resume_events(owner);
            tokio::spawn(old.shutdown());
        } else {
            self.backend_registry.cloud_backends.insert(owner);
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
        }
        self.backend_registry
            .connect(backends.session_at(backends.registered_slot(owner)));
        self.chat_widget.on_cloud_tasks_available();
        if (self.agents_overview.workspace.is_open() || self.agents_overview_present())
            && let Some(handle) = self.backend_registry.request_handle(owner)
        {
            self.start_agents_overview_refresh_for_backend(owner, handle);
        }
    }
}
