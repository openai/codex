//! A shortcut guide built from runtime bindings. It opens as a grouped action list.
//! The optional tenkeyless keyboard highlights a modifier layer with action callouts.
//! Keys outside the diagram remain available in the list. If the keyboard cannot
//! be drawn, the guide shows the full action list.

mod keyboard;

use super::footer::FooterMode;
use super::footer::FooterProps;
use crate::key_hint;
use crate::key_hint::KeyBinding;
use crate::key_hint::ShortcutHint;
use crate::keymap::KeymapContext;
use crate::keymap::KeymapContextSet;
use crate::keymap::RuntimeKeymap;
use crate::keymap::bindings_for_action;
use crate::multi_agents::next_agent_shortcut;
use crate::multi_agents::previous_agent_shortcut;
use crate::shortcut_help::Group;
use crate::shortcut_help::Shortcut;
use crate::style::accent_color;
use crate::style::secondary_text_style;
use crate::wrapping::word_wrap_lines;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyEventKind;
use crossterm::event::KeyModifiers;
use crossterm::event::ModifierKeyCode;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Styled;
use ratatui::style::Stylize;
use ratatui::text::Line;
use ratatui::widgets::Paragraph;
use ratatui::widgets::Widget;
use std::collections::HashMap;

/// Guide shortcuts selected from keys available in the current composer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ShortcutGuideKeys {
    view: Option<KeyCode>,
    layer: Option<KeyCode>,
    paste_image: Option<ShortcutHint>,
}

impl ShortcutGuideKeys {
    pub(super) fn from_keymap(keymap: &RuntimeKeymap, paste_image: KeyBinding) -> Self {
        let conflicts = |context: KeymapContext| {
            context == KeymapContext::Pager || context.overlaps(KeymapContext::Composer)
        };
        let is_free = |key| {
            // The guide opens on an empty draft, so queue has nothing to send.
            !crate::keymap::keymap_action_ids().any(|id| {
                conflicts(id.context)
                    && (id.context != KeymapContext::Composer || id.action != "queue")
                    && bindings_for_action(keymap, id.context.config_name(), id.action)
                        .is_some_and(|bindings| bindings.contains(&key))
            }) && !keymap
                .chords
                .bindings
                .iter()
                .any(|binding| conflicts(binding.action.context) && binding.chord.prefix == key)
        };
        let mut free = std::iter::once(KeyCode::Tab)
            .chain((1..=12).map(KeyCode::F))
            .filter(|&code| is_free(key_hint::plain(code)));
        let (code, modifiers) = paste_image.parts();
        let composer = KeymapContextSet::new(KeymapContext::Composer).with(KeymapContext::Editor);
        Self {
            view: free.next(),
            layer: free.next(),
            paste_image: keymap
                .allows_image_paste(KeyEvent::new(code, modifiers), composer)
                .then_some(paste_image.into()),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum ShortcutView {
    #[default]
    List,
    Keyboard(ModifierLayers),
}

impl ShortcutView {
    pub(super) fn handle_key(&mut self, event: KeyEvent, props: &FooterProps) -> bool {
        if props
            .key_hints
            .shortcut_guide
            .view
            .is_some_and(|key| key_hint::plain(key).is_press(event))
        {
            if event.kind == KeyEventKind::Press {
                *self = match self {
                    Self::List => Self::Keyboard(ModifierLayers::default()),
                    Self::Keyboard(_) => Self::List,
                };
            }
            return true;
        }
        match self {
            Self::List => false,
            Self::Keyboard(layers) => layers.handle_key(event, props),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ModifierLayers {
    left: KeyModifiers,
    right: KeyModifiers,
    held: KeyModifiers,
    selected: KeyModifiers,
}

impl Default for ModifierLayers {
    fn default() -> Self {
        Self {
            left: KeyModifiers::NONE,
            right: KeyModifiers::NONE,
            held: KeyModifiers::NONE,
            selected: KeyModifiers::NONE,
        }
    }
}

fn modifier_side(key: ModifierKeyCode) -> Option<(KeyModifiers, bool)> {
    use KeyModifiers as M;
    use ModifierKeyCode::*;
    Some(match key {
        LeftShift => (M::SHIFT, true),
        RightShift => (M::SHIFT, false),
        LeftControl => (M::CONTROL, true),
        RightControl => (M::CONTROL, false),
        LeftAlt => (M::ALT, true),
        RightAlt => (M::ALT, false),
        LeftSuper => (M::SUPER, true),
        RightSuper => (M::SUPER, false),
        LeftHyper => (M::HYPER, true),
        RightHyper => (M::HYPER, false),
        LeftMeta => (M::META, true),
        RightMeta => (M::META, false),
        IsoLevel3Shift | IsoLevel5Shift => return None,
    })
}

impl ModifierLayers {
    fn active(self) -> KeyModifiers {
        match self.held {
            KeyModifiers::NONE => self.selected,
            held => held,
        }
    }

    fn lights(self, key: ModifierKeyCode) -> bool {
        modifier_side(key).is_some_and(|(modifier, left)| {
            let side = if left { self.left } else { self.right };
            self.active().contains(modifier)
                && (side.contains(modifier) || !(self.left | self.right).contains(modifier))
        })
    }

    pub(super) fn release_held(&mut self) -> bool {
        let was_held = !self.held.is_empty();
        self.left = KeyModifiers::NONE;
        self.right = KeyModifiers::NONE;
        self.held = KeyModifiers::NONE;
        was_held
    }

    pub(super) fn handle_key(&mut self, event: KeyEvent, props: &FooterProps) -> bool {
        if let KeyCode::Modifier(key) = event.code {
            if let Some((modifier, left)) = modifier_side(key) {
                let side = if left {
                    &mut self.left
                } else {
                    &mut self.right
                };
                // Crossterm includes the key's own modifier bit even on release.
                side.set(modifier, event.kind != KeyEventKind::Release);
                self.held = self.left | self.right | (event.modifiers - modifier);
            }
            return true;
        }
        if !props
            .key_hints
            .shortcut_guide
            .layer
            .is_some_and(|key| key_hint::plain(key).is_press(event))
        {
            return false;
        }
        if event.kind == KeyEventKind::Press {
            self.selected = bindings(props)
                .into_iter()
                .flat_map(|(_, entries)| entries)
                .flat_map(|entry| entry.keys.into_iter().flatten())
                .map(|key| key_position(key).1)
                .filter(|layer| layer.bits() > self.selected.bits())
                .min_by_key(KeyModifiers::bits)
                .unwrap_or(KeyModifiers::NONE);
        }
        true
    }
}

struct Entry {
    keys: [Option<ShortcutHint>; 2],
    action: &'static str,
    callouts: [&'static str; 2],
}

impl Entry {
    fn hint(key: Option<ShortcutHint>, action: &'static str) -> Self {
        Self {
            keys: [key, None],
            action,
            callouts: [action; 2],
        }
    }

    fn key(key: KeyBinding, action: &'static str) -> Self {
        Self::hint(Some(key.into()), action)
    }

    fn pair(action: &'static str, keys: [(KeyBinding, &'static str); 2]) -> Self {
        Self {
            keys: keys.map(|(key, _)| Some(key.into())),
            action,
            callouts: keys.map(|(_, callout)| callout),
        }
    }
}

fn bindings(props: &FooterProps) -> [(&'static str, Vec<Entry>); 3] {
    use KeyCode as K;
    let hints = props.key_hints;
    let edit_previous = match hints.edit_previous {
        Some(ShortcutHint::Single(key)) if !props.esc_backtrack_hint => Some(ShortcutHint::Chord {
            prefix: key,
            completion: key,
        }),
        hint => hint,
    };
    let compose = vec![
        Entry::key(key_hint::plain(K::Char('/')), "Commands"),
        Entry::key(key_hint::plain(K::Char('@')), "Mention files"),
        Entry::key(key_hint::plain(K::Char('!')), "Shell command"),
        Entry::hint(hints.insert_newline, "New line"),
        Entry::hint(hints.shortcut_guide.paste_image, "Paste image"),
        Entry::hint(hints.external_editor, "External editor"),
        Entry::hint(hints.history_search, "Search history"),
        Entry::hint(edit_previous, "Edit last message"),
    ];

    let session = vec![
        Entry::hint(
            hints.queue,
            if props.is_task_running || props.queue_submissions {
                "Queue message"
            } else {
                "Send message"
            },
        ),
        Entry::hint(
            props
                .collaboration_modes_enabled
                .then_some(key_hint::shift(K::Tab).into()),
            "Change mode",
        ),
        Entry::hint(hints.reasoning_down, "Less reasoning"),
        Entry::hint(hints.reasoning_up, "More reasoning"),
        Entry::hint(hints.toggle_voice, "Voice"),
        Entry::hint(hints.agents, "Agents (empty prompt)"),
        Entry::pair(
            "Subagents (empty prompt)",
            [
                (previous_agent_shortcut(), "Previous subagent"),
                (next_agent_shortcut(), "Next subagent"),
            ],
        ),
        Entry::hint(hints.focus_activity, "Inspect activity"),
        Entry::key(
            key_hint::ctrl(K::Char('c')),
            if props.is_task_running {
                "Interrupt"
            } else {
                "Quit"
            },
        ),
    ];

    let alt_shift = KeyModifiers::ALT | KeyModifiers::SHIFT;
    let transcript = vec![
        Entry::hint(hints.show_transcript, "Open transcript"),
        Entry::hint(hints.find_transcript, "Find text"),
        Entry::pair(
            "Scroll",
            [
                (key_hint::plain(K::PageUp), "Transcript page up"),
                (key_hint::plain(K::PageDown), "Transcript page down"),
            ],
        ),
        Entry::key(key_hint::ctrl(K::Char(' ')), "Start selection"),
        Entry::pair(
            "Top / latest",
            [
                (key_hint::ctrl(K::Home), "Top of transcript"),
                (key_hint::ctrl(K::End), "Latest in transcript"),
            ],
        ),
        // Keep both jump alternatives: the terminal may be on another OS over SSH.
        Entry::pair(
            "Top / latest",
            [
                (
                    KeyBinding::new(K::Char(','), alt_shift),
                    "Top of transcript",
                ),
                (
                    KeyBinding::new(K::Char('.'), alt_shift),
                    "Latest in transcript",
                ),
            ],
        ),
    ];

    [
        ("Compose", compose),
        ("Session", session),
        ("Transcript (open first)", transcript),
    ]
}

// The visual layout uses US QWERTY positions. Bindings with two strokes attach
// to the prefix, and the action callout shows the complete chord.
fn key_position(hint: ShortcutHint) -> (KeyCode, KeyModifiers) {
    let binding = match hint {
        ShortcutHint::Single(key) | ShortcutHint::Chord { prefix: key, .. } => key,
    };
    let (code, modifiers) = binding.parts();
    // Input matching aliases Ctrl+5 to Ctrl+], but the diagram points to the
    // configured key.
    if (code, modifiers) == (KeyCode::Char('5'), KeyModifiers::CONTROL) {
        return (code, modifiers);
    }
    let (code, modifiers) = key_hint::normalize_key_parts(code, modifiers);
    match code {
        KeyCode::BackTab => (KeyCode::Tab, modifiers | KeyModifiers::SHIFT),
        KeyCode::Char(ch) => keyboard::unshift(ch).map_or((code, modifiers), |base| {
            (KeyCode::Char(base), modifiers | KeyModifiers::SHIFT)
        }),
        _ => (code, modifiers),
    }
}

pub(super) fn keyboard_fits_width(width: u16) -> bool {
    width >= keyboard::WIDTH
}

pub(super) fn lines(props: &FooterProps, width: u16) -> Vec<Line<'static>> {
    guide_lines(props, width, usize::MAX)
}

fn guide_lines(props: &FooterProps, width: u16, height: usize) -> Vec<Line<'static>> {
    let FooterMode::ShortcutOverlay(view) = props.mode else {
        return Vec::new();
    };
    let width_usize = usize::from(width.max(1));
    let mut heading = Line::from("Keyboard shortcuts".bold());
    let footer = footer_lines(width_usize);
    let groups = bindings(props);
    let keys = props.key_hints.shortcut_guide;

    if let ShortcutView::Keyboard(layers) = view {
        let layer = layers.active();
        let layer_label = if layer.is_empty() {
            "None".into()
        } else {
            [
                ("Shift", KeyModifiers::SHIFT),
                ("Ctrl", KeyModifiers::CONTROL),
                ("Alt", KeyModifiers::ALT),
                ("Super", KeyModifiers::SUPER),
                ("Hyper", KeyModifiers::HYPER),
                ("Meta", KeyModifiers::META),
            ]
            .into_iter()
            .filter_map(|(label, modifier)| layer.contains(modifier).then_some(label))
            .collect::<Vec<_>>()
            .join("+")
        };
        heading.extend(["  Modifiers: ".into(), layer_label.fg(accent_color())]);
        heading.extend(
            keys.layer
                .map(|key| format!(" · {key}: Change").set_style(secondary_text_style())),
        );
    }

    if let ShortcutView::Keyboard(layers) = view
        && keyboard_fits_width(width)
    {
        let layer = layers.active();
        let mut actions = HashMap::<KeyCode, String>::new();
        for entry in groups.iter().flat_map(|(_, entries)| entries) {
            for (hint, action) in entry.keys.into_iter().zip(entry.callouts) {
                let Some(hint) = hint else { continue };
                let (code, modifiers) = key_position(hint);
                if modifiers != layer {
                    continue;
                }
                let action = match hint {
                    ShortcutHint::Single(_) => action.to_owned(),
                    ShortcutHint::Chord { .. } => format!("{action} ({})", hint.display_label()),
                };
                actions
                    .entry(code)
                    .and_modify(|label| {
                        label.push_str(" / ");
                        label.push_str(&action);
                    })
                    .or_insert(action);
            }
        }
        let empty = actions.is_empty();
        let geometry = keyboard::Geometry::for_width(width);
        let geometries = [
            Some(geometry),
            matches!(geometry, keyboard::Geometry::Roomy).then_some(keyboard::Geometry::Compact),
        ];
        for geometry in geometries.into_iter().flatten() {
            let mut actions = actions.clone();
            let Some(diagram) = keyboard::lines(&mut actions, layers, geometry) else {
                continue;
            };
            let mut title = heading.clone();
            title.extend(keys.view.map(|key| {
                let extra = if actions.is_empty() {
                    ""
                } else {
                    " (more keys)"
                };
                format!(" · {key}: List{extra}").set_style(secondary_text_style())
            }));
            if !actions.is_empty() && keys.view.is_none() {
                title.push_span(" · More keys in list".set_style(secondary_text_style()));
            }
            let held_hint = " · Hold modifiers".set_style(secondary_text_style());
            if props.supports_modifier_key_reporting
                && title.width() + held_hint.width() <= width_usize
            {
                title.push_span(held_hint);
            }
            let mut result = word_wrap_lines([title], width_usize);
            result.extend(diagram);
            if empty {
                result.push(Line::from(
                    "No shortcuts in this layer".set_style(secondary_text_style()),
                ));
            }
            if result.len() + footer.len() <= height {
                result.extend(footer);
                return result;
            }
        }
    }

    let groups = groups.map(|(title, entries)| {
        let entries = entries
            .into_iter()
            .filter_map(|entry| {
                let keys = entry
                    .keys
                    .into_iter()
                    .flatten()
                    .map(ShortcutHint::display_label)
                    .collect::<Vec<_>>();
                (!keys.is_empty()).then(|| Shortcut {
                    key: keys.join(" / "),
                    action: entry.action,
                })
            })
            .collect();
        Group { title, entries }
    });
    match view {
        ShortcutView::List if keyboard_fits_width(width) => {
            heading.extend(
                keys.view
                    .map(|key| format!("  ·  {key}: Keyboard").set_style(secondary_text_style())),
            );
        }
        ShortcutView::Keyboard(_) => {
            heading.push_span("  ·  Keyboard unavailable".set_style(secondary_text_style()));
            heading.extend(
                keys.view
                    .map(|key| format!("  ·  {key}: List").set_style(secondary_text_style())),
            );
        }
        ShortcutView::List => {}
    }
    let mut result = word_wrap_lines([heading], width_usize);
    result.push(Line::default());
    result.extend(word_wrap_lines(
        crate::shortcut_help::group_lines(groups, width),
        width_usize,
    ));
    result.push(Line::default());
    result.extend(footer);
    result
}

pub(super) fn close_hint(props: &FooterProps, width: u16) -> Line<'static> {
    let mut line = Line::default();
    if let Some(key) = props.key_hints.toggle_shortcuts {
        line.extend(key.spans());
        line.push_span(" / ".set_style(secondary_text_style()));
    }
    line.extend(key_hint::plain(KeyCode::Esc).spans());
    line.push_span(" close".set_style(secondary_text_style()));
    if line.width() > usize::from(width) {
        line = Line::from(key_hint::plain(KeyCode::Esc).spans());
        line.push_span(" close".set_style(secondary_text_style()));
    }
    line
}

fn footer_lines(width: usize) -> Vec<Line<'static>> {
    word_wrap_lines(
        [Line::from(vec![
            "/keymap".fg(accent_color()),
            " customize".set_style(secondary_text_style()),
        ])],
        width,
    )
}

pub(super) fn render(props: &FooterProps, area: Rect, buf: &mut Buffer) {
    let mut lines = guide_lines(props, area.width, usize::from(area.height));
    let height = usize::from(area.height);
    if lines.len() > height && height > 0 {
        let mut footer = footer_lines(usize::from(area.width.max(/*other*/ 1)));
        footer.truncate(height);
        let body_height = height.saturating_sub(footer.len());
        lines.truncate(body_height.saturating_sub(/*rhs*/ 1));
        if body_height > 0 {
            lines.push(Line::from("… resize to see all").dim());
        }
        lines.extend(footer);
    }
    Paragraph::new(lines).render(area, buf);
}

#[cfg(test)]
#[path = "shortcut_overlay_tests.rs"]
mod tests;
