//! Completion of positional arguments and named settings for enabled slash commands.
//! Static positional suggestions stay on the first line. Named settings can span multiple lines.
//! Named values complete after either `--name=` or `--name ` when choices are known.
//! Tab revalidates and inserts the selection; the configured submit shortcut submits the literal
//! draft through ordinary routing. Mentions take priority. Suggestions retain restricted routing
//! across redraws and check completed invocations against parent-owned policy; unavailable-thread
//! recovery keeps its exemption from that policy.
//! Syntax determines the server-name target. An inventory response only updates its rows.

use std::ops::Range;

use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyModifiers;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::widgets::WidgetRef;

use super::ActivePopup;
use super::ChatComposer;
use super::InputResult;
use super::RestrictedInputMode;
use super::parent_owned_command_is_allowed;
use super::parse_slash_name;
use crate::bottom_pane::picker_style::selection_style;
use crate::bottom_pane::popup_consts::MAX_POPUP_ROWS;
use crate::bottom_pane::scroll_state::ScrollState;
use crate::bottom_pane::selection_popup_common::GenericDisplayRow;
use crate::bottom_pane::selection_popup_common::measure_rows_height;
use crate::bottom_pane::selection_popup_common::render_rows;
use crate::bottom_pane::slash_commands::SlashCommandItem;
use crate::bottom_pane::slash_commands::builtins_for_input;
use crate::key_hint::KeyBindingListExt;
use crate::slash_command::SlashCommand;

mod mcp;
mod named;

pub(super) fn choices(command: SlashCommand) -> &'static [&'static str] {
    match command {
        SlashCommand::Raw => &["on", "off"],
        SlashCommand::Ide => &["on", "off", "status"],
        SlashCommand::Usage if !crate::analytics::member_usage_hidden() => {
            &["daily", "weekly", "cumulative"]
        }
        SlashCommand::Voice => &["settings", "mute", "stop"],
        SlashCommand::Keymap => &["debug"],
        SlashCommand::Goal => crate::bottom_pane::slash_commands::GOAL_CONTROLS,
        SlashCommand::Mcp => &["verbose", "login"],
        SlashCommand::Pets => &["off"],
        _ => &[],
    }
}

#[derive(PartialEq)]
enum Source {
    Values(Vec<String>),
    McpServers(Option<String>),
    Blocked(&'static str),
}

enum ServerNames {
    Loading(uuid::Uuid),
    Ready(Vec<String>),
    Unavailable,
}

#[derive(PartialEq)]
struct Target {
    range: Range<usize>,
    prefix: String,
    identity: String,
    source: Source,
}

pub(super) struct ArgumentPopup {
    target: Target,
    servers: Option<ServerNames>,
    matches: Vec<String>,
    state: ScrollState,
}

impl ArgumentPopup {
    fn matches(target: &Target, servers: Option<&ServerNames>) -> Vec<String> {
        let choices = match (&target.source, servers) {
            (Source::Values(choices), _) | (_, Some(ServerNames::Ready(choices))) => choices,
            _ => return Vec::new(),
        };
        let prefix = target.prefix.to_ascii_lowercase();
        choices
            .iter()
            .filter(|value| value.to_ascii_lowercase().starts_with(&prefix))
            .cloned()
            .collect()
    }

    fn new(target: Target, servers: Option<ServerNames>) -> Option<Self> {
        let matches = Self::matches(&target, servers.as_ref());
        if matches.is_empty() && matches!(target.source, Source::Values(_)) {
            return None;
        }
        let mut state = ScrollState::new();
        state.clamp_selection(matches.len());
        Some(Self {
            target,
            servers,
            matches,
            state,
        })
    }

    fn rows(&self) -> Vec<GenericDisplayRow> {
        self.matches
            .iter()
            .enumerate()
            .map(|(index, value)| GenericDisplayRow {
                name: value.clone(),
                name_prefix_spans: vec![if self.state.selected_idx == Some(index) {
                    "› ".into()
                } else {
                    "  ".into()
                }],
                selection_style: Some(selection_style()),
                match_indices: Some((0..self.target.prefix.chars().count()).collect()),
                ..Default::default()
            })
            .collect()
    }

    pub(super) fn calculate_required_height(&self, width: u16) -> u16 {
        measure_rows_height(&self.rows(), &self.state, MAX_POPUP_ROWS, width)
    }
}

impl WidgetRef for ArgumentPopup {
    fn render_ref(&self, area: Rect, buf: &mut Buffer) {
        render_rows(
            area,
            buf,
            &self.rows(),
            &self.state,
            MAX_POPUP_ROWS,
            match (&self.target.source, &self.servers) {
                (Source::Blocked(reason), _) => reason,
                (_, Some(ServerNames::Loading(_))) => "Loading MCP servers…",
                (_, Some(ServerNames::Unavailable)) => "MCP servers unavailable",
                (_, Some(ServerNames::Ready(names))) if names.is_empty() => "No MCP servers",
                _ => "No matches",
            },
        );
    }
}

impl ChatComposer {
    pub(crate) fn on_mcp_server_names(&mut self, id: uuid::Uuid, names: Option<Vec<String>>) {
        if let ActivePopup::Argument(popup) = &mut self.popups.active
            && matches!(popup.servers, Some(ServerNames::Loading(pending)) if pending == id)
        {
            popup.servers = Some(names.map_or(ServerNames::Unavailable, ServerNames::Ready));
            popup.matches = ArgumentPopup::matches(&popup.target, popup.servers.as_ref());
            popup.state.clamp_selection(popup.matches.len());
        }
    }

    pub(crate) fn invalidate_mcp_server_names(&mut self) {
        if matches!(&self.popups.active, ActivePopup::Argument(popup) if popup.servers.is_some()) {
            self.popups.active = ActivePopup::None;
            self.sync_popups();
        }
    }

    fn slash_argument_target(&self) -> Option<Target> {
        let text = self.draft.textarea.text();
        let cursor = self.draft.textarea.cursor();
        if !text.is_char_boundary(cursor) {
            return None;
        }
        let first_line = text.split('\n').next()?;
        let on_first_line = cursor <= first_line.len();
        let queued = (self.is_task_running || self.queue_submissions)
            && !text.starts_with('/')
            && self.slash_input().should_parse_on_dequeue(text);
        let line = if on_first_line { first_line } else { text };
        let input = if queued { line.trim_start() } else { line };
        let (name, args, offset) = parse_slash_name(input)?;
        let start = line.len() - input.len() + offset;
        if cursor <= 1 + name.len() || cursor < start {
            return None;
        }
        let SlashCommandItem::Builtin(command) = self.slash_input().command(name)? else {
            return None;
        };
        if command == SlashCommand::Goal && !self.goal_command_enabled {
            return None;
        }
        if !builtins_for_input(self.builtin_command_flags())
            .iter()
            .any(|(_, visible)| *visible == command)
        {
            return None;
        }
        if command == SlashCommand::Mcp
            && !self.blocks_direct_input
            && self.popups.restricted_input_mode.is_none()
            && let Some(target) = self.mcp_server_target(start, cursor)
        {
            return Some(target);
        }
        if queued {
            return None;
        }
        let end = start + args.find(char::is_whitespace).unwrap_or(args.len());
        let (range, mut choices) = if on_first_line && cursor <= end && !choices(command).is_empty()
        {
            (
                start..end,
                choices(command)
                    .iter()
                    .map(|value| (*value).to_owned())
                    .collect(),
            )
        } else {
            named::target(text, cursor, start, command, &self.model_speeds)?
        };
        if self
            .draft
            .textarea
            .text_element_ranges()
            .any(|r| r.start < range.end && r.end > range.start)
        {
            return None;
        }
        match self.popups.restricted_input_mode {
            Some(
                RestrictedInputMode::Disconnected
                | RestrictedInputMode::DraftHandoff
                | RestrictedInputMode::CloudHandoff,
            ) => {
                return None;
            }
            Some(RestrictedInputMode::UnavailableThread)
                if !command.available_when_thread_unavailable()
                    || text.trim().lines().count() != 1 =>
            {
                return None;
            }
            Some(RestrictedInputMode::UnavailableThread) | None => {}
        }
        choices.retain(|value| {
            // Restricted recovery dispatch intentionally bypasses parent-owned input policy.
            if !self.blocks_direct_input
                || self.popups.restricted_input_mode == Some(RestrictedInputMode::UnavailableThread)
            {
                return true;
            }
            let Ok(value) = shlex::try_quote(value) else {
                return false;
            };
            let mut completed = text.to_owned();
            completed.replace_range(range.clone(), &value);
            parse_slash_name(&completed)
                .is_some_and(|(_, args, _)| parent_owned_command_is_allowed(command, args))
        });
        if choices.is_empty() {
            return None;
        }
        Some(Target {
            prefix: text[range.start..cursor].to_owned(),
            identity: format!("{}:{text}", range.start),
            range,
            source: Source::Values(choices),
        })
    }

    pub(super) fn sync_slash_argument_popup(&mut self, allow: bool) -> bool {
        let target = allow.then(|| self.slash_argument_target()).flatten();
        if self
            .popups
            .dismissed_argument_token
            .as_ref()
            .is_some_and(|identity| target.as_ref().is_some_and(|t| &t.identity == identity))
        {
            return false;
        }
        self.popups.dismissed_argument_token = None;
        if let Some(target) = target {
            let mut servers = None;
            if let ActivePopup::Argument(popup) = &mut self.popups.active {
                if popup.target == target {
                    return true;
                }
                if popup.target.source == target.source {
                    servers = popup.servers.take();
                }
            }
            if let Source::McpServers(environment_id) = &target.source
                && servers.is_none()
            {
                let request_id = uuid::Uuid::new_v4();
                self.app_event_tx
                    .send(crate::app_event::AppEvent::FetchMcpServerNames {
                        request_id,
                        environment_id: environment_id.clone(),
                    });
                servers = Some(ServerNames::Loading(request_id));
            }
            if let Some(popup) = ArgumentPopup::new(target, servers) {
                self.popups.active = ActivePopup::Argument(popup);
                return true;
            }
        }
        if matches!(self.popups.active, ActivePopup::Argument(_)) {
            self.popups.active = ActivePopup::None;
        }
        false
    }

    pub(super) fn handle_slash_argument_key(&mut self, key: KeyEvent) -> (InputResult, bool) {
        if self.keymap.composer.submit.is_pressed(key) {
            return self.handle_key_event_without_popup(key);
        }
        let current = (key.code == KeyCode::Tab)
            .then(|| self.slash_argument_target())
            .flatten();
        let ActivePopup::Argument(popup) = &mut self.popups.active else {
            unreachable!()
        };
        match (key.code, key.modifiers) {
            (KeyCode::Up, _) | (KeyCode::Char('p'), KeyModifiers::CONTROL) => {
                popup.state.move_up_wrap(popup.matches.len());
                popup
                    .state
                    .ensure_visible(popup.matches.len(), MAX_POPUP_ROWS.min(popup.matches.len()));
            }
            (KeyCode::Down, _) | (KeyCode::Char('n'), KeyModifiers::CONTROL) => {
                popup.state.move_down_wrap(popup.matches.len());
                popup
                    .state
                    .ensure_visible(popup.matches.len(), MAX_POPUP_ROWS.min(popup.matches.len()));
            }
            (KeyCode::Tab, _) => {
                if let Some(value) = popup
                    .state
                    .selected_idx
                    .and_then(|i| popup.matches.get(i))
                    .cloned()
                {
                    let range = popup.target.range.clone();
                    // Name-only login uses the literal tail. With --environment
                    // the dispatcher shell-parses both the name and the setting.
                    let value = if popup.target.source == Source::McpServers(None) {
                        Ok(value.as_str().into())
                    } else {
                        shlex::try_quote(&value)
                    };
                    if current.as_ref() == Some(&popup.target)
                        && let Ok(value) = value
                    {
                        self.draft.textarea.replace_range(range.clone(), &value);
                        self.draft.textarea.set_cursor(range.start + value.len());
                        self.popups.dismissed_argument_token =
                            self.slash_argument_target().map(|t| t.identity);
                    }
                    self.popups.active = ActivePopup::None;
                }
            }
            (KeyCode::Esc, _) => {
                self.popups.dismissed_argument_token = Some(popup.target.identity.clone());
                self.popups.active = ActivePopup::None;
            }
            _ => return self.handle_key_event_without_popup(key),
        }
        (InputResult::None, true)
    }
}

#[cfg(test)]
#[path = "slash_argument_tests.rs"]
mod tests;
