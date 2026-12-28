//! Session-local navigation between main screens and focused conversations.
//! Store addresses only. Reopen each destination through its normal entry point
//! and move the cursor only after the destination is visible.

use super::backend_sessions::BackendSessions;
use super::*;
use crate::app_server_session::ThreadParamsMode;
use crate::backend_id::ThreadKey;

const MAX_VISITS: usize = 100;

/// A screen supplies its stable ID and normal opener through
/// `BottomPaneView::main_screen`. Rebuild it with the selected backend on return.
#[derive(Clone, Copy, Debug, Eq)]
pub(crate) struct MainScreen {
    pub(crate) id: &'static str,
    pub(crate) open: fn(&mut App, &AppServerSession),
}

impl PartialEq for MainScreen {
    fn eq(&self, other: &Self) -> bool {
        // Function addresses can change across codegen units or be shared.
        self.id == other.id
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Destination {
    Screen(MainScreen),
    Conversation { root: ThreadKey, focused: ThreadId },
}

#[derive(Clone, Copy)]
pub(super) enum Direction {
    Back,
    Forward,
}

#[derive(Default)]
pub(super) struct Navigation {
    visits: Vec<Destination>,
    cursor: usize,
    pub(super) pending: Option<Direction>,
}

impl Navigation {
    fn visit(&mut self, destination: Destination) {
        if self.visits.get(self.cursor) == Some(&destination) {
            return;
        }
        self.visits.truncate(self.cursor + 1);
        if self.visits.len() == MAX_VISITS {
            self.visits.remove(0);
        }
        self.cursor = self.visits.len();
        self.visits.push(destination);
    }

    fn next(&self, direction: Direction) -> Option<(usize, Destination)> {
        let index = match direction {
            Direction::Back => self.cursor.checked_sub(1)?,
            Direction::Forward => self.cursor + 1,
        };
        self.visits.get(index).map(|visit| (index, *visit))
    }

    fn arrive(&mut self, index: usize, reached: Destination) {
        if self.visits[index] == reached {
            self.cursor = index;
            return;
        }
        self.cursor = index.max(self.cursor);
        self.visits.insert(self.cursor, reached);
        if self.visits.len() > MAX_VISITS {
            if self.cursor < MAX_VISITS / 2 {
                self.visits.pop();
            } else {
                self.forget(/*index*/ 0);
            }
        }
    }

    fn forget(&mut self, index: usize) {
        self.visits.remove(index);
        if index < self.cursor {
            self.cursor -= 1;
        }
    }
}

impl App {
    fn main_destination(&self) -> Option<Destination> {
        if let Some(screen) = self.main_screen() {
            return Some(Destination::Screen(screen));
        }
        if self.chat_widget.dot_room.is_some() {
            return None;
        }
        let key = self.thread_views.current_key()?;
        Some(Destination::Conversation {
            root: self.task_root.unwrap_or(key),
            focused: self
                .displayed_docked_agent()
                .map_or(key.thread_id, |(parent, _)| parent),
        })
    }

    pub(super) fn record_main_view(&mut self) {
        if let Some(destination) = self.main_destination() {
            self.navigation.visit(destination);
        }
    }

    pub(super) fn request_view_navigation(
        &mut self,
        tui: &tui::Tui,
        key: KeyEvent,
        base_command_copy: BaseCommandCopy,
    ) -> bool {
        let direction = if self.keymap.app.back.is_pressed(key) {
            Direction::Back
        } else if self.keymap.app.forward.is_pressed(key) {
            Direction::Forward
        } else {
            return false;
        };
        if self.chat_widget.fork_in_progress
            || self.reconnect.offline
            || !self.key_chord_contexts(tui).allows_view_navigation()
            || (tui.is_owned_screen()
                && self.main_screen().is_none()
                && self
                    .transcript_view
                    .owns_interaction_key(base_command_copy.selection_key(key)))
        {
            return false;
        }
        if key.kind == KeyEventKind::Press {
            self.cancel_primed_browsing_for_event(&TuiEvent::Key(key));
            let activation = self
                .routed_key_activation
                .take()
                .unwrap_or_else(|| crate::key_hint::KeyBinding::from_event(key));
            self.chat_widget.suppress_current_view_key_until_release(
                activation,
                std::time::Instant::now(),
                crate::activation_key_guard::ActivationKeySuppression::ReportedRepeats,
            );
            self.navigation.pending = Some(direction);
        }
        true
    }

    pub(super) async fn navigate_views(
        &mut self,
        tui: &mut tui::Tui,
        backends: &mut BackendSessions,
        direction: Direction,
    ) -> Result<AppRunControl> {
        let Some(current) = self.main_destination() else {
            return Ok(AppRunControl::Continue);
        };
        // Either host can lose focus without a task switch. Release the
        // outgoing session's list only after a successful visit.
        let overview_owner = self
            .agents_overview_has_focus()
            .then(|| self.selected_backend_id());
        while let Some((index, target)) = self.navigation.next(direction) {
            if current == target {
                self.navigation.forget(index);
                continue;
            }
            self.chat_widget.opening_dot = None;
            if let Some(pane) = self.threads.sidebars.get_mut(&self.sidebar_parent()) {
                pane.cancel_scrollback_cycle();
                pane.focus_document_request = None;
                pane.agents.pending_link = None;
            }
            match target {
                Destination::Screen(screen) => {
                    let slot = backends.registered_slot(self.selected_backend_id());
                    (screen.open)(self, backends.session_at(slot));
                }
                Destination::Conversation { root, focused } => {
                    match Box::pin(self.revisit_conversation(tui, backends, root, focused)).await? {
                        None => {
                            self.navigation.forget(index);
                            continue;
                        }
                        Some(AppRunControl::Continue) => {}
                        Some(exit) => return Ok(exit),
                    }
                }
            }
            // A parent may be visible even if attaching its child failed. Keep
            // the remaining visits reachable after this partial traversal.
            if let Some(reached) = self.main_destination().filter(|view| *view != current) {
                self.navigation.arrive(index, reached);
                if let Some(server) = overview_owner.and_then(|owner| backends.session(owner)) {
                    self.cancel_cloud_inventory_refresh(server).await;
                }
            }
            tui.frame_requester().schedule_frame();
            break;
        }
        Ok(AppRunControl::Continue)
    }

    /// None means the destination disappeared. Keep retryable failures in history.
    async fn revisit_conversation(
        &mut self,
        tui: &mut tui::Tui,
        backends: &mut BackendSessions,
        root: ThreadKey,
        focused: ThreadId,
    ) -> Result<Option<AppRunControl>> {
        let overview = &self.threads.overview;
        if overview.blocks_open(&root.thread_id) || overview.blocks_open(&focused) {
            return Ok(Some(AppRunControl::Continue));
        }
        if overview.removed_threads.contains(&root.thread_id)
            || overview.removed_threads.contains(&focused)
            || self.threads.abandoned_side_threads.contains(&focused)
        {
            return Ok(None);
        }
        if backends
            .background_reconnects
            .contains_key(&root.backend_id)
        {
            return Ok(Some(AppRunControl::Continue));
        }
        let Some(slot) = backends.listening_slot(root.backend_id) else {
            return Ok(None);
        };
        let leaving_side = self.active_side_parent_thread_id().is_some();
        let same_root = self.task_root == Some(root);
        let key = root.backend_id.thread(focused);
        let already_displayed = same_root && self.thread_views.current_key() == Some(key);
        let live = same_root && self.threads.thread_event_channels.contains_key(&focused);
        self.startup_protected_input_boundary = true;

        // Reopening a child may first attach its root. Defer queued parent
        // input until we know where the selection settles, as for thread links.
        let child =
            (!already_displayed && !live && root.thread_id != focused).then(|| Arc::new(key));
        if let Some(child) = &child {
            let server = backends.session_at_mut(slot);
            if matches!(self.lookup_visit(server, focused).await, Ok(None)) {
                return Ok(None);
            }
            self.thread_views.linked_child = Arc::downgrade(child);
        }
        if !same_root {
            let control = Box::pin(self.revisit_root(tui, backends, slot, root.thread_id)).await?;
            if !matches!(control, Some(AppRunControl::Continue)) || self.task_root != Some(root) {
                return Ok(control);
            }
        }
        if self.current_displayed_thread_id() != Some(focused)
            && !self.chat_widget.has_misalignment_policy_violation()
        {
            let server = backends.session_at_mut(slot);
            if live || root.thread_id == focused || self.threads.side_threads.contains_key(&focused)
            {
                crate::boxed_future!(self.select_agent_thread(tui, server, focused)).await?;
            } else if let exit @ AppRunControl::Exit(_) = crate::boxed_future!(
                thread_links::open_thread(self, tui, server, focused, Some(root.thread_id))
            )
            .await?
            {
                return Ok(Some(exit));
            }
        }
        if self.thread_views.current_key() == Some(key) {
            self.finish_main_screen();
            if self.displayed_docked_agent().is_some() {
                self.sidebar_mut().hide();
            }
            self.focus_workspace_composer(tui);
            self.repaint_agents_overview();
            if same_root && leaving_side && self.active_side_parent_thread_id().is_none() {
                self.focus_returned_parent_composer(focused).await?;
            }
        }
        Ok(Some(AppRunControl::Continue))
    }

    async fn lookup_visit(
        &self,
        server: &mut AppServerSession,
        id: ThreadId,
    ) -> Result<Option<SessionTarget>> {
        crate::lookup_startup_session_target(
            crate::resume_picker::SessionPickerAction::Resume,
            server,
            &self.config,
            &id.to_string(),
        )
        .await
    }

    async fn revisit_root(
        &mut self,
        tui: &mut tui::Tui,
        backends: &mut BackendSessions,
        slot: super::backend_sessions::SessionSlot,
        id: ThreadId,
    ) -> Result<Option<AppRunControl>> {
        let owner = self.selected_backend_id();
        let server = backends.session_at_mut(slot);
        // The pickers leave a visible child under its parent. History can
        // also contain a visit to that same child as a standalone task.
        let reattach_child =
            self.thread_views.current_key() == Some(server.backend_id().thread(id));
        if !reattach_child
            && server.backend_id() == owner
            && server.thread_params_mode() != ThreadParamsMode::Cloud
        {
            let control =
                crate::boxed_future!(self.select_agents_overview_thread(tui, server, id)).await?;
            if matches!(control, AppRunControl::Continue)
                && self.root_thread_id() != Some(id)
                && matches!(self.lookup_visit(server, id).await, Ok(None))
            {
                return Ok(None);
            }
            return Ok(Some(control));
        }
        let session = match self.lookup_visit(server, id).await {
            Ok(Some(session)) => session,
            Ok(None) => return Ok(None),
            Err(error) => {
                self.add_agents_overview_error(format!("Could not open conversation: {error}"));
                return Ok(Some(AppRunControl::Continue));
            }
        };
        self.paint_docked_task_opening(tui, id)?;
        let result = if reattach_child {
            self.capture_session_inputs().await;
            crate::boxed_future!(self.attach_task_root(tui, server, session)).await
        } else {
            self.resume_backend_session(tui, backends, session).await
        };
        self.finish_docked_task_opening(tui, id);
        result.map(Some)
    }
}
