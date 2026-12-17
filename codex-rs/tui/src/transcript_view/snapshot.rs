//! Retain displayed revisions while selecting or reading across live updates and history replay.
//! Pinned layouts respect manual disclosures; Find's expansion is applied only at display time.

use std::collections::HashMap;

use super::*;

#[derive(Clone)]
pub(super) struct ViewSnapshot {
    pub(super) aligned_y: Option<u16>,
    pub(super) cells: Arc<[Arc<dyn HistoryCell>]>,
    pub(super) pinned: HashMap<EntryKey, Arc<TextLayout>>,
    pub(super) activities: HashMap<EntryKey, Arc<[String]>>,
    // Hidden live text cannot be reconstructed from the pinned compact display.
    pub(super) search_live: Option<Arc<TextLayout>>,
}

impl TranscriptView {
    pub(crate) fn visible_dot_message(&self, cells: &[Arc<dyn HistoryCell>]) -> Option<String> {
        let cells = self.snapshot().map_or(cells, |snapshot| &snapshot.cells);
        self.visible.iter().rev().find_map(|row| {
            crate::dot::irc::DotMessageCell::from_cell(cells.get(row.index)?.as_ref())
                .map(|bubble| bubble.message.id.clone())
        })
    }

    /// Rebind a parked reader to the current Dot message by ID. A copied selection
    /// keeps its original text, while an ordinary reading anchor follows edits and reactions.
    pub(crate) fn refresh_dot_reading(&mut self, cells: &[Arc<dyn HistoryCell>]) {
        use crate::dot::irc::DotMessageCell;
        self.select_reveal_pending |= self.reply_focus.is_some();
        let (Some(snapshot), Position::Reading(anchor)) = (&self.held_reading, self.position)
        else {
            return;
        };
        let index = snapshot
            .cells
            .iter()
            .find(|cell| EntryKey::cell(cell) == anchor.key)
            .and_then(|cell| DotMessageCell::from_cell(cell.as_ref()))
            .and_then(|old| {
                cells.iter().position(|cell| {
                    DotMessageCell::from_cell(cell.as_ref())
                        .is_some_and(|new| new.message.id == old.message.id)
                })
            });
        if let Some(index) = index {
            self.release_live_reading();
            self.position = Position::Reading(Anchor {
                index,
                key: EntryKey::cell(&cells[index]),
                ..anchor
            });
        } else if cells.is_empty() {
            self.jump_to_latest();
        } else {
            // A deleted message cannot keep the old transcript revision alive.
            self.jump_to_entry(cells, anchor.index.min(cells.len() - 1));
        }
    }
    pub(super) fn snapshot(&self) -> Option<&ViewSnapshot> {
        self.selection
            .as_ref()
            .map(|selection| &selection.snapshot)
            .or(self.held_reading.as_ref())
    }

    pub(super) fn snapshot_mut(&mut self) -> Option<&mut ViewSnapshot> {
        self.selection
            .as_mut()
            .map(|selection| &mut selection.snapshot)
            .or(self.held_reading.as_mut())
    }

    /// Clone the handle before mutating view state, without copying cells per frame.
    pub(super) fn snapshot_cells(&self) -> Option<Arc<[Arc<dyn HistoryCell>]>> {
        self.snapshot().map(|snapshot| Arc::clone(&snapshot.cells))
    }

    pub(super) fn capture_snapshot(&mut self, cells: &[Arc<dyn HistoryCell>]) -> ViewSnapshot {
        let cells = self.snapshot_cells().unwrap_or_else(|| Arc::from(cells));
        let mut pinned = self
            .snapshot()
            .map(|snapshot| snapshot.pinned.clone())
            .unwrap_or_default();
        let mut activities = self
            .snapshot()
            .map(|snapshot| snapshot.activities.clone())
            .unwrap_or_default();
        pinned.extend(
            self.visible
                .iter()
                .map(|visible| (visible.key, Arc::clone(&visible.layout))),
        );
        activities.extend(
            self.visible
                .iter()
                .map(|visible| (visible.key, Arc::clone(&visible.activity_ids))),
        );
        if let Some(live) = self.base_layout(&cells, cells.len()) {
            pinned.insert(EntryKey::Live, live);
            activities.insert(
                EntryKey::Live,
                self.displayed_activity_ids(&cells, cells.len()),
            );
        }
        // visible may contain the expanded match. Pin its underlying revision even when
        // the hit has moved offscreen, so selection never retains a temporary expansion.
        if let Some(anchor) = self.search.match_anchor() {
            let index = self.resolve(&cells, anchor);
            let base = self
                .base_layout(&cells, index)
                .unwrap_or_else(|| Arc::new(TextLayout::new(Vec::new(), self.area.width)));
            pinned.insert(anchor.key, base);
        }
        ViewSnapshot {
            aligned_y: self.aligned_cells.as_ref().map(|_| self.rows_area.y),
            cells,
            pinned,
            activities,
            search_live: self
                .snapshot()
                .and_then(|snapshot| snapshot.search_live.clone())
                .or_else(|| self.search.live.clone()),
        }
    }

    /// Hold the exact revision the reader saw across a fresh subscription.
    pub(crate) fn take_for_replay(&mut self, parked: &[Arc<dyn HistoryCell>]) -> Self {
        let following = self.is_following() && self.history.has_unloaded_history();
        if matches!(self.position, Position::Reading(_)) && self.snapshot().is_none() {
            self.held_reading = Some(self.capture_snapshot(parked));
        } else if following && self.aligned_cells.is_none() {
            self.visible.clear();
        }
        std::mem::take(self)
    }

    pub(crate) fn restore_after_replay(
        &mut self,
        replayed: &[Arc<dyn HistoryCell>],
        replay_may_have_output: bool,
        replayed_live: Option<ActiveCellTranscriptKey>,
    ) {
        if !replay_may_have_output {
            self.last_tail = replayed.last().map(EntryKey::cell);
            // The parked display and replayed widget may represent the same stream differently.
            self.live_key = replayed_live.map(|mut key| {
                key.cacheable = false;
                (self.area.width, key)
            });
        }
    }

    /// Keep a live, mutable, or replaced cell revision while reading inside it. Navigation
    /// rejoins current history when it reaches a surviving cell.
    pub(super) fn hold_live_reading(
        &mut self,
        cells: &[Arc<dyn HistoryCell>],
        layout: Arc<TextLayout>,
    ) {
        if self.selection.is_some() {
            return;
        }
        let Position::Reading(anchor) = self.position else {
            self.release_live_reading();
            return;
        };
        let mutable_cell = cells.get(anchor.index).is_some_and(|cell| {
            EntryKey::cell(cell) == anchor.key
                && (!cell.has_stable_transcript_height()
                    || cell.transcript_animation_tick().is_some())
        });
        if anchor.key == EntryKey::Live || mutable_cell {
            if self
                .held_reading
                .as_ref()
                .is_none_or(|snapshot| !snapshot.pinned.contains_key(&anchor.key))
            {
                self.held_reading = None;
                let mut snapshot = self.capture_snapshot(cells);
                if !self.is_search_expanded(anchor.key) {
                    snapshot.pinned.insert(anchor.key, layout);
                }
                self.held_reading = Some(snapshot);
            }
        } else if self.aligned_cells.is_some()
            && !self.search.has_active_query()
            && self.visible_dot_message(cells).is_none()
        {
            // Pause new output on scroll. Stable Find matches already retain their context.
            if self.held_reading.is_none() {
                let mut snapshot = self.capture_snapshot(cells);
                snapshot.pinned.remove(&anchor.key);
                self.held_reading = Some(snapshot);
            }
        } else if self.held_reading.is_some()
            && let Some(index) = cells
                .iter()
                .position(|cell| EntryKey::cell(cell) == anchor.key)
        {
            self.release_live_reading();
            self.position = Position::Reading(Anchor { index, ..anchor });
        }
    }

    /// Search offsets belong to the held revision and must be refreshed when it is released.
    pub(super) fn release_live_reading(&mut self) {
        if self.held_reading.take().is_some() {
            self.invalidate_held_search();
        }
    }

    pub(super) fn rewrap_snapshot(&mut self, width: u16) {
        if let Some(snapshot) = self.snapshot_mut() {
            snapshot
                .pinned
                .retain(|_, layout| layout.dot_frame.is_none());
            for layout in snapshot.pinned.values_mut() {
                *layout = Arc::new(layout.rewrap(width));
            }
            if let Some(layout) = &mut snapshot.search_live {
                *layout = Arc::new(layout.rewrap(width));
            }
        }
    }
}
