//! Numeric prefixes for basic Vim motions and line/motion operators. Counts multiply across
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

#[derive(Debug, Default)]
pub(super) struct VimCounts {
    expires: Option<Instant>,
    digits: usize,
    operator: usize,
}

impl VimCounts {
    pub(super) fn active(&self) -> bool {
        (self.digits != 0 || self.operator != 0)
            && self
                .expires
                .is_none_or(|deadline| Instant::now() < deadline)
    }

    pub(super) fn value(&self) -> usize {
        self.digits
            .max(1)
            .saturating_mul(self.operator.max(1))
            .min(MAX_COUNT)
    }

    pub(super) fn start_operator(&mut self) {
        self.operator = std::mem::take(&mut self.digits);
    }
}

impl TextArea {
    pub(crate) fn cancel_vim_count(&mut self) {
        self.vim_commands.counts = VimCounts::default();
    }

    pub(in crate::bottom_pane) fn consume_vim_count(&mut self, event: KeyEvent) -> bool {
        if !self.vim_commands.counts.active() {
            self.cancel_vim_count();
        }
        self.vim_commands.counts.expires = None;
        if !self.is_vim_normal_mode()
            || self.vim_query().is_some()
            || !matches!(self.vim_pending, VimPending::None | VimPending::Operator(_))
            || event.modifiers != KeyModifiers::NONE
        {
            return false;
        }
        let KeyCode::Char(ch @ '0'..='9') = event.code else {
            return false;
        };
        let digits = &mut self.vim_commands.counts.digits;
        if ch == '0' && *digits == 0 {
            return false;
        }
        *digits = digits
            .saturating_mul(10)
            .saturating_add((ch as u8 - b'0') as usize)
            .min(MAX_COUNT);
        if matches!(self.vim_pending, VimPending::None) {
            self.vim_commands.counts.expires = Some(Instant::now() + Duration::from_secs(10));
        }
        true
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
