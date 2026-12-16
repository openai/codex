//! Recheck administrative restrictions before resuming a provider on another connection.

use super::AppServerBootstrap;
use super::AppServerSession;
use super::ThreadParamsMode;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::ConfigReadParams;
use codex_app_server_protocol::ConfigRequirements;
use codex_app_server_protocol::ConfigRequirementsReadResponse;
use codex_features::Feature;
use serde_json::Value;
use std::collections::HashMap;
use std::time::Duration;

// Only the origin kind matters. Server paths can belong to a different operating system.
#[derive(serde::Deserialize)]
struct PolicyConfig {
    config: codex_app_server_protocol::Config,
    origins: HashMap<String, Value>,
}

pub(super) fn required(requirements: Option<&ConfigRequirements>) -> Option<bool> {
    requirements?
        .feature_requirements
        .as_ref()?
        .get(Feature::TuiExtensionsStatusLine.key())
        .copied()
}

impl AppServerBootstrap {
    /// Startup already reads effective config. On a connection change, keep the user's
    /// startup choice and check only whether the destination forbids provider reads.
    pub(crate) async fn check_managed_statusline(
        &mut self,
        session: &mut AppServerSession,
        enabled_at_startup: bool,
    ) {
        if !enabled_at_startup
            || self.required_statusline_enabled.is_some()
            || session.thread_params_mode() == ThreadParamsMode::Cloud
        {
            return;
        }
        self.required_statusline_enabled =
            session.statusline_policy(/*read_requirements*/ false).await;
    }
}

impl AppServerSession {
    /// Returning to a loaded conversation skips bootstrap, including its requirements read.
    pub(crate) async fn loaded_statusline_blocked(&mut self, enabled_at_startup: bool) -> bool {
        enabled_at_startup
            && self.thread_params_mode() != ThreadParamsMode::Cloud
            && self.statusline_policy(/*read_requirements*/ true).await == Some(false)
    }

    async fn statusline_policy(&mut self, read_requirements: bool) -> Option<bool> {
        let read = async {
            let client = self.request_handle();
            if read_requirements {
                let response = client
                    .request_typed::<ConfigRequirementsReadResponse>(
                        ClientRequest::ConfigRequirementsRead {
                            request_id: self.next_request_id(),
                            params: None,
                        },
                    )
                    .await?;
                if let Some(enabled) = required(response.requirements.as_ref()) {
                    return Ok(Some(enabled));
                }
            }
            let response = client
                .request_typed::<PolicyConfig>(ClientRequest::ConfigRead {
                    request_id: self.next_request_id(),
                    params: ConfigReadParams {
                        include_layers: false,
                        exclude_origins: None,
                        cwd: None,
                    },
                })
                .await?;
            let key = Feature::TuiExtensionsStatusLine.key();
            let managed = response
                .origins
                .get(&format!("features.{key}"))
                .is_some_and(crate::config_update::is_legacy_managed_layer);
            Ok::<_, color_eyre::Report>(managed.then(|| {
                response
                    .config
                    .additional
                    .get("features")
                    .and_then(|features| features.get(key))
                    .and_then(Value::as_bool)
                    == Some(true)
            }))
        };
        match tokio::time::timeout(Duration::from_secs(/*secs*/ 2), read).await {
            Ok(Ok(policy)) => policy,
            _ => {
                tracing::warn!(
                    "Could not verify managed status line settings, using the built-in footer"
                );
                Some(false)
            }
        }
    }
}
