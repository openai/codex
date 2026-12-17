//! Queue native terminal output behind unfinished tool rows.
//! Fullscreen rendering reads retained cells directly and never queues terminal output.
//!
//! Entries own their render source independently of the retained view. Consolidation remaps their
//! canonical owner, so pagination, pointer reuse, and replacing stream fragments cannot cause a
//! second emission. Clearing the transcript starts a new journal; rollback prunes removed owners.

use super::*;

const CELLS_PER_FRAME: usize = 32;

struct PendingCell {
    appended_result: bool,
    source: Arc<dyn HistoryCell>,
    owner: std::sync::Weak<dyn HistoryCell>,
    /// Original render sources while an interrupted reply has only partly drained.
    interrupted_sources: Option<Arc<[Arc<dyn HistoryCell>]>>,
}

#[derive(Default)]
pub(super) struct NativeHistory {
    pending: VecDeque<PendingCell>,
    /// Width shared by all printed fragments of the current answer, if any.
    pub(super) streamed_width: Option<u16>,
}

impl NativeHistory {
    /// Keep displaced MCP rows in the editable viewport until their final output
    /// can be printed to scrollback in order.
    pub(super) fn live_mcp_rows(&self) -> impl Iterator<Item = &dyn HistoryCell> {
        self.pending
            .iter()
            .map(|entry| entry.source.as_ref())
            .filter(|cell| {
                cell.as_any().is::<history_cell::ActiveMcpCalls>()
                    || cell.as_any().is::<history_cell::McpToolCallCell>()
            })
    }

    pub(super) fn contains(&self, cell: &Arc<dyn HistoryCell>) -> bool {
        self.pending
            .iter()
            .any(|entry| Arc::ptr_eq(&entry.source, cell))
    }

    /// Retire a corrected fragment's queued output and return its printed prefix.
    pub(super) fn take_printed_sources(
        &mut self,
        cell: &Arc<dyn HistoryCell>,
    ) -> Vec<Arc<dyn HistoryCell>> {
        let owner = Arc::downgrade(cell);
        let Some(next) = self.pending.iter().find(|entry| entry.owner.ptr_eq(&owner)) else {
            return vec![cell.clone()];
        };
        let printed = next
            .interrupted_sources
            .as_deref()
            .unwrap_or_default()
            .iter()
            .take_while(|source| !Arc::ptr_eq(source, &next.source))
            .cloned()
            .collect();
        self.pending.retain(|entry| !entry.owner.ptr_eq(&owner));
        printed
    }

    pub(super) fn insert(&mut self, cell: &Arc<dyn HistoryCell>) -> bool {
        if cell.is_pending_tool() || !self.pending.is_empty() {
            self.defer(cell);
            true
        } else {
            false
        }
    }

    pub(super) fn defer(&mut self, cell: &Arc<dyn HistoryCell>) {
        self.pending.push_back(PendingCell {
            appended_result: false,
            source: cell.clone(),
            owner: Arc::downgrade(cell),
            interrupted_sources: None,
        });
    }

    /// A printed launch owns the result even when later entries delay its emission.
    pub(super) fn defer_command_result(
        &mut self,
        owner: &Arc<dyn HistoryCell>,
        result: &crate::exec_cell::ExecCell,
    ) -> bool {
        if self.pending.is_empty() {
            return false;
        }
        self.pending.push_back(PendingCell {
            appended_result: true,
            source: Arc::new(result.clone()),
            owner: Arc::downgrade(owner),
            interrupted_sources: None,
        });
        true
    }

    /// Replace an entirely unprinted stream with final source. For a partly printed stream, keep
    /// only its remaining fragments; never replay the prefix already owned by the terminal.
    pub(super) fn consolidate(
        &mut self,
        previous: &[Arc<dyn HistoryCell>],
        consolidated: &Arc<dyn HistoryCell>,
    ) {
        let belongs = |entry: &PendingCell| {
            previous
                .iter()
                .any(|cell| entry.owner.ptr_eq(&Arc::downgrade(cell)))
        };
        let all_pending = !previous.is_empty() && previous.iter().all(|cell| self.contains(cell));
        if all_pending && let Some(index) = self.pending.iter().position(&belongs) {
            self.pending.retain(|entry| !belongs(entry));
            // Keep consolidated output before unrelated cells that were queued after it.
            self.pending.insert(
                index,
                PendingCell {
                    appended_result: false,
                    source: consolidated.clone(),
                    owner: Arc::downgrade(consolidated),
                    interrupted_sources: None,
                },
            );
        } else {
            let mut sources = None;
            let interrupted = consolidated
                .as_any()
                .downcast_ref::<history_cell::AgentMarkdownCell>()
                .is_some_and(|cell| cell.interrupted_item.is_some());
            for entry in self.pending.iter_mut().filter(|entry| belongs(entry)) {
                if interrupted && entry.interrupted_sources.is_none() {
                    entry.interrupted_sources =
                        Some(Arc::clone(sources.get_or_insert_with(|| previous.into())));
                }
                entry.owner = Arc::downgrade(consolidated);
            }
        }
    }

    pub(super) fn retain(&mut self, cells: &[Arc<dyn HistoryCell>]) {
        self.pending.retain(|entry| {
            cells
                .iter()
                .any(|cell| entry.owner.ptr_eq(&Arc::downgrade(cell)))
        });
    }

    /// Historical in-progress records are not live blockers: only queued owners can hold replay.
    pub(super) fn replayable_cells<'a>(
        &self,
        cells: &'a [Arc<dyn HistoryCell>],
    ) -> &'a [Arc<dyn HistoryCell>] {
        let end = self
            .pending
            .iter()
            .find(|entry| entry.owner.strong_count() > 0 && entry.source.is_pending_tool())
            .and_then(|entry| {
                cells
                    .iter()
                    .position(|cell| entry.owner.ptr_eq(&Arc::downgrade(cell)))
            })
            .unwrap_or(cells.len());
        &cells[..end]
    }

    /// A deliberate native resize/rollback replay supersedes queued settled output.
    pub(super) fn replayed(&mut self) {
        self.streamed_width = None;
        let mut blocked = false;
        self.pending.retain(|entry| {
            blocked |= entry.source.is_pending_tool();
            // Printed launches precede the blocker and replay with their results in place.
            blocked && !entry.appended_result
        });
    }
}

impl App {
    pub(super) fn flush_native_history(&mut self, tui: &mut tui::Tui) {
        if tui.is_owned_screen() || self.overlay.is_some() {
            return;
        }
        let mut ready = Vec::new();
        while let Some(entry) = self.native_history.pending.front() {
            if entry.owner.strong_count() == 0 {
                self.native_history.pending.pop_front();
                continue;
            }
            if ready.len() == CELLS_PER_FRAME || entry.source.is_pending_tool() {
                break;
            }
            ready.push(Arc::clone(&entry.source));
            self.native_history.pending.pop_front();
        }
        for cell in ready {
            self.render_inserted_history_cell(tui, &cell);
        }
        if self
            .native_history
            .pending
            .front()
            .is_some_and(|entry| !entry.source.is_pending_tool())
        {
            tui.frame_requester().schedule_frame();
        }
    }
}

#[cfg(test)]
#[path = "native_history_tests.rs"]
mod tests;
