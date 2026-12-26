//! Bounded, context-aware two-stroke shortcuts for TUI actions.
//!
//! Single-event bindings remain in the ordinary runtime keymaps. A completed
//! chord becomes an internal function-key token appended to the target action,
//! so existing handlers remain the only action dispatch table.
//! Ordinary chords expire after one second. Shared leader prefixes stay pending until
//! completion or cancellation; both kinds cancel when their active context changes.
//! Symbolic leader expansion is capped before quadratic conflict validation.

use super::MAIN_RESERVED_BINDINGS;
use super::RuntimeKeymap;
use super::RuntimeKeymapData;
use super::TRANSCRIPT_BACKTRACK_RESERVED_BINDINGS;
use super::bindings::KeymapActionId;
use super::bindings::KeymapContext;
use super::bindings::configured_binding_for_action;
use super::bindings::keymap_action_ids;
use super::bindings::push_binding_for_action;
use super::parse_keybinding;
use super::runtime_action_bindings;
use crate::key_hint::KeyBinding;
use crate::key_hint::ctrl;
use codex_config::types::KeybindingsSpec;
use codex_config::types::TuiKeymap;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyEventKind;
use crossterm::event::KeyModifiers;
use std::time::Duration;
use tokio::time::Instant;

pub(crate) const CHORD_REVEAL_DELAY: Duration = Duration::from_millis(/*millis*/ 350);
pub(crate) const KEY_CHORD_TIMEOUT: Duration = Duration::from_secs(/*secs*/ 1);

const FIRST_DISPATCH_FUNCTION_KEY: u8 = codex_config::types::MAX_FUNCTION_KEY + 1;
const LAST_DISPATCH_FUNCTION_KEY: u8 = u8::MAX;
const MAX_LEADER_CHORD_BINDINGS: usize = 1024;

pub(super) mod leader_defaults;
const LIST_RESERVED_BINDINGS: &[(&str, KeyBinding)] = &[
    ("cancel", ctrl(KeyCode::Char('c'))),
    ("resume_picker.toggle_transcript", ctrl(KeyCode::Char('t'))),
    ("resume_picker.toggle_expansion", ctrl(KeyCode::Char('e'))),
    ("resume_picker.toggle_density", ctrl(KeyCode::Char('o'))),
];

/// Compact set of keymap contexts that share one active input path.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct KeymapContextSet(u64);

const SIDEBAR_FOLDER: u64 = 1 << 36;
const ACTIVITY_FOCUS: u64 = 1 << 13;
const TRANSCRIPT_CLOSE: u64 = 1 << 15;
const WARNINGS_FOCUS: u64 = 1 << 16;
const VOICE_TOGGLE: u64 = 1 << 17;
const RAW_KEY_CAPTURE: u64 = 1 << 18;
const VOICE_TOGGLE_BLOCKED: u64 = 1 << 19;
const TRANSCRIPT_ACTIONS: u64 = 1 << 20;
const BACKEND_CYCLING: u64 = 1 << 21;
const SIDE_PANE: u64 = 1 << 22;
const MAIN_COMPOSER_FOCUS: u64 = 1 << 23;
const PANE_DIRECTION: u64 = 1 << 24;
const OPEN_PANE: u64 = 1 << 25;
const FOCUSED_SIDE_PANE: u64 = 1 << 26;
const SIDEBAR_CHOOSER: u64 = 1 << 27;
const SIDEBAR_RESIZE: u64 = 1 << 28;
const FOCUSED_SIDEBAR: u64 = 1 << 29;
const TRANSCRIPT_SELECT: u64 = 1 << 30;
const COMPOSER_EDIT_ONLY: u64 = 1 << 31;
const CLOUD_ENVIRONMENT_SELECTION: u64 = 1 << 32;
const COMPOSER_SUBMIT: u64 = 1 << 33;
const CHAT_SCROLL: u64 = 1 << 34;
const VIEW_NAVIGATION: u64 = 1 << 35;

const TRANSCRIPT_BROWSING: u64 = 1 << 14;

impl KeymapContextSet {
    /// Retain submission without enabling other composer shortcuts in a popup.
    pub(crate) const fn with_composer_submit(self) -> Self {
        Self(self.0 | COMPOSER_SUBMIT)
    }

    pub(crate) const fn composer_edit_only() -> Self {
        Self(COMPOSER_EDIT_ONLY)
    }

    pub(crate) const fn without_composer_edits(self) -> Self {
        Self(self.0 | COMPOSER_EDIT_ONLY)
    }

    pub(crate) const fn new(context: KeymapContext) -> Self {
        Self(context_bit(context))
    }

    pub(crate) const fn sidebar_folder() -> Self {
        Self(context_bit(KeymapContext::List) | SIDEBAR_FOLDER)
    }

    /// Activity navigation combines list actions with global focus and Find.
    /// Other global actions remain inactive so existing list remaps keep priority.
    pub(crate) const fn activity() -> Self {
        Self(context_bit(KeymapContext::List) | context_bit(KeymapContext::Global) | ACTIVITY_FOCUS)
    }

    /// Offer backend cycling only while the new conversation control is visible.
    pub(crate) const fn with_backend_cycling(self) -> Self {
        Self(self.0 | BACKEND_CYCLING)
    }

    pub(crate) const fn with_cloud_environment_selection(self) -> Self {
        Self(self.0 | CLOUD_ENVIRONMENT_SELECTION)
    }

    /// Add only the detail-close action to an owned composer path.
    pub(crate) const fn with_transcript_close(self) -> Self {
        Self(self.0 | context_bit(KeymapContext::Pager) | TRANSCRIPT_CLOSE)
    }

    pub(crate) const fn with_view_navigation(self) -> Self {
        Self(self.0 | VIEW_NAVIGATION)
    }

    pub(crate) const fn allows_view_navigation(self) -> bool {
        self.0 & VIEW_NAVIGATION != 0
    }

    pub(crate) const fn with_chat_scroll(self) -> Self {
        Self(self.0 | CHAT_SCROLL)
    }

    pub(crate) const fn allows_chat_scroll(self) -> bool {
        self.0 & CHAT_SCROLL != 0
    }

    /// Native browsing keeps pager actions and the configured detail toggle active.
    /// Other global actions must not steal keys from the pager.
    pub(crate) const fn browsing() -> Self {
        Self(
            context_bit(KeymapContext::Pager)
                | context_bit(KeymapContext::Global)
                | TRANSCRIPT_BROWSING,
        )
    }

    /// Transcript overlays admit pager bindings plus the explicit selection and Find actions.
    pub(crate) const fn transcript() -> Self {
        Self(
            context_bit(KeymapContext::Pager)
                | context_bit(KeymapContext::Global)
                | TRANSCRIPT_ACTIONS,
        )
    }

    /// Enable Markdown marking while the transcript owns the selection caret.
    pub(crate) const fn with_transcript_select(self) -> Self {
        Self(self.0 | TRANSCRIPT_SELECT)
    }

    /// Warning pages admit navigation plus their own toggle and copy.
    pub(crate) const fn warnings() -> Self {
        Self(context_bit(KeymapContext::List) | context_bit(KeymapContext::Global) | WARNINGS_FOCUS)
    }

    pub(crate) const fn is_warnings(self) -> bool {
        self.0 & WARNINGS_FOCUS != 0
    }

    pub(crate) const fn raw_key_capture() -> Self {
        Self(RAW_KEY_CAPTURE)
    }

    pub(super) fn captures_raw_keys(self) -> bool {
        self.0 & RAW_KEY_CAPTURE != 0
    }

    /// Only function-key voice bindings extend beyond chat; other surfaces own editing keys.
    /// Existing surface bindings and chord prefixes still win.
    pub(crate) fn with_voice_toggle(self, keymap: &RuntimeKeymap) -> Self {
        let voice = KeymapActionId {
            context: KeymapContext::Chat,
            action: "toggle_voice",
        };
        let mut prefixes = keymap
            .chat
            .toggle_voice
            .iter()
            .map(|key| (*key, None))
            .chain(
                keymap
                    .chords
                    .bindings
                    .iter()
                    .filter(|binding| binding.action == voice)
                    .map(|binding| (binding.chord.prefix, Some(binding.chord.completion))),
            );
        // Only the native chat path combines Chat and Global; dialogs can include Chat alone.
        let native_chat =
            self.contains(KeymapContext::Chat) && self.contains(KeymapContext::Global);
        let conflicts = prefixes.any(|(prefix, completion)| {
            (!native_chat && !matches!(prefix.parts().0, KeyCode::F(_)))
                || runtime_action_bindings(keymap).any(|binding| {
                    binding.id != voice
                        && self.contains_action(binding.id)
                        && binding.bindings.iter().any(|key| {
                            normalize_chord_binding(*key) == normalize_chord_binding(prefix)
                        })
                })
                || keymap.chords.bindings.iter().any(|binding| {
                    binding.action != voice
                        && self.contains_action(binding.action)
                        && binding.chord.prefix == normalize_chord_binding(prefix)
                        && completion.is_none_or(|key| key == binding.chord.completion)
                })
        });
        if self.captures_raw_keys() || conflicts {
            Self(self.0 | VOICE_TOGGLE_BLOCKED)
        } else {
            Self(self.0 | VOICE_TOGGLE)
        }
    }

    pub(crate) const fn with_command_center_navigation(self) -> Self {
        self.with_pane_directions().with_main_composer_focus()
    }

    pub(crate) const fn with_pane_directions(self) -> Self {
        Self(self.0 | PANE_DIRECTION)
    }

    pub(crate) const fn with_main_composer_focus(self) -> Self {
        Self(self.0 | MAIN_COMPOSER_FOCUS)
    }

    pub(crate) const fn with_open_pane(self) -> Self {
        Self(self.0 | OPEN_PANE)
    }

    pub(crate) const fn with_sidebar_resize(self) -> Self {
        Self(self.0 | SIDEBAR_RESIZE)
    }

    pub(crate) const fn with_focused_side_pane(self) -> Self {
        Self(self.0 | FOCUSED_SIDE_PANE)
    }

    pub(crate) const fn with_focused_sidebar(self) -> Self {
        Self(self.0 | FOCUSED_SIDEBAR)
    }

    pub(crate) const fn focused_sidebar_chooser() -> Self {
        Self(SIDE_PANE | PANE_DIRECTION | MAIN_COMPOSER_FOCUS)
            .with_focused_sidebar()
            .with(KeymapContext::List)
    }

    pub(crate) const fn with_sidebar_chooser(self) -> Self {
        Self(self.0 | SIDEBAR_CHOOSER)
    }

    pub(crate) const fn with_side_pane(self) -> Self {
        Self(self.0 | SIDE_PANE)
    }

    /// Whether this input path can dispatch the action, including focus-specific exclusions.
    pub(crate) fn contains_action(self, action: KeymapActionId) -> bool {
        if action == KeymapActionId::REVEAL_IN_FILE_MANAGER {
            return self.0 & SIDEBAR_FOLDER != 0;
        }
        if self.0 & COMPOSER_SUBMIT != 0
            && action.context == KeymapContext::Composer
            && action.action == "submit"
        {
            return true;
        }
        if self.0 & COMPOSER_EDIT_ONLY != 0 && action.context == KeymapContext::Composer {
            let edit = matches!(action.action, "undo" | "redo");
            return edit != self.contains(KeymapContext::Composer);
        }
        if action.context == KeymapContext::Composer && matches!(action.action, "undo" | "redo") {
            return self.contains(KeymapContext::Composer) && self.contains(KeymapContext::Editor);
        }
        if action.context == KeymapContext::Pager && action.action == "mark_markdown" {
            return self.0 & TRANSCRIPT_SELECT != 0;
        }
        if action.context == KeymapContext::Global {
            match action.action {
                "open_agents" if self.0 & MAIN_COMPOSER_FOCUS != 0 => return true,
                "change_host" => return self.0 & BACKEND_CYCLING != 0,
                "choose_cloud_environment" => return self.0 & CLOUD_ENVIRONMENT_SELECTION != 0,
                _ => {}
            }
        }
        if action.is_view_navigation() {
            return self.allows_view_navigation();
        }
        if action.is_side_pane() {
            let required = match action.action {
                "focus_pane_left" | "focus_pane_right" => PANE_DIRECTION,
                "move_divider_left" | "move_divider_right" => FOCUSED_SIDE_PANE,
                "toggle_pane_zoom" => OPEN_PANE,
                "close_sidebar_tab" => SIDE_PANE | FOCUSED_SIDEBAR,
                "sidebar_up" | "sidebar_down" => FOCUSED_SIDEBAR,
                "equalize_pane_widths"
                | "minimize_pane_width"
                | "maximize_pane_width"
                | "resize_panes" => SIDEBAR_RESIZE,
                "focus_main_composer" | "hide_all_sidebars" => MAIN_COMPOSER_FOCUS,
                "focus_sidebar_content" | "focus_sidebar_tabs" => SIDE_PANE | SIDEBAR_CHOOSER,
                _ => SIDE_PANE,
            };
            return self.0 & required != 0;
        }
        if action.is_chat_scroll() {
            return self.allows_chat_scroll();
        }
        if action.is_main_chat_only() {
            return self.contains(KeymapContext::Chat)
                && self.contains(KeymapContext::Global)
                && !self.contains(KeymapContext::List);
        }
        if action.context == KeymapContext::Chat && action.action == "toggle_voice" {
            return self.0 & VOICE_TOGGLE_BLOCKED == 0
                && (self.0 & VOICE_TOGGLE != 0 || self.contains(KeymapContext::Chat));
        }
        self.contains(action.context)
            && (self.0 & ACTIVITY_FOCUS == 0
                || action.context != KeymapContext::Global
                || matches!(
                    action.action,
                    "focus_activity" | "find_transcript" | "select_transcript"
                ))
            && (self.0 & TRANSCRIPT_CLOSE == 0
                || action.context != KeymapContext::Pager
                || action.action == "close_transcript")
            && (self.0 & TRANSCRIPT_BROWSING == 0
                || action.context != KeymapContext::Global
                || matches!(action.action, "open_transcript" | "select_transcript"))
            && (self.0 & TRANSCRIPT_ACTIONS == 0
                || action.context != KeymapContext::Global
                || matches!(action.action, "find_transcript" | "select_transcript"))
            && (!self.is_warnings()
                || action.context != KeymapContext::List
                || action.action != "accept")
            && (!self.is_warnings()
                || action.context != KeymapContext::Global
                || matches!(action.action, "open_warnings" | "copy"))
    }

    pub(crate) const fn with(self, context: KeymapContext) -> Self {
        Self(self.0 | context_bit(context))
    }

    pub(crate) const fn contains(self, context: KeymapContext) -> bool {
        self.0 & context_bit(context) != 0
    }
}

const fn context_bit(context: KeymapContext) -> u64 {
    1 << match context {
        KeymapContext::Global => 0,
        KeymapContext::Chat => 1,
        KeymapContext::Composer => 2,
        KeymapContext::Editor => 3,
        KeymapContext::VimNormal => 4,
        KeymapContext::VimOperator => 5,
        KeymapContext::VimTextObject => 6,
        KeymapContext::Pager => 7,
        KeymapContext::List => 8,
        KeymapContext::Approval => 9,
        KeymapContext::Agents => 10,
        KeymapContext::VimSearch => 11,
        KeymapContext::Voice => 12,
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct KeyChord {
    pub(crate) prefix: KeyBinding,
    pub(crate) completion: KeyBinding,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RuntimeChordBinding {
    pub(crate) action: KeymapActionId,
    pub(crate) chord: KeyChord,
    pub(crate) spec: String,
}

impl RuntimeChordBinding {
    fn is_leader(&self) -> bool {
        self.spec.starts_with("leader ")
    }

    // Selection copy and offline quit can intercept either stroke before routing.
    fn conflicts_with_workspace_shortcut(&self) -> bool {
        let reserved = |key: KeyBinding| {
            let (code, mods) = key.parts();
            crate::text_selection::is_copy_key(KeyEvent::new(code, mods))
                || (mods.contains(KeyModifiers::CONTROL)
                    && matches!(code, KeyCode::Char('c' | 'C' | 'd' | 'D')))
                // Only Ctrl alone can fall back to the base-layout quit keys.
                || (mods == KeyModifiers::CONTROL
                    && matches!(code, KeyCode::Char(ch) if !ch.is_ascii()))
        };
        self.action == KeymapActionId::HIDE_ALL_SIDEBARS
            && (reserved(self.chord.prefix) || reserved(self.chord.completion))
    }

    /// Transcript selection remains active beside pager actions on native transcript surfaces.
    fn overlaps(&self, action: KeymapActionId) -> bool {
        let transcript = KeymapContextSet::transcript().with_transcript_select();
        let selection_action = |action: KeymapActionId| {
            matches!(
                (action.context, action.action),
                (KeymapContext::Global, "select_transcript")
                    | (KeymapContext::Pager, "mark_markdown")
            )
        };
        self.action.overlaps(action)
            || (selection_action(self.action) || selection_action(action))
                && transcript.contains_action(self.action)
                && transcript.contains_action(action)
            || self.is_leader()
                && [
                    KeymapContextSet::browsing(),
                    KeymapContextSet::new(KeymapContext::Global)
                        .with(KeymapContext::Chat)
                        .with_transcript_close(),
                ]
                .iter()
                .any(|contexts| {
                    contexts.contains_action(self.action) && contexts.contains_action(action)
                })
    }
}

/// Chord bindings plus configured alternatives in declaration order.
#[derive(Clone, Debug, Default)]
pub(crate) struct RuntimeChordKeymap {
    pub(crate) leader: Vec<KeyBinding>,
    pub(crate) bindings: Vec<RuntimeChordBinding>,
    configured_specs: Vec<(KeymapActionId, Vec<String>)>,
}

impl RuntimeChordKeymap {
    pub(super) fn from_config(keymap: &TuiKeymap) -> Result<Self, String> {
        let mut keymap_chords = Self::default();
        let mut leader_bindings = Vec::new();
        for action in keymap_action_ids() {
            let Some(configured) = effective_configured_binding(keymap, action) else {
                continue;
            };
            let mut configured_specs = Vec::new();
            for spec in configured.specs() {
                let raw = spec.as_str();
                if configured_specs.iter().any(|configured| configured == raw) {
                    continue;
                }
                if let Some(completion) = raw.strip_prefix("leader ") {
                    let invalid_binding = || {
                        format!(
                            "Invalid `{}` = `{raw}`. Use `leader` followed by one key, such as \
`leader c`.",
                            action.config_path()
                        )
                    };
                    leader_bindings.push((
                        action,
                        normalize_chord_binding(
                            parse_keybinding(completion).ok_or_else(invalid_binding)?,
                        ),
                        raw.to_string(),
                    ));
                } else if let Some((prefix, completion)) = raw.split_once(' ') {
                    let invalid_binding = || {
                        format!(
                            "Invalid `{}` = `{raw}`. Use a single key such as `ctrl-a` \
or a two-stroke chord such as `ctrl-x ctrl-t`.",
                            action.config_path()
                        )
                    };
                    keymap_chords.bindings.push(RuntimeChordBinding {
                        action,
                        chord: KeyChord {
                            prefix: normalize_chord_binding(
                                parse_keybinding(prefix).ok_or_else(invalid_binding)?,
                            ),
                            completion: normalize_chord_binding(
                                parse_keybinding(completion).ok_or_else(invalid_binding)?,
                            ),
                        },
                        spec: raw.to_string(),
                    });
                } else if action == KeymapActionId::HIDE_ALL_SIDEBARS {
                    return Err(format!(
                        "Invalid `{}` = `{raw}`. Use a key chord such as `leader o`.",
                        action.config_path()
                    ));
                }
                configured_specs.push(raw.to_string());
            }
            keymap_chords
                .configured_specs
                .push((action, configured_specs));
        }

        let g = crate::key_hint::plain(KeyCode::Char('g'));
        let jump_top = KeyChord {
            prefix: g,
            completion: g,
        };
        for action in keymap_action_ids().filter(|action| {
            matches!(
                (action.context, action.action),
                (KeymapContext::VimNormal, "jump_top")
                    | (KeymapContext::VimOperator, "motion_jump_top")
            )
        }) {
            if effective_configured_binding(keymap, action).is_some()
                || keymap_chords.bindings.iter().any(|configured| {
                    action.context.overlaps(configured.action.context)
                        && configured.chord == jump_top
                })
                || keymap_action_ids()
                    .filter(|configured| action.context.overlaps(configured.context))
                    .filter_map(|configured| effective_configured_binding(keymap, configured))
                    .flat_map(KeybindingsSpec::specs)
                    .any(|spec| {
                        parse_keybinding(spec.as_str())
                            .is_some_and(|binding| binding.parts() == g.parts())
                    })
            {
                continue;
            }

            keymap_chords.bindings.push(RuntimeChordBinding {
                action,
                chord: jump_top,
                spec: "g g".to_string(),
            });
        }
        super::leader::resolve(keymap, &mut keymap_chords)?;
        let explicit_count = leader_bindings
            .len()
            .saturating_mul(keymap_chords.leader.len());
        if explicit_count > MAX_LEADER_CHORD_BINDINGS {
            return Err(format!(
                "Too many leader shortcut combinations (maximum {MAX_LEADER_CHORD_BINDINGS}). \
Reduce `tui.keymap.global.leader` alternatives or `leader ...` bindings."
            ));
        }
        for (action, completion, spec) in leader_bindings {
            for &prefix in &keymap_chords.leader {
                let chord = KeyChord { prefix, completion };
                if let Some(existing) = keymap_chords
                    .bindings
                    .iter_mut()
                    .find(|existing| existing.action == action && existing.chord == chord)
                {
                    existing.spec.clone_from(&spec);
                } else {
                    keymap_chords.bindings.push(RuntimeChordBinding {
                        action,
                        chord,
                        spec: spec.clone(),
                    });
                }
            }
        }
        Ok(keymap_chords)
    }

    fn binding_for_completion(
        &self,
        prefix: KeyBinding,
        event: KeyEvent,
        contexts: KeymapContextSet,
    ) -> Option<&RuntimeChordBinding> {
        self.bindings
            .iter()
            .filter(|binding| {
                contexts.contains_action(binding.action)
                    && binding.chord.prefix == prefix
                    && chord_stroke_matches(binding.chord.completion, event)
            })
            .min_by_key(|binding| {
                (
                    !(contexts.0 & TRANSCRIPT_CLOSE != 0
                        && binding.action.context == KeymapContext::Pager
                        && binding.action.action == "close_transcript"),
                    !(contexts.0 & TRANSCRIPT_ACTIONS != 0
                        && binding.action.context == KeymapContext::Pager),
                    contexts.0 & MAIN_COMPOSER_FOCUS != 0
                        && contexts.contains(KeymapContext::Agents)
                        && binding.action.context != KeymapContext::Agents,
                    contexts.is_warnings() && binding.action.context != KeymapContext::List,
                    contexts.is_warnings() && binding.action.context == KeymapContext::Global,
                )
            })
    }

    pub(crate) fn configured_specs(&self, action: KeymapActionId) -> Option<&[String]> {
        self.configured_specs
            .iter()
            .find_map(|(configured_action, specs)| {
                (*configured_action == action).then_some(specs.as_slice())
            })
    }

    /// Return the user's first active configured shortcut without exposing dispatch tokens.
    pub(crate) fn primary_hint(
        &self,
        action: KeymapActionId,
        bindings: &[KeyBinding],
    ) -> Option<crate::key_hint::ShortcutHint> {
        if let Some(hint) = self.configured_specs(action).and_then(|specs| {
            specs.iter().find_map(|spec| {
                if let Some((prefix, completion)) = spec.split_once(' ') {
                    Some(crate::key_hint::ShortcutHint::Chord {
                        prefix: if prefix == "leader" {
                            *self.leader.first()?
                        } else {
                            parse_keybinding(prefix)?
                        },
                        completion: parse_keybinding(completion)?,
                    })
                } else {
                    parse_keybinding(spec)
                        .filter(|configured| {
                            bindings.iter().any(|binding| {
                                binding.normalized_parts() == configured.normalized_parts()
                            })
                        })
                        .map(crate::key_hint::ShortcutHint::Single)
                }
            })
        }) {
            return Some(hint);
        }

        super::primary_binding(bindings)
            .map(crate::key_hint::ShortcutHint::Single)
            .or_else(|| {
                self.bindings
                    .iter()
                    .find(|binding| binding.action == action)
                    .map(|binding| crate::key_hint::ShortcutHint::Chord {
                        prefix: binding.chord.prefix,
                        completion: binding.chord.completion,
                    })
            })
    }
}

/// Outcome of routing one physical key through the chord state machine.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum KeyChordMatch {
    PassThrough,
    Pending(KeyBinding),
    Completed(KeyEvent),
    Cancelled,
    Ignored,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct PendingChord {
    pub(crate) started_at: Instant,
    persistent: bool,
    pub(crate) prefix: KeyBinding,
    contexts: KeymapContextSet,
}

impl PendingChord {
    pub(crate) fn actions(self, keymap: &RuntimeChordKeymap) -> Vec<(KeymapActionId, Vec<String>)> {
        let mut actions = Vec::<(KeymapActionId, Vec<String>)>::new();
        for binding in self.completions(keymap) {
            let action = binding.action;
            let key = binding.chord.completion.display_label();
            if let Some((_, keys)) = actions.iter_mut().find(|(id, _)| *id == action) {
                keys.push(key);
            } else {
                actions.push((action, vec![key]));
            }
        }
        actions
    }

    pub(crate) fn guide(
        self,
        keymap: &RuntimeChordKeymap,
        is_available: impl Fn(KeymapActionId) -> bool,
    ) -> Option<crate::bottom_pane::ShortcutHud> {
        use crate::bottom_pane::ShortcutHud;
        use ratatui::style::Stylize;
        let rows: Vec<_> = self
            .actions(keymap)
            .into_iter()
            .filter(|(action, _)| is_available(*action))
            .map(|(action, keys)| {
                ShortcutHud::item(
                    keys.join(" / "),
                    crate::keymap_setup::action_label(action.action).into(),
                )
            })
            .collect();
        if rows.is_empty() {
            return None;
        }
        Some(ShortcutHud::new(
            self.prefix.display_label(),
            rows,
            vec!["Esc cancel".dim().into()],
        ))
    }

    pub(crate) fn completions(
        self,
        keymap: &RuntimeChordKeymap,
    ) -> impl Iterator<Item = &RuntimeChordBinding> {
        keymap.bindings.iter().filter(move |binding| {
            let (code, modifiers) = binding.chord.completion.parts();
            keymap
                .binding_for_completion(self.prefix, KeyEvent::new(code, modifiers), self.contexts)
                .is_some_and(|active| std::ptr::eq(active, *binding))
        })
    }
}

/// Tracks one pending chord or leader menu without buffering ordinary input.
#[derive(Clone, Debug, Default)]
pub(crate) struct KeyChordMatcher {
    pending: Option<PendingChord>,
}

impl KeyChordMatcher {
    pub(crate) fn is_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Workspace leaders support pane-specific labels and wheel passthrough.
    pub(crate) fn workspace_leader(&self) -> Option<PendingChord> {
        self.pending
            .filter(|p| p.persistent && p.contexts.0 & PANE_DIRECTION != 0)
    }

    pub(crate) fn visible_pending(
        &self,
        frames: &crate::tui::FrameRequester,
    ) -> Option<PendingChord> {
        let pending = self.pending?;
        let elapsed = pending.started_at.elapsed();
        if elapsed < CHORD_REVEAL_DELAY {
            frames.schedule_frame_in(CHORD_REVEAL_DELAY - elapsed);
            return None;
        }
        if !pending.persistent {
            let remaining = KEY_CHORD_TIMEOUT.checked_sub(elapsed)?;
            if remaining.is_zero() {
                return None;
            }
            frames.schedule_frame_in(remaining);
        }
        Some(pending)
    }

    pub(crate) fn guide(
        &self,
        keymap: &RuntimeChordKeymap,
        frames: &crate::tui::FrameRequester,
    ) -> Option<crate::bottom_pane::ShortcutHud> {
        let pending = self.visible_pending(frames)?;
        pending.guide(keymap, |_| true)
    }

    pub(crate) fn cancel(&mut self) -> bool {
        self.pending.take().is_some()
    }

    pub(crate) fn expire(&mut self, contexts: KeymapContextSet) -> Option<KeymapContextSet> {
        if self.pending.is_some_and(|pending| {
            pending.contexts != contexts
                || (!pending.persistent && pending.started_at.elapsed() >= KEY_CHORD_TIMEOUT)
        }) {
            return self.pending.take().map(|pending| pending.contexts);
        }
        None
    }

    pub(crate) fn advance(
        &mut self,
        key_event: KeyEvent,
        keymap: &RuntimeChordKeymap,
        contexts: KeymapContextSet,
    ) -> KeyChordMatch {
        if is_dispatch_token_event(key_event) {
            return KeyChordMatch::Ignored;
        }

        let _ = self.expire(contexts);

        if self.pending.is_some() && key_event.kind != KeyEventKind::Press {
            return KeyChordMatch::Ignored;
        }
        if key_event.kind != KeyEventKind::Press {
            return KeyChordMatch::PassThrough;
        }

        if let Some(pending) = self.pending.take() {
            if crate::key_hint::plain(KeyCode::Esc).is_press(key_event)
                || (pending.persistent && chord_stroke_matches(pending.prefix, key_event))
            {
                return KeyChordMatch::Cancelled;
            }
            if let Some(binding) =
                keymap.binding_for_completion(pending.prefix, key_event, contexts)
            {
                let Some(dispatch_event) = dispatch_event(binding.action) else {
                    return KeyChordMatch::Ignored;
                };
                return KeyChordMatch::Completed(dispatch_event);
            }
        }

        if let Some(prefix) = keymap
            .bindings
            .iter()
            .find(|binding| {
                contexts.contains_action(binding.action)
                    && chord_stroke_matches(binding.chord.prefix, key_event)
            })
            .map(|binding| binding.chord.prefix)
        {
            let persistent = keymap.bindings.iter().any(|binding| {
                binding.chord.prefix == prefix
                    && contexts.contains_action(binding.action)
                    && (binding.is_leader()
                        || (keymap.leader.contains(&prefix)
                            && contexts.contains(KeymapContext::Global)
                            && !contexts.contains(KeymapContext::List)
                            && binding.action.context.overlaps(KeymapContext::Global)))
            });
            self.pending = Some(PendingChord {
                started_at: Instant::now(),
                persistent,
                prefix,
                contexts,
            });
            return KeyChordMatch::Pending(prefix);
        }

        KeyChordMatch::PassThrough
    }
}

pub(super) fn install_dispatch_bindings(keymap: &mut RuntimeKeymapData) -> Result<(), String> {
    let actions = keymap
        .chords
        .bindings
        .iter()
        .map(|binding| binding.action)
        .collect::<std::collections::HashSet<_>>();
    for action in actions {
        let binding = dispatch_binding(action).ok_or_else(|| {
            format!(
                "Cannot dispatch `{}`: the keymap action inventory exceeds {} internal tokens.",
                action.config_path(),
                LAST_DISPATCH_FUNCTION_KEY - FIRST_DISPATCH_FUNCTION_KEY + 1,
            )
        })?;
        if !push_binding_for_action(keymap, action, binding) {
            return Err(format!(
                "Cannot dispatch unknown keymap action `{}`.",
                action.config_path()
            ));
        }
    }
    Ok(())
}

fn dispatch_binding(action: KeymapActionId) -> Option<KeyBinding> {
    let index = keymap_action_ids().position(|candidate| candidate == action)?;
    let function_key = FIRST_DISPATCH_FUNCTION_KEY.checked_add(u8::try_from(index).ok()?)?;
    Some(KeyBinding::new(
        KeyCode::F(function_key),
        KeyModifiers::NONE,
    ))
}

pub(crate) fn dispatch_event(action: KeymapActionId) -> Option<KeyEvent> {
    let (code, modifiers) = dispatch_binding(action)?.parts();
    Some(KeyEvent::new(code, modifiers))
}

pub(crate) fn is_dispatch_token(binding: KeyBinding) -> bool {
    matches!(
        binding.parts(),
        (
            KeyCode::F(FIRST_DISPATCH_FUNCTION_KEY..=LAST_DISPATCH_FUNCTION_KEY),
            _
        )
    )
}

pub(crate) fn is_dispatch_token_event(event: KeyEvent) -> bool {
    matches!(
        event.code,
        KeyCode::F(FIRST_DISPATCH_FUNCTION_KEY..=LAST_DISPATCH_FUNCTION_KEY)
    )
}

pub(crate) fn chord_stroke_matches(binding: KeyBinding, key_event: KeyEvent) -> bool {
    let ctrl_slash = crate::key_hint::ctrl(KeyCode::Char('/'));
    let ctrl_seven = crate::key_hint::ctrl(KeyCode::Char('7'));

    binding.is_press(key_event)
        || binding.parts() == ctrl_slash.parts() && ctrl_seven.is_press(key_event)
        || binding.parts() == ctrl_seven.parts() && ctrl_slash.is_press(key_event)
}

fn effective_configured_binding(
    keymap: &TuiKeymap,
    action: KeymapActionId,
) -> Option<&KeybindingsSpec> {
    if let Some(configured) = configured_binding_for_action(keymap, action)?.as_ref() {
        return Some(configured);
    }
    if action.context != KeymapContext::Composer {
        return None;
    }
    match action.action {
        "submit" => keymap.global.submit.as_ref(),
        "queue" => keymap.global.queue.as_ref(),
        "toggle_shortcuts" => keymap.global.toggle_shortcuts.as_ref(),
        _ => None,
    }
}

pub(crate) fn normalize_chord_binding(binding: KeyBinding) -> KeyBinding {
    let (key, modifiers) = binding.normalized_parts();
    let binding = KeyBinding::new(key, modifiers);
    if binding.parts() == crate::key_hint::ctrl(KeyCode::Char('7')).parts() {
        crate::key_hint::ctrl(KeyCode::Char('/'))
    } else {
        binding
    }
}

/// Reject chords that would shadow an active single binding or fixed shortcut.
pub(super) fn validate_chord_conflicts(keymap: &RuntimeKeymapData) -> Result<(), String> {
    for (index, binding) in keymap.chords.bindings.iter().enumerate() {
        validate_binding_shape(binding)?;
        validate_reserved_strokes(binding)?;
        if binding.chord.completion == binding.chord.prefix
            && ((keymap.chords.leader.contains(&binding.chord.prefix)
                && binding.action.context.overlaps(KeymapContext::Global))
                || keymap.chords.bindings.iter().any(|leader| {
                    leader.is_leader()
                        && leader.chord.prefix == binding.chord.prefix
                        && leader.overlaps(binding.action)
                }))
        {
            return Err(format!(
                "Ambiguous `{}` = `{}`: repeating the leader is reserved for cancellation.",
                binding.action.config_path(),
                binding.spec,
            ));
        }

        if let Some(conflict) = runtime_action_bindings(keymap)
            .filter(|candidate| binding.overlaps(candidate.id))
            .find(|candidate| {
                candidate.bindings.iter().any(|single| {
                    normalize_chord_binding(*single).parts() == binding.chord.prefix.parts()
                })
            })
        {
            return Err(format!(
                "Ambiguous `{}` = `{}`: its prefix shadows `{}`. \
Unbind or remap the existing shortcut before using it as a chord prefix.",
                binding.action.config_path(),
                binding.spec,
                conflict.id.config_path(),
            ));
        }

        for previous in &keymap.chords.bindings[..index] {
            if previous.action != binding.action
                && (previous.overlaps(binding.action) || binding.overlaps(previous.action))
                && previous.chord == binding.chord
                && !matches!(
                    (
                        (previous.action.context, previous.action.action),
                        (binding.action.context, binding.action.action),
                    ),
                    (
                        (KeymapContext::Global, "find_transcript"),
                        (KeymapContext::Pager, "find")
                    ) | (
                        (KeymapContext::Pager, "find"),
                        (KeymapContext::Global, "find_transcript")
                    )
                )
            {
                return Err(format!(
                    "Ambiguous `{}` = `{}`: the same chord is already assigned to `{}`. \
Choose a unique chord and retry.",
                    binding.action.config_path(),
                    binding.spec,
                    previous.action.config_path(),
                ));
            }
        }
    }

    Ok(())
}

fn validate_binding_shape(binding: &RuntimeChordBinding) -> Result<(), String> {
    let path = binding.action.config_path();
    let (prefix_key, prefix_modifiers) = binding.chord.prefix.parts();

    if matches!(prefix_key, KeyCode::Char(_))
        && crate::key_hint::is_altgr(prefix_modifiers)
        && !binding.action.context.allows_plain_chord_prefix()
    {
        return Err(format!(
            "Invalid `{path}` = `{}`: a ctrl-alt character prefix may be AltGr text input on \
Windows. Choose a different chord and retry.",
            binding.spec
        ));
    }

    if matches!(prefix_key, KeyCode::Char(_))
        && crate::key_hint::is_plain_text_key_event(KeyEvent::new(prefix_key, prefix_modifiers))
        && !binding.action.context.allows_plain_chord_prefix()
        && binding.action.context != KeymapContext::Agents
    {
        return Err(format!(
            "Invalid `{path}` = `{}`: a chord prefix outside Vim or the command center must use ctrl, \
alt, super, or a non-character key so ordinary text input is not intercepted.",
            binding.spec
        ));
    }

    Ok(())
}

fn validate_reserved_strokes(binding: &RuntimeChordBinding) -> Result<(), String> {
    let path = binding.action.config_path();
    if (matches!(
        binding.action.context,
        KeymapContext::VimNormal | KeymapContext::VimOperator | KeymapContext::VimSearch
    ) || binding.action.context == KeymapContext::VimTextObject
        && binding.chord.prefix.parts() == (KeyCode::Char('0'), KeyModifiers::NONE))
        && matches!(
            binding.chord.prefix.parts(),
            (KeyCode::Char('0'..='9'), KeyModifiers::NONE)
        )
    {
        return Err(format!(
            "Invalid `{path}` = `{}`: plain digit prefixes 0-9 are reserved for Vim counts. Choose a different chord prefix.",
            binding.spec
        ));
    }
    let strokes = [
        binding.chord.prefix.parts(),
        binding.chord.completion.parts(),
    ];

    if binding.conflicts_with_workspace_shortcut() {
        return Err(format!(
            "Invalid `{path}` = `{}`: this combination can copy a selection or quit Codex. Choose a different chord or leader.",
            binding.spec
        ));
    }

    if strokes.contains(&(KeyCode::Esc, KeyModifiers::NONE)) {
        return Err(format!(
            "Ambiguous `{path}` = `{}`: plain `esc` is reserved for cancelling a pending chord.",
            binding.spec
        ));
    }

    if binding.action.context == KeymapContext::Agents
        && binding.chord.prefix.parts() == (KeyCode::Backspace, KeyModifiers::NONE)
    {
        return Err(format!(
            "Invalid `{path}` = `{}`: `backspace` is reserved for editing task input.",
            binding.spec
        ));
    }

    #[cfg(unix)]
    if strokes.contains(&crate::key_hint::ctrl(KeyCode::Char('z')).parts()) {
        return Err(format!(
            "Ambiguous `{path}` = `{}`: `ctrl-z` is reserved for suspending the terminal on Unix. \
Choose a different chord and retry.",
            binding.spec
        ));
    }

    let reserved = match binding.action.context {
        KeymapContext::Pager => TRANSCRIPT_BACKTRACK_RESERVED_BINDINGS,
        KeymapContext::Global
        | KeymapContext::Chat
        | KeymapContext::Voice
        | KeymapContext::Composer
        | KeymapContext::Editor
        | KeymapContext::VimNormal
        | KeymapContext::VimOperator
        | KeymapContext::VimSearch
        | KeymapContext::VimTextObject => MAIN_RESERVED_BINDINGS,
        KeymapContext::List => LIST_RESERVED_BINDINGS,
        KeymapContext::Agents | KeymapContext::Approval => &LIST_RESERVED_BINDINGS[..1],
    };
    if let Some((reserved_action, _)) = reserved.iter().find(|(_, reserved)| {
        binding.chord.prefix.parts() == reserved.parts()
            || binding.chord.completion.parts() == reserved.parts()
                && (binding.action.context != KeymapContext::List
                    || reserved.parts() == ctrl(KeyCode::Char('c')).parts())
    }) {
        return Err(format!(
            "Ambiguous `{path}` = `{}`: the chord uses the key reserved by \
`{reserved_action}`. Choose a different chord and retry.",
            binding.spec
        ));
    }

    Ok(())
}

#[cfg(test)]
#[path = "chords_tests.rs"]
mod tests;
