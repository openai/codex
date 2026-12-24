//! Maps the signed-in account catalog to Cloud picker data without consulting local installations.

use codex_app_server_protocol::JSONRPCErrorError;
use codex_app_server_protocol::MarketplaceInterface;
use codex_app_server_protocol::PluginInstalledResponse;
use codex_app_server_protocol::PluginMarketplaceEntry;
use codex_app_server_protocol::PluginSource;
use codex_app_server_protocol::PluginSummary;
use codex_core_plugins::remote::AccountSkillCatalog;
use codex_core_plugins::remote::RemotePluginServiceConfig;
use codex_core_plugins::remote::fetch_cloud_account_skills;
use codex_core_plugins::remote::fetch_cloud_installed_plugin_marketplaces;
use codex_http_client::HttpClientFactory;
use codex_login::CodexAuth;

/// Installed plugins and uploaded skills for a signed-in Cloud account.
pub(super) struct AccountPluginCatalog {
    service: RemotePluginServiceConfig,
}

impl AccountPluginCatalog {
    pub async fn builtin_skill_files(
        &self,
        auth: &CodexAuth,
        uris: &[String],
    ) -> Result<Vec<String>, JSONRPCErrorError> {
        codex_core_plugins::remote::fetch_cloud_builtin_skill_files(&self.service, auth, uris)
            .await
            .map_err(|_| internal_error("Could not load the selected built-in skill files."))
    }

    pub async fn uploaded_skills(
        &self,
        auth: &CodexAuth,
    ) -> Result<AccountSkillCatalog, JSONRPCErrorError> {
        fetch_cloud_account_skills(&self.service, auth)
            .await
            .map_err(|_| internal_error("Could not load your ChatGPT account skills."))
    }

    pub fn new(
        chatgpt_base_url: String,
        factory: HttpClientFactory,
        product_sku: Option<String>,
    ) -> Self {
        Self {
            service: RemotePluginServiceConfig::new(
                chatgpt_base_url,
                factory.with_sensitive_header_protection(),
                product_sku,
            ),
        }
    }

    pub async fn installed(
        &self,
        auth: &CodexAuth,
    ) -> Result<PluginInstalledResponse, JSONRPCErrorError> {
        let marketplaces = fetch_cloud_installed_plugin_marketplaces(&self.service, auth)
            .await
            .map_err(|_| internal_error("Could not load your ChatGPT account plugins."))?;
        Ok(PluginInstalledResponse {
            marketplaces: marketplaces
                .into_iter()
                .map(|marketplace| PluginMarketplaceEntry {
                    name: marketplace.name,
                    path: None,
                    interface: Some(MarketplaceInterface {
                        display_name: Some(marketplace.display_name),
                    }),
                    plugins: marketplace
                        .plugins
                        .into_iter()
                        .map(|plugin| PluginSummary {
                            id: plugin.id,
                            remote_plugin_id: Some(plugin.remote_plugin_id),
                            version: plugin.version,
                            local_version: None,
                            installed_path: None,
                            name: plugin.name,
                            share_context: None,
                            source: PluginSource::Remote,
                            installed: plugin.installed,
                            installed_at: plugin.installed_at.map(|date| date.timestamp()),
                            enabled: plugin.enabled,
                            install_policy: plugin.install_policy,
                            install_policy_source: plugin.install_policy_source,
                            must_show_installation_interstitial: plugin
                                .must_show_installation_interstitial,
                            auth_policy: plugin.auth_policy,
                            availability: plugin.availability,
                            disabled_reason: plugin.disabled_reason,
                            eligible_plan_types: plugin.eligible_plan_types,
                            interface: plugin.interface,
                            keywords: plugin.keywords,
                        })
                        .collect(),
                })
                .collect(),
            marketplace_load_errors: Vec::new(),
        })
    }
}

pub(super) fn internal_error(message: &str) -> JSONRPCErrorError {
    JSONRPCErrorError {
        code: -32603,
        message: message.into(),
        data: None,
    }
}
