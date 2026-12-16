//! Working-directory slash commands for the current local session.

use super::*;
use crate::history_cell::McpInventoryLoadingCell;

const CD_REQUIRES_IDLE: &str =
    "Changing directories requires an idle primary session without queued input.";

pub(crate) fn background_terminal_message(thread_id: ThreadId, process_id: Option<&str>) -> String {
    let session = process_id
        .map(|id| format!(" (session {id})"))
        .unwrap_or_default();
    format!(
        "A background terminal{session} in thread {thread_id} prevents changing the working directory."
    )
}

impl ChatWidget {
    pub(crate) fn can_change_working_directory(&self, thread_id: ThreadId) -> bool {
        self.working_directory_blocker(thread_id, CD_REQUIRES_IDLE)
            .is_none()
    }

    pub(crate) fn working_directory_blocker(
        &self,
        thread_id: ThreadId,
        idle_message: &str,
    ) -> Option<String> {
        let active = &self.transcript.active_cell;
        let idle = self.thread_id == Some(thread_id)
            && !self.active_side_conversation
            && !self.blocks_direct_input
            && !self.config.ephemeral
            && !self.is_user_turn_pending_or_running()
            && !self.input_queue.has_queued_follow_up_messages()
            && self.input_queue.pending_steers.is_empty()
            && active
                .as_ref()
                .is_none_or(|cell| !cell.as_any().is::<McpInventoryLoadingCell>());
        if !idle {
            return Some(idle_message.to_string());
        }
        self.unified_exec_processes.first().map(|process| {
            // The tracking key falls back to the call ID when no session ID was supplied.
            let process_id = (process.key != process.call_id).then_some(process.key.as_str());
            background_terminal_message(thread_id, process_id)
        })
    }

    pub(super) fn request_working_directory_change(&mut self, path: &str) {
        if !self.is_session_configured() {
            self.add_error_message(
                "The session must start before you can change its working directory.".to_string(),
            );
            return;
        }

        let Some(thread_id) = self.thread_id else {
            return;
        };
        if let Some(message) = self.working_directory_blocker(thread_id, CD_REQUIRES_IDLE) {
            self.app_event_tx.send(AppEvent::InsertHistoryCell(Box::new(
                history_cell::new_error_event(message),
            )));
            return;
        }

        self.app_event_tx.send(AppEvent::ChangeWorkingDirectory {
            thread_id,
            requested_cwd: PathBuf::from(path),
        });
    }
}
