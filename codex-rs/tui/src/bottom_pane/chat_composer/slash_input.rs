//! Slash-command input parsing, cursor detection, and completion helpers.
//!
//! The numeric auto-submit path used by the slash popup performs the same pending-paste expansion
//! and attachment pruning, and clears pending paste state on success.
//! Slash commands with arguments (like `/plan` and `/review`) reuse the same preparation path so
//! pasted content and text elements are preserved when extracting args.
//! When Persistent is available, bare `/goal` selects it. Typed objectives remain ordinary
//! messages, while explicit goal controls can still manage an existing goal. Selecting either
//! mode command before an existing draft leaves the draft in the composer.
//! Commands requiring dispatch validation retain their draft and defer busy-state checks to
//! `ChatWidget`, which has the thread state needed to accept or reject the command.

use std::ops::Range;

use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyModifiers;

use crate::bottom_pane::command_popup::CommandItem;
use crate::bottom_pane::command_popup::CommandPopup;
use crate::bottom_pane::command_popup::CommandPopupFlags;
use crate::bottom_pane::prompt_args::parse_slash_name;
use crate::bottom_pane::slash_commands::BuiltinCommandFlags;
use crate::bottom_pane::slash_commands::ServiceTierCommand;
use crate::bottom_pane::slash_commands::SlashCommandItem;
use crate::bottom_pane::slash_commands::find_slash_command;
use crate::bottom_pane::slash_commands::has_slash_command_prefix;
use crate::slash_command::SlashCommand;

use super::super::footer::reset_mode_after_activity;
use super::ActivePopup;
use super::ChatComposer;
use super::InputResult;
use super::QueuedInputAction;
use super::parent_owned_command_is_allowed;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SlashValidation {
    Immediate,
    Deferred,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SlashPopupInputMode {
    Normal,
    Restricted,
}

pub(super) enum SubmissionValidation {
    Valid,
    UnknownCommand(String),
}

pub(super) struct InlineCommand<'a> {
    pub(super) command: SlashCommandItem,
    pub(super) rest: &'a str,
    pub(super) rest_offset: usize,
}

pub(super) struct SlashInput<'a> {
    enabled: bool,
    is_bash_mode: bool,
    command_flags: BuiltinCommandFlags,
    service_tier_commands: &'a [ServiceTierCommand],
}

impl<'a> SlashInput<'a> {
    pub(super) fn new(
        enabled: bool,
        is_bash_mode: bool,
        command_flags: BuiltinCommandFlags,
        service_tier_commands: &'a [ServiceTierCommand],
    ) -> Self {
        Self {
            enabled,
            is_bash_mode,
            command_flags,
            service_tier_commands,
        }
    }

    pub(super) fn validate_submission(
        &self,
        text: &str,
        input_starts_with_space: bool,
    ) -> SubmissionValidation {
        if !self.enabled {
            return SubmissionValidation::Valid;
        }
        let Some((name, _rest, _rest_offset)) = parse_slash_name(text) else {
            return SubmissionValidation::Valid;
        };
        if input_starts_with_space || name.contains('/') {
            return SubmissionValidation::Valid;
        }
        if self.command(name).is_some() {
            SubmissionValidation::Valid
        } else {
            SubmissionValidation::UnknownCommand(name.to_string())
        }
    }

    pub(super) fn bare_command(&self, text: &str) -> Option<SlashCommandItem> {
        if !self.enabled || self.is_bash_mode {
            return None;
        }
        let first_line = text.lines().next().unwrap_or("");
        let (name, rest, _rest_offset) = parse_slash_name(first_line)?;
        if !rest.is_empty() {
            return None;
        }
        let command = self.command(name)?;
        if (command.supports_inline_args()
            || matches!(command, SlashCommandItem::Builtin(SlashCommand::Persistent)))
            && parse_slash_name(text).is_some_and(|(_, full_rest, _)| !full_rest.is_empty())
        {
            return None;
        }
        Some(command)
    }

    pub(super) fn inline_command<'text>(&self, text: &'text str) -> Option<InlineCommand<'text>> {
        if !self.enabled || self.is_bash_mode || text.starts_with(' ') {
            return None;
        }

        let (name, rest, rest_offset) = parse_slash_name(text)?;
        if rest.is_empty() || name.contains('/') {
            return None;
        }

        let command = self.command(name)?;
        command
            .accepts_args(rest, self.command_flags)
            .then_some(InlineCommand {
                command,
                rest,
                rest_offset,
            })
    }

    pub(super) fn should_parse_on_dequeue(&self, text: &str) -> bool {
        self.enabled && !text.starts_with(' ') && text.trim().starts_with('/')
    }

    pub(super) fn command_element_range(
        &self,
        first_line: &str,
        cursor: usize,
    ) -> Option<Range<usize>> {
        if self.is_bash_mode {
            return None;
        }
        let (name, _rest, _rest_offset) = parse_slash_name(first_line)?;
        if name.contains('/') {
            return None;
        }
        let element_end = 1 + name.len();
        // A draft tail can make an in-progress prefix look complete ("/re" + "view").
        // Keep it editable until the cursor leaves the command name.
        if cursor <= first_line.len() && (1..element_end).contains(&cursor) {
            return None;
        }
        let has_space_after = first_line
            .get(element_end..)
            .and_then(|tail| tail.chars().next())
            .is_some_and(char::is_whitespace);
        if !has_space_after {
            return None;
        }
        self.command(name).is_some().then_some(0..element_end)
    }

    pub(super) fn is_editing_command_name(&self, first_line: &str, cursor: usize) -> bool {
        let Some((name, rest)) = command_under_cursor(first_line, cursor) else {
            return false;
        };
        if !self.enabled {
            return false;
        }
        if name.is_empty() {
            return rest.is_empty();
        }

        has_slash_command_prefix(name, self.command_flags, self.service_tier_commands)
    }

    pub(super) fn command_popup(
        &self,
        filter_text: &str,
        disconnected: bool,
        usage: &crate::bottom_pane::picker_usage::SelectionHistory,
    ) -> CommandPopup {
        let mut command_popup = CommandPopup::new(
            CommandPopupFlags {
                disconnected,
                collaboration_modes_enabled: self.command_flags.collaboration_modes_enabled,
                connectors_enabled: self.command_flags.connectors_enabled,
                plugins_command_enabled: self.command_flags.plugins_command_enabled,
                token_activity_command_enabled: self.command_flags.token_activity_command_enabled,
                service_tier_commands_enabled: self.command_flags.service_tier_commands_enabled,
                daybreak_command_description: self.command_flags.daybreak_command_description,
                goal_command_enabled: self.command_flags.goal_command_enabled,
                persistent_command_description: self.command_flags.persistent_command_description,
                pets_command_enabled: self.command_flags.pets_command_enabled,
                dots_enabled: self.command_flags.dots_enabled,
                voice_command_enabled: self.command_flags.voice_command_enabled,
                worktrees_enabled: self.command_flags.worktrees_enabled,
                windows_degraded_sandbox_active: self.command_flags.allow_elevate_sandbox,
                side_conversation_active: self.command_flags.side_conversation_active,
            },
            self.service_tier_commands.to_vec(),
        )
        .with_frequencies(usage.frequencies());
        command_popup.on_composer_text_change(filter_text.to_string());
        command_popup
    }

    pub(super) fn command(&self, name: &str) -> Option<SlashCommandItem> {
        find_slash_command(name, self.command_flags, self.service_tier_commands)
    }

    pub(super) fn queued_input_action(
        &self,
        draft: &str,
        prepared_text: &str,
        defer_slash_validation: bool,
    ) -> QueuedInputAction {
        if defer_slash_validation && draft.starts_with('/') {
            // Pasted text must not turn a prompt into a goal command.
            if crate::bottom_pane::slash_commands::is_goal_prompt(prepared_text)
                && draft.split_whitespace().next() != prepared_text.split_whitespace().next()
            {
                return QueuedInputAction::Literal;
            }
            crate::bottom_pane::slash_commands::queued_slash_action(draft, self.command_flags)
        } else if draft.starts_with('!') {
            QueuedInputAction::RunShell
        } else {
            QueuedInputAction::Plain
        }
    }
}

impl ChatComposer {
    pub(super) fn handle_queue_key(&mut self) -> (InputResult, bool) {
        if self.persistent_turn && !self.queue_submissions {
            // Steer ordinary prompts without turning Tab into a command execution key.
            let text = self.draft.textarea.text();
            let slash = self.slash_input();
            if self.is_bang_shell_command()
                || slash.bare_command(text).is_some()
                || slash.inline_command(text).is_some()
            {
                return (InputResult::None, true);
            }
            return self.handle_submission(/*should_queue*/ false);
        }
        self.handle_submission(/*should_queue*/ true)
    }

    pub(super) fn slash_input(&self) -> SlashInput<'_> {
        SlashInput::new(
            self.slash_commands_enabled(),
            self.draft.is_bash_mode,
            self.builtin_command_flags(),
            &self.service_tier_commands,
        )
    }

    pub(super) fn builtin_command_flags(&self) -> BuiltinCommandFlags {
        BuiltinCommandFlags {
            collaboration_modes_enabled: self.collaboration_modes_enabled,
            connectors_enabled: self.connectors_enabled,
            plugins_command_enabled: self.plugins_command_enabled,
            token_activity_command_enabled: self.token_activity_command_enabled,
            service_tier_commands_enabled: self.service_tier_commands_enabled,
            daybreak_command_description: self.popups.daybreak_command_description,
            goal_command_enabled: self.goal_command_enabled,
            persistent_command_description: self.persistent_command_description,
            pets_command_enabled: self.pets_command_enabled,
            dots_enabled: self.dots_enabled,
            voice_command_enabled: self.voice_command_enabled,
            worktrees_enabled: self.worktrees_enabled,
            allow_elevate_sandbox: self.windows_degraded_sandbox_active,
            side_conversation_active: self.side_conversation_active,
        }
    }

    pub fn set_daybreak_command_description(&mut self, description: Option<&'static str>) {
        self.update_slash_command_catalog(|composer| {
            composer.popups.daybreak_command_description = description
        });
    }

    pub(crate) fn set_token_activity_command_enabled(&mut self, enabled: bool) {
        if self.token_activity_command_enabled != enabled {
            self.rebuild_command_popup(|composer| {
                composer.token_activity_command_enabled = enabled
            });
        }
    }

    pub(crate) fn set_pets_command_enabled(&mut self, enabled: bool) {
        if self.pets_command_enabled == enabled {
            return;
        }
        self.rebuild_command_popup(|composer| composer.pets_command_enabled = enabled);
    }

    pub fn set_goal_command_enabled(&mut self, enabled: bool) {
        self.update_slash_command_catalog(|composer| composer.goal_command_enabled = enabled);
    }

    pub(crate) fn set_persistent_command_description(&mut self, description: Option<&'static str>) {
        if self.persistent_command_description != description {
            self.rebuild_command_popup(|composer| {
                composer.persistent_command_description = description
            });
        }
    }

    fn rebuild_command_popup(&mut self, update: impl FnOnce(&mut Self)) {
        // An open command popup caches the catalog. Rebuild it without retargeting Enter.
        let mut previous_selection = None;
        if let ActivePopup::Command(popup) = &self.popups.active {
            previous_selection = Some(popup.current_item());
            self.popups.active = ActivePopup::None;
        }
        self.update_slash_command_catalog(update);
        if let (Some(selected), ActivePopup::Command(popup)) =
            (previous_selection, &mut self.popups.active)
        {
            popup.restore_selection(selected);
        }
    }

    pub fn set_worktrees_enabled(&mut self, enabled: bool) {
        self.update_slash_command_catalog(|composer| composer.worktrees_enabled = enabled);
    }

    /// Handle key event when the slash-command popup is visible.
    pub(super) fn handle_key_event_with_slash_popup(
        &mut self,
        key_event: KeyEvent,
        mode: SlashPopupInputMode,
    ) -> (InputResult, bool) {
        if self.handle_empty_prompt_shortcut(&key_event) {
            return (InputResult::None, true);
        }
        if key_event.code == KeyCode::Esc {
            // Always dismiss the popup without changing the draft.
            let first_line = self.draft.textarea.text().lines().next().unwrap_or("");
            self.popups.dismissed_command_token =
                command_popup_filter_text(first_line, /*cursor*/ 0);
            self.popups.active = ActivePopup::None;
            return (InputResult::None, true);
        }
        self.footer.mode = reset_mode_after_activity(self.footer.mode);
        let ActivePopup::Command(popup) = &mut self.popups.active else {
            unreachable!();
        };

        match key_event {
            KeyEvent {
                code: KeyCode::Up, ..
            }
            | KeyEvent {
                code: KeyCode::Char('p'),
                modifiers: KeyModifiers::CONTROL,
                ..
            } => {
                popup.move_up();
                (InputResult::None, true)
            }
            KeyEvent {
                code: KeyCode::Down,
                ..
            }
            | KeyEvent {
                code: KeyCode::Char('n'),
                modifiers: KeyModifiers::CONTROL,
                ..
            } => {
                popup.move_down();
                (InputResult::None, true)
            }
            KeyEvent {
                code: KeyCode::Tab, ..
            } => {
                // Ensure popup filtering/selection reflects the latest composer text
                // before applying completion.
                let text = self.draft.textarea.text();
                let first_line = text.lines().next().unwrap_or("").to_owned();
                let cursor = self.draft.textarea.cursor();
                let filter_text = command_popup_filter_text(&first_line, cursor)
                    .unwrap_or_else(|| first_line.clone());
                popup.on_composer_text_change(filter_text.clone());
                let items = popup.filtered_items();
                let selected_item = popup.selected_item();
                let has_selectable_item = selected_item.is_some();
                if let Some(selected_cmd) =
                    selected_item.or_else(|| popup.unselected_tab_completion(&items))
                {
                    if selected_cmd.requires_explicit_selection()
                        && text.len() > filter_text.len()
                        && (text.trim_end().len() > filter_text.len()
                            || filter_text.strip_prefix('/') != Some(selected_cmd.command()))
                    {
                        // Preserve an existing draft tail and its separator.
                        let end = filter_text.len();
                        if text[end..].starts_with(char::is_whitespace) {
                            let completion = format!("/{}", selected_cmd.command());
                            let cursor = if text[end..].trim().is_empty() {
                                completion.len() + text[end..].len()
                            } else {
                                completion.len()
                            };
                            self.draft.textarea.replace_range(0..end, &completion);
                            self.draft.textarea.set_cursor(cursor);
                        }
                        return (InputResult::None, true);
                    }
                    if selected_command_dispatches_immediately_on_tab(&selected_cmd)
                        && let CommandItem::Builtin(cmd) = &selected_cmd
                    {
                        self.stage_selected_slash_command_history(&selected_cmd);
                        self.draft.textarea.set_text_clearing_elements("");
                        self.draft.is_bash_mode = false;
                        return (InputResult::Command(*cmd), true);
                    }

                    if self
                        .complete_selected_slash_command_preserving_existing_draft_tail_as_inline_args(
                            &selected_cmd,
                        )
                    {
                        return (InputResult::None, true);
                    }

                    if let Some(completed_text) =
                        selected_command_completion(&first_line, &selected_cmd)
                    {
                        self.draft
                            .textarea
                            .set_text_clearing_elements(&completed_text);
                        if !self.draft.textarea.text().is_empty() {
                            self.draft
                                .textarea
                                .set_cursor(self.draft.textarea.text().len());
                        }
                        return (InputResult::None, true);
                    }
                }
                if !items.is_empty() && !has_selectable_item {
                    return (InputResult::None, true);
                }
                if self.is_task_running && mode == SlashPopupInputMode::Normal {
                    return self.handle_queue_key();
                }
                (InputResult::None, true)
            }
            KeyEvent {
                code: KeyCode::Char('/'),
                modifiers: KeyModifiers::NONE,
                ..
            } => {
                // Treat "/" as accepting the highlighted command as text completion
                // while the slash-command popup is active.
                let text = self.draft.textarea.text();
                let first_line = text.lines().next().unwrap_or("").to_owned();
                let cursor = self.draft.textarea.cursor();
                let filter_text = command_popup_filter_text(&first_line, cursor)
                    .unwrap_or_else(|| first_line.clone());
                popup.on_composer_text_change(filter_text);
                if let Some(selected_cmd) = popup.selected_item() {
                    if self
                        .complete_selected_slash_command_preserving_existing_draft_tail_as_inline_args(
                            &selected_cmd,
                        )
                    {
                        return (InputResult::None, true);
                    }

                    if let Some(completed_text) =
                        selected_command_completion(&first_line, &selected_cmd)
                    {
                        self.draft
                            .textarea
                            .set_text_clearing_elements(&completed_text);
                        self.draft.is_bash_mode = false;
                    }
                    if !self.draft.textarea.text().is_empty() {
                        self.draft
                            .textarea
                            .set_cursor(self.draft.textarea.text().len());
                    }
                    return (InputResult::None, true);
                }
                self.handle_key_event_without_popup(key_event)
            }
            KeyEvent {
                code: KeyCode::Enter,
                modifiers: KeyModifiers::NONE,
                ..
            } => {
                if let Some(sel) = popup.selected_item() {
                    if sel.requires_explicit_selection()
                        && parse_slash_name(self.draft.textarea.text())
                            .is_some_and(|(_, rest, _)| !rest.is_empty())
                    {
                        return (InputResult::None, true);
                    }
                    if self.guard_pending_image() {
                        return (InputResult::None, true);
                    }
                    if self.blocks_direct_input && mode == SlashPopupInputMode::Normal {
                        let command_is_allowed = match &sel {
                            CommandItem::Builtin(cmd) => {
                                parse_slash_name(self.draft.textarea.text()).is_some_and(
                                    |(_, args, _)| parent_owned_command_is_allowed(*cmd, args),
                                )
                            }
                            CommandItem::ServiceTier(_) => false,
                        };
                        if !command_is_allowed {
                            return (InputResult::ParentOwnedInputBlocked, true);
                        }
                    }
                    if self.persistent_command_description.is_some()
                        && let CommandItem::Builtin(
                            cmd @ (SlashCommand::Goal | SlashCommand::Persistent),
                        ) = sel
                    {
                        let cursor = self.draft.textarea.cursor();
                        let name_len = self.persistent_command_name_len(cmd);
                        if cmd == SlashCommand::Goal
                            && name_len.is_some()
                            && let Some((name, _, _)) = parse_slash_name(self.draft.textarea.text())
                            && name != cmd.command()
                            && name.eq_ignore_ascii_case(cmd.command())
                        {
                            self.draft
                                .textarea
                                .replace_range(1..1 + name.len(), cmd.command());
                        }
                        if name_len.is_some()
                            && let Some(result) = self.try_dispatch_slash_command_with_args()
                        {
                            return (result, true);
                        }
                        let text = self.draft.textarea.text();
                        if let Some((prefix, _)) = command_under_cursor(text, cursor) {
                            let end = 1 + name_len.unwrap_or(prefix.len());
                            let tail = &text[end..];
                            if !tail.trim().is_empty() {
                                // Only an ASCII space escapes slash commands on dequeue.
                                let escape = if !tail.starts_with(' ')
                                    && tail.trim_start().starts_with('/')
                                {
                                    " "
                                } else {
                                    ""
                                };
                                self.draft.textarea.replace_range(0..end, escape);
                                return (InputResult::Command(cmd), true);
                            }
                        }
                    }
                    if self
                        .complete_selected_slash_command_preserving_existing_draft_tail_as_inline_args(
                            &sel,
                        )
                        && let Some(result) = self.try_dispatch_slash_command_with_args()
                    {
                        return (result, true);
                    }

                    self.stage_selected_slash_command_history(&sel);
                    if !matches!(sel, CommandItem::Builtin(cmd) if cmd.requires_dispatch_validation())
                    {
                        self.draft.textarea.set_text_clearing_elements("");
                        self.draft.is_bash_mode = false;
                    }
                    return (
                        match sel {
                            CommandItem::Builtin(cmd) => InputResult::Command(cmd),
                            CommandItem::ServiceTier(command) => {
                                InputResult::ServiceTierCommand(command)
                            }
                        },
                        true,
                    );
                }
                // A selection lost on disconnect must not submit the raw draft after reconnect.
                if popup.blocks_submit_fallback() {
                    return (InputResult::None, true);
                }
                self.handle_key_event_without_popup(key_event)
            }
            input => self.handle_input_basic(input),
        }
    }

    // A complete command owns its whole name even when the cursor is inside it.
    // For a prefix inserted before a draft, only consume what was typed.
    fn persistent_command_name_len(&self, cmd: SlashCommand) -> Option<usize> {
        if self.persistent_command_description.is_none()
            || !matches!(cmd, SlashCommand::Goal | SlashCommand::Persistent)
        {
            return None;
        }
        let (name, _, _) = parse_slash_name(self.draft.textarea.text())?;
        (name.eq_ignore_ascii_case(cmd.command())
            || self.slash_input().command(name) == Some(SlashCommandItem::Builtin(cmd)))
        .then_some(name.len())
    }

    fn complete_selected_slash_command_preserving_existing_draft_tail_as_inline_args(
        &mut self,
        selected_cmd: &CommandItem,
    ) -> bool {
        let CommandItem::Builtin(cmd) = selected_cmd else {
            return false;
        };
        if !cmd.supports_inline_args() && *cmd != SlashCommand::Persistent {
            return false;
        }

        let text = self.draft.textarea.text();
        let first_line_end = text.find('\n').unwrap_or(text.len());
        let cursor = self.draft.textarea.cursor();
        if cursor > first_line_end || !text.starts_with('/') || !text.is_char_boundary(cursor) {
            return false;
        }

        let command_token_end = text[1..first_line_end]
            .find(char::is_whitespace)
            .map(|idx| 1 + idx)
            .unwrap_or(first_line_end);
        let typed_command_name = &text[1..command_token_end];
        let rest_after_token_is_empty = text[command_token_end..].trim().is_empty();
        if rest_after_token_is_empty && (cursor <= 1 || cursor >= command_token_end) {
            return false;
        }
        let replace_end = if cursor <= 1
            || self.persistent_command_name_len(*cmd).is_some()
            || (typed_command_name == cmd.command() && rest_after_token_is_empty)
        {
            command_token_end
        } else {
            cursor
        };
        let tail = &text[replace_end..];
        let tail_starts_with_whitespace = tail.chars().next().is_some_and(char::is_whitespace);
        let selected_command_text = format!("/{}", cmd.command());
        let replacement = if tail_starts_with_whitespace {
            selected_command_text
        } else {
            format!("{selected_command_text} ")
        };

        let ranges_to_unmark = self
            .draft
            .textarea
            .text_elements()
            .into_iter()
            .filter_map(|element| {
                let range = element.byte_range.start..element.byte_range.end;
                (range.start < replace_end && replace_end < range.end).then_some(range)
            })
            .collect::<Vec<_>>();
        for range in ranges_to_unmark {
            self.draft.textarea.remove_element_range(range);
        }
        self.draft
            .textarea
            .replace_range(0..replace_end, &replacement);
        self.draft.is_bash_mode = false;
        self.draft
            .textarea
            .set_cursor(self.draft.textarea.text().len());
        true
    }

    /// Keep slash command elements aligned with the current first line.
    pub(super) fn sync_slash_command_elements(&mut self) {
        if !self.slash_commands_enabled() {
            return;
        }
        let text = self.draft.textarea.text();
        let first_line_end = text.find('\n').unwrap_or(text.len());
        let first_line = &text[..first_line_end];
        let cursor = self.draft.textarea.cursor();
        let desired_range = self.slash_input().command_element_range(first_line, cursor);
        // Slash commands are only valid at byte 0 of the first line.
        // Any slash-shaped element not matching the current desired prefix is stale.
        let mut has_desired = false;
        let mut stale_ranges = Vec::new();
        for elem in self.draft.textarea.text_elements() {
            let Some(payload) = elem.placeholder(text) else {
                continue;
            };
            if payload.strip_prefix('/').is_none() {
                continue;
            }
            let range = elem.byte_range.start..elem.byte_range.end;
            if desired_range.as_ref() == Some(&range) {
                has_desired = true;
            } else {
                stale_ranges.push(range);
            }
        }

        for range in stale_ranges {
            self.draft.textarea.remove_element_range(range);
        }

        if let Some(range) = desired_range
            && !has_desired
        {
            self.draft.textarea.add_element_range(range);
        }
    }
}

pub(super) fn selected_command_dispatches_immediately_on_tab(command: &CommandItem) -> bool {
    matches!(command, CommandItem::Builtin(SlashCommand::Skills))
}

pub(super) fn selected_command_completion(
    first_line: &str,
    command: &CommandItem,
) -> Option<String> {
    let selected_command_text = format!("/{}", command.command());
    let exact_with_arguments = first_line == selected_command_text
        && matches!(command, CommandItem::Builtin(cmd) if !super::slash_argument::choices(*cmd).is_empty());
    (exact_with_arguments || !first_line.trim_start().starts_with(&selected_command_text))
        .then(|| format!("{selected_command_text} "))
}

pub(super) fn prepared_args(prepared_text: &str) -> Option<(&str, usize)> {
    let (_, prepared_rest, prepared_rest_offset) = parse_slash_name(prepared_text)?;
    Some((prepared_rest, prepared_rest_offset))
}

pub(super) fn command_popup_filter_text(first_line: &str, cursor: usize) -> Option<String> {
    let (name, _rest) = command_under_cursor(first_line, cursor)?;
    Some(format!("/{name}"))
}

/// If the cursor is currently within a slash command on the first line,
/// extract the command fragment before the cursor and the rest of the line after it.
pub(super) fn command_under_cursor(first_line: &str, cursor: usize) -> Option<(&str, &str)> {
    if !first_line.starts_with('/') {
        return None;
    }
    if cursor > first_line.len() || !first_line.is_char_boundary(cursor) {
        return None;
    }

    let name_start = 1usize;
    let name_end = first_line[name_start..]
        .find(char::is_whitespace)
        .map(|idx| name_start + idx)
        .unwrap_or_else(|| first_line.len());

    let cursor = if cursor <= name_start {
        name_end
    } else {
        cursor
    };
    if cursor > name_end {
        return None;
    }

    let name = &first_line[name_start..cursor];
    let rest = &first_line[cursor..];

    Some((name, rest))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_event::AppEvent;
    use crate::bottom_pane::AppEventSender;
    use pretty_assertions::assert_eq;
    use tokio::sync::mpsc::unbounded_channel;

    fn test_composer() -> ChatComposer {
        let (tx, _rx) = unbounded_channel::<AppEvent>();
        ChatComposer::new(
            /*has_input_focus*/ true,
            AppEventSender::new(tx),
            /*enhanced_keys_supported*/ false,
            "Ask Codex to do anything".to_string(),
            /*disable_paste_burst*/ false,
        )
    }

    fn press(composer: &mut ChatComposer, code: KeyCode) -> InputResult {
        composer
            .handle_key_event(KeyEvent::new(code, KeyModifiers::NONE))
            .0
    }

    fn composer_with_text_at_cursor(text: &str, cursor: usize) -> ChatComposer {
        let mut composer = test_composer();
        composer.draft.textarea.set_text_clearing_elements(text);
        composer.draft.textarea.set_cursor(cursor);
        composer.sync_popups();
        composer
    }

    fn composer_with_draft_tail(prefix: &str, draft: &str) -> ChatComposer {
        composer_with_text_at_cursor(&format!("{prefix}{draft}"), prefix.len())
    }

    #[test]
    fn shutdown_prefix_requires_completion_before_submission() {
        let mut composer = composer_with_text_at_cursor("/q", "/q".len());
        assert_eq!(press(&mut composer, KeyCode::Enter), InputResult::None);
        assert_eq!(composer.current_text(), "/q");

        assert_eq!(press(&mut composer, KeyCode::Tab), InputResult::None);
        insta::assert_snapshot!(format!("{:?}", composer.current_text()), @r#""/quit ""#);
        assert_eq!(
            press(&mut composer, KeyCode::Tab),
            InputResult::Command(SlashCommand::Quit)
        );
    }

    #[test]
    fn second_tab_queues_completed_shutdown_command_while_running() {
        let mut composer = composer_with_text_at_cursor("/q", "/q".len());
        composer.set_task_running(/*running*/ true);
        assert_eq!(press(&mut composer, KeyCode::Enter), InputResult::None);
        assert_eq!(composer.current_text(), "/q");
        assert_eq!(press(&mut composer, KeyCode::Tab), InputResult::None);
        assert_eq!(composer.current_text(), "/quit ");

        let result = press(&mut composer, KeyCode::Tab);
        let InputResult::Queued { text, action, .. } = result else {
            panic!("expected /quit to queue, got {result:?}");
        };
        assert_eq!(text, "/quit");
        assert_eq!(action, QueuedInputAction::ParseSlash);
        assert!(composer.current_text().is_empty());
    }

    #[test]
    fn shutdown_completion_consumes_existing_trailing_space() {
        let mut composer = composer_with_draft_tail("/q", " ");
        assert_eq!(press(&mut composer, KeyCode::Tab), InputResult::None);
        assert_eq!(composer.current_text(), "/quit ");
        assert_eq!(composer.draft.textarea.cursor(), "/quit ".len());
        assert_eq!(
            press(&mut composer, KeyCode::Tab),
            InputResult::Command(SlashCommand::Quit)
        );
    }

    #[test]
    fn tab_queues_exact_shutdown_before_trailing_space() {
        let mut composer = composer_with_draft_tail("/quit", " ");
        composer.set_task_running(/*running*/ true);
        let result = press(&mut composer, KeyCode::Tab);
        let InputResult::Queued { text, action, .. } = result else {
            panic!("expected /quit to queue, got {result:?}");
        };
        assert_eq!(text, "/quit");
        assert_eq!(action, QueuedInputAction::ParseSlash);
    }

    #[test]
    fn shutdown_tab_completes_explicit_selection() {
        let mut composer = composer_with_text_at_cursor("/q", "/q".len());
        assert_eq!(press(&mut composer, KeyCode::Down), InputResult::None);
        assert_eq!(press(&mut composer, KeyCode::Tab), InputResult::None);
        assert_eq!(composer.current_text(), "/quit ");
        assert_eq!(
            press(&mut composer, KeyCode::Enter),
            InputResult::Command(SlashCommand::Quit)
        );
    }

    #[test]
    fn shutdown_tab_preserves_text_after_the_cursor() {
        let mut composer = composer_with_draft_tail("/q", " draft\nsecond line");
        assert_eq!(press(&mut composer, KeyCode::Tab), InputResult::None);
        assert_eq!(composer.current_text(), "/quit draft\nsecond line");
        assert_eq!(composer.draft.textarea.cursor(), "/quit".len());
        assert_eq!(press(&mut composer, KeyCode::Enter), InputResult::None);
        assert_eq!(composer.current_text(), "/quit draft\nsecond line");

        let mut composer = composer_with_text_at_cursor("/question", "/q".len());
        assert_eq!(press(&mut composer, KeyCode::Tab), InputResult::None);
        assert_eq!(composer.current_text(), "/question");
    }

    #[test]
    fn unavailable_side_conversation_command_still_opens_popup() {
        let mut composer = test_composer();
        composer.set_side_conversation_active(/*active*/ true);
        composer.draft.textarea.set_text_clearing_elements("/comp");
        composer.draft.textarea.set_cursor(/*pos*/ 5);
        composer.sync_popups();

        assert!(matches!(composer.popups.active, ActivePopup::Command(_)));
    }

    #[test]
    fn side_conversation_tab_completes_available_match_after_unavailable_rows() {
        let mut composer = test_composer();
        composer.set_side_conversation_active(/*active*/ true);
        composer.draft.textarea.set_text_clearing_elements("/a");
        composer.draft.textarea.set_cursor(/*pos*/ 2);
        composer.sync_popups();

        assert_eq!(press(&mut composer, KeyCode::Tab), InputResult::None);
        assert_eq!(composer.draft.textarea.text(), "/archive ");
    }

    #[test]
    fn side_conversation_tab_does_not_queue_unavailable_match_while_task_running() {
        let mut composer = test_composer();
        composer.set_side_conversation_active(/*active*/ true);
        composer.set_task_running(/*running*/ true);
        composer.draft.textarea.set_text_clearing_elements("/comp");
        composer.draft.textarea.set_cursor(/*pos*/ 5);
        composer.sync_popups();

        assert_eq!(press(&mut composer, KeyCode::Tab), InputResult::None);
        assert_eq!(composer.draft.textarea.text(), "/comp");
    }

    #[test]
    fn side_conversation_tab_queues_exact_available_match_while_task_running() {
        let mut composer = test_composer();
        composer.set_side_conversation_active(/*active*/ true);
        composer.set_task_running(/*running*/ true);
        composer
            .draft
            .textarea
            .set_text_clearing_elements("/agents");
        composer.draft.textarea.set_cursor(/*pos*/ 7);
        composer.sync_popups();

        assert_eq!(
            press(&mut composer, KeyCode::Tab),
            InputResult::Queued {
                text: "/agents".to_string(),
                text_elements: Vec::new(),
                action: QueuedInputAction::ParseSlash,
                pending_pastes: Vec::new(),
            }
        );
        assert!(composer.draft.textarea.is_empty());
    }

    #[test]
    fn side_conversation_slash_is_inserted_after_unavailable_match() {
        let mut composer = test_composer();
        composer.set_side_conversation_active(/*active*/ true);
        composer.set_disable_paste_burst(/*disabled*/ true);
        composer.draft.textarea.set_text_clearing_elements("/new");
        composer.draft.textarea.set_cursor(/*pos*/ 4);
        composer.sync_popups();

        assert_eq!(press(&mut composer, KeyCode::Char('/')), InputResult::None);
        assert_eq!(composer.draft.textarea.text(), "/new/");
    }

    #[test]
    fn esc_dismisses_slash_popup_while_idle() {
        let mut composer = composer_with_text_at_cursor("/rev", "/rev".len());
        assert!(composer.popup_active());

        assert_eq!(press(&mut composer, KeyCode::Esc), InputResult::None);

        assert!(!composer.popup_active());
        assert_eq!(composer.draft.textarea.text(), "/rev");
    }

    #[test]
    fn slash_completion_preserves_existing_draft_tail_for_inline_arg_commands() {
        let draft = "view the diff";
        let expected_text = "/review view the diff";

        let mut composer = composer_with_draft_tail("/re", draft);
        assert_eq!(press(&mut composer, KeyCode::Tab), InputResult::None);
        assert_eq!(composer.draft.textarea.text(), expected_text);
        assert_eq!(composer.draft.textarea.cursor(), expected_text.len());

        let mut composer = composer_with_draft_tail("/re", draft);
        assert_eq!(
            press(&mut composer, KeyCode::Enter),
            InputResult::CommandWithArgs(SlashCommand::Review, draft.to_string(), Vec::new())
        );
        assert_eq!(composer.draft.textarea.text(), expected_text);
    }

    #[test]
    fn persistent_menu_selection_dispatches_existing_goal_controls() {
        for (text, cursor) in [("/goal pause", 0), ("/goal pause", 3), ("/GOAL pause", 5)] {
            let mut composer = composer_with_text_at_cursor(text, cursor);
            composer.set_goal_command_enabled(/*enabled*/ true);
            composer.set_persistent_command_description(Some("enable persistent mode"));
            assert_eq!(
                press(&mut composer, KeyCode::Enter),
                InputResult::CommandWithArgs(SlashCommand::Goal, "pause".into(), Vec::new())
            );
        }
    }

    #[test]
    fn persistent_menu_selection_keeps_the_draft_for_the_next_turn() {
        for (text, cursor, command) in [
            ("/pers/clear", 5, SlashCommand::Persistent),
            ("/go /clear", 3, SlashCommand::Goal),
            ("/goal /clear", 3, SlashCommand::Goal),
            ("/GOAL /clear", 3, SlashCommand::Goal),
            ("/persistent /clear", 5, SlashCommand::Persistent),
            ("/PERSISTENT /clear", 5, SlashCommand::Persistent),
            ("/persistent /clear", 0, SlashCommand::Persistent),
        ] {
            let mut composer = composer_with_text_at_cursor(text, cursor);
            composer.set_persistent_command_description(Some("enable persistent mode"));
            assert_eq!(
                press(&mut composer, KeyCode::Enter),
                InputResult::Command(command)
            );
            assert_eq!(composer.current_text(), " /clear");

            let mut composer = composer_with_text_at_cursor(text, cursor);
            composer.set_persistent_command_description(Some("enable persistent mode"));
            assert_eq!(press(&mut composer, KeyCode::Tab), InputResult::None);
            assert_eq!(
                composer.current_text(),
                format!("/{} /clear", command.command())
            );
        }
    }

    #[test]
    fn slash_completion_does_not_preserve_existing_draft_tail_for_other_commands() {
        let mut composer = composer_with_draft_tail(
            "/sta",
            "preserve this draft only for opted-in slash commands",
        );

        assert_eq!(press(&mut composer, KeyCode::Tab), InputResult::None);
        assert_eq!(composer.draft.textarea.text(), "/status ");
        assert_eq!(composer.draft.textarea.cursor(), "/status ".len());
    }

    #[test]
    fn slash_completion_does_not_turn_command_suffix_into_args() {
        let mut composer = composer_with_text_at_cursor("/review", "/re".len());
        assert_eq!(press(&mut composer, KeyCode::Tab), InputResult::None);
        assert_eq!(composer.draft.textarea.text(), "/review ");

        let mut composer = composer_with_text_at_cursor("/review", "/re".len());
        assert_eq!(
            press(&mut composer, KeyCode::Enter),
            InputResult::Command(SlashCommand::Review)
        );
        assert_eq!(composer.draft.textarea.text(), "/review ");
    }
}
