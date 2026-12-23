//! Summarize tool invocations on the full-screen conversation surface. The transcript, Find,
//! and scrollback retain their original cells, including command output.

use super::*;
use crate::exec_cell::ExecCell;
use crate::history_cell::AgentMarkdownCell;
use crate::history_cell::AgentMessageCell;
use crate::history_cell::FinalMessageSeparator;
use crate::history_cell::ReasoningSummaryCell;
use crate::history_cell::UserHistoryCell;
use crate::history_cell::WebSearchCell;
use crate::history_cell::activity_preview::clipped_line;
use codex_protocol::models::MessagePhase;

#[derive(Clone)]
pub(crate) enum TurnRow {
    Prompt {
        id: String,
        label: String,
    },
    Tools(Arc<ToolGroup>),
    Member {
        distance: usize,
        command: Option<String>,
    },
    Hidden,
}

impl TurnRow {
    pub(crate) fn ids(&self) -> &[String] {
        match self {
            Self::Prompt { id, .. } => std::slice::from_ref(id),
            Self::Tools(group) => &group.ids,
            Self::Member { command, .. } => command.as_slice(),
            Self::Hidden => &[],
        }
    }

    /// Only the first command can share its cell with a separate group control.
    pub(super) fn first_command(&self) -> Option<&String> {
        match self {
            Self::Tools(group) if group.call_count > 1 => group.command.as_ref(),
            _ => None,
        }
    }

    pub(crate) fn layout(
        &self,
        width: u16,
        expanded: bool,
        cell: Option<&dyn HistoryCell>,
        auxiliary: Vec<HyperlinkLine>,
        bidi_layout: bool,
        first_open: bool,
    ) -> TextLayout {
        let (group, command) = match self {
            Self::Tools(group) => (Some(group), &group.command),
            Self::Member { command, .. } => (None, command),
            _ => return TextLayout::new(auxiliary, width),
        };
        let mut lines = Vec::new();
        let mut first = None;
        if (expanded || group.is_none())
            && let Some(cell) = cell
        {
            let nested = self.first_command().is_some();
            let open = if nested { first_open } else { expanded };
            if command.is_some() && open {
                lines = bidi::session_lines(cell.expanded_hyperlink_lines(width), bidi_layout);
            }
            let arrow = if open { "▾" } else { "▸" };
            for call in cell.tool_call_labels() {
                let label = call.replace(char::is_control, " ");
                if command.is_none() {
                    let line = Line::from(format!("      {label}")).dim();
                    lines.push(clipped_line(line, width));
                } else if nested {
                    first = command
                        .as_ref()
                        .map(|id| (id.clone(), format!("{arrow} {label}")));
                } else if group.is_none() {
                    lines.extend(auxiliary);
                    return TextLayout::new(lines, width).with_disclosure_control_at(
                        format!("  {arrow} {label}"),
                        /*source_offset*/ 0,
                    );
                }
            }
        }
        lines.extend(auxiliary);
        let mut layout = TextLayout::new(lines, width);
        let Some(group) = group else { return layout };
        layout.first_command = first;
        let label = group.label();
        let arrow = if expanded {
            "▾"
        } else if group
            .last_call
            .as_ref()
            .is_some_and(|call| call.starts_with("Search"))
        {
            "⌕"
        } else {
            "▸"
        };
        layout.with_disclosure_control_at(format!("{arrow} {label}"), /*source_offset*/ 0)
    }
}

#[derive(Default)]
pub(super) struct TurnDetails {
    preview: bool,
    // Rows follow canonical cell order, followed by one slot for the live tail.
    rows: Vec<Entry>,
    start: usize,
    source: Option<(usize, Option<EntryKey>)>,
    live: (Vec<String>, Vec<String>, bool, usize),
    pending: Vec<(usize, Vec<String>)>,
    indexed_snapshot: bool,
    // Counts before the mutable tail, which is rebuilt whenever live activity changes.
    prior_activity_counts: std::collections::HashMap<String, usize>,
}

struct Entry {
    key: EntryKey,
    parent: Option<usize>,
    awaiting_prompt: bool,
    row: Option<TurnRow>,
}

#[derive(Clone, Default)]
pub(crate) struct ToolGroup {
    anchor: Option<usize>,
    members: Vec<(usize, usize)>,
    command: Option<String>,
    ids: Vec<String>,
    call_count: usize,
    last_call: Option<String>,
    declined: usize,
    explored: usize,
    ran: usize,
}

pub(super) fn is_command(cell: &dyn HistoryCell) -> bool {
    cell.as_any()
        .downcast_ref::<ExecCell>()
        .is_some_and(|exec| !exec.is_exploring_cell())
}

fn summary_ids(cell: &dyn HistoryCell) -> Vec<String> {
    if let Some(search) = cell.as_any().downcast_ref::<WebSearchCell>() {
        vec![format!("web:{}", search.call_id())]
    } else {
        cell.activity_ids()
    }
}

impl ToolGroup {
    // Walk backwards so completion and phase information are known before folding a row.
    fn push(&mut self, rows: &mut [Entry], index: usize, ids: Vec<String>, mut calls: Vec<String>) {
        self.anchor = Some(index);
        self.members.push((index, self.ids.len()));
        let key = rows[index].key;
        rows[index].row = Some(TurnRow::Hidden);
        self.ids
            .extend(ids.into_iter().map(|id| format!("summary:{id}")));
        if key != EntryKey::Live {
            self.ids.push(format!("work:{key:?}"));
        }
        // Cells arrive newest first, but each cell's labels are chronological.
        // Expanded rows read their labels directly from the original cells.
        self.call_count += calls.len();
        if self.last_call.is_none() {
            self.last_call = calls.pop();
        }
    }

    fn finish(&mut self, rows: &mut [Entry], cells: &[Arc<dyn HistoryCell>]) {
        if let Some(anchor) = self.anchor {
            let mut group = std::mem::take(self);
            if group.call_count == 1
                && cells
                    .get(anchor)
                    .and_then(|cell| cell.as_any().downcast_ref::<WebSearchCell>())
                    .is_some_and(WebSearchCell::is_completed)
            {
                rows[anchor].row = None;
                return;
            }
            if group.ids.is_empty() {
                group.ids.push("work:Live".into());
            }
            rows[anchor].row = Some(TurnRow::Tools(Arc::new(group)));
        }
    }

    fn label(&self) -> String {
        let count = self.call_count;
        let (explored, ran) = (self.explored, self.ran);
        if count > 1 && explored + ran == count {
            let noun = if ran == 1 { "command" } else { "commands" };
            return match (explored, ran) {
                (0, _) => format!("Ran {ran} {noun}"),
                (_, 0) => "Explored files".into(),
                _ => format!("Explored files · ran {ran} {noun}"),
            };
        }
        if count > 1 && self.declined == count {
            return format!("Declined {count} commands");
        }
        let mut lines = self.last_call.as_deref().unwrap_or_default().lines();
        let mut label = lines
            .next()
            .unwrap_or_default()
            .replace(char::is_control, " ");
        if lines.next().is_some() {
            label.push_str(" …");
        }
        if count > 1 && self.declined > 0 {
            label = format!("{} declined · {label}", self.declined);
        }
        if count > 1 {
            return format!("{count} tool calls · {label}");
        }
        label
    }
}

impl TurnDetails {
    pub(super) fn child_keys(&self, parent: usize) -> impl Iterator<Item = EntryKey> + '_ {
        self.rows
            .iter()
            .enumerate()
            .filter_map(move |(index, entry)| {
                let member = matches!(entry.row, Some(TurnRow::Member { distance, .. }) if index - distance == parent);
                (entry.parent == Some(parent) || member).then_some(entry.key)
            })
    }

    fn index_turn(
        &mut self,
        cells: &[Arc<dyn HistoryCell>],
        latest: bool,
        snapshot: Option<&ViewSnapshot>,
    ) {
        let rows = &mut self.rows;
        let start = rows.len();
        let has_prompt = cells
            .first()
            .is_some_and(|cell| cell.as_any().is::<UserHistoryCell>());
        let keys = cells
            .iter()
            .map(EntryKey::cell)
            .chain(latest.then_some(EntryKey::Live));
        rows.extend(keys.map(|key| Entry {
            key,
            parent: None,
            awaiting_prompt: false,
            row: None,
        }));
        let rows = &mut rows[start..];
        let mut group = ToolGroup::default();
        if latest && !self.live.0.is_empty() {
            group.declined = self.live.3;
            group.push(rows, cells.len(), self.live.1.clone(), self.live.0.clone());
        }
        let mut completion = None;
        let mut separator = None;
        let mut fold = false;
        let mut hidden_count = 0;
        let mut searches = std::collections::HashSet::new();
        for (index, cell) in cells.iter().enumerate().rev() {
            if crate::thread_transcript::is_hidden_activity_detail(cell) {
                continue;
            }
            // Keep older calls outside the group whose disclosure is pinned on screen.
            if group.anchor.is_some_and(|anchor| {
                snapshot
                    .and_then(|snap| snap.pinned.get(&rows[anchor].key))
                    .is_some_and(|layout| layout.disclosure)
            }) {
                group.finish(rows, cells);
            }
            let any = cell.as_any();
            // A live web search can leave its provisional cell before the completed one.
            if let Some(search) = any.downcast_ref::<WebSearchCell>()
                && !searches.insert(search.call_id())
            {
                rows[index].row = Some(TurnRow::Hidden);
                continue;
            }
            let markdown = any.downcast_ref::<AgentMarkdownCell>();
            let phase = markdown.and_then(|message| message.phase.as_ref());
            let calls = cell.tool_call_labels();
            if let Some(done) = any.downcast_ref::<FinalMessageSeparator>() {
                // /review can complete another turn under the same prompt.
                // A live timestamp can arrive immediately after an untimed replay marker.
                if separator.is_none_or(|(next, _)| next != index + 1)
                    || done.display_label().is_some()
                {
                    separator = Some((index, done));
                }
                fold = false;
            } else if phase == Some(&MessagePhase::FinalAnswer)
                || (!fold
                    && separator.is_some()
                    && ((markdown.is_some() && phase.is_none())
                        || any.is::<crate::history_cell::ProposedPlanCell>()))
            {
                // The immutable preview has no turn metadata. Only there can
                // an explicit final answer stand in for the completion marker.
                fold |= self.preview || separator.is_some();
            } else if fold
                && phase != Some(&MessagePhase::PartialAnswer)
                && (!calls.is_empty()
                    || markdown.is_some()
                    || any.is::<AgentMessageCell>()
                    || any.is::<ReasoningSummaryCell>())
            {
                if self.preview {
                    rows[index].row = Some(TurnRow::Hidden);
                    continue;
                }
                if has_prompt {
                    rows[index].parent = Some(start);
                    hidden_count += calls.len().max(1);
                    if let Some((at, done)) = separator.take() {
                        rows[at].row = Some(TurnRow::Hidden);
                        completion.get_or_insert(done);
                    }
                } else {
                    // Only the leading fragment can gain a prompt from an earlier page.
                    rows[index].awaiting_prompt = start == 0;
                }
            }
            if cell.is_pending_tool() {
                self.pending.push((start + index, calls.clone()));
            }
            // Keep the patch's inline diff disclosure available for approval.
            if calls.is_empty() || any.is::<crate::history_cell::PatchHistoryCell>() {
                group.finish(rows, cells);
            } else {
                let exec = any.downcast_ref::<ExecCell>();
                group.declined += exec.map_or(0, ExecCell::declined_count);
                if let Some(exec) = exec
                    && !exec.is_active()
                    && exec.iter_calls().all(|call| {
                        call.output
                            .as_ref()
                            .is_some_and(|output| output.exit_code == Some(0))
                    })
                {
                    if exec.is_exploring_cell() {
                        group.explored += calls.len();
                    } else {
                        group.ran += calls.len();
                    }
                }
                group.push(rows, index, summary_ids(cell.as_ref()), calls);
            }
        }
        group.finish(rows, cells);

        // A tool can start in one group and finish in another. Assign repeated member
        // IDs in chronological order so a late result never takes the original group's
        // expansion or focus. Rebuild the live tail from the same prefix on every update.
        let mut counts = std::collections::HashMap::new();
        for index in 0..rows.len() {
            let (head, tail) = rows.split_at_mut(index + 1);
            let Some(TurnRow::Tools(group)) = &mut head[index].row else {
                continue;
            };
            let group = Arc::make_mut(group);
            for id in group.ids.iter_mut().rev() {
                if !id.starts_with("summary:") {
                    continue;
                }
                let count = counts.entry(id.clone()).or_insert_with(|| {
                    self.prior_activity_counts
                        .get(id)
                        .copied()
                        .unwrap_or_default()
                });
                if *count > 0 {
                    *id = format!("repeat:{count}:{id}");
                }
                *count += 1;
            }
            // Keep each command in its own history slot so Find, selection, and live
            // output use the same cell as the disclosure. Only the first shares a header.
            let mut members = std::mem::take(&mut group.members);
            let command_id = |(member, id): (usize, usize)| {
                cells
                    .get(member)
                    .map_or(self.live.2, |cell| is_command(cell.as_ref()))
                    .then(|| format!("command:{}", group.ids[id]))
            };
            group.command = members.pop().and_then(command_id);
            if members.is_empty() {
                group.ids.extend(group.command.iter().cloned());
                continue;
            }
            for (member, id) in members {
                let command = command_id((member, id));
                tail[member - index - 1].row = Some(TurnRow::Member {
                    distance: member - index,
                    command,
                });
            }
        }
        if !latest {
            self.prior_activity_counts.extend(counts);
        }
        if hidden_count > 0 {
            let label = completion
                .and_then(FinalMessageSeparator::display_label)
                .unwrap_or_else(|| match hidden_count {
                    1 => "1 previous message".into(),
                    count => format!("{count} previous messages"),
                });
            rows[0].row = Some(TurnRow::Prompt {
                id: format!("turn:{:?}", rows[0].key),
                label,
            });
        }
    }
}

impl TranscriptView {
    pub(crate) fn sync_cloud_preview(&mut self, cells: &[Arc<dyn HistoryCell>], enabled: bool) {
        if enabled && self.turn_details.is_none() {
            self.turn_details = Some(TurnDetails {
                preview: true,
                ..Default::default()
            });
        }
        self.sync_turn_details(cells, enabled, /*active*/ None);
    }

    pub(crate) fn sync_live_tool_summary(
        &mut self,
        cells: &[Arc<dyn HistoryCell>],
        enabled: bool,
        active: Option<&dyn HistoryCell>,
    ) -> (Option<TurnRow>, bool) {
        self.sync_turn_details(cells, enabled, active);
        let summary = self.turn_row(cells, cells.len());
        let ids = summary.as_ref().map_or_else(
            || active.map_or_else(Vec::new, HistoryCell::activity_ids),
            |row| row.ids().to_vec(),
        );
        let expanded = self.sync_live_activity(cells, ids) && self.mode == HistoryRenderMode::Rich;
        (summary, expanded)
    }

    pub(crate) fn invalidate_turn_details_from(&mut self, index: usize) {
        if let Some(details) = &mut self.turn_details {
            details.source = None;
            if index < details.start {
                details.start = 0;
            }
        }
    }

    pub(crate) fn sync_turn_details(
        &mut self,
        cells: &[Arc<dyn HistoryCell>],
        enabled: bool,
        active: Option<&dyn HistoryCell>,
    ) {
        if self.turn_details.is_some() != enabled {
            self.selection = None;
            self.select_mode = None;
            self.copy_mode = None;
            self.disclosure.focused = None;
            self.live_key = None;
            self.cache.clear();
            self.release_live_reading();
            self.turn_details = enabled.then(TurnDetails::default);
        }
        let snapshot = self
            .selection
            .as_ref()
            .map(|s| &s.snapshot)
            .or(self.held_reading.as_ref());
        let Some(details) = &mut self.turn_details else {
            return;
        };
        let held = snapshot.map(|snapshot| snapshot.cells.as_ref());
        // Appended calls keep their canonical ids while the snapshot paints its pinned rows.
        let replaced_history = held.filter(|held| {
            cells.get(..held.len()).is_none_or(|prefix| {
                prefix.last().map(EntryKey::cell) != held.last().map(EntryKey::cell)
            })
        });
        if details.indexed_snapshot && held.is_none() {
            details.start = 0;
            details.source = None;
            details.indexed_snapshot = false;
        }
        if replaced_history.is_some() && details.source.is_some() {
            return;
        }
        let cells = replaced_history.unwrap_or(cells);
        let source = (cells.len(), cells.last().map(EntryKey::cell));
        let live = active
            .map(|cell| {
                let declined = cell
                    .as_any()
                    .downcast_ref::<ExecCell>()
                    .map_or(0, ExecCell::declined_count);
                (
                    cell.tool_call_labels(),
                    summary_ids(cell),
                    is_command(cell),
                    declined,
                )
            })
            .unwrap_or_default();
        let changed_tool = details.pending.iter().any(|(index, labels)| {
            cells
                .get(*index)
                .is_none_or(|cell| cell.tool_call_labels() != *labels)
        });
        if details.source == Some(source) && details.live == live && !changed_tool {
            return;
        }
        if replaced_history.is_none() {
            details.live = live;
        }
        let mut start = details.start;
        if changed_tool
            || cells.get(start).map(EntryKey::cell)
                != details.rows.get(start).map(|entry| entry.key)
        {
            start = 0;
        }
        if start == 0 {
            details.prior_activity_counts.clear();
        }
        details.rows.truncate(start);
        details.pending.retain(|(index, _)| *index < start);
        let retained_end = held.map(<[_]>::len);
        let prompts = (start + 1..cells.len())
            .filter(|&i| Some(i) == retained_end || cells[i].as_any().is::<UserHistoryCell>());
        for end in prompts.chain([cells.len()]) {
            details.start = start;
            details.index_turn(&cells[start..end], end == cells.len(), snapshot);
            start = end;
        }
        details.indexed_snapshot = held.is_some();
        details.source = Some(source);
        // A standalone command gaining a sibling adds a second control at offset zero.
        if let Some(top) = self.visible.first()
            && top.layout.disclosure_row() == Some(top.row)
            && top.layout.first_command.is_none()
            && self
                .turn_row(cells, top.index)
                .is_some_and(|row| row.first_command().is_some())
        {
            let key = self.entry_key(cells, top.index);
            self.disclosure.anchor_control.get_or_insert((key, 0));
        }
        self.live_key = None;
        self.cache.clear_summaries();
    }

    pub(crate) fn turn_row(&self, cells: &[Arc<dyn HistoryCell>], index: usize) -> Option<TurnRow> {
        if self.detailed || self.mode != HistoryRenderMode::Rich {
            return None;
        }
        let details = self.turn_details.as_ref()?;
        let key = cells.get(index).map_or(EntryKey::Live, EntryKey::cell);
        let entry = details.rows.get(index).filter(|entry| entry.key == key)?;
        // A failed or exhausted page can leave these cells without a prompt.
        if self.preloaded_cloud
            && entry.awaiting_prompt
            && (self.history == TranscriptHistoryState::Partial || self.is_loading_history())
        {
            return Some(TurnRow::Hidden);
        }
        if let Some(parent) = entry.parent
            && let Some(TurnRow::Prompt { id, .. }) = &details.rows[parent].row
            && !self.disclosure.expanded.contains(id)
        {
            return Some(TurnRow::Hidden);
        }
        if let Some(TurnRow::Member { distance, .. }) = &entry.row
            && let Some(TurnRow::Tools(group)) = &details.rows[index - distance].row
            && !self.disclosure.is_expanded(&group.ids)
        {
            return Some(TurnRow::Hidden);
        }
        entry.row.clone()
    }
}

#[cfg(test)]
#[path = "turn_details_tests.rs"]
mod tests;
