//! Allocate the fork once, then prepare its view before selecting it.

use super::AppServerSession;
use super::AppServerStartedThread;
use super::Config;
use super::HistoryHydrationScope;
use super::LocalSettings;
use super::PreparedNavigation;
use super::ResumeModelSettings;
use super::ThreadId;
use codex_app_server_client::AppServerRequestHandle;
use color_eyre::Result;
use color_eyre::eyre::eyre;

impl AppServerSession {
    pub(super) async fn fork_cloud_thread(
        &mut self,
        local_settings: &LocalSettings,
        config: Config,
        parent: ThreadId,
        last_turn_id: Option<String>,
    ) -> Result<AppServerStartedThread> {
        let AppServerRequestHandle::Cloud(handle) = self.request_handle() else {
            return Err(eyre!("Cloud connection unavailable"));
        };
        let id = handle
            .fork_thread(parent.to_string(), last_turn_id)
            .await
            .map_err(|err| super::bootstrap_request_error("Cloud fork failed", err))?;
        let child = ThreadId::from_string(&id)
            .ok()
            .filter(|id| *id != parent)
            .ok_or_else(|| {
                eyre!("Cloud returned an invalid fork ID. Check your chats before retrying.")
            })?;
        // Only a failed creation can enter archived-source recovery. Repeating the
        // fork after an activation or history error would allocate another child.
        let mut fork = async {
            let PreparedNavigation::Cloud(prepared) = self
                .prepare_thread_for_navigation(
                    local_settings,
                    config,
                    child,
                    ResumeModelSettings::RestoreFromThread,
                    HistoryHydrationScope::PreparedCloud,
                    Some(parent),
                )
                .await?
            else {
                return Err(eyre!("Cloud connection unavailable"));
            };
            self.commit_cloud_navigation(*prepared).await
        }
        .await
        .map_err(|err| eyre!("Fork created. To open it, run codex --cloud resume {child}.\n{err}"))?
        .thread;
        fork.session.forked_from_id = Some(parent);
        Ok(fork)
    }
}
