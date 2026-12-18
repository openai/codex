//! Inline editing for asynchronous questions. Legacy request_user_input keeps its own overlay.
//! Local submissions and committed desktop replies remove questions; arrival never steals focus.
//! Completion keeps requests with local drafts answerable until another turn starts.

use crate::app_event_sender::AppEventSender;
use crate::bottom_pane::CancellationEvent;
use crate::bottom_pane::ChatComposer;
use crate::bottom_pane::ChatComposerConfig;
use crate::bottom_pane::InputResult;
use crate::bottom_pane::bottom_pane_view::BottomPaneView;
use crate::bottom_pane::chat_composer::ComposerDraft;
use crate::bottom_pane::scroll_state::ScrollState;
use crate::bottom_pane::selection_popup_common::GenericDisplayRow;
use crate::bottom_pane::selection_popup_common::styled_row_lines;
use crate::key_hint::KeyBindingListExt;
use crate::keymap::KeymapContext;
use crate::keymap::ListAction;
use crate::keymap::RuntimeKeymap;
use crate::markdown::render_markdown_for_viewport;
use crate::terminal_hyperlinks::HyperlinkLine;
use crate::terminal_hyperlinks::prefix_hyperlink_lines;
use codex_protocol::items::AsyncUserInputQuestion;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyEventKind;
use ratatui::text::Line;
use std::collections::HashSet;
use std::time::Duration;
use unicode_width::UnicodeWidthStr;

mod input;
mod layout;
mod options;
mod render;
mod state;

const OTHER_OPTION_LABEL: &str = "Other";
pub(super) const TIP_SEPARATOR: &str = "   ";
pub(super) const DESIRED_SPACERS_BETWEEN_SECTIONS: u16 = 2;

// Focus alone leaves a question unanswered. Explicit movement can select a
// choice outside the viewport, which remains ineligible until fully displayed.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DraftAnswer {
    Empty,
    Freeform,
    Choice(String),
    UnreadChoice,
}

#[derive(Debug, Clone, PartialEq)]
struct PendingQuestion {
    message_id: String,
    question_id: String,
    question: AsyncUserInputQuestion,
    options_state: ScrollState,
    answer: DraftAnswer,
    queue_answer: bool,
    draft: ComposerDraft,
}

/// Locally retained async questions; replayed message IDs cannot resurrect handled answers.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct QuestionState {
    pending: Vec<PendingQuestion>,
    current_idx: usize,
    expanded: bool,
    seen_ids: HashSet<String>,
    /// Turn that owned the async editor when the thread was left.
    pub(crate) async_turn_id: Option<String>,
    pub(crate) async_turn_started_at: Option<i64>,
    answered_ids: HashSet<String>,
    completed_turn: Option<String>,
}

pub(crate) struct QuestionSubmission {
    pub(crate) text: String,
    pub(crate) question_ids: Vec<String>,
    pub(crate) queued: bool,
}

pub(crate) struct AsyncQuestions {
    app_event_tx: AppEventSender,
    state: QuestionState,
    pub(crate) expanded: bool,
    pub(crate) has_queued_messages: bool,
    pub(crate) delivery_enabled: bool,
    pub(crate) submission: Option<QuestionSubmission>,
    // The parent supplies its delivery decision when laying out the footer.
    pub(crate) queue_on_submit: std::cell::Cell<bool>,
    // A page change or receipt can turn Next into Send between terminal frames.
    needs_redraw: std::cell::Cell<bool>,
    option_viewport: std::cell::RefCell<options::OptionViewport>,
    keymap: RuntimeKeymap,
    // Ignore autorepeat from the number key that chose an option or opened Other.
    choice_key: Option<KeyCode>,
    pub(super) composer: ChatComposer,
}

impl AsyncQuestions {
    pub(crate) fn new(
        app_event_tx: AppEventSender,
        has_input_focus: bool,
        enhanced_keys_supported: bool,
        disable_paste_burst: bool,
        keymap: RuntimeKeymap,
    ) -> Self {
        let mut composer = ChatComposer::new_with_config(
            has_input_focus,
            app_event_tx.clone(),
            enhanced_keys_supported,
            "Type your answer".into(),
            disable_paste_burst,
            ChatComposerConfig {
                reset_vim_on_submission: false,
                ..ChatComposerConfig::plain_text()
            },
        );
        composer.set_keymap_bindings(&keymap);
        composer.set_footer_hint_override(Some(Vec::new()));
        Self {
            app_event_tx,
            state: QuestionState::default(),
            expanded: false,
            has_queued_messages: false,
            delivery_enabled: true,
            submission: None,
            queue_on_submit: Default::default(),
            needs_redraw: Default::default(),
            option_viewport: Default::default(),
            keymap,
            choice_key: None,
            composer,
        }
    }

    pub(super) fn current_question(&self) -> Option<&AsyncUserInputQuestion> {
        self.current_answer().map(|answer| &answer.question)
    }

    fn current_answer_mut(&mut self) -> Option<&mut PendingQuestion> {
        self.state.pending.get_mut(self.state.current_idx)
    }

    fn current_answer(&self) -> Option<&PendingQuestion> {
        self.state.pending.get(self.state.current_idx)
    }

    pub(super) fn progress_prefix_text(&self) -> String {
        let current = self.state.current_idx + 1;
        let total = self.unanswered_count();
        format!("{current} of {total}")
    }

    pub(super) fn progress(&self, width: usize) -> Line<'static> {
        use ratatui::style::Stylize;
        let count = self.progress_prefix_text();
        if width < "Questions · ".width() + count.width() {
            return count.dim().into();
        }
        Line::from(vec!["Questions".bold(), format!(" · {count}").dim()])
    }

    fn options(&self) -> &[String] {
        self.current_question()
            .and_then(|q| q.options.as_deref())
            .unwrap_or_default()
    }

    fn has_options(&self) -> bool {
        !self.options().is_empty()
    }

    fn options_len(&self) -> usize {
        self.options().len() + usize::from(self.has_options())
    }

    fn option_index_for_digit(&self, ch: char) -> Option<usize> {
        let idx = ch.to_digit(10)?.checked_sub(1)? as usize;
        (idx < self.options_len()).then_some(idx)
    }

    fn selected_option_index(&self) -> Option<usize> {
        self.current_answer()
            .and_then(|answer| answer.options_state.selected_idx)
    }

    pub(super) fn wrapped_question_lines(&self, width: u16) -> Vec<HyperlinkLine> {
        self.current_question()
            .map(|question| render_markdown_for_viewport(&question.title, width))
            .unwrap_or_default()
    }

    fn focus_is_notes(&self) -> bool {
        !self.has_options() || self.other_selected()
    }

    pub(super) fn option_rows(&self, width: u16) -> Vec<Vec<HyperlinkLine>> {
        if !self.has_options() {
            return Vec::new();
        }
        let other = self.other_label();
        self.options()
            .iter()
            .chain((!self.other_selected()).then_some(&other))
            .enumerate()
            .map(|(index, label)| {
                let prefix = if self.selected_option_index() == Some(index) {
                    '›'
                } else {
                    ' '
                };
                let number = index + 1;
                let prefix = format!("{prefix} {number}. ");
                let indent = prefix.width();
                let is_choice = index < self.options().len();
                let mut row = GenericDisplayRow {
                    name: format!("{prefix}{label}"),
                    wrap_indent: Some(indent),
                    selection_style: is_choice.then(super::picker_style::selection_style),
                    ..Default::default()
                };
                if is_choice && usize::from(width) > indent {
                    let lines = render_markdown_for_viewport(label, width - indent as u16);
                    row.wrapped_name =
                        prefix_hyperlink_lines(lines, prefix.into(), " ".repeat(indent).into());
                }
                styled_row_lines(
                    &row,
                    self.selected_option_index() == Some(index),
                    /*desc_col*/ 0,
                    width,
                    Default::default(),
                )
            })
            .collect()
    }

    pub(super) fn answer_height(&self, width: u16, lines: &[Vec<HyperlinkLine>]) -> u16 {
        let named_height = lines.iter().map(Vec::len).sum::<usize>();
        let input_height = if !self.has_options() {
            self.composer.inline_input_height(width).clamp(1, 8)
        } else if self.other_selected() {
            let prefix = self.other_prefix_width(width);
            self.composer
                .inline_input_height(width.saturating_sub(prefix).max(1))
                .clamp(1, 8)
        } else {
            0
        };
        u16::try_from(named_height)
            .unwrap_or(u16::MAX)
            .saturating_add(input_height)
    }

    fn save_current_draft(&mut self) {
        self.composer.flush_pending_input();
        if self.focus_is_notes() {
            let draft = self.composer.snapshot_draft();
            if let Some(page) = self.current_answer_mut() {
                // Classify pasted text when saving a page, never on every footer render.
                page.answer = if draft.text_with_pending().trim().is_empty() {
                    DraftAnswer::Empty
                } else {
                    DraftAnswer::Freeform
                };
                page.draft = draft;
            }
        } else if self
            .current_answer()
            .is_some_and(|page| page.answer == DraftAnswer::UnreadChoice)
        {
            self.save_visible_choice();
        }
    }

    fn save_visible_choice(&mut self) -> bool {
        let Some(index) = self.selected_option_index() else {
            return false;
        };
        if !self.option_fully_seen(index) {
            return false;
        }
        let Some(label) = self.options().get(index).filter(|s| !s.trim().is_empty()) else {
            return false;
        };
        self.state.pending[self.state.current_idx].answer = DraftAnswer::Choice(label.clone());
        true
    }

    fn restore_current_draft(&mut self) {
        self.option_viewport.take();
        self.sync_composer_placeholder();
        let draft = self
            .current_answer()
            .map(|answer| answer.draft.clone())
            .unwrap_or_default();
        self.composer.restore_inline_draft(draft);
    }

    fn other_placeholder(&self) -> &'static str {
        if self
            .options()
            .iter()
            .any(|label| label.eq_ignore_ascii_case("Other"))
        {
            "Other (write an answer)"
        } else {
            OTHER_OPTION_LABEL
        }
    }

    fn sync_composer_placeholder(&mut self) {
        let text = if self.other_selected() {
            self.other_placeholder()
        } else {
            "Type your answer"
        };
        self.composer.set_placeholder_text(text.to_string());
    }

    pub(crate) fn unanswered_count(&self) -> usize {
        self.state.pending.len()
    }
}

#[cfg(test)]
#[path = "state_tests.rs"]
mod tests;
