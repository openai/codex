use super::Config;
use super::ConfigTomlLoadResult;
use super::ManagedFeatures;
use super::bootstrap_http_client_factory;
use super::configured_chatgpt_base_url;
use codex_config::types::AuthKeyringBackendKind;
use codex_features::Feature;
use codex_features::FeatureConfigSource;
use codex_features::FeatureOverrides;
use codex_features::Features;
use codex_login::AuthConfig;
use codex_login::AuthRouteConfig;
use codex_model_provider::ChatgptBaseUrl;
use std::path::Path;

impl Config {
    pub fn auth_keyring_backend_kind(&self) -> AuthKeyringBackendKind {
        auth_keyring_backend_kind_from_secret_auth_storage(
            self.features.enabled(Feature::SecretAuthStorage),
        )
    }

    pub fn auth_config(&self) -> AuthConfig {
        AuthConfig {
            codex_home: self.codex_home.to_path_buf(),
            auth_credentials_store_mode: self.cli_auth_credentials_store_mode,
            keyring_backend_kind: self.auth_keyring_backend_kind(),
            forced_login_method: self.forced_login_method,
            chatgpt_base_url: match self.chatgpt_backend_url() {
                ChatgptBaseUrl::Default => None,
                ChatgptBaseUrl::Configured(url) => Some(url),
            },
            forced_chatgpt_workspace_id: self.forced_chatgpt_workspace_id.clone(),
            managed_auth_policy: self.config_layer_stack.requirements().managed_auth_policy(),
            auth_route_config: self.auth_route_config(),
        }
    }
}

/// Builds authentication settings from the locally resolved bootstrap config.
///
/// Use this before fetching cloud requirements, when a full [`Config`] is not
/// yet available. Preserves the configured credential store, keyring backend,
/// ChatGPT base URL, auth routing, and managed login/workspace restrictions.
pub fn bootstrap_auth_config(
    codex_home: &Path,
    bootstrap_config: &ConfigTomlLoadResult,
) -> std::io::Result<AuthConfig> {
    let config = &bootstrap_config.config_toml;
    let requirements = bootstrap_config.config_layer_stack.requirements();
    // Empty legacy workspace settings mean unrestricted, not an empty allowlist.
    let forced_chatgpt_workspace_id = config
        .forced_chatgpt_workspace_id
        .clone()
        .map(|workspaces| {
            workspaces
                .into_vec()
                .into_iter()
                .map(|workspace| workspace.trim().to_string())
                .filter(|workspace| !workspace.is_empty())
                .collect::<Vec<_>>()
        })
        .filter(|workspaces| !workspaces.is_empty());
    let features = bootstrap_features(bootstrap_config)?;
    let mut auth_config = AuthConfig {
        codex_home: codex_home.to_path_buf(),
        auth_credentials_store_mode: config.cli_auth_credentials_store.unwrap_or_default(),
        keyring_backend_kind: auth_keyring_backend_kind_from_secret_auth_storage(
            features.enabled(Feature::SecretAuthStorage),
        ),
        forced_login_method: config.forced_login_method,
        chatgpt_base_url: configured_chatgpt_base_url(config, &bootstrap_config.config_layer_stack)
            .map(str::to_owned),
        forced_chatgpt_workspace_id,
        managed_auth_policy: requirements.managed_auth_policy(),
        auth_route_config: AuthRouteConfig::from_http_client_factory(
            bootstrap_http_client_factory(&features),
        ),
    };
    if let Some(required) = requirements.cli_auth_credentials_store.as_ref() {
        auth_config.auth_credentials_store_mode = required.value;
    }
    auth_config.validate()?;
    Ok(auth_config)
}

/// Resolve the auth keyring backend from a partially loaded bootstrap config.
///
/// This is intended for startup paths that must read auth before managed cloud
/// requirements can be loaded and before a full [`Config`] exists.
pub fn resolve_bootstrap_auth_keyring_backend_kind(
    bootstrap_config: &ConfigTomlLoadResult,
) -> std::io::Result<AuthKeyringBackendKind> {
    Ok(auth_keyring_backend_kind_from_secret_auth_storage(
        bootstrap_features(bootstrap_config)?.enabled(Feature::SecretAuthStorage),
    ))
}

fn bootstrap_features(bootstrap_config: &ConfigTomlLoadResult) -> std::io::Result<ManagedFeatures> {
    let config_toml = &bootstrap_config.config_toml;
    let features = Features::from_sources(
        FeatureConfigSource {
            features: config_toml.features.as_ref(),
            experimental_use_unified_exec_tool: config_toml.experimental_use_unified_exec_tool,
        },
        FeatureConfigSource::default(),
        FeatureOverrides::default(),
    );
    ManagedFeatures::from_configured_with_policy(
        features,
        bootstrap_config
            .config_layer_stack
            .requirements()
            .feature_requirements
            .clone(),
        &mut Vec::new(),
        bootstrap_config.config_layer_stack.feature_policy(),
    )
}

fn auth_keyring_backend_kind_from_secret_auth_storage(
    secret_auth_storage_enabled: bool,
) -> AuthKeyringBackendKind {
    if secret_auth_storage_enabled {
        AuthKeyringBackendKind::Secrets
    } else {
        AuthKeyringBackendKind::Direct
    }
}

#[cfg(test)]
#[path = "auth_keyring_tests.rs"]
mod tests;
