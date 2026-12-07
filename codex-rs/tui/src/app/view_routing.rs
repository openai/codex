//! Deliver queued server updates to the selected thread in arrival order.

use super::*;

impl App {
    pub(super) fn deliver_view_event(&mut self, thread_id: ThreadId, event: ThreadBufferedEvent) {
        if self.active_thread_id() == Some(thread_id) {
            self.ensure_thread_channel(thread_id)
                .pending_events
                .push_back(event);
        }
    }
}
