//! Key binding primitives and input matching for the TUI.
//!
//! This module provides `KeyBinding`, the runtime representation of a single
//! keybinding (key code + modifier set), along with matching logic that handles
//! cross-terminal inconsistencies in how shifted letters and raw C0 control
//! characters are reported.
//!
//! List and picker code should match navigation through these helpers instead
//! of comparing `KeyEvent` values directly. The matcher owns compatibility for
//! terminals that report control chords as C0 characters, while
//! `is_plain_text_key_event` gives searchable pickers a shared boundary between
//! text input and navigation commands.
//!
//! Rendering helpers emphasize each complete shortcut uniformly, including its separators.
//! Plain-text uses share the same compact labels.

use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyEventKind;
use crossterm::event::KeyModifiers;
use ratatui::style::Color;
use ratatui::style::Style;
use ratatui::text::Span;
use std::hash::Hash;
use std::hash::Hasher;

#[cfg(any(test, target_os = "macos"))]
const MODIFIER_LABELS: [(KeyModifiers, &str); 4] = [
    (KeyModifiers::CONTROL, "⌃"),
    (KeyModifiers::SHIFT, "⇧"),
    (KeyModifiers::ALT, "⌥"),
    (KeyModifiers::SUPER, "⌘"),
];
#[cfg(not(any(test, target_os = "macos")))]
const MODIFIER_LABELS: [(KeyModifiers, &str); 4] = [
    #[cfg(target_os = "linux")]
    (KeyModifiers::CONTROL, "^"),
    #[cfg(not(target_os = "linux"))]
    (KeyModifiers::CONTROL, "ctrl"),
    (KeyModifiers::SHIFT, "shift"),
    (KeyModifiers::ALT, "alt"),
    (KeyModifiers::SUPER, "super"),
];

/// One concrete key event that can trigger a TUI action.
///
/// Matching via `is_press` handles exact equality plus compatibility fallbacks
/// for terminals that report uppercase letters without SHIFT and Ctrl keys as
/// raw C0 control characters. This means a binding defined as `shift-a` will
/// match either `Shift+a` or plain `A`, and `ctrl-j` will match raw LF.
///
/// This does not model multi-key chords or partial matches; callers that need
/// sequences must keep that state outside this type.
#[derive(Clone, Copy, Debug, Eq)]
pub(crate) struct KeyBinding {
    key: KeyCode,
    modifiers: KeyModifiers,
    // Physical identity is only for held keys. Shortcut matching uses the active layout.
    base_key: Option<char>,
}

impl PartialEq for KeyBinding {
    fn eq(&self, other: &Self) -> bool {
        self.parts() == other.parts()
    }
}

impl Hash for KeyBinding {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.parts().hash(state);
    }
}

/// A user-visible shortcut made from one key or a two-key chord.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum ShortcutHint {
    Single(KeyBinding),
    Chord {
        prefix: KeyBinding,
        completion: KeyBinding,
    },
}

impl ShortcutHint {
    pub(crate) fn spans(self) -> Vec<Span<'static>> {
        vec![self.into()]
    }

    pub(crate) fn display_label(self) -> String {
        match self {
            Self::Single(binding) => binding.display_label(),
            Self::Chord { prefix, completion } => {
                format!("{} {}", prefix.display_label(), completion.display_label())
            }
        }
    }

    pub(crate) fn is_press(self, event: KeyEvent) -> bool {
        matches!(self, Self::Single(binding) if binding.is_press(event))
    }
}

impl From<KeyBinding> for ShortcutHint {
    fn from(binding: KeyBinding) -> Self {
        Self::Single(binding)
    }
}

impl KeyBinding {
    pub(crate) fn display_label(&self) -> String {
        if self.key == KeyCode::BackTab {
            return Self::new(KeyCode::Tab, self.modifiers | KeyModifiers::SHIFT).display_label();
        }
        let mut label = String::new();
        for (modifier, name) in MODIFIER_LABELS {
            if self.modifiers.contains(modifier) {
                label.push_str(name);
                if !matches!(name, "⌃" | "⇧" | "⌥" | "⌘" | "^") {
                    label.push('+');
                }
            }
        }
        let key = match self.key {
            #[cfg(test)]
            KeyCode::Backspace => "backspace".to_string(),
            #[cfg(test)]
            KeyCode::Delete => "del".to_string(),
            KeyCode::Enter => "enter".to_string(),
            KeyCode::Char(' ') => "space".to_string(),
            KeyCode::Up => "↑".to_string(),
            KeyCode::Down => "↓".to_string(),
            KeyCode::Left => "←".to_string(),
            KeyCode::Right => "→".to_string(),
            KeyCode::PageUp => "pgup".to_string(),
            KeyCode::PageDown => "pgdn".to_string(),
            _ => self.key.to_string().to_ascii_lowercase(),
        };
        label.push_str(&key);
        label
    }

    pub(crate) const fn new(key: KeyCode, modifiers: KeyModifiers) -> Self {
        Self {
            key,
            modifiers,
            base_key: None,
        }
    }

    pub(crate) fn from_event(event: KeyEvent) -> Self {
        let (key, modifiers) = normalize_key_parts(event.code, event.modifiers);
        Self {
            key,
            modifiers,
            base_key: event.base_layout.map(|(ch, _)| ch),
        }
    }

    pub fn is_press(&self, event: KeyEvent) -> bool {
        normalize_key_parts(self.key, self.modifiers)
            == normalize_key_parts(event.code, event.modifiers)
            && (event.kind == KeyEventKind::Press || event.kind == KeyEventKind::Repeat)
    }

    pub(crate) const fn parts(&self) -> (KeyCode, KeyModifiers) {
        (self.key, self.modifiers)
    }

    /// Legacy Ctrl+] is reported as Ctrl+5; keep matching and conflicts consistent.
    pub(crate) fn normalized_parts(&self) -> (KeyCode, KeyModifiers) {
        match self.parts() {
            (KeyCode::Char('5'), KeyModifiers::CONTROL) => ctrl(KeyCode::Char(']')).parts(),
            parts => parts,
        }
    }

    /// Return whether two events came from the same held key.
    ///
    /// Releasing Shift can change '%' into '5'. Prefer a reported base key on both events,
    /// falling back to the active key and treating Tab and BackTab alike.
    pub(crate) fn is_same_physical_key(self, other: Self) -> bool {
        if let (Some(left), Some(right)) = (self.base_key, other.base_key) {
            return left == right;
        }
        let physical_code = |binding: Self| match binding.normalized_parts().0 {
            KeyCode::BackTab => KeyCode::Tab,
            code => code,
        };
        physical_code(self) == physical_code(other)
    }

    pub(crate) fn spans(&self) -> Vec<Span<'static>> {
        vec![self.into()]
    }
}

/// The terminal can identify the physical Ctrl+C/D keys even when the active
/// layout produces another character. Check the original modifiers because a
/// shifted character can already have consumed Shift in `event.modifiers`.
pub(crate) fn base_layout_shortcut(event: KeyEvent) -> Option<KeyEvent> {
    let (KeyCode::Char(active), Some((base @ ('c' | 'd'), KeyModifiers::CONTROL))) =
        (event.code, event.base_layout)
    else {
        return None;
    };
    (!active.is_ascii()).then_some(KeyEvent {
        code: KeyCode::Char(base),
        base_layout: None,
        ..event
    })
}

pub(crate) fn normalize_key_parts(
    key: KeyCode,
    mut modifiers: KeyModifiers,
) -> (KeyCode, KeyModifiers) {
    if key == KeyCode::BackTab || (key == KeyCode::Tab && modifiers.contains(KeyModifiers::SHIFT)) {
        modifiers.remove(KeyModifiers::SHIFT);
        return (KeyCode::BackTab, modifiers);
    }
    let KeyCode::Char(ch) = key else {
        return (key, modifiers);
    };
    if modifiers.is_empty()
        && let Some(ctrl_char) = c0_control_char_to_ctrl_char(ch)
    {
        return normalize_key_parts(KeyCode::Char(ctrl_char), KeyModifiers::CONTROL);
    }
    if ch.is_ascii_uppercase() {
        modifiers.insert(KeyModifiers::SHIFT);
        return (KeyCode::Char(ch.to_ascii_lowercase()), modifiers);
    }
    let (key, modifiers) = normalize_non_ascii_key_parts(key, modifiers);
    KeyBinding::new(key, modifiers).normalized_parts()
}

/// Give configured Unicode literals and terminal events the same scalar identity.
/// ASCII and named-key aliases keep their existing configuration rules.
pub(crate) fn normalize_non_ascii_key_parts(
    key: KeyCode,
    mut modifiers: KeyModifiers,
) -> (KeyCode, KeyModifiers) {
    if let KeyCode::Char(ch) = key
        && !ch.is_ascii()
        && ch.is_uppercase()
    {
        let mut lowercase = ch.to_lowercase();
        if let Some(lower) = lowercase.next()
            && lowercase.next().is_none()
            && lower != ch
            && !lower.is_ascii()
        {
            // A key contains one scalar. Never fold a Unicode key into an ASCII consent key.
            modifiers.insert(KeyModifiers::SHIFT);
            return (KeyCode::Char(lower), modifiers);
        }
    }
    (key, modifiers)
}

fn c0_control_char_to_ctrl_char(ch: char) -> Option<char> {
    let code = u32::from(ch);
    match code {
        0x00 => Some(' '),
        0x01..=0x1a => char::from_u32(code - 0x01 + u32::from('a')),
        0x1c..=0x1f => char::from_u32(code - 0x1c + u32::from('4')),
        _ => None,
    }
}

/// Matching helpers for one action's keybinding set.
///
/// Implementations are expected to treat the slice as alternatives for one
/// action. They should not interpret order as priority for dispatch; order is
/// reserved for UI hint selection via `primary_binding`.
pub(crate) trait KeyBindingListExt {
    /// True when any binding in this set matches `event`.
    fn is_pressed(&self, event: KeyEvent) -> bool;
}

impl KeyBindingListExt for [KeyBinding] {
    fn is_pressed(&self, event: KeyEvent) -> bool {
        self.iter().any(|binding| binding.is_press(event))
    }
}

/// Returns whether an event should be treated as literal text input.
///
/// Searchable pickers use this to avoid stealing plain printable characters for
/// navigation when the same character might be a valid query. For example, a
/// list may bind `j` and `k` for movement, but a searchable list must let
/// plain `j` update the query while still allowing `Ctrl+J` or `Cmd+J` to move.
/// Calling this after normalizing keybindings would blur that distinction and
/// cause printable search input to disappear.
pub(crate) fn is_plain_text_key_event(event: KeyEvent) -> bool {
    matches!(
        event,
        KeyEvent {
            code: KeyCode::Char(ch),
            modifiers,
            ..
        } if !ch.is_ascii_control()
            && !modifiers.contains(KeyModifiers::CONTROL)
            && !modifiers.contains(KeyModifiers::ALT)
            && !modifiers.contains(KeyModifiers::SUPER)
    )
}

pub(crate) const fn plain(key: KeyCode) -> KeyBinding {
    KeyBinding::new(key, KeyModifiers::NONE)
}

pub(crate) const fn alt(key: KeyCode) -> KeyBinding {
    KeyBinding::new(key, KeyModifiers::ALT)
}

pub(crate) const fn shift(key: KeyCode) -> KeyBinding {
    KeyBinding::new(key, KeyModifiers::SHIFT)
}

pub(crate) const fn ctrl(key: KeyCode) -> KeyBinding {
    KeyBinding::new(key, KeyModifiers::CONTROL)
}

pub(crate) const fn ctrl_alt(key: KeyCode) -> KeyBinding {
    KeyBinding::new(key, KeyModifiers::CONTROL.union(KeyModifiers::ALT))
}

impl From<KeyBinding> for Span<'static> {
    fn from(binding: KeyBinding) -> Self {
        (&binding).into()
    }
}
impl From<&KeyBinding> for Span<'static> {
    fn from(binding: &KeyBinding) -> Self {
        Span::styled(binding.display_label(), key_hint_style())
    }
}

impl From<ShortcutHint> for Span<'static> {
    fn from(hint: ShortcutHint) -> Self {
        Span::styled(hint.display_label(), key_hint_style())
    }
}

fn key_hint_style() -> Style {
    let preferred = match (
        crate::terminal_palette::default_fg(),
        crate::terminal_palette::default_bg(),
    ) {
        (Some(fg), Some(bg)) if crate::color::is_light(bg) => {
            crate::terminal_palette::rgb_color(crate::color::blend(fg, bg, /*alpha*/ 0.85))
        }
        _ => Color::Reset,
    };
    Style::default()
        .fg(crate::style::readable_color_on(
            preferred, /*background*/ None,
        ))
        .bold()
        .not_dim()
}

/// Emphasize the complete key label, including chords, alternatives, and literal punctuation.
pub(crate) fn key_label_spans(label: &str) -> Vec<Span<'static>> {
    vec![Span::styled(label.to_owned(), key_hint_style())]
}

pub(crate) fn has_ctrl_or_alt(mods: KeyModifiers) -> bool {
    (mods.contains(KeyModifiers::CONTROL) || mods.contains(KeyModifiers::ALT)) && !is_altgr(mods)
}

#[cfg(windows)]
#[inline]
pub(crate) fn is_altgr(mods: KeyModifiers) -> bool {
    mods.contains(KeyModifiers::ALT) && mods.contains(KeyModifiers::CONTROL)
}

#[cfg(not(windows))]
#[inline]
pub(crate) fn is_altgr(_mods: KeyModifiers) -> bool {
    false
}

#[cfg(test)]
#[path = "key_hint_label_tests.rs"]
mod label_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_press_accepts_press_and_repeat_but_rejects_release() {
        let binding = ctrl(KeyCode::Char('k'));
        let press = KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL);
        let repeat = KeyEvent {
            kind: KeyEventKind::Repeat,
            ..press
        };
        let release = KeyEvent {
            kind: KeyEventKind::Release,
            ..press
        };
        let wrong_modifiers = KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE);

        assert!(binding.is_press(press));
        assert!(binding.is_press(repeat));
        assert!(!binding.is_press(release));
        assert!(!binding.is_press(wrong_modifiers));
    }

    #[test]
    fn keybinding_list_ext_matches_any_binding() {
        let bindings = [plain(KeyCode::Char('a')), ctrl(KeyCode::Char('b'))];

        assert!(bindings.is_pressed(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE)));
        assert!(bindings.is_pressed(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL)));
        assert!(!bindings.is_pressed(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE)));
    }

    #[test]
    fn super_char_event_is_not_plain_text() {
        assert!(!is_plain_text_key_event(KeyEvent::new(
            KeyCode::Char('j'),
            KeyModifiers::SUPER,
        )));
    }

    #[test]
    fn shifted_letter_binding_matches_uppercase_char_events() {
        let binding = shift(KeyCode::Char('a'));

        assert!(binding.is_press(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::SHIFT)));
        assert!(binding.is_press(KeyEvent::new(KeyCode::Char('A'), KeyModifiers::NONE)));
        assert!(binding.is_press(KeyEvent::new(KeyCode::Char('A'), KeyModifiers::SHIFT)));
    }

    #[test]
    fn shift_letter_binding_preserves_other_modifiers_with_uppercase_compat() {
        let binding = KeyBinding::new(
            KeyCode::Char('i'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        );

        assert!(binding.is_press(KeyEvent::new(KeyCode::Char('I'), KeyModifiers::CONTROL)));
    }

    #[test]
    fn shift_letter_binding_does_not_match_plain_lowercase_or_other_uppercase() {
        let binding = shift(KeyCode::Char('o'));

        assert!(!binding.is_press(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE)));
        assert!(!binding.is_press(KeyEvent::new(KeyCode::Char('P'), KeyModifiers::NONE)));
    }

    #[test]
    fn ctrl_letter_binding_matches_c0_control_char_events() {
        let binding = ctrl(KeyCode::Char('p'));

        assert!(binding.is_press(KeyEvent::new(KeyCode::Char('\u{0010}'), KeyModifiers::NONE)));
        assert!(!binding.is_press(KeyEvent::new(KeyCode::Char('\u{0010}'), KeyModifiers::ALT)));
    }

    #[test]
    fn ctrl_bindings_match_all_supported_c0_control_char_events() {
        let cases = [
            (' ', '\u{0000}'),
            ('a', '\u{0001}'),
            ('b', '\u{0002}'),
            ('c', '\u{0003}'),
            ('d', '\u{0004}'),
            ('e', '\u{0005}'),
            ('f', '\u{0006}'),
            ('g', '\u{0007}'),
            ('h', '\u{0008}'),
            ('i', '\u{0009}'),
            ('j', '\u{000a}'),
            ('k', '\u{000b}'),
            ('l', '\u{000c}'),
            ('m', '\u{000d}'),
            ('n', '\u{000e}'),
            ('o', '\u{000f}'),
            ('p', '\u{0010}'),
            ('q', '\u{0011}'),
            ('r', '\u{0012}'),
            ('s', '\u{0013}'),
            ('t', '\u{0014}'),
            ('u', '\u{0015}'),
            ('v', '\u{0016}'),
            ('w', '\u{0017}'),
            ('x', '\u{0018}'),
            ('y', '\u{0019}'),
            ('z', '\u{001a}'),
            ('4', '\u{001c}'),
            ('5', '\u{001d}'),
            (']', '\u{001d}'),
            ('6', '\u{001e}'),
            ('7', '\u{001f}'),
        ];

        for (ctrl_char, c0_char) in cases {
            assert!(
                ctrl(KeyCode::Char(ctrl_char))
                    .is_press(KeyEvent::new(KeyCode::Char(c0_char), KeyModifiers::NONE)),
                "expected raw C0 {c0_char:?} to match ctrl-{ctrl_char}"
            );
            assert!(
                !ctrl(KeyCode::Char(ctrl_char))
                    .is_press(KeyEvent::new(KeyCode::Char(c0_char), KeyModifiers::ALT)),
                "expected modified raw C0 {c0_char:?} not to match ctrl-{ctrl_char}"
            );
        }
    }

    #[test]
    fn ctrl_binding_does_not_match_ambiguous_c0_escape_or_delete() {
        assert!(
            !ctrl(KeyCode::Char('['))
                .is_press(KeyEvent::new(KeyCode::Char('\u{001b}'), KeyModifiers::NONE,))
        );
        assert!(
            !ctrl(KeyCode::Char('?'))
                .is_press(KeyEvent::new(KeyCode::Char('\u{007f}'), KeyModifiers::NONE,))
        );
    }

    #[test]
    fn history_search_ctrl_bindings_match_c0_control_char_events() {
        assert!(
            ctrl(KeyCode::Char('r'))
                .is_press(KeyEvent::new(KeyCode::Char('\u{0012}'), KeyModifiers::NONE))
        );
        assert!(
            ctrl(KeyCode::Char('s'))
                .is_press(KeyEvent::new(KeyCode::Char('\u{0013}'), KeyModifiers::NONE))
        );
    }

    #[test]
    fn ctrl_alt_sets_both_modifiers() {
        assert_eq!(
            ctrl_alt(KeyCode::Char('v')).parts(),
            (
                KeyCode::Char('v'),
                KeyModifiers::CONTROL | KeyModifiers::ALT
            )
        );
    }

    #[test]
    fn has_ctrl_or_alt_checks_supported_modifier_combinations() {
        assert!(!has_ctrl_or_alt(KeyModifiers::NONE));
        assert!(has_ctrl_or_alt(KeyModifiers::CONTROL));
        assert!(has_ctrl_or_alt(KeyModifiers::ALT));

        #[cfg(windows)]
        assert!(!has_ctrl_or_alt(KeyModifiers::CONTROL | KeyModifiers::ALT));
        #[cfg(not(windows))]
        assert!(has_ctrl_or_alt(KeyModifiers::CONTROL | KeyModifiers::ALT));
    }
}
