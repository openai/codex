//! Composer-side Ctrl+R reverse history search state and rendering helpers.
//!
//! The persistent and local history stores live in `chat_composer_history`, but the composer owns
//! the active search session because it has to snapshot/restore the editable draft and Vim edit
//! state, preview matches in the textarea, and render the footer prompt while the footer line is
//! acting as the search input.
//!
//! This module is responsible for the UI-facing lifecycle of a search session: recognizing the
//! keys that enter and drive search mode, keeping the footer query separate from the textarea
//! preview, restoring the saved draft on cancellation, and translating history search results into
//! composer-visible state. It deliberately does not decide which history entries
//! match, how duplicate results are skipped, or when persistent history should be fetched; those
//! traversal invariants stay with `ChatComposerHistory`.
//!
//! A search session starts idle with an empty footer query, so opening Ctrl+R never previews the
//! latest history entry by itself. Typing or pasting a query restarts traversal from newest to oldest,
//! repeated Ctrl+R/Up and Ctrl+S/Down move between unique matches, `Enter` accepts the current
//! preview as an editable draft, and `Esc` or Ctrl+C restores the saved draft, including background
//! updates since search started. Buffered keys are integrated before that snapshot without reclassifying them as
//! an explicit paste. Only accepting a nonempty preview dismisses any unused Astra sparkle opportunity.
//! Background draft updates stay hidden during search. Cancellation restores those updates;
//! accepting a match replaces the saved draft, including any recovered answers.
//! Explicit fresh draft replacements discard the saved draft and end search.

#[path = "history_search_draft.rs"]
mod draft;

use std::ops::Range;

use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyEventKind;
use crossterm::event::KeyModifiers;
use ratatui::layout::Rect;
use ratatui::style::Stylize;
use ratatui::text::Line;
use ratatui::text::Span;
use unicode_segmentation::UnicodeSegmentation;

use super::super::chat_composer_history::HistorySearchDirection;
use super::super::chat_composer_history::HistorySearchResult;
use super::super::footer::reset_mode_after_activity;
use super::super::textarea::VimPersistentState;
use super::ActivePopup;
use super::ChatComposer;
use super::ComposerDraft;
use super::InputResult;
use super::edit_history::EditHistory;
use crate::app_event::AppEvent;
use crate::key_hint;
use crate::key_hint::KeyBinding;
use crate::key_hint::KeyBindingListExt;
use crate::key_hint::has_ctrl_or_alt;
use crate::ui_consts::FOOTER_INDENT_COLS;

/// Active composer-owned state for one Ctrl+R search interaction.
///
/// The session is created only by [`ChatComposer::begin_history_search`] and is cleared only by
/// accepting, canceling, or replacing the search mode. It stores the cancellation draft and Vim
/// edit state separately from the footer query and preview so background edits stay hidden.
#[derive(Debug)]
pub(super) struct HistorySearchSession {
    /// Saved draft to restore on cancellation, including background updates.
    original_draft: ComposerDraft,
    /// Freeze the fallback only when background edits diverge from the saved draft.
    preview_draft: Option<ComposerDraft>,
    /// Same-draft Vim edits to restore when a temporary preview is canceled.
    original_edit_history: EditHistory,
    /// Active and completed Vim commands suspended during temporary draft replacement.
    original_vim_state: VimPersistentState,
    /// Footer-owned query text typed or pasted while Ctrl+R search is active.
    pub(super) query: String,
    /// User-visible search status used to choose footer hints and composer preview behavior.
    status: HistorySearchStatus,
}

impl HistorySearchSession {
    fn preview_draft(&self) -> &ComposerDraft {
        self.preview_draft.as_ref().unwrap_or(&self.original_draft)
    }

    /// Renders newlines and tabs as visible markers for the footer and cursor placement.
    /// Matching continues to use the original query.
    fn display_query(&self) -> String {
        self.query.replace('\n', "↵").replace('\t', "⇥")
    }
}

/// User-visible phase of the active Ctrl+R search session.
///
/// Search keeps the footer query and composer preview separate: `Idle` shows the frozen fallback
/// draft, `Searching` waits for persistent history, `Match` previews a found entry, and `NoMatch`
/// restores the frozen fallback while leaving the search input open for more typing.
#[derive(Clone, Debug)]
enum HistorySearchStatus {
    Idle,
    Searching,
    Match,
    NoMatch,
}

impl ChatComposer {
    #[cfg(test)]
    pub(in crate::bottom_pane) fn history_search_active(&self) -> bool {
        self.history_search.is_some()
    }

    /// Returns whether a key event should open reverse history search or step to an older match.
    ///
    /// The check accepts both normal Ctrl+R reports and the raw control character variant that
    /// some terminals emit. Callers should only use this before generic text handling; treating the
    /// raw control character as ordinary input would insert an invisible byte into the search query
    /// or composer draft.
    pub(super) fn is_history_search_key(key_event: &KeyEvent, bindings: &[KeyBinding]) -> bool {
        bindings.is_pressed(*key_event)
    }

    fn is_history_search_forward_key(key_event: &KeyEvent, bindings: &[KeyBinding]) -> bool {
        bindings.is_pressed(*key_event)
    }

    /// Opens footer-owned reverse history search without previewing history yet.
    ///
    /// Entering search mode first integrates already-classified paste-burst text with
    /// [`Self::apply_paste`], then snapshots the full composer draft, clears any file/search popup
    /// state, and resets history traversal. The first visible match is produced only after the
    /// footer query becomes non-empty, which keeps Ctrl+R from replacing an empty composer with
    /// the latest prompt before the user has searched for anything.
    pub(super) fn begin_history_search(&mut self) -> (InputResult, bool) {
        if let Some(pasted) = self.draft.paste_burst.flush_before_modified_input() {
            self.apply_paste(pasted);
        }
        self.draft.paste_burst.clear_window_after_non_char();

        if self.popups.current_file_query.is_some() {
            self.app_event_tx
                .send(AppEvent::StartFileSearch(String::new()));
            self.popups.current_file_query = None;
        }
        self.popups.active = ActivePopup::None;
        self.attachments.clear_remote_image_selection();
        let original_draft = self.snapshot_draft();
        let original_edit_history = std::mem::take(&mut self.edit_history);
        let mut original_vim_state = VimPersistentState::default();
        self.draft
            .textarea
            .swap_vim_persistent_state(&mut original_vim_state);
        self.history_search = Some(HistorySearchSession {
            preview_draft: None,
            original_draft,
            original_edit_history,
            original_vim_state,
            query: String::new(),
            status: HistorySearchStatus::Idle,
        });
        self.history.reset_search();
        (InputResult::None, true)
    }

    /// Handles every key while the footer is acting as the history search input.
    ///
    /// The method consumes search-mode keys before normal composer editing sees them. It guarantees
    /// that `Esc` and Ctrl+C restore the original draft, `Enter` only accepts an actual match, plain
    /// characters edit the footer query, and navigation keys delegate traversal to
    /// `ChatComposerHistory`. Calling this when no search session exists is harmless for ignored
    /// keys but would make query-edit branches no-op, so route here only after
    /// `history_search.is_some()` has been established.
    pub(super) fn handle_history_search_key(&mut self, key_event: KeyEvent) -> (InputResult, bool) {
        if key_event.kind == KeyEventKind::Release {
            return (InputResult::None, false);
        }

        if Self::is_history_search_key(&key_event, &self.keymap.composer.history_search_previous)
            || matches!(key_event.code, KeyCode::Up)
        {
            let result = self.history_search_in_direction(HistorySearchDirection::Older);
            return (result, true);
        }

        if Self::is_history_search_forward_key(
            &key_event,
            &self.keymap.composer.history_search_next,
        ) || matches!(key_event.code, KeyCode::Down)
        {
            let result = self.history_search_in_direction(HistorySearchDirection::Newer);
            return (result, true);
        }

        match key_event {
            KeyEvent {
                code: KeyCode::Esc, ..
            } => {
                self.cancel_history_search();
                (InputResult::None, true)
            }
            KeyEvent {
                code: KeyCode::Char(c),
                modifiers,
                ..
            } if modifiers.contains(KeyModifiers::CONTROL) && c.eq_ignore_ascii_case(&'c') => {
                self.cancel_history_search();
                (InputResult::None, true)
            }
            KeyEvent {
                code: KeyCode::Char('\u{0003}'),
                modifiers: KeyModifiers::NONE,
                ..
            } => {
                self.cancel_history_search();
                (InputResult::None, true)
            }
            KeyEvent {
                code: KeyCode::Enter,
                modifiers: KeyModifiers::NONE,
                ..
            } => {
                if self
                    .history_search
                    .as_ref()
                    .is_some_and(|search| matches!(search.status, HistorySearchStatus::Match))
                {
                    self.history_search = None;
                    if !self.is_empty() {
                        self.dismiss_sparkle();
                    }
                    self.history.reset_search();
                    self.footer.mode = reset_mode_after_activity(self.footer.mode);
                    self.move_cursor_to_end();
                }
                (InputResult::None, true)
            }
            KeyEvent {
                code: KeyCode::Backspace,
                ..
            }
            | KeyEvent {
                code: KeyCode::Char('h'),
                modifiers: KeyModifiers::CONTROL,
                ..
            } => {
                self.update_history_search_query(|query| {
                    query.pop();
                });
                (InputResult::None, true)
            }
            KeyEvent {
                code: KeyCode::Char('u'),
                modifiers: KeyModifiers::CONTROL,
                ..
            } => {
                self.update_history_search_query(String::clear);
                (InputResult::None, true)
            }
            KeyEvent {
                code: KeyCode::Char(ch),
                modifiers,
                ..
            } if !has_ctrl_or_alt(modifiers) => {
                self.update_history_search_query(|query| query.push(ch));
                (InputResult::None, true)
            }
            _ => (InputResult::None, true),
        }
    }

    fn history_search_in_direction(&mut self, direction: HistorySearchDirection) -> InputResult {
        let Some((query, original_draft)) = self
            .history_search
            .as_ref()
            .map(|search| (search.query.clone(), search.preview_draft().clone()))
        else {
            return InputResult::None;
        };
        if query.is_empty() {
            self.history.reset_search();
            if let Some(search) = self.history_search.as_mut() {
                search.status = HistorySearchStatus::Idle;
            }
            self.with_sparkle_history_preview(|composer| composer.restore_draft(original_draft));
            return InputResult::None;
        }
        let result = self.history.search(
            &query,
            direction,
            /*restart*/ false,
            &self.app_event_tx,
        );
        self.apply_history_search_result(result);
        InputResult::None
    }

    /// Edits the footer query and restarts history traversal from the newest entry.
    /// An empty query restores the original draft and leaves search open.
    pub(super) fn update_history_search_query(&mut self, edit: impl FnOnce(&mut String)) {
        let Some(search) = self.history_search.as_mut() else {
            return;
        };
        edit(&mut search.query);
        search.status = HistorySearchStatus::Searching;
        let query = search.query.clone();
        let original_draft = search.preview_draft().clone();
        self.with_sparkle_history_preview(|composer| composer.restore_draft(original_draft));
        if query.is_empty() {
            self.history.reset_search();
            if let Some(search) = self.history_search.as_mut() {
                search.status = HistorySearchStatus::Idle;
            }
            return;
        }
        let result = self.history.search(
            &query,
            HistorySearchDirection::Older,
            /*restart*/ true,
            &self.app_event_tx,
        );
        self.apply_history_search_result(result);
    }

    /// Cancels active history search and restores the draft from before search mode opened.
    ///
    /// This clears normal history navigation as well as search traversal because previewing a match
    /// temporarily updates the shared history cursor. Callers that handle global cancellation, such
    /// as Ctrl+C, should use the boolean result to consume the key without also clearing the
    /// restored draft or triggering quit/interrupt behavior.
    pub(crate) fn cancel_history_search(&mut self) -> bool {
        let Some(mut search) = self.history_search.take() else {
            return false;
        };
        self.history.reset_navigation();
        self.footer.mode = reset_mode_after_activity(self.footer.mode);
        self.with_sparkle_history_preview(|composer| composer.restore_draft(search.original_draft));
        self.edit_history = search.original_edit_history;
        self.draft
            .textarea
            .swap_vim_persistent_state(&mut search.original_vim_state);
        true
    }

    /// Applies a traversal result to the composer preview and search status.
    ///
    /// `Found` previews the matching entry, `Pending` keeps the footer in a waiting state while an
    /// async persistent entry lookup is outstanding, `AtBoundary` preserves the current match, and
    /// `NotFound` restores the original draft while keeping the query available for further edits,
    /// and `Unavailable` does the same without claiming there was no match. Treating `AtBoundary`
    /// like `NotFound` would produce the visible "no match" flicker at the end of a one-result
    /// search and desynchronize Up/Down counts.
    pub(super) fn apply_history_search_result(&mut self, result: HistorySearchResult) {
        match result {
            HistorySearchResult::Found(entry) => {
                if let Some(search) = self.history_search.as_mut() {
                    search.status = HistorySearchStatus::Match;
                }
                self.with_sparkle_history_preview(|composer| composer.apply_history_entry(entry));
            }
            HistorySearchResult::Pending => {
                if let Some(search) = self.history_search.as_mut() {
                    search.status = HistorySearchStatus::Searching;
                }
            }
            HistorySearchResult::AtBoundary => {
                if let Some(search) = self.history_search.as_mut() {
                    search.status = HistorySearchStatus::Match;
                }
            }
            result @ (HistorySearchResult::NotFound | HistorySearchResult::Unavailable) => {
                let original_draft = self
                    .history_search
                    .as_ref()
                    .map(|search| search.preview_draft().clone());
                if let Some(search) = self.history_search.as_mut() {
                    search.status = if matches!(result, HistorySearchResult::NotFound) {
                        HistorySearchStatus::NoMatch
                    } else {
                        HistorySearchStatus::Idle
                    };
                }
                if let Some(original_draft) = original_draft {
                    self.with_sparkle_history_preview(|composer| {
                        composer.restore_draft(original_draft)
                    });
                }
            }
        }
    }

    fn with_sparkle_history_preview(&mut self, preview: impl FnOnce(&mut Self)) {
        let previous = self.sparkle.history_preview;
        self.sparkle.history_preview = true;
        preview(self);
        self.sparkle.history_preview = previous;
    }

    /// Builds the footer line shown while reverse history search is active.
    ///
    /// The footer displays the query as the editable field and uses the status to decide whether
    /// to show searching, match actions, or no-match feedback. Newlines and tabs use visible markers
    /// while matching keeps the original query. The line is intentionally separate from cursor
    /// placement so rendering can fall back to normal footer layout if a small terminal cannot
    /// allocate a distinct hint row.
    pub(super) fn history_search_footer_line(&self) -> Option<Line<'static>> {
        let search = self.history_search.as_ref()?;
        let mut line = Line::from(vec![
            "reverse-i-search: ".dim(),
            search.display_query().cyan(),
        ]);
        match search.status {
            HistorySearchStatus::Idle => {}
            HistorySearchStatus::Searching => line.push_span("  searching".dim()),
            HistorySearchStatus::Match => {
                line.push_span("  ".dim());
                line.push_span(Self::history_search_action_key_span(KeyCode::Enter));
                line.push_span(" accept".dim());
                line.push_span(" · ".dim());
                line.push_span(Self::history_search_action_key_span(KeyCode::Esc));
                line.push_span(" cancel".dim());
            }
            HistorySearchStatus::NoMatch => line.push_span("  no match".red()),
        }
        Some(line)
    }

    fn history_search_action_key_span(key: KeyCode) -> Span<'static> {
        Span::from(key_hint::plain(key))
    }

    /// Returns byte ranges that should be highlighted in the current composer preview.
    ///
    /// Highlights are only exposed while a matched history entry is being previewed. Once the user
    /// accepts with `Enter`, the search session is cleared and this returns an empty set so the
    /// accepted text becomes an ordinary editable draft again.
    pub(super) fn history_search_highlight_ranges(&self) -> Vec<Range<usize>> {
        let Some(search) = self.history_search.as_ref() else {
            return Vec::new();
        };
        if !matches!(search.status, HistorySearchStatus::Match) || search.query.is_empty() {
            return Vec::new();
        }
        let prefix_len = usize::from(self.draft.is_bash_mode);
        Self::case_insensitive_match_ranges(&self.current_text(), &search.query, prefix_len)
            .into_iter()
            .filter_map(|range| {
                let start = range.start.saturating_sub(prefix_len);
                let end = range.end.saturating_sub(prefix_len);
                (start < end).then_some(start..end)
            })
            .collect()
    }

    fn case_insensitive_match_ranges(
        text: &str,
        query: &str,
        prefix_len: usize,
    ) -> Vec<Range<usize>> {
        if query.is_empty() {
            return Vec::new();
        }

        let query_lower = query
            .chars()
            .flat_map(char::to_lowercase)
            .collect::<String>();
        if query_lower.is_empty() {
            return Vec::new();
        }

        let mut folded = String::new();
        let mut folded_spans: Vec<(Range<usize>, Range<usize>)> = Vec::new();
        // The bash prompt is rendered separately and cannot share a grapheme with the textarea.
        let graphemes = text[..prefix_len].grapheme_indices(true).chain(
            text[prefix_len..]
                .grapheme_indices(true)
                .map(|(start, grapheme)| (prefix_len + start, grapheme)),
        );
        for (original_start, grapheme) in graphemes {
            let original_range = original_start..original_start + grapheme.len();
            for lower in grapheme.chars().flat_map(char::to_lowercase) {
                let folded_start = folded.len();
                folded.push(lower);
                folded_spans.push((folded_start..folded.len(), original_range.clone()));
            }
        }

        let mut ranges = Vec::new();
        let mut search_from = 0;
        // Use two-pointer method to find matches in linear time.
        let mut start_span = 0;
        let mut end_span = 0;
        while search_from <= folded.len()
            && let Some(relative_start) = folded[search_from..].find(&query_lower)
        {
            let folded_start = search_from + relative_start;
            let folded_end = folded_start + query_lower.len();
            while folded_spans[start_span].0.end <= folded_start {
                start_span += 1;
            }
            while folded_spans[end_span].0.end < folded_end {
                end_span += 1;
            }
            let range = folded_spans[start_span].1.start..folded_spans[end_span].1.end;
            if ranges.last() != Some(&range) {
                ranges.push(range);
            }
            search_from = folded_end;
        }
        ranges
    }

    /// Returns the screen cursor position for the footer query when search mode is active.
    ///
    /// The cursor tracks the end of the footer query rather than the textarea preview. If the
    /// footer area is collapsed or too narrow, the x coordinate is clamped inside the hint rect so
    /// terminal backends do not receive an off-screen cursor position.
    pub(super) fn history_search_cursor_pos(&self, hint_rect: Rect) -> Option<(u16, u16)> {
        self.history_search.as_ref()?;
        if hint_rect.is_empty() {
            return None;
        }

        let indent = (FOOTER_INDENT_COLS as u16).min(hint_rect.width.saturating_sub(1));
        self.history_search_query_cursor_pos(Rect {
            x: hint_rect.x.saturating_add(indent),
            width: hint_rect.width.saturating_sub(indent),
            ..hint_rect
        })
    }

    pub(super) fn history_search_query_cursor_pos(&self, area: Rect) -> Option<(u16, u16)> {
        let search = self.history_search.as_ref()?;
        if area.is_empty() {
            return None;
        }
        let prompt_width = Line::from("reverse-i-search: ").width() as u16;
        let query_width =
            u16::try_from(Line::from(search.display_query()).width()).unwrap_or(u16::MAX);
        let desired_x = area
            .x
            .saturating_add(prompt_width)
            .saturating_add(query_width);
        let max_x = area.x.saturating_add(area.width.saturating_sub(1));
        Some((desired_x.min(max_x), area.y))
    }
}

#[cfg(test)]
#[path = "history_search_paste_tests.rs"]
mod paste_tests;

#[cfg(test)]
mod tests {
    use crossterm::event::KeyCode;
    use crossterm::event::KeyEvent;
    use crossterm::event::KeyModifiers;
    use pretty_assertions::assert_eq;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::style::Modifier;
    use tokio::sync::mpsc::unbounded_channel;

    use super::super::super::chat_composer_history::HistoryEntry;
    use super::super::super::chat_composer_history::HistorySearchResult;
    use super::super::super::footer::FooterMode;
    use super::super::ChatComposer;
    use super::super::InputResult;
    use super::super::tests::type_chars_humanlike;
    use super::HistorySearchStatus;
    use crate::app_event::AppEvent;
    use crate::app_event_sender::AppEventSender;
    use crate::render::renderable::Renderable;

    #[test]
    fn vim_normal_j_k_navigate_history_at_history_boundaries() {
        let (tx, _rx) = unbounded_channel::<AppEvent>();
        let sender = AppEventSender::new(tx);
        let mut composer = ChatComposer::new(
            /*has_input_focus*/ true,
            sender,
            /*enhanced_keys_supported*/ false,
            "Ask Codex to do anything".to_string(),
            /*disable_paste_burst*/ false,
        );

        type_chars_humanlike(&mut composer, &['f', 'i', 'r', 's', 't']);
        let (result, _needs_redraw) =
            composer.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(result, InputResult::Submitted { .. }));

        type_chars_humanlike(&mut composer, &['s', 'e', 'c', 'o', 'n', 'd']);
        let (result, _needs_redraw) =
            composer.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(result, InputResult::Submitted { .. }));

        composer.set_vim_enabled(/*enabled*/ true);

        let (_result, _needs_redraw) =
            composer.handle_key_event(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE));
        assert_eq!(composer.draft.textarea.text(), "second");
        assert_eq!(composer.draft.textarea.cursor(), "second".len() - 1);

        let (_result, _needs_redraw) =
            composer.handle_key_event(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE));
        assert_eq!(composer.draft.textarea.text(), "first");
        assert_eq!(composer.draft.textarea.cursor(), "first".len() - 1);

        let (_result, _needs_redraw) =
            composer.handle_key_event(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        assert_eq!(composer.draft.textarea.text(), "second");
        assert_eq!(composer.draft.textarea.cursor(), "second".len() - 1);

        let (_result, _needs_redraw) =
            composer.handle_key_event(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        assert!(composer.draft.textarea.is_empty());
        assert_eq!(
            composer.draft.textarea.cursor(),
            composer.draft.textarea.text().len()
        );
    }

    #[test]
    fn remapped_vim_normal_history_navigation_does_not_fall_back_to_j_k() {
        use crate::key_hint;
        use crate::keymap::RuntimeKeymap;

        let (tx, _rx) = unbounded_channel::<AppEvent>();
        let sender = AppEventSender::new(tx);
        let mut composer = ChatComposer::new(
            /*has_input_focus*/ true,
            sender,
            /*enhanced_keys_supported*/ false,
            "Ask Codex to do anything".to_string(),
            /*disable_paste_burst*/ false,
        );

        type_chars_humanlike(&mut composer, &['f', 'i', 'r', 's', 't']);
        let (result, _needs_redraw) =
            composer.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(result, InputResult::Submitted { .. }));

        let mut keymap = RuntimeKeymap::defaults();
        std::sync::Arc::make_mut(&mut keymap.vim_normal).move_up =
            vec![key_hint::plain(KeyCode::F(2))];
        std::sync::Arc::make_mut(&mut keymap.vim_normal).move_down =
            vec![key_hint::plain(KeyCode::F(3))];
        composer.set_keymap_bindings(&keymap);
        composer.set_vim_enabled(/*enabled*/ true);

        let _ = composer.handle_key_event(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE));
        assert!(composer.draft.textarea.is_empty());

        let _ = composer.handle_key_event(KeyEvent::new(KeyCode::F(2), KeyModifiers::NONE));
        assert_eq!(composer.draft.textarea.text(), "first");

        let _ = composer.handle_key_event(KeyEvent::new(KeyCode::F(3), KeyModifiers::NONE));
        assert!(composer.draft.textarea.is_empty());
    }

    #[test]
    fn vim_normal_j_k_fall_back_to_multiline_cursor_movement() {
        let (tx, _rx) = unbounded_channel::<AppEvent>();
        let sender = AppEventSender::new(tx);
        let mut composer = ChatComposer::new(
            /*has_input_focus*/ true,
            sender,
            /*enhanced_keys_supported*/ false,
            "Ask Codex to do anything".to_string(),
            /*disable_paste_burst*/ false,
        );
        composer
            .draft
            .textarea
            .set_text_clearing_elements("one\ntwo");
        composer.draft.textarea.set_cursor(/*pos*/ 0);
        composer.set_vim_enabled(/*enabled*/ true);

        let _ = composer.handle_key_event(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        assert_eq!(composer.draft.textarea.cursor(), "one\n".len());

        let _ = composer.handle_key_event(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE));
        assert_eq!(composer.draft.textarea.cursor(), 0);
    }

    #[test]
    fn vim_normal_operator_motion_does_not_navigate_history() {
        let (tx, _rx) = unbounded_channel::<AppEvent>();
        let sender = AppEventSender::new(tx);
        let mut composer = ChatComposer::new(
            /*has_input_focus*/ true,
            sender,
            /*enhanced_keys_supported*/ false,
            "Ask Codex to do anything".to_string(),
            /*disable_paste_burst*/ false,
        );

        type_chars_humanlike(&mut composer, &['f', 'i', 'r', 's', 't']);
        let (result, _needs_redraw) =
            composer.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(result, InputResult::Submitted { .. }));

        type_chars_humanlike(&mut composer, &['s', 'e', 'c', 'o', 'n', 'd']);
        let (result, _needs_redraw) =
            composer.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(result, InputResult::Submitted { .. }));

        composer.set_vim_enabled(/*enabled*/ true);

        let _ = composer.handle_key_event(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE));
        assert_eq!(composer.draft.textarea.text(), "second");

        let _ = composer.handle_key_event(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
        let _ = composer.handle_key_event(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE));
        assert!(composer.draft.textarea.is_empty());
        assert_eq!(composer.current_text(), "");
    }

    #[test]
    fn history_search_opens_without_previewing_latest_entry() {
        let (tx, _rx) = unbounded_channel::<AppEvent>();
        let sender = AppEventSender::new(tx);
        let mut composer = ChatComposer::new(
            /*has_input_focus*/ true,
            sender,
            /*enhanced_keys_supported*/ false,
            "Ask Codex to do anything".to_string(),
            /*disable_paste_burst*/ false,
        );
        composer
            .history
            .record_local_submission(HistoryEntry::new("remembered command".to_string()));
        composer.set_text_content(String::new(), Vec::new(), Vec::new());

        let _ = composer.handle_key_event(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));

        assert!(composer.history_search_active());
        assert!(composer.draft.textarea.is_empty());
        assert_eq!(composer.footer_mode(), FooterMode::HistorySearch);
    }

    #[test]
    fn unavailable_history_search_restores_idle_draft() {
        let (tx, _rx) = unbounded_channel::<AppEvent>();
        let sender = AppEventSender::new(tx);
        let mut composer = ChatComposer::new(
            /*has_input_focus*/ true,
            sender,
            /*enhanced_keys_supported*/ false,
            "Ask Codex to do anything".to_string(),
            /*disable_paste_burst*/ false,
        );
        composer.set_text_content("draft".to_string(), Vec::new(), Vec::new());
        composer.begin_history_search();
        composer.apply_history_search_result(HistorySearchResult::Pending);

        composer.apply_history_search_result(HistorySearchResult::Unavailable);

        assert_eq!(composer.draft.textarea.text(), "draft");
        assert!(
            composer
                .history_search
                .as_ref()
                .is_some_and(|search| matches!(search.status, HistorySearchStatus::Idle))
        );
    }

    #[test]
    fn history_search_match_ranges_are_case_insensitive() {
        assert_eq!(
            ChatComposer::case_insensitive_match_ranges(
                "git status git",
                "GIT",
                /*prefix_len*/ 0
            ),
            vec![0..3, 11..14]
        );
        assert_eq!(
            ChatComposer::case_insensitive_match_ranges("aİ i", "i", /*prefix_len*/ 0),
            vec![1..3, 4..5]
        );
        assert!(
            ChatComposer::case_insensitive_match_ranges("git", "", /*prefix_len*/ 0).is_empty()
        );
    }

    #[test]
    fn history_search_match_ranges_preserve_unicode_boundaries() {
        for (text, query, expected) in [
            ("İİ", "i", vec![0..2, 2..4]),
            ("İİ", "\u{307}", vec![0..2, 2..4]),
            ("İİİ", "\u{307}i", vec![0..4, 2..6]),
            ("éÉ é", "É", vec![0..2, 2..4, 5..7]),
            (
                "a\u{301}\u{301}b\u{301}\u{301}",
                "\u{301}",
                vec![0..5, 5..10],
            ),
            ("aaaaa", "aa", vec![0..2, 2..4]),
            ("", "x", vec![]),
            ("abc", "z", vec![]),
        ] {
            assert_eq!(
                ChatComposer::case_insensitive_match_ranges(text, query, /*prefix_len*/ 0),
                expected,
                "text: {text:?}, query: {query:?}"
            );
        }
    }

    #[test]
    fn history_search_accepts_matching_entry() {
        let (tx, _rx) = unbounded_channel::<AppEvent>();
        let sender = AppEventSender::new(tx);
        let mut composer = ChatComposer::new(
            /*has_input_focus*/ true,
            sender,
            /*enhanced_keys_supported*/ false,
            "Ask Codex to do anything".to_string(),
            /*disable_paste_burst*/ false,
        );
        composer
            .history
            .record_local_submission(HistoryEntry::new("git status".to_string()));
        composer
            .history
            .record_local_submission(HistoryEntry::new("cargo test".to_string()));
        composer.set_text_content("draft".to_string(), Vec::new(), Vec::new());

        let _ = composer.handle_key_event(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        assert!(composer.history_search_active());
        assert_eq!(composer.draft.textarea.text(), "draft");

        for ch in ['g', 'i', 't'] {
            let _ = composer.handle_key_event(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        assert_eq!(composer.draft.textarea.text(), "git status");
        assert_eq!(composer.footer_mode(), FooterMode::HistorySearch);

        let _ = composer.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(!composer.history_search_active());
        assert_eq!(composer.draft.textarea.text(), "git status");
        assert_eq!(
            composer.draft.textarea.cursor(),
            composer.draft.textarea.text().len()
        );
    }

    #[test]
    fn vim_normal_history_search_preview_places_cursor_on_last_char() {
        let (tx, _rx) = unbounded_channel::<AppEvent>();
        let sender = AppEventSender::new(tx);
        let mut composer = ChatComposer::new(
            /*has_input_focus*/ true,
            sender,
            /*enhanced_keys_supported*/ false,
            "Ask Codex to do anything".to_string(),
            /*disable_paste_burst*/ false,
        );
        composer
            .history
            .record_local_submission(HistoryEntry::new("git status".to_string()));
        composer.set_vim_enabled(/*enabled*/ true);
        let mut keymap = crate::keymap::RuntimeKeymap::defaults();
        std::sync::Arc::make_mut(&mut keymap.vim_normal)
            .redo
            .clear();
        composer.set_keymap_bindings(&keymap);

        let _ = composer.handle_key_event(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        for ch in ['g', 'i', 't'] {
            let _ = composer.handle_key_event(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }

        assert_eq!(composer.draft.textarea.text(), "git status");
        assert_eq!(composer.draft.textarea.cursor(), "git status".len() - 1);
        assert_eq!(composer.footer_mode(), FooterMode::HistorySearch);
    }

    #[test]
    fn history_search_stays_on_single_match_at_boundaries() {
        let (tx, _rx) = unbounded_channel::<AppEvent>();
        let sender = AppEventSender::new(tx);
        let mut composer = ChatComposer::new(
            /*has_input_focus*/ true,
            sender,
            /*enhanced_keys_supported*/ false,
            "Ask Codex to do anything".to_string(),
            /*disable_paste_burst*/ false,
        );
        composer.history.record_local_submission(HistoryEntry::new(
            "Find and fix a bug in @filename".to_string(),
        ));
        composer.set_text_content("draft".to_string(), Vec::new(), Vec::new());

        let _ = composer.handle_key_event(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        for ch in ['b', 'u', 'g'] {
            let _ = composer.handle_key_event(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        assert_eq!(
            composer.draft.textarea.text(),
            "Find and fix a bug in @filename"
        );

        for _ in 0..3 {
            let _ =
                composer.handle_key_event(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        }
        assert_eq!(
            composer.draft.textarea.text(),
            "Find and fix a bug in @filename"
        );
        assert!(
            composer
                .history_search
                .as_ref()
                .is_some_and(|search| matches!(search.status, HistorySearchStatus::Match))
        );

        for _ in 0..3 {
            let _ = composer.handle_key_event(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        }
        assert_eq!(
            composer.draft.textarea.text(),
            "Find and fix a bug in @filename"
        );
        assert!(
            composer
                .history_search
                .as_ref()
                .is_some_and(|search| matches!(search.status, HistorySearchStatus::Match))
        );
    }

    #[test]
    fn history_search_footer_action_hints_are_emphasized() {
        crate::terminal_palette::with_test_default_colors(
            crate::terminal_probe::DefaultColors {
                fg: (240, 240, 240),
                bg: (24, 24, 24),
            },
            || {
                let (tx, _rx) = unbounded_channel::<AppEvent>();
                let sender = AppEventSender::new(tx);
                let mut composer = ChatComposer::new(
                    /*has_input_focus*/ true,
                    sender,
                    /*enhanced_keys_supported*/ true,
                    "Ask Codex to do anything".to_string(),
                    /*disable_paste_burst*/ false,
                );
                composer
                    .history
                    .record_local_submission(HistoryEntry::new("cargo test".to_string()));

                let _ = composer
                    .handle_key_event(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
                let _ = composer
                    .handle_key_event(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));

                let line = composer
                    .history_search_footer_line()
                    .expect("expected history search footer line");
                assert_eq!(
                    line.spans
                        .iter()
                        .map(|span| span.content.as_ref())
                        .collect::<Vec<_>>(),
                    vec![
                        "reverse-i-search: ",
                        "c",
                        "  ",
                        "enter",
                        " accept",
                        " · ",
                        "esc",
                        " cancel"
                    ]
                );

                let query_style = line.spans[1].style;
                assert_eq!(query_style.fg, Some(ratatui::style::Color::Cyan));

                let enter_style = line.spans[3].style;
                assert_eq!(
                    enter_style.fg,
                    Some(crate::terminal_palette::rgb_color((240, 240, 240)))
                );
                assert!(enter_style.add_modifier.contains(Modifier::BOLD));
                assert!(enter_style.sub_modifier.contains(Modifier::DIM));

                let accept_style = line.spans[4].style;
                assert!(accept_style.add_modifier.contains(Modifier::DIM));

                let separator_style = line.spans[5].style;
                assert!(separator_style.add_modifier.contains(Modifier::DIM));

                let esc_style = line.spans[6].style;
                assert_eq!(
                    esc_style.fg,
                    Some(crate::terminal_palette::rgb_color((240, 240, 240)))
                );
                assert!(esc_style.add_modifier.contains(Modifier::BOLD));
                assert!(esc_style.sub_modifier.contains(Modifier::DIM));

                let cancel_style = line.spans[7].style;
                assert!(cancel_style.add_modifier.contains(Modifier::DIM));
            },
        );
    }

    #[test]
    fn history_search_highlights_matches_until_accepted() {
        let (tx, _rx) = unbounded_channel::<AppEvent>();
        let sender = AppEventSender::new(tx);
        let mut composer = ChatComposer::new(
            /*has_input_focus*/ true,
            sender,
            /*enhanced_keys_supported*/ true,
            "Ask Codex to do anything".to_string(),
            /*disable_paste_burst*/ false,
        );
        composer
            .history
            .record_local_submission(HistoryEntry::new("cargo test".to_string()));
        composer
            .history
            .record_local_submission(HistoryEntry::new("git status".to_string()));

        let _ = composer.handle_key_event(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        for ch in ['g', 'i', 't'] {
            let _ = composer.handle_key_event(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }

        let area = Rect::new(0, 0, 60, 8);
        let textarea_rect = composer
            .layout_with_options(area, Default::default())
            .textarea;
        let mut buf = Buffer::empty(area);
        composer.render(area, &mut buf);
        let x = textarea_rect.x;
        let y = textarea_rect.y;
        assert_eq!(buf[(x, y)].symbol(), "g");
        for offset in 0..3 {
            let modifier = buf[(x + offset, y)].style().add_modifier;
            assert!(modifier.contains(Modifier::REVERSED));
            assert!(modifier.contains(Modifier::BOLD));
        }
        assert!(
            !buf[(x + 3, y)]
                .style()
                .add_modifier
                .contains(Modifier::REVERSED)
        );

        let _ = composer.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let accepted_textarea_rect = composer
            .layout_with_options(area, Default::default())
            .textarea;
        let mut accepted_buf = Buffer::empty(area);
        composer.render(area, &mut accepted_buf);
        for offset in 0..3 {
            let modifier = accepted_buf
                [(accepted_textarea_rect.x + offset, accepted_textarea_rect.y)]
                .style()
                .add_modifier;
            assert!(!modifier.contains(Modifier::REVERSED));
            assert!(!modifier.contains(Modifier::BOLD));
        }

        composer
            .history
            .record_local_submission(HistoryEntry::new("!git status".to_string()));
        let _ = composer.handle_key_event(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        for ch in ['!', 'g', 'i', 't'] {
            let _ = composer.handle_key_event(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        assert_eq!(composer.current_text(), "!git status");
        assert_eq!(composer.history_search_highlight_ranges(), vec![0..3]);

        let _ = composer.handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        composer
            .history
            .record_local_submission(HistoryEntry::new("!🏽echo".to_string()));
        let _ = composer.handle_key_event(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        let _ = composer.handle_key_event(KeyEvent::new(KeyCode::Char('!'), KeyModifiers::NONE));
        assert!(composer.history_search_highlight_ranges().is_empty());
        let mut prompt_buf = Buffer::empty(area);
        composer.render(area, &mut prompt_buf);
        let prompt_highlighted = prompt_buf[(x, y)]
            .style()
            .add_modifier
            .contains(Modifier::REVERSED);

        let _ = composer.handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        composer
            .history
            .record_local_submission(HistoryEntry::new("a\u{301}".to_string()));
        let _ = composer.handle_key_event(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        let _ =
            composer.handle_key_event(KeyEvent::new(KeyCode::Char('\u{301}'), KeyModifiers::NONE));
        let mut buf = Buffer::empty(area);
        composer.render(area, &mut buf);
        let cell = &buf[(x, y)];
        let modifiers = cell.style().add_modifier;
        insta::assert_snapshot!(
            format!(
                "prompt-only match highlights body: {prompt_highlighted}\n{}: bold={}, reversed={}",
                cell.symbol(),
                modifiers.contains(Modifier::BOLD),
                modifiers.contains(Modifier::REVERSED)
            ),
            @"
            prompt-only match highlights body: false
            á: bold=true, reversed=true
            "
        );
    }

    #[test]
    fn history_search_esc_restores_original_draft() {
        let (tx, _rx) = unbounded_channel::<AppEvent>();
        let sender = AppEventSender::new(tx);
        let mut composer = ChatComposer::new(
            /*has_input_focus*/ true,
            sender,
            /*enhanced_keys_supported*/ false,
            "Ask Codex to do anything".to_string(),
            /*disable_paste_burst*/ false,
        );
        composer
            .history
            .record_local_submission(HistoryEntry::new("remembered command".to_string()));
        composer.set_text_content("draft".to_string(), Vec::new(), Vec::new());
        composer.draft.textarea.set_cursor(/*pos*/ 2);

        let _ = composer.handle_key_event(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        assert_eq!(composer.draft.textarea.text(), "draft");
        let _ = composer.handle_key_event(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE));
        assert_eq!(composer.draft.textarea.text(), "remembered command");

        let _ = composer.handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!composer.history_search_active());
        assert_eq!(composer.draft.textarea.text(), "draft");
        assert_eq!(composer.draft.textarea.cursor(), 2);
    }

    #[test]
    fn history_search_ctrl_c_restores_original_draft() {
        fn composer_with_search_preview() -> ChatComposer {
            let (tx, _rx) = unbounded_channel::<AppEvent>();
            let sender = AppEventSender::new(tx);
            let mut composer = ChatComposer::new(
                /*has_input_focus*/ true,
                sender,
                /*enhanced_keys_supported*/ false,
                "Ask Codex to do anything".to_string(),
                /*disable_paste_burst*/ false,
            );
            composer
                .history
                .record_local_submission(HistoryEntry::new("remembered command".to_string()));
            composer.set_text_content("draft".to_string(), Vec::new(), Vec::new());
            composer.draft.textarea.set_cursor(/*pos*/ 2);

            let _ =
                composer.handle_key_event(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
            let _ =
                composer.handle_key_event(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE));
            assert_eq!(composer.draft.textarea.text(), "remembered command");
            composer
        }

        for cancel_key in [
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::Char('\u{0003}'), KeyModifiers::NONE),
        ] {
            let mut composer = composer_with_search_preview();

            let _ = composer.handle_key_event(cancel_key);

            assert!(!composer.history_search_active());
            assert_eq!(composer.draft.textarea.text(), "draft");
            assert_eq!(composer.draft.textarea.cursor(), 2);
        }
    }

    #[test]
    fn history_search_flushes_pending_first_char_before_snapshot() {
        let (tx, _rx) = unbounded_channel::<AppEvent>();
        let sender = AppEventSender::new(tx);
        let mut composer = ChatComposer::new(
            /*has_input_focus*/ true,
            sender,
            /*enhanced_keys_supported*/ false,
            "Ask Codex to do anything".to_string(),
            /*disable_paste_burst*/ false,
        );

        let _ = composer.handle_key_event(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE));
        assert!(composer.is_in_paste_burst());
        assert_eq!(composer.draft.textarea.text(), "");

        let _ = composer.handle_key_event(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));

        assert!(composer.history_search_active());
        assert!(!composer.is_in_paste_burst());
        assert_eq!(composer.draft.textarea.text(), "h");

        let _ = composer.handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        assert!(!composer.history_search_active());
        assert_eq!(composer.draft.textarea.text(), "h");
    }

    #[test]
    fn history_search_flushes_buffered_paste_before_snapshot() {
        use std::time::Duration;
        use std::time::Instant;

        let (tx, _rx) = unbounded_channel::<AppEvent>();
        let sender = AppEventSender::new(tx);
        let mut composer = ChatComposer::new(
            /*has_input_focus*/ true,
            sender,
            /*enhanced_keys_supported*/ false,
            "Ask Codex to do anything".to_string(),
            /*disable_paste_burst*/ false,
        );

        let mut now = Instant::now();
        for ch in ['p', 'a', 's', 't', 'e'] {
            let _ = composer.handle_input_basic_with_time(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                now,
            );
            now += Duration::from_millis(1);
        }
        assert!(composer.is_in_paste_burst());
        assert_eq!(composer.draft.textarea.text(), "");

        let _ = composer.handle_key_event(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));

        assert!(composer.history_search_active());
        assert!(!composer.is_in_paste_burst());
        assert_eq!(composer.draft.textarea.text(), "paste");

        let _ = composer.handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        assert!(!composer.history_search_active());
        assert_eq!(composer.draft.textarea.text(), "paste");
    }

    #[test]
    fn history_search_esc_resets_normal_history_navigation() {
        let (tx, _rx) = unbounded_channel::<AppEvent>();
        let sender = AppEventSender::new(tx);
        let mut composer = ChatComposer::new(
            /*has_input_focus*/ true,
            sender,
            /*enhanced_keys_supported*/ false,
            "Ask Codex to do anything".to_string(),
            /*disable_paste_burst*/ false,
        );
        composer
            .history
            .record_local_submission(HistoryEntry::new("oldest matching entry".to_string()));
        composer
            .history
            .record_local_submission(HistoryEntry::new("newest entry".to_string()));
        composer.set_text_content(String::new(), Vec::new(), Vec::new());

        let _ = composer.handle_key_event(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        for ch in ['m', 'a', 't', 'c', 'h'] {
            let _ = composer.handle_key_event(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        assert_eq!(composer.draft.textarea.text(), "oldest matching entry");

        let _ = composer.handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!composer.history_search_active());
        assert!(composer.draft.textarea.is_empty());

        let _ = composer.handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(composer.draft.textarea.text(), "newest entry");
    }

    #[test]
    fn history_search_no_match_restores_preview_but_keeps_search_open() {
        let (tx, _rx) = unbounded_channel::<AppEvent>();
        let sender = AppEventSender::new(tx);
        let mut composer = ChatComposer::new(
            /*has_input_focus*/ true,
            sender,
            /*enhanced_keys_supported*/ false,
            "Ask Codex to do anything".to_string(),
            /*disable_paste_burst*/ false,
        );
        composer
            .history
            .record_local_submission(HistoryEntry::new("git status".to_string()));
        composer.set_text_content("draft".to_string(), Vec::new(), Vec::new());

        let _ = composer.handle_key_event(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        for ch in ['z', 'z', 'z'] {
            let _ = composer.handle_key_event(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }

        assert!(composer.history_search_active());
        assert_eq!(composer.draft.textarea.text(), "draft");
        assert_eq!(composer.footer_mode(), FooterMode::HistorySearch);
    }
}
