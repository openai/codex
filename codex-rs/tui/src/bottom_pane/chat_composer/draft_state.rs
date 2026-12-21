//! Editable composer draft state and restoration of its bound mentions.

use super::ends_plaintext_at_dollar_mention;
use codex_protocol::user_input::TextElement;
use std::cell::RefCell;
use std::collections::HashMap;
use std::collections::HashSet;
use std::ops::Range;

use super::ChatComposer;
use crate::bottom_pane::MentionBinding;
use crate::bottom_pane::paste_burst::PasteBurst;
use crate::bottom_pane::textarea::TextArea;
use crate::bottom_pane::textarea::TextAreaState;
use crate::keymap::RuntimeKeymap;
use crate::mention_codec;
use crate::width::AmbiguousWidth;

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
    pub(super) fn current_text_elements(&self) -> Vec<TextElement> {
        let shift = if self.draft.is_bash_mode { 1 } else { 0 };
        let elements = self.draft.textarea.text_element_snapshots();
        let bindings = &self.draft.mention_bindings;
        let plugin_tokens: HashSet<_> = elements
            .iter()
            .filter_map(|e| {
                let binding = bindings.get(&e.id)?;
                mention_codec::is_cloud_plugin_mention_path(&binding.path).then(|| e.text.clone())
            })
            .collect();
        elements
            .into_iter()
            .filter(|e| bindings.contains_key(&e.id) || !plugin_tokens.contains(&e.text))
            .map(|element| TextElement::new(element.range.into(), Some(element.text)))
            .filter_map(|element| Self::shift_text_element(element, shift))
            .collect()
    }

    pub(super) fn draft_text_elements(&self) -> Vec<TextElement> {
        let shift = if self.draft.is_bash_mode { 1 } else { 0 };
        self.draft
            .textarea
            .text_elements()
            .into_iter()
            .filter_map(|element| Self::shift_text_element(element, shift))
            .collect()
    }

    pub(super) fn shift_text_element(element: TextElement, shift: isize) -> Option<TextElement> {
        let start = element.byte_range.start.checked_add_signed(shift)?;
        let end = element.byte_range.end.checked_add_signed(shift)?;
        if start >= end {
            return None;
        }

        Some(element.map_range(|_| (start..end).into()))
    }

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
    pub(super) implicit_image_paste: Option<tokio_util::sync::CancellationToken>,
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
    pub(super) fn bind_mentions_from_snapshot(&mut self, mention_bindings: Vec<MentionBinding>) {
        self.mention_bindings.clear();
        if mention_bindings.is_empty() {
            return;
        }

        let text = self.textarea.text().to_string();
        let mut scan_from = 0usize;
        let plugin_tokens: HashSet<_> = mention_bindings
            .iter()
            .filter(|binding| mention_codec::is_cloud_plugin_mention_path(&binding.path))
            .map(|binding| format!("{}{}", binding.sigil, binding.mention))
            .collect();
        let mut pending = mention_bindings.into_iter();
        while let Some(binding) = pending.next() {
            let token = format!("{}{}", binding.sigil, binding.mention);
            let task_mention = crate::task_mentions::valid_thread_path(&binding.path).is_some();
            let mut range = None;
            if task_mention
                || plugin_tokens.contains(&token)
                || crate::mention_codec::is_cloud_mention_path(&binding.path)
            {
                let mut matching = self
                    .textarea
                    .text_element_snapshots()
                    .into_iter()
                    .filter(|element| element.range.start >= scan_from && element.text == token);
                let candidate = matching.next();
                // Older structured mentions may lack spans. Reserve later bound elements.
                let later_spans = pending
                    .as_slice()
                    .iter()
                    .filter(|later| {
                        later.sigil == binding.sigil
                            && later.mention == binding.mention
                            && crate::task_mentions::valid_thread_path(&later.path).is_some()
                    })
                    .count();
                range = candidate
                    .filter(|_| task_mention || matching.count() >= later_spans)
                    .map(|element| element.range);
            }
            let hosted_skill = binding.sigil == '$'
                && codex_core_plugins::remote::is_cloud_skill_uri(&binding.path);
            if range.is_none() && !task_mention && !hosted_skill {
                range = find_next_mention_token_range(text.as_str(), token.as_str(), scan_from);
            }
            let Some(range) = range else {
                continue;
            };

            let id = if let Some(id) = self.textarea.add_element_range(range.clone()) {
                Some(id)
            } else {
                self.textarea.element_id_for_exact_range(range.clone())
            };

            if let Some(id) = id {
                self.mention_bindings.insert(
                    id,
                    ComposerMentionBinding {
                        sigil: binding.sigil,
                        mention: binding.mention,
                        path: binding.path,
                    },
                );
                scan_from = range.end;
            }
        }
    }

    pub(super) fn new(keymap: RuntimeKeymap, ambiguous_width: AmbiguousWidth) -> Self {
        Self {
            preview_started: None,
            textarea: TextArea::with_keymap(keymap, ambiguous_width),
            textarea_state: RefCell::new(TextAreaState::default()),
            is_bash_mode: false,
            implicit_image_paste: None,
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

pub(crate) fn find_next_mention_token_range(
    text: &str,
    token: &str,
    from: usize,
) -> Option<Range<usize>> {
    if token.is_empty() || from >= text.len() {
        return None;
    }
    let bytes = text.as_bytes();
    let token_bytes = token.as_bytes();
    let sigil = *token_bytes.first()?;
    let mut index = from;

    while index < bytes.len() {
        if bytes[index] != sigil {
            index += 1;
            continue;
        }

        let end = index.saturating_add(token_bytes.len());
        if end > bytes.len() {
            return None;
        }
        if &bytes[index..end] != token_bytes {
            index += 1;
            continue;
        }

        // Fix for restored `@` mentions: rebinding must not attach to embedded substrings such
        // as email addresses, while preserving the existing `$` mention matching behavior.
        let starts_plaintext_mention = if sigil == b'@' {
            mention_codec::starts_plaintext_mention(text, index)
        } else {
            true
        };
        // Fix for restored `@` mentions: mirror history encoding's trailing boundary so path-like
        // text such as `@sample/pkg` is not rebound as the plain `@sample` mention.
        let ends_plaintext_mention = if sigil == b'@' {
            mention_codec::ends_plaintext_mention(bytes, end)
        } else {
            ends_plaintext_at_dollar_mention(bytes, end)
        };

        if starts_plaintext_mention && ends_plaintext_mention {
            return Some(index..end);
        }

        index = end;
    }

    None
}
