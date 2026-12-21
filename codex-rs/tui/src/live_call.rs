//! Pair the local CLI's Live offer with its bootstrap.
//! Voice uses the ChatGPT gateway independently of the coding provider.
//! Only an embedded app-server can admit the observer. Remote workspaces keep
//! their own execution model even when audio devices are on this machine.

use crate::app_server_session::AppServerSession;
use crate::legacy_core::config::Config;
use codex_app_server_protocol::Thread;
use codex_realtime_webrtc::CallBootstrap;

pub(super) const MODEL: &str = "gpt-live-1.1-codex";

pub(crate) struct LiveCall {
    pub(super) gateway: String,
    pub(crate) bootstrap: CallBootstrap,
}

impl LiveCall {
    pub(crate) fn for_thread(
        config: &Config,
        server: &AppServerSession,
        thread: &Thread,
        gate_enabled: impl FnOnce() -> bool,
    ) -> Option<Self> {
        if !server.uses_embedded_app_server() || server.uses_remote_workspace() {
            return None;
        }
        let gateway = codex_app_server_client::cli_voice_gateway(&config.chatgpt_base_url)?;
        gate_enabled().then(|| Self {
            gateway,
            bootstrap: CallBootstrap::new(&thread.id, MODEL),
        })
    }
}
