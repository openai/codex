use std::collections::HashMap;
use std::io::IsTerminal;
use std::path::PathBuf;

use codex_app_server_protocol::CommandExecutionStatus;
use codex_app_server_protocol::McpToolCallStatus;
use codex_app_server_protocol::PatchApplyStatus;
use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::ThreadItemPayload;
use codex_app_server_protocol::ThreadTokenUsage;
use codex_app_server_protocol::TurnError;
use codex_app_server_protocol::TurnStatus;
use codex_core::config::Config;
use codex_exec_server::BoundOutput;
use codex_model_provider_info::WireApi;
use codex_protocol::num_format::format_with_separators;
use codex_protocol::protocol::SessionConfiguredEvent;
use codex_utils_cli::sanitize_terminal_text;
use codex_utils_path_uri::PathUri;
use codex_utils_sandbox_summary::summarize_permission_profile;
use owo_colors::OwoColorize;
use owo_colors::Style;

use crate::event_processor::CodexStatus;
use crate::event_processor::EventProcessor;

pub(crate) struct EventProcessorWithHumanOutput {
    output: crate::event_processor::ExecOutput,
    bold: Style,
    cyan: Style,
    dimmed: Style,
    green: Style,
    italic: Style,
    magenta: Style,
    red: Style,
    yellow: Style,
    show_agent_reasoning: bool,
    show_raw_agent_reasoning: bool,
    last_message_path: Option<PathBuf>,
    final_message: Option<String>,
    final_message_rendered: bool,
    emit_final_message_on_shutdown: bool,
    last_total_token_usage: Option<ThreadTokenUsage>,
    last_turn_diff: String,
    running_mcp_calls: HashMap<String, (String, String)>,
}

impl EventProcessorWithHumanOutput {
    pub(crate) fn create_with_ansi(
        with_ansi: bool,
        config: Option<&Config>,
        last_message_path: Option<PathBuf>,
    ) -> Self {
        let style = |styled: Style, plain: Style| if with_ansi { styled } else { plain };
        Self {
            output: Default::default(),
            bold: style(Style::new().bold(), Style::new()),
            cyan: style(Style::new().cyan(), Style::new()),
            dimmed: style(Style::new().dimmed(), Style::new()),
            green: style(Style::new().green(), Style::new()),
            italic: style(Style::new().italic(), Style::new()),
            magenta: style(Style::new().magenta(), Style::new()),
            red: style(Style::new().red(), Style::new()),
            yellow: style(Style::new().yellow(), Style::new()),
            show_agent_reasoning: config.is_none_or(|config| !config.hide_agent_reasoning),
            show_raw_agent_reasoning: config.is_some_and(|config| config.show_raw_agent_reasoning),
            last_message_path,
            final_message: None,
            final_message_rendered: false,
            emit_final_message_on_shutdown: false,
            last_total_token_usage: None,
            last_turn_diff: String::new(),
            running_mcp_calls: HashMap::new(),
        }
    }

    fn render_turn_error(&mut self, error: &TurnError) {
        self.output.stderr(format_args!(
            "{} {}",
            "ERROR:".style(self.red).style(self.bold),
            sanitize_terminal_text(error.message.as_str().into())
        ));
    }

    fn render_item_started(&mut self, item: &ThreadItemPayload) {
        match item {
            ThreadItemPayload::CommandExecution { command, cwd, .. } => {
                self.output.stderr(format_args!(
                    "{}\n{} in {cwd}",
                    "exec".style(self.italic).style(self.magenta),
                    command.style(self.bold),
                ));
            }
            ThreadItemPayload::McpToolCall {
                id, server, tool, ..
            } => {
                let label = format!("{server}/{tool}");
                self.output.stderr(format_args!(
                    "{} {} {}",
                    "mcp:".style(self.bold),
                    label.style(self.cyan),
                    "started".style(self.dimmed)
                ));
                self.running_mcp_calls
                    .insert(id.clone(), (label, String::new()));
            }
            ThreadItemPayload::WebSearch(item) => {
                self.output.stderr(format_args!(
                    "{} {}",
                    "web search:".style(self.bold),
                    item.query
                ));
            }
            ThreadItemPayload::FileChange { .. } => {
                self.output
                    .stderr(format_args!("{}", "apply patch".style(self.bold)));
            }
            ThreadItemPayload::CollabAgentToolCall { tool, .. } => {
                self.output
                    .stderr(format_args!("{} {:?}", "collab:".style(self.bold), tool));
            }
            _ => {}
        }
    }

    fn render_agent_message(&mut self, text: &str) {
        self.output.stderr(format_args!(
            "{}\n{}",
            "codex".style(self.italic).style(self.magenta),
            text
        ));
    }

    fn render_item_completed(&mut self, item: ThreadItemPayload) {
        match item {
            ThreadItemPayload::AgentMessage { text, .. } => {
                self.render_agent_message(&text);
                self.final_message = Some(text);
                self.final_message_rendered = true;
            }
            ThreadItemPayload::Reasoning {
                summary, content, ..
            } => {
                if self.show_agent_reasoning
                    && let Some(text) =
                        reasoning_text(&summary, &content, self.show_raw_agent_reasoning)
                    && !text.trim().is_empty()
                {
                    self.output
                        .stderr(format_args!("{}", text.style(self.dimmed)));
                }
            }
            ThreadItemPayload::CommandExecution {
                command: _,
                aggregated_output,
                exit_code,
                status,
                duration_ms,
                ..
            } => {
                let duration_suffix = duration_ms
                    .map(|duration_ms| format!(" in {duration_ms}ms"))
                    .unwrap_or_default();
                match status {
                    CommandExecutionStatus::Completed => {
                        self.output.stderr(format_args!(
                            "{}",
                            format!(" succeeded{duration_suffix}:").style(self.green)
                        ));
                    }
                    CommandExecutionStatus::Failed => {
                        let exit_code = exit_code.unwrap_or(1);
                        self.output.stderr(format_args!(
                            "{}",
                            format!(" exited {exit_code}{duration_suffix}:").style(self.red)
                        ));
                    }
                    CommandExecutionStatus::Declined => {
                        self.output.stderr(format_args!(
                            "{}",
                            format!(" declined{duration_suffix}:").style(self.yellow)
                        ));
                    }
                    CommandExecutionStatus::InProgress => {
                        self.output.stderr(format_args!(
                            "{}",
                            format!(" in progress{duration_suffix}:").style(self.dimmed)
                        ));
                    }
                }
                if let Some(output) = aggregated_output
                    && !output.trim().is_empty()
                {
                    self.output.stderr(format_args!("{output}"));
                }
            }
            ThreadItemPayload::FileChange {
                changes, status, ..
            } => {
                let status_text = match status {
                    PatchApplyStatus::Completed => "completed",
                    PatchApplyStatus::Failed => "failed",
                    PatchApplyStatus::Declined => "declined",
                    PatchApplyStatus::InProgress => "in_progress",
                };
                self.output.stderr(format_args!(
                    "{} {}",
                    "patch:".style(self.bold),
                    status_text
                ));
                for change in changes {
                    let path = change.display_label(/*cwd*/ None);
                    self.output
                        .stderr(format_args!("{}", path.style(self.dimmed)));
                }
            }
            ThreadItemPayload::McpToolCall {
                id,
                server,
                tool,
                status,
                error,
                ..
            } => {
                self.running_mcp_calls.remove(&id);
                let status_text = match status {
                    McpToolCallStatus::Completed => "completed".style(self.green),
                    McpToolCallStatus::Failed => "failed".style(self.red),
                    McpToolCallStatus::InProgress => "in_progress".style(self.dimmed),
                };
                self.output.stderr(format_args!(
                    "{} {} {}",
                    "mcp:".style(self.bold),
                    format!("{server}/{tool}").style(self.cyan),
                    format!("({status_text})").style(self.dimmed)
                ));
                if let Some(error) = error {
                    self.output
                        .stderr(format_args!("{}", error.message.style(self.red)));
                }
            }
            ThreadItemPayload::WebSearch(item) => {
                self.output.stderr(format_args!(
                    "{} {}",
                    "web search:".style(self.bold),
                    item.query
                ));
            }
            ThreadItemPayload::ContextCompaction { .. } => {
                self.output
                    .stderr(format_args!("{}", "context compacted".style(self.dimmed)));
            }
            _ => {}
        }
    }
}

impl EventProcessor for EventProcessorWithHumanOutput {
    fn output(&mut self) -> &mut crate::event_processor::ExecOutput {
        &mut self.output
    }

    fn print_config_summary(
        &mut self,
        config: &Config,
        prompt: &str,
        session_configured_event: &SessionConfiguredEvent,
        workspace_roots: &[PathUri],
    ) {
        const VERSION: &str = env!("CARGO_PKG_VERSION");
        self.output
            .stderr(format_args!("OpenAI Codex v{VERSION}\n--------"));
        for (key, value) in
            config_summary_entries(config, session_configured_event, workspace_roots)
        {
            self.output.stderr(format_args!(
                "{} {}",
                format!("{key}:").style(self.bold),
                value
            ));
        }
        self.output.stderr(format_args!("--------"));
        self.output
            .stderr(format_args!("{}\n{}", "user".style(self.cyan), prompt));
    }

    fn print_thread_started(&mut self, thread_id: &str) {
        self.output.stderr(format_args!("thread id: {thread_id}"));
    }

    fn process_server_notification(&mut self, notification: ServerNotification) -> CodexStatus {
        match notification {
            ServerNotification::ConfigWarning(notification) => {
                let details = notification
                    .details
                    .map(|details| format!(" ({details})"))
                    .unwrap_or_default();
                self.output.stderr(format_args!(
                    "{} {}{}",
                    "warning:".style(self.yellow).style(self.bold),
                    notification.summary,
                    details
                ));
                CodexStatus::Running
            }
            ServerNotification::Warning(notification) => self.process_warning(notification.message),
            ServerNotification::AuthRecoveryStarted(notification) => {
                self.output.stderr(format_args!("{}", notification.message));
                CodexStatus::Running
            }
            ServerNotification::AuthRecoveryCompleted(notification) => {
                self.output
                    .stderr(format_args!("{}", notification.message.style(self.green)));
                CodexStatus::Running
            }
            ServerNotification::Error(notification) => {
                self.render_turn_error(&notification.error);
                CodexStatus::Running
            }
            ServerNotification::DeprecationNotice(notification) => {
                self.output.stderr(format_args!(
                    "{} {}",
                    "deprecated:".style(self.yellow).style(self.bold),
                    notification.summary
                ));
                if let Some(details) = notification.details {
                    self.output
                        .stderr(format_args!("{}", details.style(self.dimmed)));
                }
                CodexStatus::Running
            }
            ServerNotification::HookStarted(notification) => {
                self.output.stderr(format_args!(
                    "{} {}",
                    "hook:".style(self.bold),
                    format!("{:?}", notification.run.event_name).style(self.dimmed)
                ));
                CodexStatus::Running
            }
            ServerNotification::HookCompleted(notification) => {
                self.output.stderr(format_args!(
                    "{} {} {:?}",
                    "hook:".style(self.bold),
                    format!("{:?}", notification.run.event_name).style(self.dimmed),
                    notification.run.status
                ));
                CodexStatus::Running
            }
            ServerNotification::ItemStarted(notification) => {
                self.render_item_started(&notification.item.payload);
                CodexStatus::Running
            }
            ServerNotification::McpToolCallProgress(progress) => {
                let message =
                    sanitize_terminal_text(progress.message.into()).replace(['\n', '\t'], " ");
                if let Some((label, last_message)) =
                    self.running_mcp_calls.get_mut(&progress.item_id)
                    && !message.trim().is_empty()
                    && *last_message != message
                {
                    *last_message = message;
                    self.output.stderr(format_args!(
                        "{} {} {}",
                        "mcp:".style(self.bold),
                        label.style(self.cyan),
                        last_message.style(self.dimmed)
                    ));
                }
                CodexStatus::Running
            }
            ServerNotification::ItemCompleted(notification) => {
                self.render_item_completed(notification.item.payload);
                CodexStatus::Running
            }
            ServerNotification::ModelRerouted(notification) => {
                self.output.stderr(format_args!(
                    "{} {} -> {}",
                    "model rerouted:".style(self.yellow).style(self.bold),
                    notification.from_model,
                    notification.to_model
                ));
                CodexStatus::Running
            }
            ServerNotification::ModelVerification(_) => CodexStatus::Running,
            ServerNotification::ThreadTokenUsageUpdated(notification) => {
                self.last_total_token_usage = Some(notification.token_usage);
                CodexStatus::Running
            }
            ServerNotification::TurnCompleted(notification) => match notification.turn.status {
                TurnStatus::Completed => {
                    let rendered_message = self
                        .final_message_rendered
                        .then(|| self.final_message.clone())
                        .flatten();
                    if let Some(final_message) =
                        final_message_from_turn_items(notification.turn.items.as_slice())
                    {
                        self.final_message_rendered =
                            rendered_message.as_deref() == Some(final_message.as_str());
                        self.final_message = Some(final_message);
                    }
                    self.emit_final_message_on_shutdown = true;
                    CodexStatus::InitiateShutdown
                }
                TurnStatus::Failed => {
                    self.final_message = None;
                    self.final_message_rendered = false;
                    self.emit_final_message_on_shutdown = false;
                    if let Some(error) = notification.turn.error {
                        self.render_turn_error(&error);
                    }
                    CodexStatus::InitiateShutdown
                }
                TurnStatus::Interrupted => {
                    self.final_message = None;
                    self.final_message_rendered = false;
                    self.emit_final_message_on_shutdown = false;
                    self.output
                        .stderr(format_args!("{}", "turn interrupted".style(self.dimmed)));
                    CodexStatus::InitiateShutdown
                }
                TurnStatus::InProgress => CodexStatus::Running,
            },
            ServerNotification::TurnDiffUpdated(notification) => {
                if notification.diff != self.last_turn_diff && !notification.diff.trim().is_empty()
                {
                    self.output.stderr(format_args!("{}", notification.diff));
                }
                // Remember empty updates too, so a restored diff is rendered again.
                self.last_turn_diff = notification.diff;
                CodexStatus::Running
            }
            ServerNotification::TurnPlanUpdated(notification) => {
                if let Some(explanation) = notification.explanation {
                    self.output
                        .stderr(format_args!("{}", explanation.style(self.italic)));
                }
                for step in notification.plan {
                    match step.status {
                        codex_app_server_protocol::TurnPlanStepStatus::Completed => {
                            self.output.stderr(format_args!(
                                "  {} {}",
                                "✓".style(self.green),
                                step.step
                            ));
                        }
                        codex_app_server_protocol::TurnPlanStepStatus::InProgress => {
                            self.output.stderr(format_args!(
                                "  {} {}",
                                "→".style(self.cyan),
                                step.step
                            ));
                        }
                        codex_app_server_protocol::TurnPlanStepStatus::Pending => {
                            self.output.stderr(format_args!(
                                "  {} {}",
                                "•".style(self.dimmed),
                                step.step.style(self.dimmed)
                            ));
                        }
                    }
                }
                CodexStatus::Running
            }
            ServerNotification::TurnStarted(_) => {
                // A continuation skips shutdown, where recovered messages normally print.
                if let Some(message) = self.final_message.take()
                    && !self.final_message_rendered
                {
                    self.render_agent_message(&message);
                }
                self.final_message_rendered = false;
                self.running_mcp_calls.clear();
                self.last_turn_diff.clear();
                CodexStatus::Running
            }
            _ => CodexStatus::Running,
        }
    }

    fn process_warning(&mut self, message: String) -> CodexStatus {
        self.output.stderr(format_args!(
            "{} {message}",
            "warning:".style(self.yellow).style(self.bold)
        ));
        CodexStatus::Running
    }

    fn print_final_output(&mut self, output: Option<BoundOutput>) -> anyhow::Result<()> {
        let print_to_stdout = should_print_final_message_to_stdout(
            self.emit_final_message_on_shutdown
                .then_some(self.final_message.as_deref())
                .flatten(),
            std::io::stdout().is_terminal(),
            std::io::stderr().is_terminal(),
        );
        let output_result = if self.emit_final_message_on_shutdown
            && let (Some(path), Some(file)) = (self.last_message_path.as_deref(), output)
            && !(print_to_stdout && file.is_stdout())
        {
            self.output
                .handle_last_message(self.final_message.as_deref(), path, file)
        } else {
            Ok(())
        };

        if let Some(usage) = &self.last_total_token_usage {
            self.output.stderr(format_args!(
                "{}\n{}",
                "tokens used".style(self.dimmed),
                format_with_separators(blended_total(usage))
            ));
        }

        if print_to_stdout && let Some(message) = self.final_message.as_deref() {
            self.output.stdout(message.to_owned());
        } else if should_print_final_message_to_tty(
            self.emit_final_message_on_shutdown
                .then_some(self.final_message.as_deref())
                .flatten(),
            self.final_message_rendered,
            std::io::stdout().is_terminal(),
            std::io::stderr().is_terminal(),
        ) && let Some(message) = self.final_message.as_deref()
        {
            self.output.stderr(format_args!(
                "{}\n{}",
                "codex".style(self.italic).style(self.magenta),
                message
            ));
        }
        output_result
    }
}

fn config_summary_entries(
    config: &Config,
    session_configured_event: &SessionConfiguredEvent,
    workspace_roots: &[PathUri],
) -> Vec<(&'static str, String)> {
    let mut entries = vec![
        (
            "workdir",
            session_configured_event.cwd.display().to_string(),
        ),
        ("model", session_configured_event.model.clone()),
        (
            "provider",
            session_configured_event.model_provider_id.clone(),
        ),
        (
            "approval",
            session_configured_event.approval_policy.to_string(),
        ),
        (
            "sandbox",
            summarize_permission_profile(
                &session_configured_event.permission_profile,
                &PathUri::from_abs_path(&session_configured_event.cwd),
                workspace_roots,
            ),
        ),
    ];
    if config.model_provider.wire_api == WireApi::Responses {
        entries.push((
            "reasoning effort",
            session_configured_event
                .reasoning_effort
                .as_ref()
                .map(std::string::ToString::to_string)
                .unwrap_or_else(|| "none".to_string()),
        ));
        entries.push((
            "reasoning summaries",
            config
                .model_reasoning_summary
                .map(|summary| summary.to_string())
                .unwrap_or_else(|| "none".to_string()),
        ));
    }
    entries.push((
        "session id",
        session_configured_event.session_id.to_string(),
    ));
    entries
}

fn reasoning_text(
    summary: &[String],
    content: &[String],
    show_raw_agent_reasoning: bool,
) -> Option<String> {
    let entries = if show_raw_agent_reasoning && !content.is_empty() {
        content
    } else {
        summary
    };
    if entries.is_empty() {
        None
    } else {
        Some(entries.join("\n"))
    }
}

fn final_message_from_turn_items(
    items: &[impl std::borrow::Borrow<ThreadItemPayload>],
) -> Option<String> {
    items
        .iter()
        .rev()
        .find_map(|item| match item.borrow() {
            ThreadItemPayload::AgentMessage { text, .. } => Some(text.clone()),
            _ => None,
        })
        .or_else(|| {
            items.iter().rev().find_map(|item| match item.borrow() {
                ThreadItemPayload::Plan { text, .. } => Some(text.clone()),
                _ => None,
            })
        })
}

fn blended_total(usage: &ThreadTokenUsage) -> i64 {
    let cached_input = usage.total.cached_input_tokens.max(0);
    let non_cached_input = (usage.total.input_tokens - cached_input).max(0);
    (non_cached_input + usage.total.output_tokens.max(0)).max(0)
}

fn should_print_final_message_to_stdout(
    final_message: Option<&str>,
    stdout_is_terminal: bool,
    stderr_is_terminal: bool,
) -> bool {
    final_message.is_some() && !(stdout_is_terminal && stderr_is_terminal)
}

fn should_print_final_message_to_tty(
    final_message: Option<&str>,
    final_message_rendered: bool,
    stdout_is_terminal: bool,
    stderr_is_terminal: bool,
) -> bool {
    final_message.is_some() && !final_message_rendered && stdout_is_terminal && stderr_is_terminal
}

#[cfg(test)]
#[path = "event_processor_with_human_output_tests.rs"]
mod tests;
