//! Recover a parked daemon in its existing slot. Only a user selection hands off the
//! displayed conversation. The event loop and selection await the same reconnect task.

use super::*;
use crate::app::backend_sessions::BackendSessions;
use crate::app::backend_sessions::SessionSlot;
use crate::backend_id::BackendId;
use tokio_util::task::AbortOnDropHandle;

impl App {
    pub(in crate::app) fn backend_disconnected(
        &mut self,
        backends: &mut BackendSessions,
        owner: BackendId,
    ) {
        if backends.background_reconnects.contains_key(&owner) {
            return;
        }
        self.disconnect_backend(owner);
        self.cancel_dynamic_tools_for_backend(owner);
        self.cancel_agents_overview_refresh(owner);
        self.reset_agents_overview_discovery(owner);
        if owner == self.selected_backend_id() {
            return;
        }
        let Some(settings) = backends.settings.get(&owner) else {
            return;
        };
        if !matches!(settings.target, AppServerTarget::LocalDaemon { .. }) {
            return;
        }
        let slot = backends.registered_slot(owner);
        let session = backends.session_at(slot);
        let attempt = reconnect(
            owner,
            settings.target.clone(),
            settings.config.clone(),
            settings.local_settings.clone(),
            self.chat_widget.statusline_feature_enabled,
            /*thread_id*/ None,
            /*interrupted_daybreak_switch*/ None,
            session.remote_cwd_override().map(Path::to_path_buf),
            session.thread_tool_transport(),
            ReconnectPresentation::Background,
            session.model_provider_override.clone(),
        );
        let attempt = with_network_policy(session, attempt);
        backends.stop_events(slot);
        backends
            .background_reconnects
            .insert(owner, AbortOnDropHandle::new(tokio::spawn(attempt)));
    }

    pub(in crate::app) async fn finish_background_reconnect(
        &mut self,
        backends: &mut BackendSessions,
        owner: BackendId,
        connected: Reconnected,
    ) -> AppServerBootstrap {
        let session = backends.session_at_mut(backends.registered_slot(owner));
        self.clear_disconnected_overview(owner);
        self.install_reconnected_session(session, connected.session, /*archived_thread*/ None)
            .await;
        self.register_reconnected_backend(session);
        self.refresh_agents_overview_threads(session);
        backends.resume_events(owner);
        connected.bootstrap
    }

    pub(in crate::app) async fn bootstrap_for_backend_switch(
        &mut self,
        tui: &mut tui::Tui,
        backends: &mut BackendSessions,
        slot: SessionSlot,
        settings: &crate::app::resume_preparation::BackendSettings,
    ) -> Result<AppServerBootstrap> {
        let local_daemon = matches!(settings.target, AppServerTarget::LocalDaemon { .. });
        if backends.accepts_requests(slot) {
            let destination = backends.session_at_mut(slot);
            let enabled_at_startup = self.chat_widget.statusline_feature_enabled;
            let prepare = async {
                let mut bootstrap = destination.bootstrap(&settings.config).await?;
                bootstrap
                    .check_managed_statusline(destination, enabled_at_startup)
                    .await;
                Ok::<_, color_eyre::Report>(bootstrap)
            };
            match self.wait_for_opening_task(tui, prepare).await {
                Ok(bootstrap) => return Ok(bootstrap),
                Err(error) if error.is::<crate::app::cloud_open::Canceled>() => return Err(error),
                Err(error)
                    if local_daemon
                        && matches!(
                            error.downcast_ref::<TypedRequestError>(),
                            Some(TypedRequestError::Transport { .. })
                        ) => {}
                Err(error) => {
                    color_eyre::eyre::bail!("Failed to prepare the conversation: {error}");
                }
            }
        }
        if !local_daemon {
            color_eyre::eyre::bail!(
                "The connection for this conversation is unavailable. Open the session picker again."
            );
        }
        let owner = backends.session_at(slot).backend_id();
        self.backend_disconnected(backends, owner);
        let Some(attempt) = backends.background_reconnects.get_mut(&owner) else {
            color_eyre::eyre::bail!("The local daemon is unavailable.");
        };
        let mut input = tui.input_stream();
        let selection = async {
            // Cancel this selection only. The event loop still owns the reconnect handle.
            tokio::select! {
                biased;
                () = input.wait_for_selection_escape() => Err(crate::app::cloud_open::Canceled.into()),
                result = tokio::time::timeout(Duration::from_secs(/*secs*/ 10), attempt) => {
                    result.wrap_err("Still reconnecting to the local daemon. Select the conversation again.")
                }
            }
        };
        let result = self.wait_for_opening_task(tui, selection).await?;
        backends.background_reconnects.remove(&owner);
        Ok(self
            .finish_background_reconnect(backends, owner, result??)
            .await)
    }
}
