//! Handles Command Center selection after opening or removing a task.
//! Choose against the displayed order before mutation; pending successors survive
//! batched removals and duplicate completion notifications until the next repaint.

use super::App;
use crate::app_server_session::AppServerSession;
use crate::tui::Tui;
use codex_protocol::ThreadId;
use std::collections::HashSet;

pub(in crate::app) struct DockedSelection {
    thread_id: ThreadId,
    pub(super) close_dock_id: Option<uuid::Uuid>,
}

impl App {
    /// Resuming a thread can replace the local settings. Use the preference
    /// that was active when the user selected the row.
    pub(in crate::app) fn docked_selection(&self, thread_id: ThreadId) -> DockedSelection {
        DockedSelection {
            thread_id,
            close_dock_id: self.agents_overview.workspace.dock_id().filter(|_| {
                self.local_settings.tui.close_command_center_on_chat_switch
                    && self.workspace_center_owns_input()
                    && self.current_displayed_thread_id() != Some(thread_id)
            }),
        }
    }

    /// A failed or cancelled resume can still return Continue. Only dismiss the
    /// dock once the selected conversation is actually on screen.
    pub(in crate::app) async fn finish_docked_selection(
        &mut self,
        tui: &mut Tui,
        server: &AppServerSession,
        selection: DockedSelection,
    ) {
        if !self.agents_overview.workspace.is_open()
            || !self.viewing_overview_thread(selection.thread_id)
        {
            return;
        }
        if let Some(id) = selection.close_dock_id
            && self.agents_overview.workspace.dock_id() == Some(id)
        {
            self.close_command_center(tui, server).await;
            tui.frame_requester().schedule_frame();
        } else {
            self.focus_workspace_composer(tui);
            self.repaint_agents_overview();
        }
    }

    pub(in crate::app) fn prepare_agents_overview_removal(&mut self, removed: &HashSet<ThreadId>) {
        let selected = self
            .agents_overview
            .selection_after_removal
            .or_else(|| self.overview_selected_thread_id());
        let Some(selected) = selected.filter(|id| removed.contains(id)) else {
            return;
        };
        let threads = self
            .threads
            .overview
            .threads
            .values()
            .flatten()
            .cloned()
            .collect();
        self.agents_overview.selection_after_removal = self
            .agents_overview_view(threads, Some(selected))
            .selection_after_removal(removed);
    }
}
