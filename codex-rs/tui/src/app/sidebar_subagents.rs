//! Sidebar subagents follow the primary conversation's spawn tree and retain observed outcomes.
use super::sidebar::PaneFocus;
use super::sidebar::SidebarContent;
use super::*;
use crate::backend_id::BackendId;
use crate::backend_id::ThreadKey;
use crate::keymap::ListAction;
use crate::sidebar_chooser::AgentRow;
use crate::sidebar_tab_strip::SidebarTab;
use codex_app_server_protocol::CollabAgentStatus;
use codex_app_server_protocol::CollabAgentTool;
use codex_app_server_protocol::ThreadStatus;
use std::collections::HashSet;

#[path = "sidebar_agent_status.rs"]
mod status;
use status::State;

pub(super) enum OutcomeReplay {
    History,
    Reconnect,
}

pub(super) struct PendingLink {
    pub(super) backend: BackendId,
    pub(super) source: ThreadId,
    pub(super) agent: ThreadId,
}

#[derive(Default)]
pub(super) struct Overview {
    members: HashSet<ThreadId>,
    // Replay can contain activity inherited from another thread. Only backend ancestry
    // can authorize navigation from a transcript link.
    confirmed_members: HashSet<ThreadId>,
    pub(super) pending_link: Option<PendingLink>,
    states: HashMap<ThreadId, State>,
    restored_outcomes: HashSet<ThreadId>,
    pub(super) rows: Vec<AgentRow>,
    pub(super) detail: Option<ThreadId>,
    pub(super) pending_reading: Option<Box<crate::transcript_view::TranscriptView>>,
}

impl Overview {
    pub(super) fn observe_status(&mut self, event: &ServerNotification) {
        status::observe(event, self);
    }

    /// Returns whether the child still needs ancestry confirmation.
    pub(super) fn observe_parked_child(
        &mut self,
        root: ThreadId,
        parent: ThreadId,
        child: ThreadId,
        confirmed: bool,
    ) -> bool {
        if child != root && (root == parent || self.members.contains(&parent)) {
            self.members.insert(child);
            if confirmed && (root == parent || self.confirmed_members.contains(&parent)) {
                self.confirmed_members.insert(child);
            }
        }
        self.members.contains(&child) && !self.confirmed_members.contains(&child)
    }

    pub(super) fn chooser_rows(&self, nav: &AgentNavigationState) -> Vec<AgentRow> {
        let mut rows: Vec<_> = nav
            .visible_threads()
            .into_iter()
            .filter(|(id, _)| self.members.contains(id))
            .map(|(id, entry)| {
                let state = self.states.get(&id).copied().unwrap_or(if entry.is_closed {
                    State::Unavailable
                } else if entry.is_running {
                    State::Running
                } else {
                    State::Idle
                });
                (id, entry, state)
            })
            .collect();
        rows.sort_by_key(|(_, _, state)| (!state.active(), state.done()));
        rows.into_iter()
            .map(|(id, entry, state)| {
                let name = entry
                    .agent_path
                    .as_deref()
                    .map(|path| path.strip_prefix("/root/").unwrap_or(path).to_owned())
                    .unwrap_or_else(|| {
                        if entry.agent_nickname.is_none() && entry.agent_role.is_none() {
                            id.to_string()
                        } else {
                            format_agent_picker_item_name(
                                entry.agent_nickname.as_deref(),
                                entry.agent_role.as_deref(),
                                /*is_primary*/ false,
                            )
                        }
                    });
                let (symbol, label) = state.label();
                let confirmed = self.confirmed_members.contains(&id);
                let selectable = confirmed && state != State::Starting;
                let status = if selectable || state == State::Starting {
                    label
                } else if nav.picker_refresh.is_some() {
                    "Loading transcript…"
                } else {
                    "Transcript unavailable"
                };
                AgentRow {
                    id,
                    name,
                    symbol,
                    status,
                    selectable,
                }
            })
            .collect()
    }
}

impl App {
    pub(super) fn observe_parked_spawn(&mut self, parent: ThreadKey, item: &ThreadItemPayload) {
        status::visit_item(item, |raw, state, spawned| {
            let created_worker = spawned && state != State::Unavailable;
            if created_worker && let Ok(id) = ThreadId::from_string(raw) {
                self.update_parked_child(parent, id, /*confirmed*/ false, |navigation, _| {
                    if navigation.get(&id).is_none() {
                        navigation.upsert(
                            id, /*agent_nickname*/ None, /*agent_role*/ None,
                            /*is_closed*/ false,
                        );
                    }
                });
            }
        });
    }

    pub(super) async fn handle_docked_agent_input(
        &mut self,
        tui: &mut tui::Tui,
        server: &mut AppServerSession,
        event: &TuiEvent,
    ) -> bool {
        let Some((root, agent)) = self.displayed_docked_agent() else {
            return false;
        };
        let TuiEvent::Key(key) = event else {
            return false;
        };
        if !self.chat_widget.no_modal_or_popup_active()
            || self.transcript_view.has_active_interaction()
        {
            return false;
        }
        let thread_view = self.thread_views.current_mut();
        if self.threads.agent_navigation.is_parent_owned(agent)
            && thread_view.transcript_view.navigate_pager(
                *key,
                &thread_view.transcript_cells,
                &self.keymap.pager,
            )
        {
            tui.frame_requester().schedule_frame();
            return true;
        }
        if key.kind != KeyEventKind::Press
            || self.keymap.list.action_for(*key) != Some(ListAction::Cancel)
        {
            return false;
        }
        if self.has_sidebar_link_history() {
            if let Err(error) =
                Box::pin(self.close_sidebar_tab(tui, server, SidebarTab::Subagents)).await
            {
                self.chat_widget.add_error_message(error.to_string());
            }
            return true;
        }
        if let Err(error) = Box::pin(self.select_agent_thread(tui, server, root)).await {
            self.chat_widget.add_error_message(error.to_string());
        }
        if self.current_displayed_thread_id() == Some(root) {
            let pane = self.sidebar_mut();
            if let Some(index) = pane.chat_tabs().agent_index(agent) {
                pane.choice = index;
                pane.chooser_scroll = Default::default();
            }
            self.close_sidebar_agent();
            self.sidebar_mut()
                .show(SidebarContent::Chooser, PaneFocus::Sidebar);
        }
        tui.frame_requester().schedule_frame();
        true
    }

    fn release_detached_peer(&mut self, agent: ThreadId) {
        if self.inactive_view_key(agent).is_none() {
            self.thread_views.remove(self.thread_view_key(agent));
        }
    }

    pub(super) fn close_sidebar_agent(&mut self) -> bool {
        let pane = self.sidebar_mut();
        let agent = pane.agents.detail;
        pane.agents.pending_reading = None;
        let active = pane.close_agents();
        if !active {
            // A background close dismisses the shared tab, including its earlier readers.
            pane.link_history.retain(|entry| entry.agent.is_none());
        }
        if let Some(agent) = agent {
            self.release_detached_peer(agent);
        }
        active
    }

    pub(super) fn displayed_docked_agent(&self) -> Option<(ThreadId, ThreadId)> {
        self.docked_agent()
            .filter(|(_, agent)| Some(*agent) == self.current_displayed_thread_id())
    }

    pub(super) fn docked_agent(&self) -> Option<(ThreadId, ThreadId)> {
        let parent = self.root_thread_id()?;
        let pane = self.threads.sidebars.get(&Some(parent))?;
        (pane.visible_content() == Some(SidebarContent::Subagents))
            .then_some((parent, pane.agents.detail?))
    }

    pub(super) async fn open_sidebar_agent(
        &mut self,
        tui: &mut tui::Tui,
        server: &mut AppServerSession,
        agent: ThreadId,
    ) -> Result<()> {
        let Some(parent) = self.root_thread_id() else {
            return Ok(());
        };
        if self.chat_widget.has_misalignment_policy_violation()
            || !self.is_confirmed_sidebar_agent(parent, agent)
            || self.sidebar_parent() != Some(parent)
        {
            return Ok(());
        }
        let pane = self.threads.sidebars.entry(Some(parent)).or_default();
        let previous_content = pane.visible_content();
        let previous_agent = pane.agents.detail.replace(agent);
        pane.show(SidebarContent::Subagents, PaneFocus::Sidebar);
        let result = Box::pin(self.select_agent_thread(tui, server, agent)).await;
        if self.current_displayed_thread_id() != Some(agent) {
            let pane = self.threads.sidebars.entry(Some(parent)).or_default();
            if previous_agent.is_none() {
                pane.close_agents();
            }
            pane.agents.detail = previous_agent;
            pane.show(
                previous_content.unwrap_or(SidebarContent::Chooser),
                PaneFocus::Sidebar,
            );
        } else if let Some(previous) = previous_agent {
            let reading = self.sidebar_mut().agents.pending_reading.take();
            if previous == agent
                && let Some(reading) = reading
            {
                self.before_replay = Some(*reading);
            }
            self.release_detached_peer(previous);
        }
        tui.frame_requester().schedule_frame();
        result
    }

    pub(super) fn sidebar_agent_link_root(
        &self,
        tui: &tui::Tui,
        source: ThreadId,
    ) -> Option<ThreadId> {
        let root = self.root_thread_id()?;
        if self.sidebar_parent() != Some(root) || !self.conversation_focus_available(tui) {
            return None;
        }
        let docked = self.docked_agent();
        if source != root && docked != Some((root, source)) {
            return None;
        }
        let screen = tui.terminal.last_known_screen_size.into();
        (self.current_displayed_thread_id() == Some(source)
            || (docked.is_some()
                && super::side_pane::layout(self, tui, screen)
                    .is_some_and(|layout| layout.passive_thread == source)))
        .then_some(root)
    }

    pub(super) fn is_confirmed_sidebar_agent(&self, root: ThreadId, agent: ThreadId) -> bool {
        self.threads
            .sidebars
            .get(&Some(root))
            .is_some_and(|pane| pane.agents.confirmed_members.contains(&agent))
    }

    pub(super) fn confirm_sidebar_agent(&mut self, parent: ThreadId, agent: ThreadId) -> bool {
        let Some(root) = self.root_thread_id() else {
            return false;
        };
        if (parent == root || self.is_confirmed_sidebar_agent(root, parent))
            && self.register_sidebar_agent(parent, agent)
        {
            self.threads
                .sidebars
                .entry(Some(root))
                .or_default()
                .agents
                .confirmed_members
                .insert(agent);
            return true;
        }
        false
    }

    pub(super) fn is_sidebar_agent(&self, id: ThreadId) -> bool {
        self.root_thread_id()
            .and_then(|root| self.threads.sidebars.get(&Some(root)))
            .is_some_and(|pane| pane.agents.members.contains(&id))
    }
    pub(in crate::app) fn restore_sidebar_agent_outcomes(
        &mut self,
        root: ThreadId,
        turns: &[codex_app_server_protocol::Turn],
        source: OutcomeReplay,
    ) {
        let mut restored = HashMap::new();
        for item in turns.iter().flat_map(|turn| &turn.items) {
            status::visit_item(&item.payload, |raw, state, start_hint| {
                if let Ok(id) = ThreadId::from_string(raw)
                    && state.supersedes(restored.get(&id).copied(), start_hint)
                {
                    restored.insert(id, state);
                }
            });
        }
        for (id, state) in restored {
            if state.done()
                && self.register_sidebar_agent(root, id)
                && let Some(tabs) = self.threads.sidebars.get_mut(&Some(root))
                && tabs.agents.states.get(&id).is_none_or(|previous| {
                    matches!(source, OutcomeReplay::Reconnect) && previous.active()
                })
            {
                tabs.agents.states.insert(id, state);
                tabs.agents.restored_outcomes.insert(id);
            }
        }
    }

    // Idle and unloaded threads have readable history. Clear a provisional start and let
    // navigation supply the status so reconnect can still restore explicit outcomes.
    pub(super) fn seed_discovered_sidebar_agent(
        &mut self,
        root: ThreadId,
        child: ThreadId,
        status: &ThreadStatus,
    ) {
        let Some(pane) = self.threads.sidebars.get_mut(&Some(root)) else {
            return;
        };
        match status {
            ThreadStatus::Idle | ThreadStatus::NotLoaded => {
                if pane.agents.states.get(&child) == Some(&State::Starting) {
                    pane.agents.states.remove(&child);
                }
            }
            ThreadStatus::Active { .. } | ThreadStatus::SystemError => {
                // A discovery snapshot can supersede saved history. Live updates take precedence.
                if pane.agents.restored_outcomes.remove(&child)
                    || pane
                        .agents
                        .states
                        .get(&child)
                        .is_none_or(|state| *state == State::Starting)
                {
                    pane.agents
                        .states
                        .insert(child, status::thread_status(status));
                }
            }
        }
    }

    pub(in crate::app) fn register_sidebar_agent(
        &mut self,
        parent: ThreadId,
        child: ThreadId,
    ) -> bool {
        let Some(root) = self.root_thread_id() else {
            return false;
        };
        if !self.local_settings.workspace_enabled(&self.config) || root == child {
            return false;
        }
        let parents = &mut self.threads.sidebars;
        if parent != root
            && !parents
                .get(&Some(root))
                .is_some_and(|t| t.agents.members.contains(&parent))
        {
            return false;
        }
        let tabs = parents.entry(Some(root)).or_default();
        if tabs.agents.members.insert(child) {
            self.chat_widget.request_redraw();
        }
        true
    }

    pub(super) fn queue_sidebar_agent_discovery(&mut self) {
        let Some(root) = self.task_root else {
            return;
        };
        self.threads.agent_navigation.needs_discovery = true;
        self.app_event_tx
            .send(AppEvent::DiscoverSidebarAgents(root));
    }

    fn discover_observed_sidebar_agent(&mut self, child: ThreadId) {
        if let Some(root) = self.root_thread_id()
            && !self.is_confirmed_sidebar_agent(root, child)
            && !self.threads.agent_navigation.queue_picker_refresh(root)
        {
            self.queue_sidebar_agent_discovery();
        }
    }

    pub(in crate::app) fn observe_sidebar_agent_event(&mut self, event: &ServerNotification) {
        if !self.local_settings.workspace_enabled(&self.config) {
            return;
        }
        match event {
            ServerNotification::ThreadStarted(e) => {
                if let Some(parent) =
                    super::loaded_threads::thread_spawn_parent_thread_id(&e.thread.source)
                    && let Ok(child) = ThreadId::from_string(&e.thread.id)
                    && self.confirm_sidebar_agent(parent, child)
                {
                    self.upsert_agent_picker_thread(
                        child,
                        e.thread.agent_nickname.clone(),
                        e.thread.agent_role.clone(),
                        /*is_closed*/ false,
                    );
                    self.threads.agent_navigation.set_agent_path(
                        child,
                        crate::app_server_session::source_agent_path(&e.thread.source),
                    );
                    self.threads.agent_navigation.set_running(
                        child,
                        matches!(e.thread.status, ThreadStatus::Active { .. }),
                    );
                    if crate::app_server_session::thread_blocks_direct_input(&e.thread) {
                        self.threads.agent_navigation.mark_parent_owned(child);
                    }
                }
            }
            ServerNotification::ThreadStatusChanged(e) => {
                if let Ok(id) = ThreadId::from_string(&e.thread_id)
                    && self.is_sidebar_agent(id)
                {
                    let running = matches!(e.status, ThreadStatus::Active { .. });
                    if running {
                        self.discover_observed_sidebar_agent(id);
                    }
                    self.threads.agent_navigation.set_running(id, running);
                    self.chat_widget.request_redraw();
                }
            }
            ServerNotification::ItemStarted(_) | ServerNotification::ItemCompleted(_) => {
                let (sender, item) = match event {
                    ServerNotification::ItemStarted(e) => (&e.thread_id, &e.item.payload),
                    ServerNotification::ItemCompleted(e) => (&e.thread_id, &e.item.payload),
                    _ => return,
                };
                let Ok(parent) = ThreadId::from_string(sender) else {
                    return;
                };
                if let Some(activity) = sub_agent_activity_display(item) {
                    if self.register_sidebar_agent(parent, activity.thread_id) {
                        self.discover_observed_sidebar_agent(activity.thread_id);
                        self.record_sub_agent_activity(activity);
                        self.chat_widget.request_redraw();
                    }
                } else if let ThreadItemPayload::CollabAgentToolCall {
                    tool,
                    receiver_thread_ids,
                    agents_states,
                    ..
                } = item
                {
                    for id in receiver_thread_ids {
                        let Ok(child) = ThreadId::from_string(id) else {
                            continue;
                        };
                        let state = agents_states.get(id);
                        if state.is_some_and(|s| s.status == CollabAgentStatus::NotFound) {
                            continue;
                        }
                        if *tool == CollabAgentTool::SpawnAgent
                            && self.register_sidebar_agent(parent, child)
                        {
                            self.discover_observed_sidebar_agent(child);
                            if self.threads.agent_navigation.get(&child).is_none() {
                                self.upsert_agent_picker_thread(
                                    child, /*agent_nickname*/ None, /*agent_role*/ None,
                                    /*is_closed*/ false,
                                );
                            }
                        }
                        if let Some(state) = state
                            && self.is_sidebar_agent(child)
                        {
                            let running = matches!(
                                state.status,
                                CollabAgentStatus::PendingInit | CollabAgentStatus::Running
                            );
                            self.threads.agent_navigation.set_running(child, running);
                            self.chat_widget.request_redraw();
                        }
                    }
                }
            }
            _ => {}
        }
        let mut changed = false;
        for tabs in self.threads.sidebars.values_mut() {
            changed |= status::observe(event, &mut tabs.agents);
        }
        if changed {
            self.chat_widget.request_redraw();
        }
    }
}
