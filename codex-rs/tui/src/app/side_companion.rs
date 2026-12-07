//! The unfocused pane projects assistant replies and turn status while the thread event
//! store continues to own replay.

use super::ThreadEventStore;
use super::resize_reflow::trailing_run_start;
use super::thread_views::ThreadView;
use crate::app_event::CapturedSideDisplay;
use crate::app_event::CapturedSideStream;
use crate::app_event::CapturedSideWork;
use crate::git_action_directives::parse_assistant_markdown;
use crate::history_cell;
use crate::history_cell::AgentMarkdownCell;
use crate::history_cell::FinalMessageSeparator;
use crate::history_cell::HistoryCell;
use crate::transcript_view::TranscriptView;
use chrono::Local;
use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::ThreadItemPayload;
use codex_app_server_protocol::TurnStatus;
use codex_protocol::items::AsyncUserInputQuestion;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

pub(super) struct SideCompanion {
    pub(super) display: CapturedSideDisplay,
    pub(super) cells: Vec<Arc<dyn HistoryCell>>,
    pub(super) view: TranscriptView,
    pub(super) answer: Option<SideAnswer>,
    pub(super) parked_tail: usize,
}

pub(super) struct SideAnswer {
    turn_id: String,
    item_id: String,
    pub(super) index: usize,
    pending: String,
}

impl SideAnswer {
    pub(super) fn new((turn_id, item_id): (String, String), index: usize) -> Self {
        Self {
            turn_id,
            item_id,
            index,
            pending: String::new(),
        }
    }

    fn matches(&self, turn_id: &str, item_id: &str) -> bool {
        self.turn_id == turn_id && self.item_id == item_id
    }
}

impl SideCompanion {
    pub(super) fn can_scroll_without_refresh(&self) -> bool {
        self.answer
            .as_ref()
            .is_none_or(|answer| answer.pending.is_empty())
            && self
                .view
                .can_scroll_without_refresh(&self.cells, /*live_key*/ None)
    }

    pub(super) fn capture(view: &mut ThreadView) -> Self {
        let width = view.transcript_view.remaining_area().width.max(1);
        let commit_activity = view.chat_widget.has_completed_tool_activity();
        let (stream, mut display) = view.chat_widget.take_side_display(width);
        // This is the last callback for the retiring view. Commit its finished
        // tool group here so it precedes any trailing stream in the transcript.
        if commit_activity && let Some(cell) = display.active.take() {
            view.insert_history_cell(&mut super::view_history::HistoryOutput::default(), cell);
        }
        view.transcript_view
            .sync_history_tail(&view.transcript_cells);
        let mut answer = None;
        if let Some(stream) = stream {
            let cells = &mut view.transcript_cells;
            let (start, replacement): (_, Arc<dyn HistoryCell>) = match stream {
                CapturedSideStream::Answer { cell, item } => {
                    let start = trailing_run_start::<history_cell::AgentMessageCell>(cells);
                    answer = item.map(|item| SideAnswer::new(item, start));
                    (start, cell)
                }
                CapturedSideStream::Plan(cell) => (
                    trailing_run_start::<history_cell::ProposedPlanStreamCell>(cells),
                    cell,
                ),
            };
            let range = start..cells.len();
            view.transcript_view
                .replace_group(cells, range.clone(), &replacement);
            cells.splice(range, [replacement]);
        }
        view.transcript_view.document_links = false;
        Self {
            display,
            parked_tail: view.transcript_cells.len(),
            cells: std::mem::take(&mut view.transcript_cells),
            view: std::mem::take(&mut view.transcript_view),
            answer,
        }
    }

    pub(super) fn empty(cwd: PathBuf) -> Self {
        Self {
            display: CapturedSideDisplay {
                rendered_completion_turn_ids: Default::default(),
                generated_images: Default::default(),
                active: None,
                auxiliary: Vec::new(),
                draft: Box::default(),
                status_line: None,
                work: None,
                last_completed_agent_message: None,
                cwd,
                visualizations: None,
            },
            cells: Vec::new(),
            view: TranscriptView::default(),
            answer: None,
            parked_tail: 0,
        }
    }

    pub(super) fn apply_notification(
        &mut self,
        notification: &ServerNotification,
        store: &ThreadEventStore,
        new_status: impl FnOnce() -> crate::status_indicator_widget::StatusIndicatorWidget,
    ) -> bool {
        match notification {
            ServerNotification::TurnStarted(event)
                if self
                    .display
                    .work
                    .as_ref()
                    .is_none_or(|work| work.turn_id != event.turn.id) =>
            {
                self.display.work = Some(CapturedSideWork::new(
                    event.turn.id.clone(),
                    new_status(),
                    Duration::ZERO,
                ));
            }
            ServerNotification::AgentMessageDelta(delta)
                if !delta.delta.is_empty() && !store.is_realtime_delegated_turn(&delta.turn_id) =>
            {
                if self
                    .answer
                    .as_ref()
                    .is_some_and(|answer| !answer.matches(&delta.turn_id, &delta.item_id))
                {
                    self.flush_answer();
                    self.answer = None;
                }
                let answer = self.answer.get_or_insert_with(|| {
                    SideAnswer::new(
                        (delta.turn_id.clone(), delta.item_id.clone()),
                        self.cells.len(),
                    )
                });
                answer.pending.push_str(&delta.delta);
            }
            ServerNotification::ItemCompleted(event) => {
                let item = &event.item.payload;
                if store.is_realtime_delegated_turn(&event.turn_id)
                    && crate::chatwidget::is_private_realtime_agent_item(item)
                {
                    return false;
                }
                return self.finish_item(&event.turn_id, item);
            }
            ServerNotification::TurnCompleted(event)
                if event.turn.status != TurnStatus::InProgress =>
            {
                let turn = &event.turn;
                if self.display.active.is_some() {
                    for item in turn.item_payloads() {
                        if matches!(item, ThreadItemPayload::CommandExecution { .. }) {
                            self.finish_item(&turn.id, item);
                        }
                    }
                }
                if turn.status == TurnStatus::Completed
                    && let Some((item, _)) = crate::chatwidget::final_agent_message(
                        turn,
                        store.is_realtime_delegated_turn(&turn.id),
                    )
                    && crate::chatwidget::needs_agent_message(
                        self.display.last_completed_agent_message.as_ref(),
                        &turn.id,
                        item,
                    )
                {
                    self.finish_item(&turn.id, item);
                }
                if self
                    .answer
                    .as_ref()
                    .is_some_and(|answer| answer.turn_id == turn.id)
                {
                    self.flush_answer();
                    self.answer = None;
                }
                self.cells.extend(
                    self.display
                        .generated_images
                        .take(&turn.id)
                        .into_iter()
                        .map(|image| Arc::new(image) as Arc<dyn HistoryCell>),
                );
                let work = self.display.work.take_if(|work| work.turn_id == turn.id);
                if turn.status == TurnStatus::Completed
                    && (work.is_some() || store.active_turn_id() == Some(turn.id.as_str()))
                    && let Some(completion) = FinalMessageSeparator::from_turn_once(
                        turn,
                        &mut self.display.rendered_completion_turn_ids,
                        work.map(|work| work.timer.elapsed_at(Instant::now())),
                        Some(Local::now()),
                    )
                {
                    self.cells.push(Arc::new(completion));
                }
            }
            ServerNotification::ThreadClosed(_) => return self.display.work.take().is_some(),
            _ => return false,
        }
        true
    }

    /// History pages may arrive while a reply or command still owns a slot in the parked transcript.
    pub(super) fn splice_older_cells(
        &mut self,
        range: std::ops::Range<usize>,
        cells: Vec<Arc<dyn HistoryCell>>,
    ) {
        let shift = |index: usize| {
            if index >= range.end {
                index - range.len() + cells.len()
            } else {
                index
            }
        };
        self.parked_tail = shift(self.parked_tail);
        if let Some(answer) = &mut self.answer {
            answer.index = shift(answer.index);
        }
        self.cells.splice(range, cells);
    }

    fn finish_item(&mut self, turn: &str, item: &ThreadItemPayload) -> bool {
        match item {
            ThreadItemPayload::AgentMessage {
                id,
                text,
                questions,
                ..
            } => {
                let replaces = self
                    .answer
                    .as_ref()
                    .is_some_and(|answer| answer.matches(turn, id));
                if !replaces || text.is_empty() {
                    self.flush_answer();
                }
                let finished = self.answer.take_if(|_| replaces);
                if !text.is_empty() {
                    let index = finished.map_or(self.cells.len(), |answer| answer.index);
                    self.write_answer(
                        index,
                        text.clone(),
                        questions.as_deref().unwrap_or_default(),
                    );
                }
                self.display.last_completed_agent_message = Some((turn.to_owned(), id.clone()));
            }
            ThreadItemPayload::ImageGeneration(item)
                if item.status == "completed" && item.saved_path.is_some() =>
            {
                let image = crate::history_cell::new_image_generation_call(
                    item.id.clone(),
                    &item.status,
                    item.revised_prompt.clone(),
                    item.saved_path.clone(),
                );
                self.display.generated_images.record(turn.to_owned(), image);
            }
            ThreadItemPayload::CommandExecution {
                id,
                status,
                exit_code,
                source,
                aggregated_output,
                duration_ms,
                ..
            } => {
                if *status == codex_app_server_protocol::CommandExecutionStatus::InProgress {
                    return false;
                }
                let complete = |cell: &mut crate::exec_cell::ExecCell| {
                    cell.complete_call(
                        id,
                        crate::exec_cell::CommandOutput::from_execution(
                            status.clone(),
                            *exit_code,
                            *source,
                            aggregated_output.clone(),
                        ),
                        Duration::from_millis(duration_ms.unwrap_or_default().max(0) as u64),
                    )
                };
                let active = self.display.active.as_mut().and_then(|active| {
                    active
                        .as_any_mut()
                        .downcast_mut::<crate::exec_cell::ExecCell>()
                });
                let Some(cell) =
                    active.filter(|cell| cell.iter_calls().any(|call| call.call_id == *id))
                else {
                    let Some((index, _, mut group)) =
                        super::activity_groups::pending_command_group(&self.cells, id)
                    else {
                        return false;
                    };
                    complete(&mut group);
                    let group: Arc<dyn HistoryCell> = Arc::new(group);
                    self.view
                        .replace_group(&self.cells, index..index + 1, &group);
                    self.cells[index] = group;
                    return true;
                };
                complete(cell);
                if !cell.is_active()
                    && let Some(active) = self.display.active.take()
                {
                    // Later answer deltas may already have appended a cell after the parked command.
                    self.cells.insert(self.parked_tail, Arc::from(active));
                    if let Some(answer) = &mut self.answer
                        && answer.index >= self.parked_tail
                    {
                        answer.index += 1;
                    }
                }
            }
            _ => return false,
        }
        true
    }

    /// Commit pending deltas at paint time so parsing and wrapping run once per frame.
    pub(super) fn flush_answer(&mut self) {
        let Some(answer) = self
            .answer
            .as_mut()
            .filter(|answer| !answer.pending.is_empty())
        else {
            return;
        };
        let index = answer.index;
        let mut source = self
            .cells
            .get(index)
            .and_then(|cell| cell.copy_source())
            .unwrap_or_default()
            .to_owned();
        source.push_str(&answer.pending);
        answer.pending.clear();
        self.write_answer(index, source, &[]);
    }

    fn write_answer(&mut self, index: usize, source: String, questions: &[AsyncUserInputQuestion]) {
        let cwd = &self.display.cwd;
        let markdown = parse_assistant_markdown(&source, cwd.as_path());
        let cell: Arc<dyn HistoryCell> = Arc::new(AgentMarkdownCell::from_parsed_message(
            markdown.visible_markdown,
            source,
            cwd.as_path(),
            self.display.visualizations.clone(),
            questions,
        ));
        if index == self.cells.len() {
            self.cells.push(cell);
        } else {
            self.view
                .replace_range(&self.cells, index..index + 1, &cell);
            self.cells[index] = cell;
        }
    }
}

#[cfg(test)]
#[path = "side_companion_tests.rs"]
mod tests;
