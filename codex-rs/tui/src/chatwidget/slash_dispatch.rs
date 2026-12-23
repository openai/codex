//! Slash-command dispatch and local-recall handoff for `ChatWidget`.
//!
//! `ChatComposer` parses slash input and stages recognized command text for local
//! Up-arrow recall before returning an input result. This module owns the app-level
//! dispatch step and records the staged entry once the command has been handled, so
//! slash-command recall follows the same submitted-input rule as ordinary text.

use super::*;
use crate::app::WindowsSandboxHost;
use crate::app_event::ManagedWorktreeMode;
use crate::app_event::ThreadGoalSetMode;
use crate::bottom_pane::prompt_args::parse_slash_name;
use crate::bottom_pane::prompt_args::slash_args_elements;
use crate::bottom_pane::slash_commands::BuiltinCommandFlags;
use crate::bottom_pane::slash_commands::ServiceTierCommand;
use crate::bottom_pane::slash_commands::SlashCommandItem;
use crate::bottom_pane::slash_commands::find_slash_command;
use crate::goal_display::GOAL_USAGE;
use crate::goal_files::GoalDraft;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SlashCommandDispatchSource {
    Live,
    Queued,
    QueuedPersistent,
}

struct PreparedSlashCommandArgs {
    args: String,
    text_elements: Vec<TextElement>,
    pending_pastes: Vec<(String, String)>,
    local_images: Vec<LocalImageAttachment>,
    remote_image_urls: Vec<Arc<str>>,
    mention_bindings: Vec<MentionBinding>,
    source: SlashCommandDispatchSource,
}

const SIDE_STARTING_CONTEXT_LABEL: &str = "Side starting...";
const SIDE_SLASH_COMMAND_UNAVAILABLE_HINT: &str =
    "Press Ctrl+C to return to the main thread first.";
const GOAL_USAGE_HINT: &str = "Example: /goal improve benchmark coverage";
const RAW_USAGE: &str = "Usage: /raw [on|off]";
const USAGE_CHATGPT_LOGIN_REQUIRED: &str = "Sign in with ChatGPT to use /usage.";

impl ChatWidget {
    pub(crate) fn show_archive_confirmation(
        &mut self,
        side_thread_id: Option<ThreadId>,
        warning: String,
    ) {
        self.bottom_pane.show_selection_view(SelectionViewParams {
            title: Some("Archive this session?".to_string()),
            view_id: Some(crate::bottom_pane::SESSION_CONFIRMATION_VIEW_ID),
            require_full_confirmation: true,
            subtitle: Some(warning),
            footer_hint: Some(standard_popup_hint_line()),
            items: vec![
                SelectionItem {
                    name: "No, don't archive".to_string(),
                    description: Some("Return to the current session".to_string()),
                    dismiss_on_select: true,
                    ..Default::default()
                },
                SelectionItem {
                    name: "Yes, archive".to_string(),
                    description: Some("Archive this session now".to_string()),
                    on_accept_key: Some(Box::new(move |tx, key| {
                        tx.send(match side_thread_id {
                            Some(thread_id) => AppEvent::ArchiveSideThread { thread_id, key },
                            None => AppEvent::ArchiveCurrentThread,
                        });
                    })),
                    dismiss_on_select: true,
                    ..Default::default()
                },
            ],
            ..SelectionViewParams::confirmation()
        });
        self.request_redraw();
    }

    /// Dispatch a bare slash command and record its staged local-history entry.
    ///
    /// The composer stages history before returning `InputResult::Command`; this wrapper commits
    /// that staged entry after dispatch so slash-command recall follows the same "submitted input"
    /// rule as normal text.
    pub(super) fn handle_slash_command_dispatch(&mut self, cmd: SlashCommand) {
        self.dispatch_command(cmd);
        if cmd == SlashCommand::Goal && !self.persistent_mode_available() {
            self.bottom_pane.drain_pending_submission_state();
        }
        self.bottom_pane.record_pending_slash_command_history();
    }

    pub(super) fn handle_service_tier_command_dispatch(&mut self, command: ServiceTierCommand) {
        if self.active_side_conversation {
            self.add_error_message(format!(
                "'/{}' is unavailable in side conversations. {SIDE_SLASH_COMMAND_UNAVAILABLE_HINT}",
                command.name
            ));
            self.bottom_pane.drain_pending_submission_state();
            self.bottom_pane.record_pending_slash_command_history();
            return;
        }
        self.picker_usage_mut().record_command(&command.name);
        self.toggle_service_tier_from_ui(command);
        self.bottom_pane.record_pending_slash_command_history();
    }

    /// Dispatch an inline slash command and record its staged local-history entry.
    ///
    /// Inline command arguments may later be prepared through the normal submission pipeline, but
    /// local command recall still tracks the original command invocation. Treating this wrapper as
    /// the only input-result entry point avoids double-recording commands with inline args.
    pub(super) fn handle_slash_command_with_args_dispatch(
        &mut self,
        cmd: SlashCommand,
        args: String,
        text_elements: Vec<TextElement>,
    ) {
        self.dispatch_command_with_args(cmd, args, text_elements);
        self.bottom_pane.record_pending_slash_command_history();
    }

    /// Re-anchor the local daemon's sandbox at the session cwd. A profile ID
    /// cannot carry extra runtime roots or permissions from a remote executor.
    pub(super) fn local_workspace_permissions(
        &self,
    ) -> Option<&crate::legacy_core::config::Permissions> {
        if !self.remote_connection.as_ref()?.is_local_daemon {
            return None;
        }
        let matches_workspace = match &self.default_environment_cwd {
            // History and inferred sessions can borrow another thread's settings.
            Some(only) => {
                self.thread_settings_confirmed
                    && !self.read_only_history
                    && only.is_server_local
                    && only.cwd_is_only_root
                    && only.path.to_path_buf() == self.session_cwd().to_path_buf()
            }
            // Before thread creation, the TUI only has the startup workspace.
            None => {
                self.thread_id().is_none()
                    && self.session_workspace_roots() == std::slice::from_ref(self.session_cwd())
            }
        };
        // command/exec can reload a profile by ID, but cannot replay the
        // permission definitions that thread/start received from CLI flags.
        if !matches_workspace
            || self
                .config
                .config_layer_stack
                .layers_high_to_low()
                .any(|layer| {
                    matches!(layer.name, codex_config::ConfigLayerSource::SessionFlags)
                        && ["permissions", "sandbox_workspace_write", "network"]
                            .iter()
                            .any(|key| layer.config.get(*key).is_some())
                })
        {
            return None;
        }
        Some(&self.config.permissions)
    }

    pub(crate) fn diff_permission_profile(&self) -> Option<String> {
        self.local_workspace_permissions()?
            .active_permission_profile()
            .map(|profile| profile.id)
    }

    fn apply_plan_slash_command(&mut self) -> bool {
        if !self.collaboration_modes_enabled() {
            self.add_info_message(
                "Collaboration modes are disabled.".to_string(),
                Some("Enable collaboration modes to use /plan.".to_string()),
            );
            return false;
        }
        if let Some(mask) = collaboration_modes::plan_mask(self.model_catalog.as_ref()) {
            self.set_collaboration_mask_from_user_action(mask);
            true
        } else {
            self.add_info_message(
                "Plan mode unavailable right now.".to_string(),
                /*hint*/ None,
            );
            false
        }
    }

    fn request_side_conversation(
        &mut self,
        parent_thread_id: ThreadId,
        user_message: Option<UserMessage>,
    ) {
        self.set_side_conversation_context_label(Some(SIDE_STARTING_CONTEXT_LABEL.to_string()));
        self.request_redraw();
        self.app_event_tx.send(AppEvent::StartSide {
            parent_thread_id,
            mode: if user_message.is_some() {
                crate::app_event::SideStartMode::New
            } else {
                crate::app_event::SideStartMode::Reuse
            },
            user_message,
        });
    }

    pub(crate) fn sidebar_chooser_available(&self) -> bool {
        !self.review.is_review_mode && !self.is_external_writer_view()
    }

    fn request_empty_side_conversation(&mut self, cmd: SlashCommand) {
        let Some(parent_thread_id) = self.thread_id else {
            let command = cmd.command();
            self.add_error_message(format!(
                "'/{command}' is unavailable before the session starts."
            ));
            return;
        };

        self.request_side_conversation(parent_thread_id, /*user_message*/ None);
    }

    fn emit_raw_output_mode_changed(&self, enabled: bool) {
        self.app_event_tx
            .send(AppEvent::RawOutputModeChanged { enabled });
    }

    fn slash_command_blocked_by_active_task(
        &self,
        cmd: SlashCommand,
        source: SlashCommandDispatchSource,
    ) -> bool {
        if cmd.switches_session() {
            // Only a started turn stays subscribed when navigating away.
            let busy = self.turn_lifecycle.is_running_or_admitted() || self.review.is_review_mode;
            let resumable =
                self.is_agent_turn_running() && self.thread_id.is_some() && !self.config.ephemeral;
            return self.has_pending_submission()
                || self.pending_image_submission.is_some()
                || (busy && !self.read_only_history && !resumable);
        }

        if source == SlashCommandDispatchSource::Live && cmd.queues_during_task() {
            if self.blocks_direct_input || self.turn_lifecycle.is_persistent_turn() {
                return true;
            }
            if cmd == SlashCommand::Review {
                return if self.is_user_turn_pending_or_running() {
                    // Review instructions have no image field. Keep the draft intact.
                    !self.bottom_pane.composer_local_images().is_empty()
                        || !self.bottom_pane.remote_image_urls().is_empty()
                } else {
                    self.input_queue.has_queued_follow_up_messages()
                };
            }
            return false;
        }

        (!cmd.available_during_task()
            && (self.turn_lifecycle.agent_turn_running
                || self.review.is_review_mode
                || (self.bottom_pane.is_task_running()
                    && (self.mcp_startup_status.is_none()
                        || self.input_queue.user_turn_pending_start))))
            || (cmd == SlashCommand::Cd && self.input_queue.user_turn_pending_start)
            || (cmd == SlashCommand::Export && self.input_queue.suppress_queue_autosend)
    }

    pub(crate) fn dispatch_command(&mut self, cmd: SlashCommand) {
        self.dispatch_command_from_source(cmd, SlashCommandDispatchSource::Live);
    }

    fn dispatch_command_from_source(
        &mut self,
        cmd: SlashCommand,
        source: SlashCommandDispatchSource,
    ) {
        if cmd == SlashCommand::Pets && !self.pets_enabled() {
            return;
        }
        if !self.ensure_slash_command_allowed_in_side_conversation(cmd) {
            return;
        }
        if !self.ensure_side_command_allowed_outside_review(cmd) {
            return;
        }
        // The full-screen picker stops polling for approvals. Named resumes skip it.
        if self.slash_command_blocked_by_active_task(cmd, source)
            || (cmd == SlashCommand::Resume && self.is_agent_turn_running())
        {
            let message = format!(
                "'/{}' is disabled while a task is in progress.",
                cmd.command()
            );
            self.add_to_history(history_cell::new_error_event(message));
            // Retain attachments when the composer has deferred consuming the draft.
            if self.bottom_pane.composer_text().is_empty() {
                self.bottom_pane.drain_pending_submission_state();
            }
            self.request_redraw();
            return;
        }

        if source == SlashCommandDispatchSource::Live && cmd.requires_dispatch_validation() {
            self.bottom_pane
                .set_composer_text(String::new(), Vec::new(), Vec::new());
            if cmd.switches_session() || cmd == SlashCommand::Review {
                self.bottom_pane.drain_pending_submission_state();
            }
            if self.composer_is_vim_enabled() {
                self.bottom_pane.enable_vim_in_insert_mode();
            }
            if cmd.queues_during_task() && self.is_user_turn_pending_or_running() {
                let input = format!("/{}", cmd.command()).into();
                self.queue_user_message_with_options(
                    input,
                    QueuedInputAction::ParseSlash,
                    Vec::new(),
                );
                return;
            }
        }
        // Bare /cd delegates to the inline argument dispatcher.
        if cmd != SlashCommand::Cd {
            self.picker_usage_mut().record_command(cmd.command());
        }

        match cmd {
            SlashCommand::Daybreak => {
                if !self.config.features.enabled(Feature::CliDaybreak) {
                    return;
                }
                let (model, _) = self.selected_model_and_effort();
                if self.model_requires_daybreak(&model) {
                    self.add_info_message(
                        format!("{model} requires Daybreak. Use /model to choose a model with Standard access."),
                        /*hint*/ None,
                    );
                    return;
                }
                if !self.daybreak_enabled {
                    if !self.daybreak_account_eligible() {
                        self.add_error_message("Daybreak requires the OpenAI provider with either ChatGPT sign-in or an API key with Daybreak support enabled.".into());
                        return;
                    }
                    if !crate::daybreak::available(self.model_catalog.models()) {
                        if crate::daybreak::availability(self.model_catalog.models()) == Some(false)
                        {
                            self.add_info_message(
                                "Daybreak is not available for this account. Apply at https://openai.com/form/enterprise-trusted-access-for-cyber/. Learn more at https://help.openai.com/en/articles/20001326.".into(),
                                /*hint*/ None,
                            );
                        } else {
                            self.add_error_message("Daybreak availability could not be determined from the connected host's model catalog.".into());
                        }
                        return;
                    }
                }
                let Some(thread_id) = self.thread_id else {
                    self.add_error_message(
                        "Daybreak is unavailable until the thread starts.".into(),
                    );
                    return;
                };
                self.app_event_tx.send(AppEvent::PersistDaybreakSelection {
                    thread_id,
                    enabled: !self.daybreak_enabled,
                });
            }
            SlashCommand::Feedback => {
                self.app_event_tx.send(AppEvent::OpenFeedback);
            }
            SlashCommand::New => {
                self.show_session_checkout_picker(ManagedWorktreeMode::New, /*name*/ None);
            }
            SlashCommand::Archive => {
                if self.active_side_conversation {
                    if let Some(target) = self.thread_id {
                        self.app_event_tx.send(AppEvent::RequestSideArchive(target));
                    }
                    return;
                }
                let warning = if self.bottom_pane.is_task_running() {
                    "This will stop the current turn and archive the session."
                } else {
                    "Are you sure? This will archive the current session"
                };
                self.show_archive_confirmation(/*side_thread_id*/ None, warning.to_string());
            }
            SlashCommand::Logout if !self.is_user_turn_pending_or_running() => {
                self.app_event_tx.send(AppEvent::Logout);
            }
            SlashCommand::Delete | SlashCommand::Logout => {
                let logout = cmd == SlashCommand::Logout;
                let running = self.is_user_turn_pending_or_running();
                let (title, warning, cancel, confirm, description) = if logout {
                    (
                        "Log out of Codex?",
                        "This will exit Codex and may stop the current turn.",
                        "No, stay signed in",
                        "Yes, log out",
                        "Sign out and exit Codex",
                    )
                } else {
                    (
                        "Delete this session?",
                        if running {
                            "Stops the current turn and deletes this session, subagents and saved side chats. Cannot be undone."
                        } else {
                            "Also deletes subagents and saved side chats. Cannot be undone."
                        },
                        "No, keep this session",
                        "Yes, delete and return to command center",
                        "Permanently delete this session now",
                    )
                };
                self.bottom_pane.show_selection_view(SelectionViewParams {
                    title: Some(title.to_string()),
                    subtitle: Some(warning.to_string()),
                    view_id: Some(crate::bottom_pane::SESSION_CONFIRMATION_VIEW_ID),
                    require_full_confirmation: true,
                    footer_hint: Some(standard_popup_hint_line()),
                    items: vec![
                        SelectionItem {
                            name: cancel.to_string(),
                            description: Some("Return to the current session".to_string()),
                            dismiss_on_select: true,
                            ..Default::default()
                        },
                        SelectionItem {
                            name: confirm.to_string(),
                            description: Some(description.to_string()),
                            actions: vec![Box::new(move |tx| {
                                tx.send(if logout {
                                    AppEvent::Logout
                                } else {
                                    AppEvent::DeleteCurrentThread
                                });
                            })],
                            dismiss_on_select: true,
                            ..Default::default()
                        },
                    ],
                    ..SelectionViewParams::confirmation()
                });
                self.input_queue.wait_for_picker = running;
                self.request_redraw();
            }
            SlashCommand::Clear => {
                self.app_event_tx.send(AppEvent::ClearUi { name: None });
            }
            SlashCommand::Resume => {
                self.app_event_tx.send(AppEvent::OpenResumePicker);
            }
            SlashCommand::Fork => {
                self.show_session_checkout_picker(ManagedWorktreeMode::Fork, /*name*/ None);
            }
            SlashCommand::Worktree => {
                self.show_managed_worktree_picker();
            }
            SlashCommand::App => {
                let Some(thread_id) = self.thread_id else {
                    self.add_error_message(
                        "Session is still starting; try /app again in a moment.".to_string(),
                    );
                    return;
                };
                self.app_event_tx
                    .send(AppEvent::OpenDesktopThread { thread_id });
            }
            SlashCommand::Init => {
                const INIT_PROMPT: &str = include_str!("../../assets/prompt_for_init_command.md");
                self.submit_user_message(INIT_PROMPT.to_string().into());
            }
            SlashCommand::Compact => {
                if self.blocks_direct_input {
                    self.add_error_message(PARENT_OWNED_INPUT_MESSAGE.to_string());
                    return;
                }
                self.clear_token_usage();
                if !self.bottom_pane.is_task_running() {
                    self.bottom_pane.set_task_running(/*running*/ true);
                }
                self.bottom_pane.ensure_status_indicator();
                self.set_status(
                    compaction::COMPACTION_HEADER.to_string(),
                    Some(compaction::COMPACTION_DETAILS.to_string()),
                    StatusDetailsCapitalization::Preserve,
                    STATUS_DETAILS_DEFAULT_MAX_LINES,
                );
                self.input_queue.user_turn_pending_start = true;
                self.app_event_tx.compact();
            }
            SlashCommand::Recap => {
                let Some(thread_id) = self.thread_id else {
                    self.add_error_message(
                        "Session is still starting; try /recap again in a moment.".to_string(),
                    );
                    return;
                };
                self.app_event_tx
                    .send(AppEvent::GenerateRecap { thread_id });
            }
            SlashCommand::Review => {
                self.open_review_popup();
                self.input_queue.wait_for_picker = true;
            }
            SlashCommand::Rename => {
                self.session_telemetry
                    .counter("codex.thread.rename", /*inc*/ 1, &[]);
                self.show_rename_prompt();
            }
            SlashCommand::Model => {
                self.open_model_popup();
                self.defer_input_until_settings_applied();
            }
            SlashCommand::Presets => {
                self.open_quick_dial_menu();
            }
            SlashCommand::Plan => {
                self.apply_plan_slash_command();
            }
            SlashCommand::Persistent => self.handle_persistent_command(cmd),
            SlashCommand::Goal
                if source != SlashCommandDispatchSource::Queued
                    && self.persistent_mode_available() =>
            {
                self.handle_persistent_command(cmd);
            }
            SlashCommand::Goal => {
                if !self.config.features.enabled(Feature::Goals) {
                    return;
                }
                if let Some(thread_id) = self.thread_id {
                    self.app_event_tx
                        .send(AppEvent::OpenThreadGoalMenu { thread_id });
                    self.append_message_history_entry("/goal".to_string());
                } else {
                    self.add_info_message(
                        GOAL_USAGE.to_string(),
                        Some(GOAL_USAGE_HINT.to_string()),
                    );
                }
            }
            SlashCommand::Voice => {
                self.app_event_tx.send(AppEvent::VoiceControl {
                    thread_id: self.thread_id(),
                    control: crate::app_event::VoiceControl::Toggle,
                });
            }
            SlashCommand::Side | SlashCommand::Btw => {
                self.request_empty_side_conversation(cmd);
            }
            SlashCommand::Dot => self
                .app_event_tx
                .send(AppEvent::Dot(crate::dot::Event::Open(
                    /*target*/ None,
                    crate::dot::OpenOrigin::Conversation,
                ))),
            SlashCommand::Agents => {
                self.app_event_tx.send(AppEvent::OpenAgentsOverview);
            }
            SlashCommand::MultiAgents => {
                self.app_event_tx.send(AppEvent::OpenAgentPicker);
            }
            SlashCommand::Permissions => {
                // Hold queued prompts while the app checks whether it can open the menu.
                self.set_queue_autosend_suppressed(/*suppressed*/ true);
                self.permission_popup_pending = true;
                self.app_event_tx.send(AppEvent::OpenPermissionsPopup);
            }
            SlashCommand::Vim => {
                self.toggle_vim_mode_and_notify();
            }
            SlashCommand::Keymap => {
                self.open_keymap_picker();
            }
            SlashCommand::ElevateSandbox => {
                #[cfg(target_os = "windows")]
                {
                    if !self.builtin_command_flags().allow_elevate_sandbox {
                        // This command should not be visible/recognized outside degraded mode,
                        // but guard anyway in case something dispatches it directly.
                        return;
                    }

                    let Some(preset) = builtin_approval_presets()
                        .into_iter()
                        .find(|preset| preset.id == "auto")
                    else {
                        // Avoid panicking in interactive UI; treat this as a recoverable
                        // internal error.
                        self.add_error_message(
                            "Internal error: missing the 'auto' approval preset.".to_string(),
                        );
                        return;
                    };

                    if let Err(err) = self
                        .config
                        .permissions
                        .approval_policy
                        .can_set(&preset.approval)
                    {
                        self.add_error_message(err.to_string());
                        return;
                    }

                    self.session_telemetry.counter(
                        "codex.windows_sandbox.setup_elevated_sandbox_command",
                        /*inc*/ 1,
                        &[],
                    );
                    self.app_event_tx
                        .send(AppEvent::BeginWindowsSandboxElevatedSetup {
                            preset,
                            profile_selection: None,
                        });
                }
                #[cfg(not(target_os = "windows"))]
                {
                    let _ = &self.session_telemetry;
                    // Not supported; on non-Windows this command should never be reachable.
                }
            }
            SlashCommand::Experimental => {
                self.open_experimental_popup();
            }
            SlashCommand::AutoReview => {
                self.open_auto_review_denials_popup();
            }
            SlashCommand::Memories => {
                self.open_memories_popup();
            }
            SlashCommand::Quit | SlashCommand::Exit => {
                self.request_quit_without_confirmation();
            }
            SlashCommand::Copy => {
                self.show_copy_picker();
            }
            SlashCommand::Export => {
                self.show_transcript_export_popup();
            }
            SlashCommand::Raw => {
                let enabled = self.toggle_raw_output_mode_and_notify();
                self.emit_raw_output_mode_changed(enabled);
            }
            SlashCommand::Tui => self.show_tui_mode_picker(),
            SlashCommand::Diff => {
                self.app_event_tx.send(AppEvent::OpenDiff {
                    thread_id: self.thread_id(),
                    cwd: self.session_cwd().clone(),
                });
            }
            SlashCommand::Mention => {
                self.insert_str("@");
            }
            SlashCommand::Skills => {
                self.open_skills_menu();
            }
            SlashCommand::Import => {
                self.app_event_tx
                    .send(AppEvent::OpenExternalAgentConfigMigration);
            }
            SlashCommand::Hooks => {
                self.add_hooks_output();
            }
            SlashCommand::Daemon => self.app_event_tx.send(AppEvent::OpenDaemonMenu),
            SlashCommand::Rc => self.app_event_tx.send(AppEvent::RemoteControl(
                crate::app::remote_control::Action::Menu,
            )),
            SlashCommand::Warnings => self.app_event_tx.send(AppEvent::OpenWarnings),
            SlashCommand::Status => {
                let quota_request = self.rate_limit_source().map(|_| uuid::Uuid::new_v4());
                self.show_status(quota_request);
                if let Some(request_id) = quota_request {
                    self.app_event_tx.send(AppEvent::RefreshRateLimits {
                        origin: RateLimitRefreshOrigin::StatusCommand { request_id },
                    });
                }
            }
            SlashCommand::Cd => {
                self.dispatch_command_with_args(SlashCommand::Cd, "~".to_string(), Vec::new());
            }
            SlashCommand::Pwd => {
                self.add_info_message(
                    format!(
                        "Current working directory: {}",
                        self.session_cwd().inferred_native_path_string()
                    ),
                    /*hint*/ None,
                );
            }
            SlashCommand::Usage => {
                if self.ensure_usage_command_available() {
                    self.open_usage_menu();
                }
            }
            SlashCommand::Ide => {
                self.handle_ide_command();
            }
            SlashCommand::DebugConfig => {
                self.add_debug_config_output();
            }
            SlashCommand::Title => {
                self.open_terminal_title_setup();
            }
            SlashCommand::Statusline => {
                self.open_status_line_setup();
            }
            SlashCommand::Config => {
                self.config_panel_reasoning_summary = None;
                self.open_config_panel();
                self.app_event_tx
                    .send(AppEvent::RefreshConfigReasoningSummary);
            }
            SlashCommand::Theme => {
                self.open_theme_picker();
            }
            SlashCommand::Pets => {
                self.open_pets_picker();
            }
            SlashCommand::Ps => {
                self.add_ps_output();
            }
            SlashCommand::Stop => {
                self.clean_background_terminals();
            }
            SlashCommand::MemoryDrop => {
                self.add_app_server_stub_message("Memory maintenance");
            }
            SlashCommand::MemoryUpdate => {
                self.add_app_server_stub_message("Memory maintenance");
            }
            SlashCommand::Mcp => {
                self.add_mcp_output(McpServerStatusDetail::ToolsAndAuthOnly);
            }
            SlashCommand::Apps => {
                self.add_connectors_output();
            }
            SlashCommand::Plugins => {
                if self.thread_params_mode == crate::ThreadParamsMode::Cloud
                    && self.config.features.enabled(Feature::Plugins)
                {
                    self.open_cloud_plugins_popup();
                    self.defer_input_until_settings_applied();
                    self.app_event_tx.send(AppEvent::RefreshPluginMentions);
                } else {
                    self.add_plugins_output();
                }
            }
            SlashCommand::Rollout => {
                if let Some(path) = self.rollout_path() {
                    self.add_info_message(
                        format!("Current rollout path: {}", path.display()),
                        /*hint*/ None,
                    );
                } else {
                    self.add_info_message(
                        "Rollout path is not available yet.".to_string(),
                        /*hint*/ None,
                    );
                }
            }
            SlashCommand::TestApproval => {
                use crate::approval_events::ApplyPatchApprovalRequestEvent;
                use codex_app_server_protocol::PatchChangeKind;

                self.on_apply_patch_approval_request(
                    "1".to_string(),
                    ApplyPatchApprovalRequestEvent {
                        call_id: "1".to_string(),
                        turn_id: "turn-1".to_string(),
                        changes: vec![
                            FileUpdateChange {
                                path: "/tmp/test.txt".into(),
                                path_uri: None,
                                kind: PatchChangeKind::Add,
                                diff: "test".into(),
                            },
                            FileUpdateChange {
                                path: "/tmp/test2.txt".into(),
                                path_uri: None,
                                kind: PatchChangeKind::Update {
                                    move_path: None,
                                    move_path_uri: None,
                                },
                                diff: "+test\n-test2".into(),
                            },
                        ],
                        reason: None,
                        grant_root: Some(PathBuf::from("/tmp")),
                    },
                );
            }
        }
    }

    /// Run an inline slash command.
    ///
    /// Branches that prepare arguments should pass `record_history: false` to the composer because
    /// the staged slash-command entry is the recall record; using the normal submission-history
    /// path as well would make a single command appear twice during Up-arrow navigation.
    pub(super) fn dispatch_command_with_args(
        &mut self,
        cmd: SlashCommand,
        args: String,
        text_elements: Vec<TextElement>,
    ) {
        if cmd == SlashCommand::Pets && !self.pets_enabled() {
            return;
        }
        if !self.ensure_slash_command_allowed_in_side_conversation(cmd) {
            return;
        }
        if !self.ensure_side_command_allowed_outside_review(cmd) {
            return;
        }
        if !cmd.supports_inline_args() {
            self.dispatch_command(cmd);
            return;
        }
        if self.slash_command_blocked_by_active_task(cmd, SlashCommandDispatchSource::Live) {
            let message = format!(
                "'/{}' is disabled while a task is in progress.",
                cmd.command()
            );
            self.add_to_history(history_cell::new_error_event(message));
            self.request_redraw();
            return;
        }

        let trimmed = args.trim();
        if trimmed.is_empty() {
            self.dispatch_command(cmd);
            return;
        }

        if cmd == SlashCommand::Goal {
            self.dispatch_prepared_command_with_args(
                cmd,
                PreparedSlashCommandArgs {
                    args,
                    text_elements,
                    pending_pastes: self.bottom_pane.composer_pending_pastes(),
                    local_images: self.bottom_pane.composer_local_images().to_vec(),
                    remote_image_urls: self.bottom_pane.remote_image_urls(),
                    mention_bindings: Vec::new(),
                    source: SlashCommandDispatchSource::Live,
                },
            );
            return;
        }

        let Some((prepared_args, prepared_elements)) =
            self.prepare_live_inline_args(args, text_elements)
        else {
            return;
        };
        if (cmd.queues_during_task() && self.is_user_turn_pending_or_running())
            || (cmd == SlashCommand::Plan && !self.is_session_configured())
        {
            let mut input = self.user_message_from_submission(prepared_args, prepared_elements);
            input.prepend_prefix(&format!("/{} ", cmd.command()));
            self.queue_user_message_with_options(input, QueuedInputAction::ParseSlash, Vec::new());
            return;
        }
        self.dispatch_prepared_command_with_args(
            cmd,
            PreparedSlashCommandArgs {
                args: prepared_args,
                text_elements: prepared_elements,
                pending_pastes: Vec::new(),
                local_images: Vec::new(),
                remote_image_urls: Vec::new(),
                mention_bindings: Vec::new(),
                source: SlashCommandDispatchSource::Live,
            },
        );
    }

    fn prepare_live_inline_args(
        &mut self,
        args: String,
        text_elements: Vec<TextElement>,
    ) -> Option<(String, Vec<TextElement>)> {
        if self.bottom_pane.composer_text().is_empty() {
            Some((args, text_elements))
        } else {
            self.bottom_pane
                .prepare_inline_args_submission(/*record_history*/ false)
        }
    }

    fn clear_live_goal_submission(&mut self) {
        self.bottom_pane
            .set_composer_text(String::new(), Vec::new(), Vec::new());
        self.bottom_pane.set_composer_pending_pastes(Vec::new());
        self.bottom_pane.drain_pending_submission_state();
        if self.bottom_pane.composer_is_vim_enabled() {
            self.bottom_pane.enable_vim_in_insert_mode();
        }
    }

    fn prepared_inline_user_message(
        &mut self,
        args: String,
        text_elements: Vec<TextElement>,
        mut local_images: Vec<LocalImageAttachment>,
        mut remote_image_urls: Vec<Arc<str>>,
        mut mention_bindings: Vec<MentionBinding>,
        source: SlashCommandDispatchSource,
    ) -> UserMessage {
        if source == SlashCommandDispatchSource::Live {
            local_images = self
                .bottom_pane
                .take_recent_submission_images_with_placeholders();
            remote_image_urls = self.take_remote_image_urls();
            mention_bindings = self.bottom_pane.take_recent_submission_mention_bindings();
        }
        UserMessage {
            text: args,
            local_images,
            remote_image_urls,
            text_elements,
            mention_bindings,
        }
    }

    fn dispatch_prepared_command_with_args(
        &mut self,
        cmd: SlashCommand,
        prepared: PreparedSlashCommandArgs,
    ) {
        let PreparedSlashCommandArgs {
            args,
            text_elements,
            pending_pastes,
            local_images,
            remote_image_urls,
            mention_bindings,
            source,
        } = prepared;
        let trimmed = args.trim();
        if trimmed.is_empty() {
            self.dispatch_command_from_source(cmd, source);
            return;
        }
        self.picker_usage_mut().record_command(cmd.command());
        match cmd {
            SlashCommand::Rc => self.add_error_message(
                "Open /rc and choose Disable to turn off remote control.".into(),
            ),
            SlashCommand::Model if !trimmed.is_empty() => {
                self.handle_model_command_args(trimmed);
                self.app_event_tx.send(AppEvent::SettingsSelectionClosed);
            }
            SlashCommand::Title => {
                self.handle_terminal_title_command_args(trimmed);
                self.app_event_tx.send(AppEvent::SettingsSelectionClosed);
            }
            SlashCommand::Statusline => {
                self.handle_status_line_command_args(trimmed);
                self.app_event_tx.send(AppEvent::SettingsSelectionClosed);
            }
            SlashCommand::Permissions
                if self.windows_sandbox_local_server
                    && self.windows_sandbox_host != WindowsSandboxHost::Remote
                    && self.windows_sandbox_config.requirements.is_none() =>
            {
                self.set_queue_autosend_suppressed(/*suppressed*/ true);
                self.app_event_tx.send(AppEvent::ResolvePermissionProfile {
                    profile_id: trimmed.to_string(),
                });
            }
            SlashCommand::Permissions => self.select_permission_profile(trimmed),
            SlashCommand::Export => {
                self.set_queue_autosend_suppressed(/*suppressed*/ true);
                self.app_event_tx.send(AppEvent::ExportTranscript {
                    loaded_only: self.is_user_turn_pending_or_running(),
                    destination: crate::app_event::TranscriptExportDestination::File(
                        PathBuf::from(trimmed),
                    ),
                });
            }
            SlashCommand::Cd => self.request_working_directory_change(trimmed),
            SlashCommand::Pwd => {
                self.add_error_message("Usage: /pwd".to_string());
            }
            SlashCommand::Usage => {
                if self.ensure_usage_command_available() {
                    match crate::analytics::TokenActivityView::parse(trimmed) {
                        Some(view) => self
                            .app_event_tx
                            .send(AppEvent::OpenAnalytics { view: Some(view) }),
                        None if crate::analytics::member_usage_hidden() => {
                            self.add_error_message("Usage: /usage".to_string());
                        }
                        None => self.add_error_message(
                            "Usage: /usage [daily|weekly|cumulative]".to_string(),
                        ),
                    }
                }
            }
            SlashCommand::Voice => match trimmed.to_ascii_lowercase().as_str() {
                "settings" => self.app_event_tx.send(AppEvent::OpenRealtimeSettings),
                "mute" => self.app_event_tx.send(AppEvent::VoiceControl {
                    thread_id: self.thread_id(),
                    control: crate::app_event::VoiceControl::Mute,
                }),
                "stop" => self.app_event_tx.send(AppEvent::VoiceControl {
                    thread_id: self.thread_id(),
                    control: crate::app_event::VoiceControl::Stop,
                }),
                _ => self.add_error_message("Usage: /voice [settings|mute|stop]".to_string()),
            },
            SlashCommand::Ide => {
                self.handle_ide_command_args(trimmed);
            }
            SlashCommand::Mcp => {
                if trimmed.eq_ignore_ascii_case("verbose") {
                    self.add_mcp_output(McpServerStatusDetail::Full);
                } else if let Some((command, name)) = trimmed.split_once(' ')
                    && command.eq_ignore_ascii_case("login")
                    && !name.trim().is_empty()
                {
                    if let Some(thread_id) = self.thread_id {
                        // Keep the old name-only syntax intact, including spaces and quotes.
                        let (name, environment_id) = if name.split_whitespace().any(|word| {
                            word == "--environment" || word.starts_with("--environment=")
                        }) {
                            let args = match super::slash_command_args::parse_settings(
                                name,
                                SlashCommand::Mcp,
                            ) {
                                Ok(args) => args,
                                Err(error) => {
                                    self.add_error_message(error);
                                    return;
                                }
                            };
                            if args.positionals.is_empty() {
                                self.add_error_message(
                                    "Usage: /mcp login <name> [--environment <id>]".to_string(),
                                );
                                return;
                            }
                            (
                                args.positionals.join(" "),
                                args.value("--environment").map(str::to_owned),
                            )
                        } else {
                            (name.trim().to_string(), None)
                        };
                        self.app_event_tx.send(AppEvent::StartMcpLogin {
                            name,
                            environment_id,
                            thread_id,
                        });
                    } else {
                        self.add_error_message(
                            "MCP sign-in requires an active session.".to_string(),
                        );
                    }
                } else {
                    self.add_error_message(
                        "Usage: /mcp [verbose | login <name> [--environment <id>]]".to_string(),
                    );
                }
            }
            SlashCommand::Keymap => match trimmed.to_ascii_lowercase().as_str() {
                "" => self.open_keymap_picker(),
                "debug" => {
                    match crate::keymap::RuntimeKeymap::for_session(
                        &self.local_settings.tui.keymap,
                        self.local_settings.workspace_enabled(self.config_ref()),
                    ) {
                        Ok(runtime_keymap) => self.open_keymap_debug(&runtime_keymap),
                        Err(err) => {
                            self.add_error_message(format!(
                                "Invalid `tui.keymap` configuration: {err}"
                            ));
                        }
                    }
                }
                _ => self.add_error_message("Usage: /keymap [debug]".to_string()),
            },
            SlashCommand::Raw => match trimmed.to_ascii_lowercase().as_str() {
                "on" => {
                    self.set_raw_output_mode_and_notify(/*enabled*/ true);
                    self.emit_raw_output_mode_changed(/*enabled*/ true);
                }
                "off" => {
                    self.set_raw_output_mode_and_notify(/*enabled*/ false);
                    self.emit_raw_output_mode_changed(/*enabled*/ false);
                }
                _ => self.add_error_message(RAW_USAGE.to_string()),
            },
            SlashCommand::Rename if !trimmed.is_empty() => {
                if !self.ensure_thread_rename_allowed() {
                    return;
                }
                self.session_telemetry
                    .counter("codex.thread.rename", /*inc*/ 1, &[]);
                let Some(name) = normalize_thread_name(&args) else {
                    self.add_error_message("Thread name cannot be empty.".to_string());
                    return;
                };
                self.app_event_tx.set_thread_name(name);
            }
            SlashCommand::New if !trimmed.is_empty() => {
                self.show_session_checkout_picker(
                    ManagedWorktreeMode::New,
                    Some(trimmed.to_string()),
                );
            }
            SlashCommand::Clear if !trimmed.is_empty() => {
                self.app_event_tx.send(AppEvent::ClearUi {
                    name: Some(trimmed.to_string()),
                });
            }
            SlashCommand::Fork if !trimmed.is_empty() => {
                self.show_session_checkout_picker(
                    ManagedWorktreeMode::Fork,
                    Some(trimmed.to_string()),
                );
            }
            SlashCommand::Plan if !trimmed.is_empty() => {
                let mut user_message = self.prepared_inline_user_message(
                    args,
                    text_elements,
                    local_images,
                    remote_image_urls,
                    mention_bindings,
                    source,
                );
                if !self.apply_plan_slash_command() {
                    user_message.prepend_prefix("/plan ");
                    self.restore_user_message_to_composer(user_message);
                    return;
                }
                self.reasoning_buffer.clear();
                self.reasoning_header = None;
                self.reasoning_summary_parts.clear();
                self.set_status_header(String::from("Working"));
                let (accepted, _) = self.submit_user_message_with_history_and_shell_escape_policy(
                    user_message,
                    UserMessageHistoryRecord::UserMessageText,
                    ShellEscapePolicy::Disallow,
                    UserMessageSource::InlinePlan,
                );
                if !accepted {
                    // Leave the recovered draft's bindings and attachments intact.
                    return;
                }
            }
            SlashCommand::Goal if !trimmed.is_empty() => {
                if !self.config.features.enabled(Feature::Goals) {
                    if source == SlashCommandDispatchSource::Live {
                        self.clear_live_goal_submission();
                    }
                    return;
                }
                enum GoalControlCommand {
                    Clear,
                    SetStatus(AppThreadGoalStatus),
                }
                let control_command = match trimmed.to_ascii_lowercase().as_str() {
                    "clear" => Some(GoalControlCommand::Clear),
                    "edit" => {
                        self.app_event_tx.send(AppEvent::OpenThreadGoalEditor {
                            thread_id: self.thread_id,
                        });
                        if source == SlashCommandDispatchSource::Live {
                            self.clear_live_goal_submission();
                        }
                        return;
                    }
                    "pause" => Some(GoalControlCommand::SetStatus(AppThreadGoalStatus::Paused)),
                    "resume" => Some(GoalControlCommand::SetStatus(AppThreadGoalStatus::Active)),
                    _ => None,
                };
                if let Some(command) = control_command {
                    let Some(thread_id) = self.thread_id else {
                        self.add_info_message(
                            GOAL_USAGE.to_string(),
                            Some(
                                "The session must start before you can change a goal.".to_string(),
                            ),
                        );
                        if source == SlashCommandDispatchSource::Live {
                            self.clear_live_goal_submission();
                        }
                        return;
                    };
                    match command {
                        GoalControlCommand::Clear => {
                            self.app_event_tx
                                .send(AppEvent::ClearThreadGoal { thread_id });
                        }
                        GoalControlCommand::SetStatus(status) => {
                            self.app_event_tx
                                .send(AppEvent::SetThreadGoalStatus { thread_id, status });
                        }
                    }
                    self.append_message_history_entry(format!("/goal {trimmed}"));
                    if source == SlashCommandDispatchSource::Live {
                        self.clear_live_goal_submission();
                    }
                    return;
                }
                let draft = GoalDraft {
                    objective: args,
                    text_elements,
                    pending_pastes,
                    local_images,
                    remote_image_urls,
                };
                let Some(thread_id) = self.thread_id else {
                    if source == SlashCommandDispatchSource::Live {
                        const GOAL_PREFIX: &str = "/goal ";
                        let text_elements = draft
                            .text_elements
                            .into_iter()
                            .map(|element| {
                                element.map_range(|range| ByteRange {
                                    start: range.start + GOAL_PREFIX.len(),
                                    end: range.end + GOAL_PREFIX.len(),
                                })
                            })
                            .collect();
                        self.queue_user_message_with_options(
                            UserMessage {
                                text: format!("{GOAL_PREFIX}{}", draft.objective),
                                local_images: draft.local_images,
                                remote_image_urls: draft.remote_image_urls,
                                text_elements,
                                mention_bindings: Vec::new(),
                            },
                            QueuedInputAction::ParseSlash,
                            draft.pending_pastes,
                        );
                        self.clear_live_goal_submission();
                    } else {
                        self.add_info_message(
                            GOAL_USAGE.to_string(),
                            Some("The session must start before you can set a goal.".to_string()),
                        );
                    }
                    return;
                };
                let history_objective = draft.objective.clone();
                self.app_event_tx.send(AppEvent::SetThreadGoalDraft {
                    thread_id,
                    draft,
                    mode: ThreadGoalSetMode::ConfirmIfExists,
                });
                self.append_message_history_entry(format!("/goal {history_objective}"));
                if source == SlashCommandDispatchSource::Live {
                    self.clear_live_goal_submission();
                }
            }
            SlashCommand::Side | SlashCommand::Btw if !trimmed.is_empty() => {
                let Some(parent_thread_id) = self.thread_id else {
                    let command = cmd.command();
                    self.add_error_message(format!(
                        "'/{command}' is unavailable before the session starts."
                    ));
                    return;
                };
                let user_message = self.prepared_inline_user_message(
                    args,
                    text_elements,
                    local_images,
                    remote_image_urls,
                    mention_bindings,
                    source,
                );
                self.request_side_conversation(parent_thread_id, Some(user_message));
            }
            SlashCommand::Review if !trimmed.is_empty() => {
                self.submit_op(AppCommand::review(ReviewTarget::Custom {
                    instructions: args,
                }));
            }
            SlashCommand::Resume if !trimmed.is_empty() => {
                self.app_event_tx
                    .send(AppEvent::ResumeSessionByIdOrName(args));
            }
            SlashCommand::Pets
                if matches!(
                    args.trim().to_ascii_lowercase().as_str(),
                    "disable" | "disabled" | "hide" | "hidden" | "off" | "none"
                ) =>
            {
                self.app_event_tx.send(AppEvent::PetDisabled);
            }
            SlashCommand::Pets if !trimmed.is_empty() => {
                self.select_pet_by_id(args);
            }
            _ => self.dispatch_command_from_source(cmd, source),
        }
        if source == SlashCommandDispatchSource::Live && cmd != SlashCommand::Goal {
            self.bottom_pane.drain_pending_submission_state();
        }
    }

    pub(super) fn submit_queued_slash_prompt(
        &mut self,
        queued_message: QueuedUserMessage,
    ) -> QueueDrain {
        let source = if queued_message.action == QueuedInputAction::PersistentCommand {
            if !self.persistent_mode_available() {
                self.add_error_message("Persistent mode is no longer available.".into());
                return QueueDrain::Continue;
            }
            SlashCommandDispatchSource::QueuedPersistent
        } else {
            SlashCommandDispatchSource::Queued
        };
        let QueuedUserMessage {
            user_message,
            pending_pastes,
            ..
        } = queued_message;
        let UserMessage {
            text,
            local_images,
            remote_image_urls,
            text_elements,
            mention_bindings,
        } = user_message;
        let Some((name, rest, rest_offset)) = parse_slash_name(&text) else {
            self.submit_user_message(UserMessage {
                text,
                local_images,
                remote_image_urls,
                text_elements,
                mention_bindings,
            });
            return QueueDrain::Stop;
        };

        if name.contains('/') {
            self.submit_user_message(UserMessage {
                text,
                local_images,
                remote_image_urls,
                text_elements,
                mention_bindings,
            });
            return QueueDrain::Stop;
        }

        let service_tier_commands = self.current_model_service_tier_commands();
        let mut flags = self.builtin_command_flags();
        if source == SlashCommandDispatchSource::Queued {
            // A catalog refresh must not turn a legacy command into a persistent alias.
            flags.persistent_command_description = None;
        }
        let Some(command) = find_slash_command(name, flags, &service_tier_commands) else {
            self.add_info_message(
                format!(
                    r#"Unrecognized command '/{name}'. Type "/" for a list of supported commands."#
                ),
                /*hint*/ None,
            );
            return QueueDrain::Continue;
        };

        if rest.is_empty() {
            return match command {
                SlashCommandItem::Builtin(cmd) => {
                    self.dispatch_command_from_source(cmd, source);
                    match cmd {
                        SlashCommand::Resume => QueueDrain::Stop, // The picker resumes the queue.
                        SlashCommand::Plan if self.active_mode_kind() == ModeKind::Plan => {
                            QueueDrain::Continue
                        }
                        _ => self.queued_command_drain_result(cmd),
                    }
                }
                SlashCommandItem::ServiceTier(command) => {
                    self.handle_service_tier_command_dispatch(command);
                    QueueDrain::Continue
                }
            };
        }

        // Literal prompts were separated at enqueue time. Keep queued goal
        // objectives as commands even if the model catalog has since changed.
        if !command.supports_inline_args() {
            self.submit_user_message(UserMessage {
                text,
                local_images,
                remote_image_urls,
                text_elements,
                mention_bindings,
            });
            return QueueDrain::Stop;
        }
        let SlashCommandItem::Builtin(cmd) = command else {
            self.submit_user_message(UserMessage {
                text,
                local_images,
                remote_image_urls,
                text_elements,
                mention_bindings,
            });
            return QueueDrain::Stop;
        };

        let trimmed_start = rest.trim_start();
        let leading_trimmed = rest.len().saturating_sub(trimmed_start.len());
        let trimmed_rest = trimmed_start.trim_end();
        let args_elements =
            slash_args_elements(trimmed_rest, rest_offset + leading_trimmed, &text_elements);
        self.dispatch_prepared_command_with_args(
            cmd,
            PreparedSlashCommandArgs {
                args: trimmed_rest.to_string(),
                text_elements: args_elements,
                pending_pastes,
                local_images,
                remote_image_urls,
                mention_bindings,
                source: SlashCommandDispatchSource::Queued,
            },
        );
        self.queued_command_drain_result(cmd)
    }

    pub(super) fn builtin_command_flags(&self) -> BuiltinCommandFlags {
        #[cfg(target_os = "windows")]
        let allow_elevate_sandbox = {
            let windows_sandbox_level = self.windows_sandbox_config.level();
            matches!(windows_sandbox_level, WindowsSandboxLevel::RestrictedToken)
                && self.windows_sandbox_local_server
                && self.windows_sandbox_host == crate::app::WindowsSandboxHost::Local
                && self
                    .windows_sandbox_config
                    .allows(WindowsSandboxSetupMode::Elevated)
        };
        #[cfg(not(target_os = "windows"))]
        let allow_elevate_sandbox = false;

        BuiltinCommandFlags {
            collaboration_modes_enabled: self.collaboration_modes_enabled(),
            connectors_enabled: self.connectors_enabled(),
            plugins_command_enabled: self.config.features.enabled(Feature::Plugins),
            token_activity_command_enabled: self.usage_command_available(),
            goal_command_enabled: self.config.features.enabled(Feature::Goals),
            persistent_command_description: self.persistent_command_description(),
            pets_command_enabled: self.pets_enabled(),
            dots_enabled: self.config.features.enabled(Feature::TuiDots),
            service_tier_commands_enabled: !self.current_model_service_tier_commands().is_empty(),
            daybreak_command_description: self.daybreak_command_description(),
            voice_command_enabled: self.realtime_conversation_available_for_thread,
            worktrees_enabled: self.local_worktree_operations,
            allow_elevate_sandbox,
            side_conversation_active: self.active_side_conversation,
        }
    }

    fn ensure_usage_command_available(&mut self) -> bool {
        if self.usage_command_available() {
            return true;
        }
        let message = if crate::analytics::member_usage_hidden() {
            "Usage analytics are unavailable."
        } else if self.requires_openai_auth && self.quota_source() == Some(RateLimitSource::Account)
        {
            USAGE_CHATGPT_LOGIN_REQUIRED
        } else {
            "/usage is unavailable for this provider. Use /status to check usage."
        };
        self.add_error_message(message.to_string());
        false
    }

    fn queued_command_drain_result(&mut self, cmd: SlashCommand) -> QueueDrain {
        // A rejected /plan must keep the next prompt paused even after a picker closes.
        if cmd == SlashCommand::Plan && !self.is_user_turn_pending_or_running() {
            self.input_queue.recovered_queue |= self.input_queue.has_queued_follow_up_messages();
        }
        if cmd.switches_session() && self.has_queued_follow_up_messages() {
            self.resume_queue_after_dispatch();
        }
        if self.is_user_turn_pending_or_running()
            || (!self.bottom_pane.no_modal_or_popup_active()
                && self.bottom_pane.active_view_id() != Some(crate::bottom_pane::STATUS_VIEW_ID))
        {
            return QueueDrain::Stop;
        }
        match cmd {
            SlashCommand::Ide
            | SlashCommand::Status
            | SlashCommand::Daemon
            | SlashCommand::Rc
            | SlashCommand::Pwd
            | SlashCommand::Usage
            | SlashCommand::DebugConfig
            | SlashCommand::Ps
            | SlashCommand::Stop
            | SlashCommand::MemoryDrop
            | SlashCommand::MemoryUpdate
            | SlashCommand::Mcp
            | SlashCommand::Apps
            | SlashCommand::Plugins
            | SlashCommand::Rollout
            | SlashCommand::Copy
            | SlashCommand::Raw
            | SlashCommand::Vim
            | SlashCommand::Daybreak
            | SlashCommand::Diff
            | SlashCommand::App
            | SlashCommand::Rename
            | SlashCommand::Voice
            | SlashCommand::Recap
            | SlashCommand::TestApproval => QueueDrain::Continue,
            SlashCommand::Cd => match self.thread_id {
                Some(thread_id) if self.can_change_working_directory(thread_id) => QueueDrain::Stop,
                _ => QueueDrain::Continue,
            },
            SlashCommand::Worktree => {
                if self.managed_worktree_available() {
                    QueueDrain::Stop
                } else {
                    QueueDrain::Continue
                }
            }
            // Rejected mode commands won't open settings to restart the queue.
            SlashCommand::Goal | SlashCommand::Persistent if self.active_side_conversation => {
                QueueDrain::Continue
            }
            SlashCommand::Feedback
            | SlashCommand::Warnings
            | SlashCommand::Export
            | SlashCommand::New
            | SlashCommand::Archive
            | SlashCommand::Delete
            | SlashCommand::Clear
            | SlashCommand::Resume
            | SlashCommand::Fork
            | SlashCommand::Init
            | SlashCommand::Compact
            | SlashCommand::Review
            | SlashCommand::Model
            | SlashCommand::Presets
            | SlashCommand::Plan
            | SlashCommand::Goal
            | SlashCommand::Persistent
            | SlashCommand::Side
            | SlashCommand::Btw
            | SlashCommand::Keymap
            | SlashCommand::Dot
            | SlashCommand::Agents
            | SlashCommand::MultiAgents
            | SlashCommand::Permissions
            | SlashCommand::ElevateSandbox
            | SlashCommand::Experimental
            | SlashCommand::AutoReview
            | SlashCommand::Memories
            | SlashCommand::Quit
            | SlashCommand::Exit
            | SlashCommand::Logout
            | SlashCommand::Mention
            | SlashCommand::Skills
            | SlashCommand::Import
            | SlashCommand::Hooks
            | SlashCommand::Title
            | SlashCommand::Statusline
            | SlashCommand::Config
            | SlashCommand::Theme
            | SlashCommand::Tui
            | SlashCommand::Pets => QueueDrain::Stop,
        }
    }

    fn ensure_slash_command_allowed_in_side_conversation(&mut self, cmd: SlashCommand) -> bool {
        if !self.active_side_conversation || cmd.available_in_side_conversation() {
            return true;
        }
        self.add_error_message(format!(
            "'/{}' is unavailable in side conversations. {SIDE_SLASH_COMMAND_UNAVAILABLE_HINT}",
            cmd.command()
        ));
        if !cmd.requires_dispatch_validation()
            && !matches!(cmd, SlashCommand::Persistent | SlashCommand::Goal)
        {
            self.bottom_pane.drain_pending_submission_state();
        }
        false
    }

    fn ensure_side_command_allowed_outside_review(&mut self, cmd: SlashCommand) -> bool {
        if !matches!(cmd, SlashCommand::Side | SlashCommand::Btw) || !self.review.is_review_mode {
            return true;
        }

        let command = cmd.command();
        self.add_error_message(format!(
            "'/{command}' is unavailable while code review is running."
        ));
        self.bottom_pane.drain_pending_submission_state();
        false
    }
}
