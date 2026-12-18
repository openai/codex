//! Numeric prefixes shared by Vim editing and transcript selection. Counts multiply across
//! an operator, are discarded on completion/cancellation, and travel with semantic edits for dot.
//! Digits 1-9 are reserved in Normal/operator/search keymaps, as are all digit chord prefixes.
//! Bare counts expire silently after ten seconds without a digit; zero then starts a line.
//! Counts saturate at 999, including multiplied operator counts; traversal also stops at boundaries.

use super::TextArea;
use super::VimMotion;
use super::VimPending;
use crate::key_hint::KeyBindingListExt;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyModifiers;
use std::ops::Range;
use std::time::Duration;
use tokio::time::Instant;

const MAX_COUNT: usize = 999;

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct VimCounts {
    expires: Option<Instant>,
    digits: usize,
    operator: usize,
}

impl VimCounts {
    pub(crate) fn active(self) -> bool {
        self.digits() != 0 || self.operator != 0
    }

    pub(crate) fn value(self) -> usize {
        self.digits()
            .max(1)
            .saturating_mul(self.operator.max(1))
            .min(MAX_COUNT)
    }

    pub(crate) fn start_operator(&mut self) {
        self.operator = std::mem::take(self).digits();
    }

    fn digits(self) -> usize {
        match self.expires {
            Some(deadline) if Instant::now() >= deadline => 0,
            _ => self.digits,
        }
    }

    pub(crate) fn push_digit(&mut self, key: KeyEvent) -> bool {
        let KeyCode::Char(ch @ '0'..='9') = key.code else {
            return false;
        };
        let digits = self.digits();
        if key.modifiers != KeyModifiers::NONE || (digits == 0 && ch == '0') {
            return false;
        }
        self.digits = (digits * 10 + usize::from(ch as u8 - b'0')).min(MAX_COUNT);
        self.expires = Some(Instant::now() + Duration::from_secs(10));
        true
    }

    /// A command in progress owns its count until it completes or is cancelled.
    pub(crate) fn freeze(&mut self) {
        self.digits = self.digits();
        self.expires = None;
    }
}

impl TextArea {
    pub(crate) fn cancel_vim_count(&mut self) {
        self.vim_commands.counts = VimCounts::default();
    }

    pub(in crate::bottom_pane) fn consume_vim_count(&mut self, event: KeyEvent) -> bool {
        let consumed = self.is_vim_normal_mode()
            && self.vim_query().is_none()
            && matches!(self.vim_pending, VimPending::None | VimPending::Operator(_))
            && self.vim_commands.counts.push_digit(event);
        if !consumed || !matches!(self.vim_pending, VimPending::None) {
            self.vim_commands.counts.freeze();
        }
        consumed
    }

    pub(super) fn vim_normal_motion(&self, event: KeyEvent) -> Option<VimMotion> {
        let keys = &self.keymap.vim_normal;
        [
            (&keys.move_left, VimMotion::Left),
            (&keys.move_right, VimMotion::Right),
            (&keys.move_down, VimMotion::Down),
            (&keys.move_up, VimMotion::Up),
            (&keys.move_word_forward, VimMotion::WordForward),
            (&keys.move_word_backward, VimMotion::WordBackward),
            (&keys.move_word_end, VimMotion::WordEnd),
            (&keys.move_line_start, VimMotion::LineStart),
            (&keys.move_line_end, VimMotion::LineEnd),
        ]
        .into_iter()
        .find_map(|(keys, motion)| keys.is_pressed(event).then_some(motion))
    }

    pub(super) fn move_vim_counted(&mut self, motion: VimMotion, count: usize) {
        if motion == VimMotion::LineEnd {
            if count > 1 {
                self.set_cursor(self.vim_counted_lines(count - 1).end);
            }
            self.set_cursor(self.vim_line_end_cursor());
            return;
        }
        let horizontal_boundary = match motion {
            VimMotion::Left => self.beginning_of_current_line(),
            VimMotion::Right => self.vim_line_end_cursor(),
            VimMotion::Up
            | VimMotion::Down
            | VimMotion::WordForward
            | VimMotion::WordBackward
            | VimMotion::WordEnd
            | VimMotion::LineStart
            | VimMotion::LineEnd => 0,
        };
        for _ in 0..count.min(self.text.len().saturating_add(1)) {
            let before = self.cursor_pos;
            match motion {
                VimMotion::Left => {
                    self.set_cursor(
                        self.prev_atomic_boundary(self.cursor_pos)
                            .max(horizontal_boundary),
                    );
                }
                VimMotion::Right => {
                    let next = self.next_atomic_boundary(self.cursor_pos);
                    self.set_cursor(next.min(horizontal_boundary).max(self.cursor_pos));
                }
                VimMotion::Up => self.move_cursor_up(),
                VimMotion::Down => self.move_cursor_down(),
                VimMotion::WordForward => self.set_cursor(self.beginning_of_next_word()),
                VimMotion::WordBackward => self.set_cursor(self.beginning_of_previous_word()),
                VimMotion::WordEnd => self.set_cursor(self.vim_word_end_cursor()),
                VimMotion::LineStart => self.set_cursor(self.beginning_of_current_line()),
                VimMotion::LineEnd => unreachable!(),
            }
            if before == self.cursor_pos {
                break;
            }
        }
    }

    pub(super) fn vim_counted_lines(&self, count: usize) -> Range<usize> {
        let start = self.beginning_of_current_line();
        let mut end = start;
        for _ in 0..count.min(self.text.len().saturating_add(1)) {
            let eol = self.end_of_line(end);
            end = eol + usize::from(eol < self.text.len());
            if end == self.text.len() {
                break;
            }
        }
        start..end
    }
}
