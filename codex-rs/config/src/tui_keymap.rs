//! TUI keymap config schema and canonical key-spec normalization.
//!
//! This module defines the on-disk `[tui.keymap]` contract used by
//! `~/.codex/config.toml` and normalizes user-entered key specs into canonical
//! forms consumed by runtime keymap resolution in `codex-rs/tui/src/keymap.rs`.
//!
//! Responsibilities:
//!
//! 1. Define strongly typed config contexts/actions. Unknown fields are ignored
//!    during deserialization and reported by the shared strict-config policy.
//! 2. Normalize accepted key aliases into canonical names.
//! 3. Reject malformed bindings early with user-facing diagnostics.
//!
//! Non-responsibilities:
//!
//! 1. Dispatch precedence and conflict validation.
//! 2. Input event matching at runtime.

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::de::Error as SerdeError;
use serde::de::SeqAccess;
use serde::de::Visitor;
use std::collections::BTreeMap;
use std::fmt;
use unicode_general_category::GeneralCategory;
use unicode_general_category::get_general_category;

/// Highest function key supported by portable TUI keymap configuration.
pub const MAX_FUNCTION_KEY: u8 = 24;

/// Maximum number of key events in one configurable TUI binding.
const MAX_KEY_CHORD_STROKES: usize = 2;

/// Normalized representation of one key event or a two-stroke key chord.
///
/// The parser accepts a small alias set (for example `escape` -> `esc`,
/// `pageup` -> `page-up`) and stores each stroke in its canonical form. Chord
/// strokes are separated by one space, for example `ctrl-x ctrl-s`. Arrays of
/// bindings remain alternatives; their entries do not form a chord together.
#[derive(Serialize, Debug, Clone, PartialEq, Eq, JsonSchema)]
#[serde(transparent)]
pub struct KeybindingSpec(#[schemars(with = "String")] pub String);

impl KeybindingSpec {
    /// Whether a character can be written literally in a keybinding stroke.
    pub fn is_literal_character(ch: char) -> bool {
        !ch.is_control()
            && !ch.is_whitespace()
            && ch != '-'
            && get_general_category(ch) != GeneralCategory::Format
    }

    /// Returns the canonical key-spec string (for example `ctrl-x ctrl-s`).
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl<'de> Deserialize<'de> for KeybindingSpec {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        let normalized = normalize_keybinding_spec(&raw).map_err(SerdeError::custom)?;
        Ok(Self(normalized))
    }
}

/// One action binding value in config.
///
/// This accepts either:
///
/// 1. A single key or chord string (`"ctrl-a"` or `"ctrl-x ctrl-s"`).
/// 2. A list of alternative bindings (`["ctrl-a", "ctrl-x ctrl-s"]`).
///
/// An empty list explicitly unbinds the action in that scope. Because an
/// explicit empty list is still a configured value, runtime resolution must not
/// fall through to global or built-in defaults for that action.
#[derive(Serialize, Debug, Clone, PartialEq, Eq, JsonSchema)]
#[serde(untagged)]
pub enum KeybindingsSpec {
    One(KeybindingSpec),
    Many(Vec<KeybindingSpec>),
}

impl<'de> Deserialize<'de> for KeybindingsSpec {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        // Dispatch by value type so untagged enum matching cannot hide validation errors.
        struct KeybindingsVisitor;

        impl<'de> Visitor<'de> for KeybindingsVisitor {
            type Value = KeybindingsSpec;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("a keybinding string or a list of keybinding strings")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: SerdeError,
            {
                let normalized = normalize_keybinding_spec(value).map_err(E::custom)?;
                Ok(KeybindingsSpec::One(KeybindingSpec(normalized)))
            }

            fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut bindings = Vec::new();
                while let Some(binding) = sequence.next_element::<KeybindingSpec>()? {
                    bindings.push(binding);
                }
                Ok(KeybindingsSpec::Many(bindings))
            }
        }

        deserializer.deserialize_any(KeybindingsVisitor)
    }
}

impl KeybindingsSpec {
    /// Returns all configured key specs for one action in declaration order.
    ///
    /// Callers should preserve this ordering when deriving UI hints so the
    /// first binding remains the primary affordance shown to users.
    pub fn specs(&self) -> Vec<&KeybindingSpec> {
        match self {
            Self::One(spec) => vec![spec],
            Self::Many(specs) => specs.iter().collect(),
        }
    }
}

/// Global keybindings. These are used when a context does not define an override.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct TuiGlobalKeymap {
    /// Prefix for persistent, context-aware shortcut menus.
    pub leader: Option<KeybindingsSpec>,
    /// Change where a new conversation runs.
    pub change_host: Option<KeybindingsSpec>,
    /// Choose a saved environment for a new Cloud conversation.
    pub choose_cloud_environment: Option<KeybindingsSpec>,
    /// Focus the main conversation composer.
    pub focus_main_composer: Option<KeybindingsSpec>,
    /// Focus the side conversation, or hide it when already focused.
    pub focus_sidebar_content: Option<KeybindingsSpec>,
    /// Open the sidebar tab chooser.
    pub focus_sidebar_tabs: Option<KeybindingsSpec>,
    /// Hide the focused sidebar pane.
    pub hide_pane: Option<KeybindingsSpec>,
    /// Hide Command Center and the sidebar with a key chord (default `leader o`).
    pub hide_all_sidebars: Option<KeybindingsSpec>,
    /// Close the active sidebar tab.
    pub close_sidebar_tab: Option<KeybindingsSpec>,
    /// Switch to the previous sidebar tab.
    pub sidebar_up: Option<KeybindingsSpec>,
    /// Switch to the next sidebar tab.
    pub sidebar_down: Option<KeybindingsSpec>,
    /// Focus the parent conversation.
    pub focus_pane_left: Option<KeybindingsSpec>,
    /// Focus the open side conversation.
    pub focus_pane_right: Option<KeybindingsSpec>,
    /// Minimize the focused pane width.
    pub minimize_pane_width: Option<KeybindingsSpec>,
    /// Maximize the focused pane width.
    pub maximize_pane_width: Option<KeybindingsSpec>,
    /// Equalize visible pane widths.
    pub equalize_pane_widths: Option<KeybindingsSpec>,
    /// Enter keyboard resize mode for visible dividers.
    pub resize_panes: Option<KeybindingsSpec>,
    /// Move the divider left when the side pane has focus.
    pub move_divider_left: Option<KeybindingsSpec>,
    /// Move the divider right when the side pane has focus.
    pub move_divider_right: Option<KeybindingsSpec>,
    /// Zoom or restore the focused pane.
    pub toggle_pane_zoom: Option<KeybindingsSpec>,
    /// Return to the previous main view.
    pub back: Option<KeybindingsSpec>,
    /// Revisit the next main view after going back.
    pub forward: Option<KeybindingsSpec>,
    /// Open the shared agent-session overview.
    pub open_agents: Option<KeybindingsSpec>,
    /// Open the transcript overlay.
    pub open_transcript: Option<KeybindingsSpec>,
    /// Find text in the full transcript.
    pub find_transcript: Option<KeybindingsSpec>,
    /// Enter keyboard selection mode for the transcript.
    pub select_transcript: Option<KeybindingsSpec>,
    /// Focus activity groups in the owned transcript to inspect their details.
    pub focus_activity: Option<KeybindingsSpec>,
    /// Open the external editor for the current draft.
    pub open_external_editor: Option<KeybindingsSpec>,
    /// Copy the last agent response to the clipboard.
    pub copy: Option<KeybindingsSpec>,
    /// Clear the terminal UI.
    pub clear_terminal: Option<KeybindingsSpec>,
    /// Submit the current composer draft.
    pub submit: Option<KeybindingsSpec>,
    /// Queue the current composer draft while a task is running.
    pub queue: Option<KeybindingsSpec>,
    /// Toggle the composer shortcut overlay.
    pub toggle_shortcuts: Option<KeybindingsSpec>,
    /// Toggle Vim mode for the composer input.
    pub toggle_vim_mode: Option<KeybindingsSpec>,
    /// Toggle Fast mode.
    pub toggle_fast_mode: Option<KeybindingsSpec>,
    /// Toggle raw scrollback mode for copy-friendly transcript selection.
    pub toggle_raw_output: Option<KeybindingsSpec>,
    /// Switch between a side conversation and its parent without closing either.
    pub toggle_side_conversation: Option<KeybindingsSpec>,
}

/// Chat context keybindings.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct TuiChatKeymap {
    /// Scroll the fullscreen chat up by one row.
    pub scroll_up: Option<KeybindingsSpec>,
    /// Scroll the fullscreen chat down by one row.
    pub scroll_down: Option<KeybindingsSpec>,
    /// Open saved prompts and slash commands.
    pub open_presets: Option<KeybindingsSpec>,
    /// Start or stop a voice conversation.
    pub toggle_voice: Option<KeybindingsSpec>,
    /// Toggle the microphone in an active voice conversation.
    pub toggle_voice_mute: Option<KeybindingsSpec>,
    /// Interrupt the active turn.
    pub interrupt_turn: Option<KeybindingsSpec>,
    /// Decrease the active reasoning effort.
    pub decrease_reasoning_effort: Option<KeybindingsSpec>,
    /// Increase the active reasoning effort.
    pub increase_reasoning_effort: Option<KeybindingsSpec>,
    /// Switch to the previous available permission mode.
    pub previous_permission_mode: Option<KeybindingsSpec>,
    /// Switch to the next available permission mode.
    pub next_permission_mode: Option<KeybindingsSpec>,
    /// Move up through pending async questions, then edit the most recently queued message.
    pub edit_queued_message: Option<KeybindingsSpec>,
    /// Move back through pending async questions toward the composer.
    pub prompt_stack_back: Option<KeybindingsSpec>,
    /// Skip the focused question.
    pub skip_question: Option<KeybindingsSpec>,
}

/// Composer context keybindings. These override corresponding `global` actions.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct TuiComposerKeymap {
    /// Submit the current composer draft.
    pub submit: Option<KeybindingsSpec>,
    /// Queue the current composer draft while a task is running.
    pub queue: Option<KeybindingsSpec>,
    /// Toggle the composer shortcut overlay.
    pub toggle_shortcuts: Option<KeybindingsSpec>,
    /// Open reverse history search or move to the previous match.
    pub history_search_previous: Option<KeybindingsSpec>,
    /// Move to the next match in reverse history search.
    pub history_search_next: Option<KeybindingsSpec>,
    /// Undo the last edit to the composer draft.
    pub undo: Option<KeybindingsSpec>,
    /// Redo an undone composer edit.
    pub redo: Option<KeybindingsSpec>,
}

/// Editor context keybindings for text editing inside text areas.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct TuiEditorKeymap {
    /// Insert a newline in the editor.
    pub insert_newline: Option<KeybindingsSpec>,
    /// Move cursor left by one grapheme.
    pub move_left: Option<KeybindingsSpec>,
    /// Move cursor right by one grapheme.
    pub move_right: Option<KeybindingsSpec>,
    /// Move cursor up one visual line.
    pub move_up: Option<KeybindingsSpec>,
    /// Move cursor down one visual line.
    pub move_down: Option<KeybindingsSpec>,
    /// Move cursor to beginning of previous word.
    pub move_word_left: Option<KeybindingsSpec>,
    /// Move cursor to end of next word.
    pub move_word_right: Option<KeybindingsSpec>,
    /// Move cursor to beginning of line.
    pub move_line_start: Option<KeybindingsSpec>,
    /// Move cursor to end of line.
    pub move_line_end: Option<KeybindingsSpec>,
    /// Delete one grapheme to the left.
    pub delete_backward: Option<KeybindingsSpec>,
    /// Delete one grapheme to the right.
    pub delete_forward: Option<KeybindingsSpec>,
    /// Delete the previous word.
    pub delete_backward_word: Option<KeybindingsSpec>,
    /// Delete the next word.
    pub delete_forward_word: Option<KeybindingsSpec>,
    /// Kill text from cursor to line start.
    pub kill_line_start: Option<KeybindingsSpec>,
    /// Kill the current line.
    pub kill_whole_line: Option<KeybindingsSpec>,
    /// Kill text from cursor to line end.
    pub kill_line_end: Option<KeybindingsSpec>,
    /// Yank the kill buffer.
    pub yank: Option<KeybindingsSpec>,
}

/// Vim normal-mode keybindings for modal editing inside text areas.
///
/// Actions that use uppercase letters (like `A` for append-line-end) should
/// be specified as `shift-a` in config; the runtime matcher handles
/// cross-terminal shift-reporting differences automatically.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct TuiVimNormalKeymap {
    /// Enter insert mode at cursor (`i`).
    pub enter_insert: Option<KeybindingsSpec>,
    /// Enter insert mode after cursor (`a`).
    pub append_after_cursor: Option<KeybindingsSpec>,
    /// Enter insert mode at end of line (`A`).
    pub append_line_end: Option<KeybindingsSpec>,
    /// Enter insert mode at first non-blank of line (`I`).
    pub insert_line_start: Option<KeybindingsSpec>,
    /// Open a new line below and enter insert mode (`o`).
    pub open_line_below: Option<KeybindingsSpec>,
    /// Open a new line above and enter insert mode (`O`).
    pub open_line_above: Option<KeybindingsSpec>,
    /// Enter replace mode and overwrite characters under the cursor (`R`).
    pub enter_replace_mode: Option<KeybindingsSpec>,
    /// Move cursor left (`h`).
    pub move_left: Option<KeybindingsSpec>,
    /// Move cursor right (`l`).
    pub move_right: Option<KeybindingsSpec>,
    /// Move cursor up (`k`), or recall older composer history at history boundaries.
    pub move_up: Option<KeybindingsSpec>,
    /// Move cursor down (`j`), or recall newer composer history at history boundaries.
    pub move_down: Option<KeybindingsSpec>,
    /// Move cursor to start of next word (`w`).
    pub move_word_forward: Option<KeybindingsSpec>,
    /// Move cursor to start of previous word (`b`).
    pub move_word_backward: Option<KeybindingsSpec>,
    /// Move cursor to end of current/next word (`e`).
    pub move_word_end: Option<KeybindingsSpec>,
    /// Move cursor to start of line (`0`).
    pub move_line_start: Option<KeybindingsSpec>,
    /// Move cursor to end of line (`$`).
    pub move_line_end: Option<KeybindingsSpec>,
    /// Find the next character on the current line (`f`).
    pub find_forward: Option<KeybindingsSpec>,
    /// Find the previous character on the current line (`F`).
    pub find_backward: Option<KeybindingsSpec>,
    /// Stop before the next character on the current line (`t`).
    pub till_forward: Option<KeybindingsSpec>,
    /// Stop after the previous character on the current line (`T`).
    pub till_backward: Option<KeybindingsSpec>,
    /// Begin a jump to the first buffer line (`gg`).
    pub jump_top: Option<KeybindingsSpec>,
    /// Jump to the last buffer line (`G`).
    pub jump_bottom: Option<KeybindingsSpec>,
    /// Delete character under cursor (`x`).
    pub delete_char: Option<KeybindingsSpec>,
    /// Replace the character under the cursor (`r`).
    pub replace_char: Option<KeybindingsSpec>,
    /// Toggle the case of the character under the cursor and move right (`~`).
    pub toggle_case: Option<KeybindingsSpec>,
    /// Repeat the last complete edit (`.`).
    pub repeat_last_change: Option<KeybindingsSpec>,
    /// Delete character under cursor and enter insert mode (`s`).
    pub substitute_char: Option<KeybindingsSpec>,
    /// Delete from cursor to end of line (`D`).
    pub delete_to_line_end: Option<KeybindingsSpec>,
    /// Change from cursor to end of line and enter insert mode (`C`).
    pub change_to_line_end: Option<KeybindingsSpec>,
    /// Yank the entire line (`Y`).
    pub yank_line: Option<KeybindingsSpec>,
    /// Delete the character before the cursor (`X`).
    pub delete_char_backward: Option<KeybindingsSpec>,
    /// Change the current line and enter insert mode (`S`).
    pub substitute_line: Option<KeybindingsSpec>,
    /// Paste before cursor or above the current line (`P`).
    pub paste_before: Option<KeybindingsSpec>,
    /// Paste after cursor (`p`).
    pub paste_after: Option<KeybindingsSpec>,
    /// Begin delete operator; next key selects motion (`d`).
    pub start_delete_operator: Option<KeybindingsSpec>,
    /// Begin yank operator; next key selects motion (`y`).
    pub start_yank_operator: Option<KeybindingsSpec>,
    /// Begin change operator; next keys select a text object.
    pub start_change_operator: Option<KeybindingsSpec>,
    /// Undo the last complete edit (`u`).
    pub undo: Option<KeybindingsSpec>,
    /// Redo the last undone edit (`ctrl-r`).
    pub redo: Option<KeybindingsSpec>,
    /// Cancel a pending operator and return to normal mode.
    pub cancel_operator: Option<KeybindingsSpec>,
}

/// Vim operator-pending keybindings for modal editing inside text areas.
///
/// This context is active only while waiting for a motion after `d` or `y`.
/// Repeating the operator key (`dd`, `yy`) targets the entire line. Pressing
/// `Esc` cancels the pending operator and returns to normal mode without
/// modifying text.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct TuiVimOperatorKeymap {
    /// Repeat delete operator to delete the whole line (`dd`).
    pub delete_line: Option<KeybindingsSpec>,
    /// Repeat yank operator to yank the whole line (`yy`).
    pub yank_line: Option<KeybindingsSpec>,
    /// Motion: left (`h`).
    pub motion_left: Option<KeybindingsSpec>,
    /// Motion: right (`l`).
    pub motion_right: Option<KeybindingsSpec>,
    /// Motion: up one line (`k`).
    pub motion_up: Option<KeybindingsSpec>,
    /// Motion: down one line (`j`).
    pub motion_down: Option<KeybindingsSpec>,
    /// Motion: to start of next word (`w`).
    pub motion_word_forward: Option<KeybindingsSpec>,
    /// Motion: to start of previous word (`b`).
    pub motion_word_backward: Option<KeybindingsSpec>,
    /// Motion: to end of current/next word (`e`).
    pub motion_word_end: Option<KeybindingsSpec>,
    /// Motion: to start of line (`0`).
    pub motion_line_start: Option<KeybindingsSpec>,
    /// Motion: to end of line (`$`).
    pub motion_line_end: Option<KeybindingsSpec>,
    /// Motion: find the next character on the current line (`f`).
    pub motion_find_forward: Option<KeybindingsSpec>,
    /// Motion: find the previous character on the current line (`F`).
    pub motion_find_backward: Option<KeybindingsSpec>,
    /// Motion: stop before the next character on the current line (`t`).
    pub motion_till_forward: Option<KeybindingsSpec>,
    /// Motion: stop after the previous character on the current line (`T`).
    pub motion_till_backward: Option<KeybindingsSpec>,
    /// Motion: begin a jump to the first buffer line (`gg`).
    pub motion_jump_top: Option<KeybindingsSpec>,
    /// Motion: jump to the last buffer line (`G`).
    pub motion_jump_bottom: Option<KeybindingsSpec>,
    /// Select an inner text object after an operator.
    pub select_inner_text_object: Option<KeybindingsSpec>,
    /// Select an around text object after an operator.
    pub select_around_text_object: Option<KeybindingsSpec>,
    /// Cancel the pending operator and return to normal mode.
    pub cancel: Option<KeybindingsSpec>,
}

/// Search motions shared by Vim normal and operator-pending input.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct TuiVimSearchKeymap {
    /// Search forward in the active buffer (`/`).
    pub forward: Option<KeybindingsSpec>,
    /// Search backward in the active buffer (`?`).
    pub backward: Option<KeybindingsSpec>,
    /// Repeat the accepted search (`n`).
    pub next: Option<KeybindingsSpec>,
    /// Repeat in the opposite direction (`N`).
    pub previous: Option<KeybindingsSpec>,
}

/// Vim text-object keybindings for modal editing inside text areas.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct TuiVimTextObjectKeymap {
    /// Text object: word.
    pub word: Option<KeybindingsSpec>,
    /// Text object: whitespace-delimited WORD.
    pub big_word: Option<KeybindingsSpec>,
    /// Text object: parentheses.
    pub parentheses: Option<KeybindingsSpec>,
    /// Text object: brackets.
    pub brackets: Option<KeybindingsSpec>,
    /// Text object: braces.
    pub braces: Option<KeybindingsSpec>,
    /// Text object: double quotes.
    pub double_quote: Option<KeybindingsSpec>,
    /// Text object: single quotes.
    pub single_quote: Option<KeybindingsSpec>,
    /// Text object: backticks.
    pub backtick: Option<KeybindingsSpec>,
    /// Cancel the pending text-object command.
    pub cancel: Option<KeybindingsSpec>,
}

/// Pager context keybindings for transcript and static overlays.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct TuiPagerKeymap {
    /// Scroll up by one row.
    pub scroll_up: Option<KeybindingsSpec>,
    /// Scroll down by one row.
    pub scroll_down: Option<KeybindingsSpec>,
    /// Scroll up by one page.
    pub page_up: Option<KeybindingsSpec>,
    /// Scroll down by one page.
    pub page_down: Option<KeybindingsSpec>,
    /// Scroll up by half a page.
    pub half_page_up: Option<KeybindingsSpec>,
    /// Scroll down by half a page.
    pub half_page_down: Option<KeybindingsSpec>,
    /// Jump to the beginning.
    pub jump_top: Option<KeybindingsSpec>,
    /// Jump to the end.
    pub jump_bottom: Option<KeybindingsSpec>,
    /// Close the pager overlay.
    pub close: Option<KeybindingsSpec>,
    /// Close the transcript overlay via its dedicated toggle key.
    pub close_transcript: Option<KeybindingsSpec>,
    /// Find text in a transcript pager.
    pub find: Option<KeybindingsSpec>,
    /// Mark Markdown structure under the caret in transcript selection mode.
    pub mark_markdown: Option<KeybindingsSpec>,
}

/// List selection context keybindings for popup-style selectable lists.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct TuiListKeymap {
    /// Move list selection up.
    pub move_up: Option<KeybindingsSpec>,
    /// Move list selection down.
    pub move_down: Option<KeybindingsSpec>,
    /// Move horizontally left in list pickers that support horizontal actions.
    pub move_left: Option<KeybindingsSpec>,
    /// Move horizontally right in list pickers that support horizontal actions.
    pub move_right: Option<KeybindingsSpec>,
    /// Move list selection up by one page.
    pub page_up: Option<KeybindingsSpec>,
    /// Move list selection down by one page.
    pub page_down: Option<KeybindingsSpec>,
    /// Jump to the first list item.
    pub jump_top: Option<KeybindingsSpec>,
    /// Jump to the last list item.
    pub jump_bottom: Option<KeybindingsSpec>,
    /// Show the current sidebar folder in the system file manager (default `f`).
    pub reveal_in_file_manager: Option<KeybindingsSpec>,
    /// Accept current selection.
    pub accept: Option<KeybindingsSpec>,
    /// Cancel and close selection view.
    pub cancel: Option<KeybindingsSpec>,
}

/// Shortcuts specific to the shared agents overview.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct TuiAgentsKeymap {
    /// Select the first task in the next group.
    pub next_group: Option<KeybindingsSpec>,
    /// Select the first task in the previous group.
    pub previous_group: Option<KeybindingsSpec>,
    /// Open the session resume picker.
    pub resume: Option<KeybindingsSpec>,
    /// Search the available agent tasks.
    pub search: Option<KeybindingsSpec>,
    /// Open a new session in the selected checkout.
    pub new_task: Option<KeybindingsSpec>,
    /// Open a new session in a worktree from the project default branch.
    pub new_worktree: Option<KeybindingsSpec>,
    /// Fork the selected conversation and open the new session.
    pub fork: Option<KeybindingsSpec>,
    /// Rename the selected task.
    pub rename: Option<KeybindingsSpec>,
    /// Stop the selected running task.
    pub stop: Option<KeybindingsSpec>,
    /// Archive the selected task and its child agents after confirmation.
    pub archive: Option<KeybindingsSpec>,
    /// Permanently delete the selected task and its child agents after confirmation.
    pub delete: Option<KeybindingsSpec>,
    /// Hide the selected task until explicitly resumed or the TUI restarts.
    pub hide: Option<KeybindingsSpec>,
    /// Pin or unpin the selected task in the shared sidebar section.
    pub toggle_pin: Option<KeybindingsSpec>,
    /// Toggle grouping tasks by status or project.
    pub toggle_grouping: Option<KeybindingsSpec>,
}

/// Approval overlay keybindings.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct TuiApprovalKeymap {
    /// Open the full-screen approval details view.
    pub open_fullscreen: Option<KeybindingsSpec>,
    /// Open the thread that requested approval when shown from another thread.
    pub open_thread: Option<KeybindingsSpec>,
    /// Approve the primary option.
    pub approve: Option<KeybindingsSpec>,
    /// Approve for session when that option exists.
    pub approve_for_session: Option<KeybindingsSpec>,
    /// Approve with exec-policy prefix when that option exists.
    pub approve_for_prefix: Option<KeybindingsSpec>,
    /// Deny without providing follow-up guidance.
    pub deny: Option<KeybindingsSpec>,
    /// Decline and provide corrective guidance.
    pub decline: Option<KeybindingsSpec>,
    /// Cancel an elicitation request.
    pub cancel: Option<KeybindingsSpec>,
}

/// Raw keymap configuration from `[tui.keymap]`.
///
/// Each context contains action-level overrides. Missing actions inherit from
/// built-in defaults, and selected chat/composer actions can fall back
/// through `global` during runtime resolution.
///
/// This type is intentionally a persistence shape, not the structure used by
/// input handlers. Runtime consumers should resolve it into
/// `RuntimeKeymap` first so precedence, empty-list unbinding, and duplicate-key
/// validation are applied consistently.
#[derive(Serialize, Deserialize, Debug, PartialEq, Eq, Default, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct TuiKeymap {
    #[serde(default)]
    pub global: TuiGlobalKeymap,
    #[serde(default)]
    pub chat: TuiChatKeymap,
    #[serde(default)]
    pub composer: TuiComposerKeymap,
    #[serde(default)]
    pub editor: TuiEditorKeymap,
    #[serde(default)]
    pub vim_normal: TuiVimNormalKeymap,
    #[serde(default)]
    pub vim_operator: TuiVimOperatorKeymap,
    #[serde(default)]
    pub vim_search: TuiVimSearchKeymap,
    #[serde(default)]
    pub vim_text_object: TuiVimTextObjectKeymap,
    #[serde(default)]
    pub pager: TuiPagerKeymap,
    #[serde(default)]
    pub list: TuiListKeymap,
    #[serde(default)]
    pub agents: TuiAgentsKeymap,
    #[serde(default)]
    pub approval: TuiApprovalKeymap,
}

impl Clone for TuiKeymap {
    // Keep the field-by-field clone out of line so callers share one copy of the code.
    #[inline(never)]
    fn clone(&self) -> Self {
        Self {
            global: self.global.clone(),
            chat: self.chat.clone(),
            composer: self.composer.clone(),
            editor: self.editor.clone(),
            vim_normal: self.vim_normal.clone(),
            vim_operator: self.vim_operator.clone(),
            vim_search: self.vim_search.clone(),
            vim_text_object: self.vim_text_object.clone(),
            pager: self.pager.clone(),
            list: self.list.clone(),
            agents: self.agents.clone(),
            approval: self.approval.clone(),
        }
    }
}

/// Normalize one user-entered key spec into canonical storage format.
///
/// The output always orders modifiers as `ctrl-alt-shift-super-<key>` when present
/// and applies accepted aliases (`escape` -> `esc`, `pageup` -> `page-up`).
/// Inputs that cannot be represented unambiguously are rejected.
///
/// Normalization happens at config-deserialization time so downstream runtime
/// code only has to parse one spelling for each key. Callers should not bypass
/// this function when accepting user-authored key specs, or otherwise equivalent
/// keys can fail to compare equal in tests, UI hints, and duplicate detection.
fn normalize_keybinding_spec(raw: &str) -> Result<String, String> {
    let strokes = raw.split_whitespace().collect::<Vec<_>>();
    if strokes.is_empty() {
        return normalize_keybinding_stroke(raw);
    }
    if strokes.len() > MAX_KEY_CHORD_STROKES {
        return Err(format!(
            "invalid keybinding `{raw}`: key chords may contain at most \
{MAX_KEY_CHORD_STROKES} strokes (for example `ctrl-x ctrl-s`)."
        ));
    }

    if strokes[0].eq_ignore_ascii_case("leader") {
        let [_, completion] = strokes.as_slice() else {
            return Err(format!(
                "invalid keybinding `{raw}`: `leader` must be followed by one key \
(for example `leader c`)."
            ));
        };
        return normalize_keybinding_stroke(completion)
            .map(|completion| format!("leader {completion}"));
    }

    strokes
        .into_iter()
        .map(normalize_keybinding_stroke)
        .collect::<Result<Vec<_>, _>>()
        .map(|normalized| normalized.join(" "))
}

/// Normalize the key and modifiers for one stroke in a key binding.
fn normalize_keybinding_stroke(raw: &str) -> Result<String, String> {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return Err(
            "keybinding cannot be empty. Use values like `ctrl-a` or `shift-enter`.\n\
See the Codex keymap documentation for supported actions and examples."
                .to_string(),
        );
    }

    let segments: Vec<&str> = lower
        .split('-')
        .filter(|segment| !segment.is_empty())
        .collect();
    if segments.is_empty() {
        return Err(format!(
            "invalid keybinding `{raw}`. Use values like `ctrl-a`, `shift-enter`, or `page-down`."
        ));
    }

    let mut modifiers = BTreeMap::<&str, bool>::from([
        ("ctrl", false),
        ("alt", false),
        ("shift", false),
        ("super", false),
    ]);
    let mut key_segments = Vec::new();
    let mut saw_key = false;

    for segment in segments {
        let canonical_mod = match segment {
            "ctrl" | "control" => Some("ctrl"),
            "alt" | "option" => Some("alt"),
            "shift" => Some("shift"),
            "super" | "cmd" | "command" => Some("super"),
            _ => None,
        };

        if !saw_key && let Some(modifier) = canonical_mod {
            if modifiers.get(modifier).copied().unwrap_or(false) {
                return Err(format!(
                    "duplicate modifier in keybinding `{raw}`. Use each modifier at most once."
                ));
            }
            modifiers.insert(modifier, true);
            continue;
        }

        saw_key = true;
        key_segments.push(segment);
    }

    if key_segments.is_empty() {
        return Err(format!(
            "missing key in keybinding `{raw}`. Add a key name like `a`, `enter`, or `page-down`."
        ));
    }

    if key_segments.iter().any(|segment| {
        matches!(
            *segment,
            "ctrl" | "control" | "alt" | "option" | "shift" | "super" | "cmd" | "command"
        )
    }) {
        return Err(format!(
            "invalid keybinding `{raw}`: modifiers must come before the key (for example `ctrl-a`)."
        ));
    }

    let key = normalize_key_name(&key_segments.join("-"), raw)?;
    let mut normalized = Vec::new();
    if modifiers.get("ctrl").copied().unwrap_or(false) {
        normalized.push("ctrl".to_string());
    }
    if modifiers.get("alt").copied().unwrap_or(false) {
        normalized.push("alt".to_string());
    }
    if modifiers.get("shift").copied().unwrap_or(false) {
        normalized.push("shift".to_string());
    }
    if modifiers.get("super").copied().unwrap_or(false) {
        normalized.push("super".to_string());
    }
    normalized.push(key);
    Ok(normalized.join("-"))
}

/// Normalize and validate one key name segment.
///
/// This accepts a constrained key vocabulary to keep runtime parser behavior
/// deterministic across platforms.
fn normalize_key_name(key: &str, original: &str) -> Result<String, String> {
    let alias = match key {
        "escape" => "esc",
        "return" => "enter",
        "spacebar" => "space",
        "pgup" | "pageup" => "page-up",
        "pgdn" | "pagedown" => "page-down",
        "del" => "delete",
        other => other,
    };

    if alias
        .parse()
        .is_ok_and(KeybindingSpec::is_literal_character)
    {
        return Ok(alias.to_string());
    }

    if matches!(
        alias,
        "enter"
            | "tab"
            | "backspace"
            | "esc"
            | "delete"
            | "up"
            | "down"
            | "left"
            | "right"
            | "home"
            | "end"
            | "page-up"
            | "page-down"
            | "space"
            | "minus"
    ) {
        return Ok(alias.to_string());
    }

    if let Some(number) = alias.strip_prefix('f')
        && let Ok(number) = number.parse::<u8>()
        && (1..=MAX_FUNCTION_KEY).contains(&number)
    {
        return Ok(alias.to_string());
    }

    Err(format!(
        "unknown key `{key}` in keybinding `{original}`. \
Use a printable character (for example `a`), function keys (`f1`-`f{MAX_FUNCTION_KEY}`), \
or one of: enter, tab, backspace, esc, delete, arrows, home/end, page-up/page-down, space, minus.\n\
See the Codex keymap documentation for supported actions and examples."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn formatting_characters_cannot_replace_list_shortcuts() {
        for ch in ['\u{200b}', '\u{202e}', '\u{2066}', '\u{feff}', '\u{e0001}'] {
            for binding in [ch.to_string(), format!("ctrl-{ch}"), format!("ctrl-x {ch}")] {
                let config = format!("[list]\nmove_down = '{binding}'");
                let error = toml::from_str::<TuiKeymap>(&config)
                    .expect_err("formatting characters must not replace navigable shortcuts");
                assert!(error.to_string().contains("unknown key"));
            }
        }
        for binding in ["с", "ctrl-с", "界", "shift-Ф", "ctrl-x é", "alt-y"] {
            let config = format!("[list]\nmove_down = '{binding}'");
            let parsed = toml::from_str::<TuiKeymap>(&config).expect("visible shortcut");
            assert_eq!(
                parsed.list.move_down,
                Some(KeybindingsSpec::One(KeybindingSpec(binding.to_owned())))
            );
        }
    }

    #[test]
    fn action_under_global_context_is_accepted() {
        let toml_input = r#"
            [global]
            open_transcript = "ctrl-s"
        "#;
        let keymap: TuiKeymap = toml::from_str(toml_input).expect("valid config");
        assert!(keymap.global.open_transcript.is_some());
    }

    #[test]
    fn transcript_find_accepts_custom_chords_and_can_be_disabled() {
        for (bindings, expected) in [
            (
                "'ctrl-x f'",
                KeybindingsSpec::One(KeybindingSpec("ctrl-x f".to_owned())),
            ),
            ("[]", KeybindingsSpec::Many(Vec::new())),
        ] {
            for (context, action) in [("pager", "find"), ("global", "find_transcript")] {
                let keymap: TuiKeymap =
                    toml::from_str(&format!("[{context}]\n{action} = {bindings}\n"))
                        .expect("Find binding");
                let mut expected_keymap = TuiKeymap::default();
                if context == "pager" {
                    expected_keymap.pager.find = Some(expected.clone());
                } else {
                    expected_keymap.global.find_transcript = Some(expected.clone());
                }
                assert_eq!(keymap, expected_keymap);
            }
        }
    }

    #[test]
    fn activity_focus_accepts_custom_chords_and_can_be_disabled() {
        for (bindings, expected) in [
            (
                "'ctrl-x t'",
                KeybindingsSpec::One(KeybindingSpec("ctrl-x t".to_owned())),
            ),
            ("[]", KeybindingsSpec::Many(Vec::new())),
        ] {
            let keymap: TuiKeymap =
                toml::from_str(&format!("[global]\nfocus_activity = {bindings}\n"))
                    .expect("activity focus binding");
            let mut expected_keymap = TuiKeymap::default();
            expected_keymap.global.focus_activity = Some(expected);
            assert_eq!(keymap, expected_keymap);
        }
    }

    #[test]
    fn minus_bindings_under_global_context_are_accepted() {
        for (spec, expected) in [
            (
                "minus",
                KeybindingsSpec::One(KeybindingSpec("minus".to_string())),
            ),
            (
                "alt-minus",
                KeybindingsSpec::One(KeybindingSpec("alt-minus".to_string())),
            ),
        ] {
            let toml_input = format!(
                r#"
                [global]
                open_transcript = "{spec}"
                "#
            );
            let keymap: TuiKeymap = toml::from_str(&toml_input).expect("valid config");
            let mut expected_keymap = TuiKeymap::default();
            expected_keymap.global.open_transcript = Some(expected);

            assert_eq!(keymap, expected_keymap);
        }
    }

    #[test]
    fn function_keys_through_f24_are_accepted() {
        assert_eq!(normalize_keybinding_spec("F13"), Ok("f13".to_string()));
        assert_eq!(normalize_keybinding_spec("f24"), Ok("f24".to_string()));
        assert!(normalize_keybinding_spec("f25").is_err());
    }

    #[test]
    fn command_modifier_aliases_normalize_to_super() {
        for spec in ["cmd-left", "command-left", "super-left"] {
            assert_eq!(
                normalize_keybinding_spec(spec),
                Ok("super-left".to_string())
            );
        }
    }
}

#[cfg(test)]
#[path = "tui_keymap_chord_tests.rs"]
mod chord_tests;
