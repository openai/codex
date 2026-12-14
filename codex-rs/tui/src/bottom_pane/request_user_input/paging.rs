//! Paging for a wrapped question. Keep the first visible line stable when the
//! reply editor grows or shrinks, and use the last rendered height for input.

use std::cell::Cell;
use std::ops::Range;

use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyModifiers;

use crate::key_hint::KeyBinding;
use crate::keymap::KeymapContext;
use crate::keymap::KeymapContextSet;
use crate::keymap::RuntimeKeymap;

#[derive(Default)]
struct Viewport {
    start: usize,
    // Preserve the same source byte through successive rewraps until the reader pages.
    anchor: usize,
    height: usize,
    starts: Vec<usize>,
}

pub(super) struct QuestionPaging {
    keys: [Option<KeyBinding>; 2],
    viewport: Cell<Viewport>,
}

impl QuestionPaging {
    pub(super) fn new(keymap: &RuntimeKeymap) -> Self {
        Self {
            keys: paging_keys(keymap),
            viewport: Cell::default(),
        }
    }

    pub(super) fn reset(&mut self) {
        self.viewport.set(Viewport::default());
    }

    pub(super) fn hint(&self) -> Option<String> {
        match self.keys {
            [Some(up), Some(down)] => {
                Some(format!("{}/{}", up.display_label(), down.display_label()))
            }
            [Some(key), None] | [None, Some(key)] => Some(key.display_label()),
            [None, None] => None,
        }
    }

    pub(super) fn visible_lines(&self, starts: Vec<usize>, rows: u16) -> Range<usize> {
        let height = usize::from(rows).max(1);
        let anchor = self.viewport.take().anchor;
        let start = if starts.len() <= height {
            0
        } else {
            starts
                .partition_point(|&byte| byte <= anchor)
                .saturating_sub(1)
        };
        let end = (start + height).min(starts.len());
        self.viewport.set(Viewport {
            start,
            anchor,
            height,
            starts,
        });
        start..end
    }

    pub(super) fn handle_key(&mut self, key: KeyEvent) -> bool {
        let [up, down] = self.keys;
        let view = self.viewport.get_mut();
        if view.starts.len() <= view.height {
            return false;
        }
        if up.is_some_and(|binding| binding.is_press(key)) {
            // After a resize, resume at a page boundary without skipping any lines.
            let previous = if view.start == 0 && down.is_none() {
                view.starts.len()
            } else {
                view.start
            };
            view.start = previous.saturating_sub(1) / view.height * view.height;
        } else if down.is_some_and(|binding| binding.is_press(key)) {
            let next = (view.start / view.height + 1) * view.height;
            if next < view.starts.len() {
                view.start = next;
            } else if up.is_none() {
                view.start = 0;
            }
        } else {
            return false;
        }
        view.anchor = view.starts[view.start];
        true
    }
}

fn paging_keys(keymap: &RuntimeKeymap) -> [Option<KeyBinding>; 2] {
    // Use the same pair in the list and the editor so Tab never changes its meaning.
    let common = KeymapContextSet::new(KeymapContext::Global).with(KeymapContext::Chat);
    let contexts = [
        common.with(KeymapContext::List),
        common
            .with(KeymapContext::Composer)
            .with(KeymapContext::Editor),
    ];
    let pages = [KeyCode::PageUp, KeyCode::PageDown];
    let mut keys = [None, None];
    for (codes, modifiers) in [
        (pages, KeyModifiers::ALT),
        (pages, KeyModifiers::CONTROL),
        ([KeyCode::Home, KeyCode::End], KeyModifiers::ALT),
        (pages, KeyModifiers::ALT | KeyModifiers::SHIFT),
        (pages, KeyModifiers::CONTROL | KeyModifiers::SHIFT),
        (pages, KeyModifiers::CONTROL | KeyModifiers::ALT),
    ] {
        let pair = codes.map(|code| {
            let event = KeyEvent::new(code, modifiers);
            contexts
                .iter()
                .all(|&ctx| !keymap.has_binding_or_prefix(event, ctx))
                .then_some(KeyBinding::new(code, modifiers))
        });
        if pair.iter().all(Option::is_some) {
            return pair;
        }
        // Keep independent fallbacks in case no matching pair is available.
        keys = [keys[0].or(pair[0]), keys[1].or(pair[1])];
    }
    keys
}
