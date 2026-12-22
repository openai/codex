//! Exit output distinguishes a disconnected client from a stopped embedded server.
//! After embedded shutdown, a parent-owned sub-agent can only be reopened through its root.

use super::agents_overview::CLOUD_ARCHIVE_LOGIN_TIMEOUT;
use super::*;
use crate::RemoteAppServerEndpoint;
use crate::exec_command::escape_command;
use crate::status::remote_connection::sanitized_websocket_url;

/// A persisted thread that can be resumed after the TUI exits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumableThread {
    pub thread_id: ThreadId,
    pub thread_name: Option<String>,
}

/// Reconnection and stop guidance for a task owned by a persistent app server.
#[derive(Debug, Clone)]
pub struct DisconnectInfo {
    /// CLI arguments identifying the server, without credential values.
    pub command: Vec<String>,
    /// Present only when a turn may still be running after disconnect.
    pub stop_hint: Option<String>,
}

impl App {
    /// Restore the displayed local conversation, including when its sidebar has focus.
    pub(super) async fn terminal_resume_candidate(
        &self,
    ) -> Option<(tokio::sync::MappedMutexGuard<'_, ThreadSessionState>, bool)> {
        let id = self.sidebar_parent()?;
        if self.app_server_target.uses_remote_workspace()
            || self.is_offline()
            || self.should_attach_live_thread_for_selection(id)
            || self.agents().is_parent_owned(id)
            || self.chat_widget.thread_id() != self.current_displayed_thread_id()
            || (self.chat_widget.thread_id() == Some(id) && self.chat_widget.is_read_only_view())
            || self.threads.overview.removed_threads.contains(&id)
            || self.threads.overview.is_archiving(&id)
        {
            return None;
        }
        // A worker can briefly hold the store. Contention must not withdraw
        // a verified resume record or discard a pending save check.
        let store = self.root_channel()?.store.lock().await;
        let running = store.active_turn_id().is_some();
        tokio::sync::MutexGuard::try_map(store, |store| {
            store.session.as_mut().filter(|session| {
                session.thread_id == id
                    && !session.read_only_history
                    && session.rollout_path.is_some()
                    && session
                        .default_environment_cwd
                        .as_ref()
                        .is_none_or(|cwd| cwd.is_server_local)
            })
        })
        .ok()
        .map(|session| (session, running))
    }

    pub(super) async fn finish_pending_archives(
        &mut self,
        deadline: tokio::time::Instant,
    ) -> Vec<String> {
        let mut warnings = Vec::new();
        let now = tokio::time::Instant::now();
        for (key, mut archive) in self.threads.overview.pending_archives.drain() {
            let thread_id = key.thread_id;
            // Reserve the remaining sign-in time once, even when several jobs drain together.
            let deadline = if self.backend_registry.is_cloud(key.backend_id) {
                let dispatch_by = archive.preflight_by + CLOUD_ARCHIVE_LOGIN_TIMEOUT;
                deadline + dispatch_by.saturating_duration_since(now)
            } else {
                deadline
            };
            match tokio::time::timeout_at(deadline, archive.outcome).await {
                Ok(Ok(Ok(detached))) => {
                    archive.targets.extend(detached);
                    let removed = archive.targets.difference(&archive.restored);
                    self.threads.overview.removed_threads.extend(removed);
                }
                Ok(Ok(Err(error))) => {
                    warnings.push(format!("Failed to archive thread {thread_id}: {error}"));
                }
                Ok(Err(_)) | Err(_) => {
                    warnings.push(format!("Archive of thread {thread_id} was not confirmed."));
                }
            }
        }
        warnings.sort();
        warnings
    }

    pub(super) async fn exit_info(&self, exit_reason: ExitReason) -> AppExitInfo {
        let displayed_thread_id = self.chat_widget.thread_id();
        let displayed = displayed_thread_id.or(self.root_thread_id());
        let (thread_id, thread_name, rollout_path) =
            if matches!(self.app_server_target, AppServerTarget::Embedded)
                && displayed.is_some_and(|id| self.agents().is_parent_owned(id))
            {
                let root = self
                    .root_session()
                    .await
                    .filter(|session| !self.agents().is_parent_owned(session.thread_id));
                let (name, path) = root
                    .map(|session| (session.thread_name, session.rollout_path))
                    .unwrap_or_default();
                (self.root_thread_id().or(displayed), name, path)
            } else {
                (
                    displayed,
                    self.chat_widget.thread_name(),
                    self.chat_widget.rollout_path(),
                )
            };
        let thread_id = thread_id.filter(|id| !self.threads.overview.removed_threads.contains(id));
        let disconnect_info = thread_id.and_then(|thread_id| {
            let command = match &self.app_server_target {
                AppServerTarget::Embedded | AppServerTarget::Cloud => return None,
                AppServerTarget::LocalDaemon { .. } => vec!["codex".to_string()],
                AppServerTarget::Remote { endpoint } => {
                    let address = match endpoint {
                        RemoteAppServerEndpoint::WebSocket { websocket_url, .. } => {
                            sanitized_websocket_url(websocket_url)
                                .and_then(|url| {
                                    let host = url.host()?;
                                    let port = url.port_or_known_default()?;
                                    // The CLI requires an explicit port, including 80/443.
                                    Some(format!("{}://{host}:{port}{}", url.scheme(), url.path()))
                                })
                                .unwrap_or_else(|| "<server-address>".to_string())
                        }
                        RemoteAppServerEndpoint::UnixSocket { socket_path } => {
                            format!("unix://{}", socket_path.display())
                        }
                    };
                    vec!["codex".to_string(), "--remote".to_string(), address]
                }
            };
            let turn_may_be_running = match exit_reason {
                // Only a live view of this thread can confirm that it is idle.
                ExitReason::UserRequested => {
                    displayed_thread_id.is_none()
                        || self.is_offline()
                        || self.chat_widget.read_only_history
                        || self.chat_widget.is_user_turn_pending_or_running()
                        // A server-initiated turn can be queued before the widget sees it.
                        || self.threads.thread_event_channels.get(&thread_id).is_some_and(|channel| {
                            channel.store.try_lock().map_or(/*default*/ true, |store| {
                                store.active_turn_id().is_some()
                            })
                        })
                }
                ExitReason::Fatal(_) => true,
                ExitReason::TurnInterrupted => false,
            };
            let stop_hint = turn_may_be_running.then(|| {
                self.keymap
                    .agents
                    .primary_hint("stop", &self.keymap.agents.stop)
                    .map_or_else(
                        || "use the configured stop shortcut".to_string(),
                        |key| format!("press {}", key.display_label()),
                    )
            });
            Some(DisconnectInfo { command, stop_hint })
        });
        AppExitInfo {
            token_usage: self.token_usage(),
            thread_id,
            resume_hint: resumable_thread(thread_id, thread_name, rollout_path.as_deref()),
            disconnect_info,
            update_action: self.pending_update_action,
            exit_reason,
            ..Default::default()
        }
    }
}

impl AppExitInfo {
    #[expect(
        clippy::print_stdout,
        reason = "The terminal is restored before the CLI prints the exit summary."
    )]
    pub fn print_exit_messages(self) {
        // Formatting consumes self. Keep the listener alive through the last write.
        #[cfg(windows)]
        let _shutdown_ctrl_c = self.shutdown_ctrl_c.clone();
        for line in self.format_exit_messages(crate::stdout_supports_color()) {
            println!("{line}");
        }
    }

    /// Format the terminal summary for both the CLI and standalone TUI binaries.
    pub fn format_exit_messages(self, color_enabled: bool) -> Vec<String> {
        let color_command = |command: String| {
            if color_enabled {
                format!("\u{1b}[36m{command}\u{1b}[39m")
            } else {
                command
            }
        };
        let mut lines = self.archive_warnings;
        if let Some(disconnect) = self.disconnect_info
            && let Some(thread_id) = self.thread_id
        {
            let message = match self.exit_reason {
                ExitReason::UserRequested if disconnect.stop_hint.is_none() => {
                    "Disconnected. No turn is running."
                }
                ExitReason::UserRequested => {
                    "Disconnected from this task. Any running work continues."
                }
                ExitReason::Fatal(_) => "Disconnected from this task. Work may still be running.",
                ExitReason::TurnInterrupted => {
                    "Disconnected from this task. The current turn was stopped."
                }
            };
            lines.push(message.to_string());
            let mut resume_command = disconnect.command.clone();
            resume_command.extend(["resume".to_string(), thread_id.to_string()]);
            lines.push("To reconnect, run:".to_string());
            lines.push(format!(
                "  {}",
                color_command(escape_command(&resume_command)),
            ));
            if let Some(stop_hint) = &disconnect.stop_hint {
                let mut agents_command = disconnect.command;
                agents_command.push("agents".to_string());
                lines.push(format!(
                    "Stop the current turn: run {}, select this task, and {stop_hint}.",
                    color_command(escape_command(&agents_command)),
                ));
            }
            if !self.token_usage.is_zero() {
                let usage = self.token_usage.to_string();
                lines.push(if disconnect.stop_hint.is_none() {
                    usage
                } else {
                    usage.replacen("Token usage:", "Token usage so far:", /*count*/ 1)
                });
            }
            return lines;
        }

        if !self.token_usage.is_zero() {
            lines.push(self.token_usage.to_string());
        }
        if let Some(thread) = self.resume_hint {
            lines.push("To continue this session, run:".to_string());
            lines.push(format!(
                "  {}",
                color_command(format!("codex resume {}", thread.thread_id)),
            ));
            if let Some(thread_name) = thread.thread_name.filter(|name| !name.is_empty()) {
                lines.push(format!(
                    "Or run {} and select {}.",
                    color_command("codex resume --all".to_string()),
                    color_command(thread_name),
                ));
            }
        } else if let Some(thread_id) = self.thread_id {
            lines.push(format!("Session ID: {thread_id}"));
        }
        lines
    }
}
