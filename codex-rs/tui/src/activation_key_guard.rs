//! Keep a held activation key from triggering another action.
//!
//! Terminals with enhanced keyboard reporting distinguish a held `Repeat` from a fresh `Press`.
//! A view transition on a press-only terminal can use a bounded window to block ambiguous presses.

use crate::key_hint::KeyBinding;
use crossterm::event::KeyEventKind;
use crossterm::event::KeyModifiers;
use std::time::Duration;
use std::time::Instant;

const INITIAL_GUARD: Duration = Duration::from_secs(/*secs*/ 1);
const LEGACY_REPEAT_GUARD: Duration = Duration::from_secs(/*secs*/ 1);

pub(crate) enum ActivationKeySuppression {
    ViewTransition,
    ReportedRepeats,
    PressOnlyFallback,
}

#[derive(Clone, Copy)]
pub(crate) struct ActivationKeyGuard {
    key: KeyBinding,
    block_until: Instant,
    legacy_repeat_fallback: bool,
    ignore_paired_release: bool,
    active: bool,
}

impl ActivationKeyGuard {
    pub(crate) fn new_at(key: KeyBinding, now: Instant, reported_repeats_only: bool) -> Self {
        Self {
            key,
            block_until: now.checked_add(INITIAL_GUARD).unwrap_or(now),
            legacy_repeat_fallback: !reported_repeats_only,
            ignore_paired_release: false,
            active: true,
        }
    }

    /// Protect a task action from autorepeat delivered as plain presses. Some keyboard
    /// settings delay the first repeat a full second, so leave room for delivery latency.
    /// Subsequent repeats extend the window. A physical release or distinct press ends it.
    pub(crate) fn for_task_action(key: KeyBinding, now: Instant) -> Self {
        Self {
            block_until: now + Duration::from_millis(1_250),
            ignore_paired_release:
                crate::terminal_capabilities::keyboard_modes::activation_release_may_be_paired(),
            ..Self::new_at(key, now, /*reported_repeats_only*/ false)
        }
    }

    /// Input may have queued while resuming a task. Keep reported-repeat-only
    /// guards (such as Enter) from swallowing a new press.
    pub(crate) fn resume_task_input(&mut self, now: Instant) {
        if self.legacy_repeat_fallback {
            self.extend_for_protected_view(now);
        }
    }

    pub(crate) fn extend_for_protected_view(&mut self, now: Instant) {
        self.legacy_repeat_fallback = true;
        self.block_until = self.block_until.max(now + INITIAL_GUARD);
    }

    pub(crate) fn consume(&mut self, key: KeyBinding, kind: KeyEventKind) -> bool {
        self.consume_at(key, kind, Instant::now())
    }

    fn consume_at(&mut self, key: KeyBinding, kind: KeyEventKind, now: Instant) -> bool {
        if !self.active {
            return false;
        }

        if self.key.is_same_physical_key(key) {
            if kind == KeyEventKind::Release {
                self.active = self.ignore_paired_release;
                return true;
            }
            // A new Ctrl shortcut (e.g. Ctrl+C after leader c) is a distinct press.
            // Reported repeats still belong to the original key as modifiers change.
            let added_ctrl = key.parts().1.contains(KeyModifiers::CONTROL)
                && !self.key.parts().1.contains(KeyModifiers::CONTROL);
            if kind == KeyEventKind::Press && (!self.legacy_repeat_fallback || added_ctrl) {
                self.active = false;
                return false;
            }
            if kind == KeyEventKind::Repeat || now <= self.block_until {
                let repeat_until = now.checked_add(LEGACY_REPEAT_GUARD).unwrap_or(now);
                self.block_until = self.block_until.max(repeat_until);
                return true;
            }
            self.active = false;
        } else if matches!(kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            self.active = false;
        }

        false
    }

    pub(crate) fn is_active(self) -> bool {
        self.active
    }
}

#[cfg(test)]
#[path = "activation_key_guard_tests.rs"]
mod tests;
