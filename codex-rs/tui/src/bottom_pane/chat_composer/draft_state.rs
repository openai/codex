//! Editable composer draft state kept separate from composer control flow.

use std::cell::RefCell;
use std::collections::HashMap;

use super::ChatComposer;
use crate::bottom_pane::MentionBinding;
use crate::bottom_pane::paste_burst::PasteBurst;
use crate::bottom_pane::textarea::TextArea;
use crate::bottom_pane::textarea::TextAreaState;

/// How to interpret command prefixes when importing an entire draft.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct CommandPrefixHandling {
    /// Keep a leading bang as text when restoring a draft outside shell mode.
    pub(super) literal_bang: bool,
    /// Byte offset in the saved text, including the shell prompt's virtual bang.
    pub(super) literal_slash: Option<usize>,
}

impl CommandPrefixHandling {
    pub(crate) const NO_SHELL: Self = Self {
        literal_bang: true,
        literal_slash: None,
    };

    /// Resolve the slash only after history overrides and message merging have produced the draft.
    pub(crate) fn for_recall(text: &str, literal: bool) -> Self {
        let leading = text.trim_start();
        Self {
            literal_bang: literal,
            literal_slash: (literal && leading.starts_with('/'))
                .then_some(text.len() - leading.len()),
        }
    }
}

impl ChatComposer {
    /// Returns true if the composer currently contains no user-entered input.
    pub(crate) fn is_empty(&self) -> bool {
        self.draft.textarea.is_empty() && !self.draft.is_bash_mode && self.attachments.is_empty()
    }

    pub(super) fn slash_commands_enabled(&self) -> bool {
        let textarea = &self.draft.textarea;
        let starts_with_literal_slash = !self.draft.is_bash_mode
            && textarea
                .literal_slash
                .is_some_and(|slash| textarea.text()[..slash].trim().is_empty());
        self.config.slash_commands_enabled && !starts_with_literal_slash
    }

    pub(super) fn is_bang_shell_command(&self) -> bool {
        self.config.shell_commands_enabled && self.draft.is_bash_mode
    }
}

pub(super) struct DraftState {
    /// Set only for a held character eligible to be painted over the rendered draft.
    pub(super) preview_started: Option<std::time::Instant>,
    pub(super) textarea: TextArea,
    pub(super) textarea_state: RefCell<TextAreaState>,
    pub(super) is_bash_mode: bool,
    pub(super) pending_pastes: Vec<(String, String)>,
    pub(super) input_enabled: bool,
    pub(super) input_disabled_placeholder: Option<String>,
    pub(super) paste_burst: PasteBurst,
    pub(super) disable_paste_burst: bool,
    /// Byte offset of the space added by the last skill completion, until the next key is resolved.
    pub(super) skill_completion_space: Option<usize>,
    pub(super) mention_bindings: HashMap<u64, ComposerMentionBinding>,
    pub(super) recent_submission_mention_bindings: Vec<MentionBinding>,
}

impl DraftState {
    pub(super) fn new() -> Self {
        Self {
            preview_started: None,
            textarea: TextArea::new(),
            textarea_state: RefCell::new(TextAreaState::default()),
            is_bash_mode: false,
            pending_pastes: Vec::new(),
            input_enabled: true,
            input_disabled_placeholder: None,
            paste_burst: PasteBurst::default(),
            disable_paste_burst: false,
            skill_completion_space: None,
            mention_bindings: HashMap::new(),
            recent_submission_mention_bindings: Vec::new(),
        }
    }

    pub(super) fn command_prefix(&self) -> CommandPrefixHandling {
        CommandPrefixHandling {
            literal_bang: !self.is_bash_mode,
            literal_slash: self
                .textarea
                .literal_slash
                .map(|slash| slash + usize::from(self.is_bash_mode)),
        }
    }

    pub(super) fn skill_completion_space_for_char(&self, ch: char) -> Option<usize> {
        self.skill_completion_space.filter(|&space| {
            ",.;:!?)]}。，、！？》".contains(ch)
                && self.textarea.allows_paste_burst()
                && !self.textarea.is_vim_replace_mode()
                && self.textarea.cursor() == space + 1
                && self.textarea.mouse_selection_range().is_none()
                && self.textarea.text().get(space..space + 1) == Some(" ")
        })
    }
}

#[derive(Clone, Debug)]
pub(super) struct ComposerMentionBinding {
    pub(super) sigil: char,
    pub(super) mention: String,
    pub(super) path: String,
}
