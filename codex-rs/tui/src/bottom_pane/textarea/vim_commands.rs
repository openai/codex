//! Semantic Vim editing transactions, character find/till motions, and complete-change replay.
//!
//! `f`/`F` land on a matching grapheme; `t`/`T` stop just before/after it. Forward operator
//! motions include the destination, while backward motions exclude the original cursor.
//! All four motions share these boundaries for navigation, `c`/`d`/`y`, and semantic `.` replay.

use super::TextArea;
use super::VimMode;
use super::VimMotion;
use super::VimOperator;
use super::VimPending;
use super::VimTextObject;
use super::VimTextObjectScope;
use super::vim::VimFindMotion;
use crate::key_hint::KeyBindingListExt;
use crate::vim_search::SearchQuery;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyModifiers;
use itertools::Itertools;
use unicode_segmentation::GraphemeCursor;
use unicode_segmentation::UnicodeSegmentation;

#[derive(Clone, Debug)]
pub(crate) enum VimEdit {
    Editor(VimEditorEdit),
    Text(String),
}

/// Vim command recording and searches preserved across same-draft restoration.
#[derive(Debug, Default)]
pub(crate) struct VimPersistentState {
    pub(crate) commands: VimCommandState,
    search: crate::vim_search::SearchQuery,
}

#[derive(Clone, Debug)]
pub(crate) struct VimEditorEdit {
    action: VimAction,
    count: usize,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum VimInsertPosition {
    Cursor,
    AfterCursor,
    LineStart,
    LineEnd,
    OpenAbove,
    OpenBelow,
}

#[derive(Clone, Debug)]
pub(super) enum VimEditTarget {
    Character,
    Line,
    LineEnd,
    Motion(VimMotion),
    Search(SearchQuery),
    TextObject {
        scope: VimTextObjectScope,
        object: VimTextObject,
    },
    Find {
        motion: VimFindMotion,
        target: char,
    },
    BufferJump {
        last: bool,
    },
}

#[derive(Clone, Debug)]
pub(super) enum VimAction {
    Insert(VimInsertPosition),
    EnterReplaceMode,
    RestoreReplacedCharacter,
    Delete(VimEditTarget),
    Change(VimEditTarget),
    Replace(char),
    ToggleCase,
    PasteAfter,
    PasteBefore,
    Yank(std::sync::Arc<super::register::RegisterSnapshot>),
    DeleteBackward,
    DeleteForward,
    DeleteBackwardWord,
    DeleteForwardWord,
    KillLineStart,
    KillLine,
    KillLineEnd,
    MoveLeft,
    MoveRight,
    MoveUp,
    MoveDown,
    MoveWordLeft,
    MoveWordRight,
    MoveLineStart { move_up_at_bol: bool },
    MoveLineEnd { move_down_at_eol: bool },
}

#[derive(Debug, Default)]
pub(crate) struct VimCommandState {
    pub(super) counts: super::vim_counts::VimCounts,
    pub(super) pending_change: Vec<VimEdit>,
    pub(crate) last_change: Vec<VimEdit>,
    changed: bool,
    pub(super) replaying: bool,
    replace_steps: Vec<VimReplaceStep>,
}

#[derive(Debug)]
struct VimReplaceStep {
    // Backspace also retraces attachments skipped before the replacement.
    cursor_before: usize,
    start: usize,
    inserted_len: usize,
    original: String,
}

impl TextArea {
    pub(crate) fn is_vim_replace_mode(&self) -> bool {
        self.vim_enabled && self.vim_mode == VimMode::Replace
    }

    pub(super) fn clear_vim_replace_recovery(&mut self) {
        self.vim_commands.replace_steps.clear();
    }

    /// Remove a newly typed prompt marker without losing its Vim Replace recovery step.
    pub(in crate::bottom_pane) fn absorb_prompt_prefix(&mut self, prefix_len: usize) {
        if self.is_vim_replace_mode()
            && self.cursor_pos == prefix_len
            && let Some(step) = self.vim_commands.replace_steps.last_mut()
            && step.cursor_before == 0
            && step.start == 0
            && step.inserted_len == prefix_len
        {
            step.inserted_len = 0;
            self.replace_range_preserving_recovery(0..prefix_len, "");
        } else {
            self.replace_range(0..prefix_len, "");
        }
    }

    pub(in crate::bottom_pane) fn replace_vim_text(&mut self, text: &str) {
        for grapheme in text.graphemes(/*is_extended*/ true) {
            let cursor_before = self.cursor_pos;
            while let Some(element) = self
                .elements
                .iter()
                .find(|element| element.range.start == self.cursor_pos)
            {
                self.set_cursor(element.range.end);
            }
            let start = self.cursor_pos;
            let end = if grapheme == "\n" || start >= self.end_of_current_line() {
                start
            } else {
                self.next_atomic_boundary(start)
            };
            let original = self.text[start..end].to_string();
            self.replace_range_preserving_recovery(start..end, grapheme);
            self.vim_commands.replace_steps.push(VimReplaceStep {
                cursor_before,
                start,
                inserted_len: grapheme.len(),
                original,
            });
        }
    }

    pub(super) fn restore_vim_replaced_character(&mut self) -> bool {
        let steps = &mut self.vim_commands.replace_steps;
        let Some(step) = steps
            .pop()
            .filter(|step| self.cursor_pos == step.start + step.inserted_len)
        else {
            steps.clear();
            return false;
        };
        // Replace skips existing elements, so an overlapping marker was added after typing.
        // Unmark it before restoring one character; never expand recovery to the whole token.
        self.elements.retain(|element| {
            element.range.end <= step.start || element.range.start >= step.start + step.inserted_len
        });
        self.replace_range_preserving_recovery(
            step.start..step.start + step.inserted_len,
            &step.original,
        );
        self.set_cursor(step.cursor_before);
        true
    }

    /// Retract a detected paste prefix without losing overwritten text or crossing attachments.
    pub(crate) fn retract_paste_burst(&mut self, start: usize) -> bool {
        if self.is_vim_replace_mode() {
            let restored_start = self
                .vim_commands
                .replace_steps
                .iter()
                .rev()
                .take_while(|step| step.start >= start)
                .try_fold(self.cursor_pos, |cursor, step| {
                    (step.start + step.inserted_len == cursor && step.cursor_before == step.start)
                        .then_some(step.start)
                });
            if restored_start != Some(start) {
                return false;
            }
            while self.cursor_pos > start {
                self.apply_vim_insert_action(VimAction::RestoreReplacedCharacter);
            }
        } else {
            self.replace_range(start..self.cursor_pos, "");
        }
        true
    }

    pub(crate) fn swap_vim_persistent_state(&mut self, state: &mut VimPersistentState) {
        std::mem::swap(&mut self.vim_commands, &mut state.commands);
        std::mem::swap(&mut self.vim_search.last, &mut state.search);
    }

    pub(crate) fn vim_repeat_actions(&self) -> Option<Vec<VimEdit>> {
        (!self.vim_commands.last_change.is_empty()).then(|| self.vim_commands.last_change.clone())
    }

    pub(super) fn record_vim_inserted_text(&mut self, text: &str) {
        if !self.vim_enabled
            || !matches!(self.vim_mode, VimMode::Insert | VimMode::Replace)
            || self.vim_commands.replaying
            || self.vim_commands.pending_change.is_empty()
            || text.is_empty()
        {
            return;
        }
        if self.vim_mode == VimMode::Insert
            && let Some(VimEdit::Text(pending)) = self.vim_commands.pending_change.last_mut()
        {
            pending.push_str(text);
        } else {
            self.vim_commands
                .pending_change
                .push(VimEdit::Text(text.to_owned()));
        }
        self.vim_commands.changed = true;
    }

    pub(super) fn apply_vim_insert_action(&mut self, action: VimAction) -> bool {
        if matches!(action, VimAction::Yank(_)) && self.kill_buffer.is_empty() {
            return false;
        }
        let deletion = matches!(
            action,
            VimAction::DeleteBackward
                | VimAction::DeleteForward
                | VimAction::DeleteBackwardWord
                | VimAction::DeleteForwardWord
                | VimAction::KillLineStart
                | VimAction::KillLine
                | VimAction::KillLineEnd
        );
        if deletion && let Some(range) = self.mouse_selection_range() {
            self.vim_commands = VimCommandState::default();
            if matches!(action, VimAction::DeleteBackward | VimAction::DeleteForward) {
                self.replace_range(range, "");
            } else {
                self.kill_range(range);
            }
            return true;
        }
        let selection_yank =
            matches!(action, VimAction::Yank(_)) && self.mouse_selection_range().is_some();
        if selection_yank {
            self.vim_commands = VimCommandState::default();
        } else {
            self.mouse_selection = None;
        }
        let recording = self.vim_enabled
            && matches!(self.vim_mode, VimMode::Insert | VimMode::Replace)
            && !self.vim_commands.replaying
            && !self.vim_commands.pending_change.is_empty();
        let prior_len = self.text.len();
        if !self.apply_vim_editor_action(action.clone(), /*count*/ 1) {
            return false;
        }
        let changed = self.text.len() != prior_len
            || matches!(action, VimAction::RestoreReplacedCharacter)
            || (matches!(action, VimAction::Yank(_)) && !self.kill_buffer.is_empty());
        if recording && (changed || !deletion) {
            self.vim_commands
                .pending_change
                .push(VimEdit::Editor(VimEditorEdit { action, count: 1 }));
        }
        self.vim_commands.changed |= recording && changed;
        true
    }

    pub(super) fn start_vim_edit(&mut self, action: VimAction) -> bool {
        let count = self.vim_commands.counts.value();
        let prior_len = self.text.len();
        self.vim_commands.pending_change = vec![VimEdit::Editor(VimEditorEdit {
            action: action.clone(),
            count,
        })];
        self.vim_commands.changed = false;
        if !self.apply_vim_editor_action(action.clone(), count) {
            self.vim_commands.pending_change.clear();
            return false;
        }
        self.vim_commands.changed = self.text.len() != prior_len
            || matches!(action, VimAction::Replace(_) | VimAction::ToggleCase);
        if self.vim_mode == VimMode::Normal {
            self.finish_pending_vim_change();
        }
        true
    }

    pub(super) fn finish_pending_vim_change(&mut self) {
        if self.vim_commands.changed {
            self.vim_commands.last_change = std::mem::take(&mut self.vim_commands.pending_change);
        } else {
            self.vim_commands.pending_change.clear();
        }
        self.vim_commands.changed = false;
    }

    fn vim_case_target(&self) -> Option<(char, usize)> {
        let pos = self.cursor_pos;
        let cell = self.text[pos..].graphemes(/*is_extended*/ true).next()?;
        let end = self.adjust_pos_out_of_elements(pos + cell.len(), /*prefer_start*/ false);
        (!self.text[pos..end].contains(['\r', '\n'])).then_some((cell.chars().next()?, end))
    }

    pub(crate) fn begin_vim_repeat(&mut self) -> Option<Vec<VimEdit>> {
        let prefix = std::mem::take(&mut self.vim_commands.counts);
        if prefix.active() {
            self.vim_case_target()?;
            match self.vim_commands.last_change.as_mut_slice() {
                [VimEdit::Editor(edit)] if matches!(edit.action, VimAction::ToggleCase) => {
                    edit.count = prefix.value();
                }
                _ => return None,
            }
        }
        let edits = self.vim_repeat_actions()?;
        self.vim_commands.replaying = true;
        Some(edits)
    }

    pub(crate) fn finish_vim_repeat(&mut self) {
        if matches!(self.vim_mode, VimMode::Insert | VimMode::Replace) {
            self.leave_vim_insert_mode();
        }
        self.vim_pending = VimPending::None;
        self.vim_commands.replaying = false;
    }

    pub(crate) fn apply_vim_edit(&mut self, edit: &VimEdit) -> bool {
        match edit {
            VimEdit::Editor(VimEditorEdit { action, count }) => {
                self.apply_vim_editor_action(action.clone(), *count)
            }
            VimEdit::Text(text) => {
                if !matches!(self.vim_mode, VimMode::Insert | VimMode::Replace) {
                    return false;
                }
                self.insert_str(text);
                true
            }
        }
    }

    fn apply_vim_editor_action(&mut self, action: VimAction, count: usize) -> bool {
        // Plain yanks extend contiguous Replace recovery through insert_str. Rich yanks reset
        // recovery through replace_range, just like inserting an element.
        if !matches!(
            action,
            VimAction::RestoreReplacedCharacter | VimAction::Yank(_)
        ) {
            self.clear_vim_replace_recovery();
        }
        let prior_len = self.text.len();
        let is_change = matches!(action, VimAction::Change(_));
        match action {
            VimAction::EnterReplaceMode => {
                self.vim_mode = VimMode::Replace;
            }
            VimAction::RestoreReplacedCharacter => {
                return self.restore_vim_replaced_character();
            }
            VimAction::Insert(position) => {
                match position {
                    VimInsertPosition::Cursor => {}
                    VimInsertPosition::AfterCursor => {
                        self.set_cursor(self.next_atomic_boundary(self.cursor_pos));
                    }
                    VimInsertPosition::LineStart => {
                        self.set_cursor(self.first_non_blank_of_current_line());
                    }
                    VimInsertPosition::LineEnd => self.set_cursor(self.end_of_current_line()),
                    VimInsertPosition::OpenAbove => {
                        let bol = self.beginning_of_current_line();
                        self.insert_str_at(bol, "\n");
                        self.set_cursor(bol);
                    }
                    VimInsertPosition::OpenBelow => {
                        let eol = self.end_of_current_line();
                        let insert_at = if eol < prior_len { eol + 1 } else { eol };
                        self.insert_str_at(insert_at, "\n");
                        self.set_cursor(if eol < prior_len {
                            insert_at
                        } else {
                            insert_at + 1
                        });
                    }
                }
                self.vim_mode = VimMode::Insert;
            }
            VimAction::Delete(target) | VimAction::Change(target) => {
                let operator = if !is_change {
                    VimOperator::Delete
                } else {
                    VimOperator::Change
                };
                use VimEditTarget as Target;
                let target = match target {
                    Target::Character
                        if count > 1 && self.cursor_pos < self.end_of_current_line() =>
                    {
                        Target::Motion(VimMotion::Right)
                    }
                    Target::LineEnd if count > 1 => Target::Motion(VimMotion::LineEnd),
                    Target::Character | Target::Line | Target::Motion(_) => target,
                    _ if count > 1 => return false,
                    _ => target,
                };
                match target {
                    VimEditTarget::Line | VimEditTarget::Motion(_) => {
                        if !self.apply_vim_operator(operator, &target, count) {
                            return false;
                        }
                    }
                    VimEditTarget::Character => {
                        if self.cursor_pos < self.end_of_current_line() {
                            self.delete_forward_kill(/*n*/ 1);
                        }
                        if operator == VimOperator::Change {
                            self.vim_mode = VimMode::Insert;
                        }
                    }
                    VimEditTarget::LineEnd => {
                        self.vim_kill_to_end_of_line();
                        if operator == VimOperator::Change {
                            self.vim_mode = VimMode::Insert;
                        }
                    }
                    VimEditTarget::Search(query) => {
                        if !self.apply_vim_search(&query, Some(operator)) {
                            return false;
                        }
                    }
                    VimEditTarget::TextObject { scope, object } => {
                        let Some(range) = self.text_object_range(object, scope) else {
                            return false;
                        };
                        self.apply_vim_operator_to_range(operator, range);
                    }
                    VimEditTarget::Find { motion, target } => {
                        if !self.find_vim_character(motion, Some(operator), target) {
                            return false;
                        }
                    }
                    VimEditTarget::BufferJump { last } => {
                        self.jump_to_vim_buffer_line(last, Some(operator));
                    }
                }
                if operator == VimOperator::Change {
                    return self.vim_mode == VimMode::Insert;
                }
                return self.text.len() != prior_len;
            }
            VimAction::Replace(ch) => {
                if self.cursor_pos >= self.end_of_current_line() {
                    return false;
                }
                let start = self.cursor_pos;
                let end = self.next_atomic_boundary(start);
                self.replace_range(start..end, &ch.to_string());
                self.set_cursor(start + usize::from(ch == '\n'));
            }
            VimAction::ToggleCase => {
                let mut last = None;
                for _ in 0..count {
                    let Some((ch, end)) = self.vim_case_target() else {
                        break;
                    };
                    let pos = self.cursor_pos;
                    last = Some(pos);
                    self.set_cursor(end);
                    if !self.is_vim_command_target(pos) {
                        continue;
                    }
                    // Vim switches one character, even when full case conversion expands it.
                    let toggled = match ch {
                        'ß' => 'ẞ',
                        // Full uppercase adds a separate iota. In UnicodeData.txt each of
                        // these three groups of eight is followed by its simple capitals.
                        '\u{1f80}'..='\u{1f87}'
                        | '\u{1f90}'..='\u{1f97}'
                        | '\u{1fa0}'..='\u{1fa7}' => {
                            char::from_u32(u32::from(ch) + 8).unwrap_or(ch)
                        }
                        'ᾳ' => 'ᾼ',
                        'ῃ' => 'ῌ',
                        'ῳ' => 'ῼ',
                        _ => match ch.to_uppercase().exactly_one() {
                            Ok(upper) if upper != ch => upper,
                            _ => ch.to_lowercase().next().unwrap_or(ch),
                        },
                    };
                    if toggled != ch {
                        let range = pos..pos + ch.len_utf8();
                        self.replace_range(range, toggled.encode_utf8(&mut [0; 4]));
                    }
                }
                let Some(last) = last else {
                    return false;
                };
                self.keep_vim_undo_step = true;
                if self.vim_case_target().is_none() {
                    self.set_cursor(last);
                }
            }
            VimAction::PasteBefore => {
                if self.kill_buffer.is_empty() {
                    return false;
                }
                let linewise = self.kill_buffer_kind == super::KillBufferKind::Linewise;
                let start = if linewise {
                    self.beginning_of_current_line()
                } else {
                    self.cursor_pos
                };
                if linewise && self.text.is_empty() {
                    self.paste_line_after_current_line();
                } else {
                    let mut text = self.kill_buffer.clone();
                    if linewise && !text.ends_with('\n') {
                        text.push('\n');
                    }
                    self.insert_str_at_with_prefix_policy(
                        start, &text, /*recognize_prefix*/ false,
                    );
                    if let Some(slash) = self.kill_buffer_literal_slash
                        && (self.literal_slash.is_none() || self.text[..start].trim().is_empty())
                    {
                        self.literal_slash = Some(start + slash);
                    }
                    super::register::paste(self, start);
                }
                if linewise {
                    self.set_cursor(start);
                    let first_non_blank = self.first_non_blank_of_current_line();
                    let end = self.end_of_current_line();
                    self.set_cursor(if first_non_blank == end && end > start {
                        self.prev_atomic_boundary(end)
                    } else {
                        first_non_blank
                    });
                } else {
                    self.set_cursor(if self.kill_buffer.contains('\n') {
                        start
                    } else {
                        self.prev_atomic_boundary(self.cursor_pos)
                    });
                }
                return self.text.len() != prior_len;
            }
            VimAction::PasteAfter => {
                self.paste_after_cursor();
                return self.text.len() != prior_len;
            }
            VimAction::Yank(snapshot) => self.yank_snapshot(&snapshot),
            VimAction::DeleteBackward => self.delete_backward(/*n*/ 1),
            VimAction::DeleteForward => self.delete_forward(/*n*/ 1),
            VimAction::DeleteBackwardWord => self.delete_backward_word(),
            VimAction::DeleteForwardWord => self.delete_forward_word(),
            VimAction::KillLineStart => self.kill_to_beginning_of_line(),
            VimAction::KillLine => self.kill_current_line(),
            VimAction::KillLineEnd => self.kill_to_end_of_line(),
            VimAction::MoveLeft => self.move_cursor_left(),
            VimAction::MoveRight => self.move_cursor_right(),
            VimAction::MoveUp => self.move_cursor_up(),
            VimAction::MoveDown => self.move_cursor_down(),
            VimAction::MoveWordLeft => self.set_cursor(self.beginning_of_previous_word()),
            VimAction::MoveWordRight => self.set_cursor(self.end_of_next_word()),
            VimAction::MoveLineStart { move_up_at_bol } => {
                self.move_cursor_to_beginning_of_line(move_up_at_bol);
            }
            VimAction::MoveLineEnd { move_down_at_eol } => {
                self.move_cursor_to_end_of_line(move_down_at_eol);
            }
        }
        true
    }

    pub(super) fn handle_vim_extra_command(&mut self, event: KeyEvent) -> bool {
        if self.keymap.vim_normal.toggle_case.is_pressed(event) {
            self.start_vim_edit(VimAction::ToggleCase);
            return true;
        }
        if self.keymap.vim_normal.enter_replace_mode.is_pressed(event) {
            self.start_vim_edit(VimAction::EnterReplaceMode);
            return true;
        }

        if self.keymap.vim_normal.replace_char.is_pressed(event)
            && self.cursor_pos < self.end_of_current_line()
        {
            self.vim_pending = VimPending::Replace;
            return true;
        }
        if self.keymap.vim_normal.repeat_last_change.is_pressed(event) {
            if let Some(edits) = self.begin_vim_repeat() {
                for edit in edits {
                    if !self.apply_vim_edit(&edit) {
                        break;
                    }
                }
                self.finish_vim_repeat();
            }
            return true;
        }
        if self.keymap.vim_normal.find_forward.is_pressed(event) {
            self.start_vim_find(VimFindMotion::Forward, /*operator*/ None);
        } else if self.keymap.vim_normal.find_backward.is_pressed(event) {
            self.start_vim_find(VimFindMotion::Backward, /*operator*/ None);
        } else if self.keymap.vim_normal.till_forward.is_pressed(event) {
            self.start_vim_find(VimFindMotion::TillForward, /*operator*/ None);
        } else if self.keymap.vim_normal.till_backward.is_pressed(event) {
            self.start_vim_find(VimFindMotion::TillBackward, /*operator*/ None);
        } else if self.keymap.vim_normal.jump_top.is_pressed(event) {
            self.jump_to_vim_buffer_line(/*last*/ false, /*operator*/ None);
        } else if self.keymap.vim_normal.jump_bottom.is_pressed(event) {
            self.jump_to_vim_buffer_line(/*last*/ true, /*operator*/ None);
        } else {
            return false;
        }
        true
    }

    pub(super) fn handle_vim_operator_command(
        &mut self,
        operator: VimOperator,
        event: KeyEvent,
    ) -> bool {
        if self
            .keymap
            .vim_operator
            .motion_find_forward
            .is_pressed(event)
        {
            self.start_vim_find(VimFindMotion::Forward, Some(operator));
        } else if self
            .keymap
            .vim_operator
            .motion_find_backward
            .is_pressed(event)
        {
            self.start_vim_find(VimFindMotion::Backward, Some(operator));
        } else if self
            .keymap
            .vim_operator
            .motion_till_forward
            .is_pressed(event)
        {
            self.start_vim_find(VimFindMotion::TillForward, Some(operator));
        } else if self
            .keymap
            .vim_operator
            .motion_till_backward
            .is_pressed(event)
        {
            self.start_vim_find(VimFindMotion::TillBackward, Some(operator));
        } else if self.keymap.vim_operator.motion_jump_top.is_pressed(event)
            || self
                .keymap
                .vim_operator
                .motion_jump_bottom
                .is_pressed(event)
        {
            let last = self
                .keymap
                .vim_operator
                .motion_jump_bottom
                .is_pressed(event);
            match operator {
                VimOperator::Delete => {
                    self.start_vim_edit(VimAction::Delete(VimEditTarget::BufferJump { last }));
                }
                VimOperator::Change => {
                    self.start_vim_edit(VimAction::Change(VimEditTarget::BufferJump { last }));
                }
                VimOperator::Yank => self.jump_to_vim_buffer_line(last, Some(operator)),
            }
        } else {
            return false;
        }
        true
    }

    pub(super) fn handle_vim_pending_command(&mut self, pending: VimPending, event: KeyEvent) {
        match pending {
            VimPending::Replace => {
                if let Some(ch) = vim_command_char(event)
                    && !(self.single_line && matches!(ch, '\r' | '\n'))
                {
                    self.start_vim_edit(VimAction::Replace(ch));
                }
            }
            VimPending::Find { motion, operator } => {
                if let Some(ch) = vim_command_char(event) {
                    match operator {
                        Some(VimOperator::Delete) => {
                            self.start_vim_edit(VimAction::Delete(VimEditTarget::Find {
                                motion,
                                target: ch,
                            }));
                        }
                        Some(VimOperator::Change) => {
                            self.start_vim_edit(VimAction::Change(VimEditTarget::Find {
                                motion,
                                target: ch,
                            }));
                        }
                        Some(VimOperator::Yank) | None => {
                            self.find_vim_character(motion, operator, ch);
                        }
                    }
                }
            }
            VimPending::None | VimPending::Operator(_) | VimPending::TextObject { .. } => {}
        }
    }

    fn start_vim_find(&mut self, motion: VimFindMotion, operator: Option<VimOperator>) {
        self.vim_pending = VimPending::Find { motion, operator };
    }

    fn find_vim_character(
        &mut self,
        motion: VimFindMotion,
        operator: Option<VimOperator>,
        target: char,
    ) -> bool {
        let origin = self.cursor_pos;
        let found = match motion {
            VimFindMotion::Forward | VimFindMotion::TillForward => {
                let line_end = self.end_of_current_line();
                if origin >= line_end {
                    return false;
                }
                let start = self.next_atomic_boundary(origin);
                self.text[start..line_end]
                    .grapheme_indices(/*is_extended*/ true)
                    .find(|(offset, grapheme)| {
                        grapheme.starts_with(target) && self.is_vim_command_target(start + offset)
                    })
                    .map(|(offset, grapheme)| start + offset..start + offset + grapheme.len())
            }
            VimFindMotion::Backward | VimFindMotion::TillBackward => {
                let line_start = self.beginning_of_current_line();
                self.text[line_start..origin]
                    .grapheme_indices(/*is_extended*/ true)
                    .rev()
                    .find(|(offset, grapheme)| {
                        grapheme.starts_with(target)
                            && self.is_vim_command_target(line_start + offset)
                    })
                    .map(|(offset, grapheme)| {
                        let start = line_start + offset;
                        start..start + grapheme.len()
                    })
            }
        };
        let Some(position) = found else {
            return false;
        };
        if let Some(operator) = operator {
            let range = match motion {
                VimFindMotion::Forward => origin..position.end,
                VimFindMotion::Backward => position.start..origin,
                VimFindMotion::TillForward => origin..position.start,
                VimFindMotion::TillBackward => position.end..origin,
            };
            if operator == VimOperator::Yank {
                self.set_cursor(range.start);
            }
            self.apply_vim_operator_to_range(operator, range);
        } else {
            let destination = match motion {
                VimFindMotion::Forward | VimFindMotion::Backward => position.start,
                VimFindMotion::TillForward => {
                    let previous = self.text[..position.start]
                        .grapheme_indices(/*is_extended*/ true)
                        .next_back()
                        .map_or(origin, |(offset, _)| offset);
                    self.find_element_containing(previous)
                        .map_or(previous, |idx| self.elements[idx].range.start)
                }
                VimFindMotion::TillBackward => position.end,
            };
            self.set_cursor(destination);
        }
        true
    }

    fn jump_to_vim_buffer_line(&mut self, last: bool, operator: Option<VimOperator>) {
        if let Some(operator) = operator {
            let current = self.current_line_range_with_newline();
            let range = if last {
                current.start..self.text.len()
            } else {
                0..current.end
            };
            let append_final_empty = (last || self.cursor_pos == self.text.len())
                && !range.is_empty()
                && self.text[range.clone()].ends_with('\n');
            match operator {
                VimOperator::Delete => self.kill_line_range(range),
                VimOperator::Yank => self.yank_line_range(range),
                VimOperator::Change => {
                    self.kill_line_range(range);
                    self.vim_mode = VimMode::Insert;
                }
            }
            if append_final_empty {
                self.kill_buffer.push('\n');
            }
            return;
        }
        let start = if last {
            self.beginning_of_line(self.text.len())
        } else {
            0
        };
        self.set_cursor(start);
        self.set_cursor(self.first_non_blank_of_current_line());
    }

    pub(super) fn is_vim_command_target(&self, position: usize) -> bool {
        !self
            .elements
            .iter()
            .any(|element| element.range.contains(&position))
            && GraphemeCursor::new(position, self.text.len(), /*is_extended*/ true)
                .is_boundary(&self.text, /*chunk_start*/ 0)
                .unwrap_or(false)
    }
}

fn vim_command_char(event: KeyEvent) -> Option<char> {
    if event.code == KeyCode::Enter {
        return Some('\n');
    }
    let KeyCode::Char(ch) = event.code else {
        return None;
    };
    match event.modifiers {
        KeyModifiers::NONE => Some(ch),
        KeyModifiers::SHIFT => Some(if ch.is_ascii_lowercase() {
            ch.to_ascii_uppercase()
        } else {
            ch
        }),
        modifiers if crate::key_hint::is_altgr(modifiers) => Some(ch),
        _ => None,
    }
}

#[cfg(test)]
#[path = "vim_commands_tests.rs"]
mod tests;
