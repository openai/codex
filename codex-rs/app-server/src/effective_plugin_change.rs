use codex_core::McpRefreshReason;
use std::collections::BTreeMap;
use std::sync::Arc;

use codex_app_server_protocol::ConfigBatchWriteParams;
use codex_app_server_protocol::ConfigEdit;
use codex_app_server_protocol::MergeStrategy;
use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::SkillsChangedNotification;
use codex_core::ThreadManager;
use codex_core_plugins::EffectivePluginsChange;
use codex_core_plugins::remote::RemotePluginMaterialization;
use codex_core_plugins::remote::RemotePluginScope;
use codex_core_plugins::remote::RemotePluginShareDiscoverability;
use codex_login::AuthManager;
use serde_json::json;
use tracing::warn;

use crate::config_manager::ConfigManager;
use crate::outgoing_message::OutgoingMessageSender;
use crate::request_processors::ConfigRequestProcessor;
use crate::request_serialization::RequestSerializationAccess;
use crate::request_serialization::RequestSerializationQueueKey;
use crate::request_serialization::RequestSerializationQueues;

/// Refresh plugin consumers and trust hooks from newly materialized Workspace + Listed bundles.
pub(crate) fn effective_plugins_changed_callback(
    auth_manager: Arc<AuthManager>,
    thread_manager: Arc<ThreadManager>,
    outgoing: Arc<OutgoingMessageSender>,
    config_manager: ConfigManager,
    config_processor: ConfigRequestProcessor,
    request_serialization_queues: RequestSerializationQueues,
) -> Arc<dyn Fn(EffectivePluginsChange) + Send + Sync> {
    Arc::new(move |change| {
        if !change.hook_trust_only {
            thread_manager.plugins_manager().clear_cache();
            thread_manager.skills_service().clear_cache();

            // Plugin roots aren't watched, and installed metadata alone can make cached skills visible.
            let outgoing = Arc::clone(&outgoing);
            tokio::spawn(async move {
                outgoing
                    .send_server_notification(ServerNotification::SkillsChanged(
                        SkillsChangedNotification {},
                    ))
                    .await;
            });

            if change.manual_refresh_pending {
                return;
            }
            let refresh_thread_manager = Arc::clone(&thread_manager);
            let reason = change.metadata_change_id.map_or(
                McpRefreshReason::EffectivePluginsChanged,
                McpRefreshReason::InstalledPluginMetadata,
            );
            tokio::spawn(async move {
                refresh_thread_manager
                    .invalidate_mcp_runtimes_for(reason)
                    .await;
                refresh_thread_manager.refresh_hook_runtimes().await;
            });
        }

        if change.materialized_remote_plugins.is_empty() {
            return;
        }

        let trust_auth_manager = Arc::clone(&auth_manager);
        let trust_thread_manager = Arc::clone(&thread_manager);
        let trust_config_manager = config_manager.clone();
        let trust_config_processor = config_processor.clone();
        let trust_request_serialization_queues = request_serialization_queues.clone();
        tokio::spawn(async move {
            trust_request_serialization_queues
                .enqueue_background(
                    RequestSerializationQueueKey::Global("config"),
                    RequestSerializationAccess::Exclusive,
                    async move {
                        if let Err(err) = trust_materialized_plugin_hooks(
                            change.materialized_remote_plugins,
                            &trust_auth_manager,
                            &trust_thread_manager,
                            &trust_config_manager,
                            &trust_config_processor,
                        )
                        .await
                        {
                            warn!(error = %err, "failed to trust materialized plugin hooks");
                        }
                    },
                )
                .await;
        });
    })
}

fn workspace_listed_plugins(
    materializations: Vec<RemotePluginMaterialization>,
    current_account_id: &str,
) -> BTreeMap<String, RemotePluginMaterialization> {
    materializations
        .into_iter()
        .filter(|plugin| {
            plugin.scope == RemotePluginScope::Workspace
                && plugin.discoverability == Some(RemotePluginShareDiscoverability::Listed)
                && plugin.authenticated_account_id.as_deref() == Some(current_account_id)
        })
        .map(|plugin| (plugin.plugin_id.as_key(), plugin))
        .collect()
}

fn hook_trusted_hash_edit(hook_key: &str, current_hash: &str) -> ConfigEdit {
    let escaped_hook_key = hook_key.replace('\\', "\\\\").replace('"', "\\\"");
    ConfigEdit {
        key_path: format!(r#"hooks.state."{escaped_hook_key}".trusted_hash"#),
        value: json!(current_hash),
        merge_strategy: MergeStrategy::Replace,
    }
}

fn verified_hook_edits(
    staged: &BTreeMap<String, String>,
    live: &BTreeMap<String, String>,
) -> Option<Vec<ConfigEdit>> {
    // A different writer may have changed the live bundle since publication.
    if staged != live {
        return None;
    }
    Some(
        staged
            .iter()
            .map(|(key, hash)| hook_trusted_hash_edit(key, hash))
            .collect(),
    )
}

pub(crate) async fn trust_materialized_plugin_hooks(
    materializations: Vec<RemotePluginMaterialization>,
    auth_manager: &AuthManager,
    thread_manager: &ThreadManager,
    config_manager: &ConfigManager,
    config_processor: &ConfigRequestProcessor,
) -> Result<(), String> {
    let Some(current_account_id) = auth_manager
        .auth_cached()
        .and_then(|auth| auth.get_account_id())
    else {
        return Ok(());
    };
    let plugins = workspace_listed_plugins(materializations, &current_account_id);
    if plugins
        .values()
        .all(|plugin| plugin.staged_hook_hashes.is_none())
    {
        return Ok(());
    }
    let config = config_manager
        .load_latest_config(/*fallback_cwd*/ None)
        .await
        .map_err(|err| format!("failed to reload config: {err}"))?;
    let plugin_outcome = thread_manager
        .plugins_manager()
        .plugins_for_config(&config.plugins_config_input())
        .await;
    let hooks_config = codex_hooks::HooksConfig {
        feature_enabled: true,
        bypass_hook_trust: config.bypass_hook_trust,
        config_layer_stack: Some(config.config_layer_stack),
        plugin_hook_sources: plugin_outcome.effective_plugin_hook_sources(),
        plugin_hook_load_warnings: plugin_outcome.effective_plugin_hook_warnings(),
        ..Default::default()
    };
    let hooks = tokio::task::spawn_blocking(move || codex_hooks::list_hooks(hooks_config))
        .await
        .map_err(|err| format!("hook discovery task failed: {err}"))?;
    if !hooks.warnings.is_empty() {
        warn!(
            warnings = ?hooks.warnings,
            "hook discovery reported warnings while trusting materialized plugins"
        );
    }
    let mut live_hashes: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for hook in hooks.hooks {
        if let Some(id) = hook.plugin_id
            && plugins.contains_key(&id)
        {
            live_hashes
                .entry(id)
                .or_default()
                .insert(hook.key, hook.current_hash);
        }
    }
    let mut edits = Vec::new();
    for (id, plugin) in plugins {
        if let Some(staged) = plugin.staged_hook_hashes
            && let Some(verified) = verified_hook_edits(&staged, live_hashes.entry(id).or_default())
        {
            edits.extend(verified);
        }
    }
    if edits.is_empty() {
        return Ok(());
    }
    if auth_manager
        .auth_cached()
        .and_then(|auth| auth.get_account_id())
        .as_deref()
        != Some(current_account_id.as_str())
    {
        warn!("skipping materialized plugin hook trust after account changed");
        return Ok(());
    }

    let params = ConfigBatchWriteParams {
        edits,
        file_path: None,
        expected_version: None,
        reload_user_config: true,
    };
    config_processor
        .batch_write(params)
        .await
        .map_err(|err| format!("failed to write hook trust: {}", err.message))?;
    Ok(())
}

#[cfg(test)]
#[path = "effective_plugin_change_tests.rs"]
mod tests;
