//! Opens the internal Cloud preview with the selected ChatGPT credentials and local transport policy.

use super::CloudTitleClient;
use super::start_worker;
use crate::AppServerClient;
use crate::legacy_core::config::Config;
use codex_app_server_protocol as protocol;
use codex_cloud_client as cloud;
use codex_config::CloudConfigBundleLoader;
use codex_config::ConfigLoadOptions;
use codex_config::ConfigRequirementsToml;
use codex_config::LoaderOverrides;
use codex_login::AuthConfig;
use codex_login::CodexAuth;
use codex_login::token_data::parse_jwt_expiration;
use codex_protocol::account::PlanType;
use color_eyre::eyre::Result;
use color_eyre::eyre::bail;
use color_eyre::eyre::eyre;

const ORIGIN: &str = "https://codex-cloud-backend.chatgpt.com";

/// Validate client requirements before connecting to the hosted executor.
pub fn validate_cli_config(config: &Config) -> Result<()> {
    if codex_login::is_workload_identity_selected() {
        bail!("Cloud is unavailable with workload identity");
    }
    config.config_layer_stack.ensure_config_server_applied()?;
    client_requirements(config.config_layer_stack.requirements_toml().clone())?;
    if config.chatgpt_base_url != codex_model_provider::DEFAULT_CHATGPT_BASE_URL {
        bail!("Cloud requires the production ChatGPT backend");
    }
    Ok(())
}

fn client_requirements(mut requirements: ConfigRequirementsToml) -> Result<ConfigRequirementsToml> {
    // The native workspace bundle targets local execution. Cloud selects its
    // own task policy. Check device layers separately before connecting.
    let mut features = requirements.feature_requirements.take();
    requirements.hooks = None;
    requirements.apps = None;
    requirements.rules = None;
    requirements.auto_review = None;
    requirements.guardian_policy_config = None;
    let mut requirements = device_client_requirements(requirements)?;

    // Hooks run on the executor. Other features can configure the client's
    // credential store or HTTP transport, so compare them across reloads.
    if let Some(features) = features.as_mut() {
        features.entries.remove("hooks");
        features.entries.remove("codex_hooks");
    }
    requirements.feature_requirements = features.filter(|features| !features.is_empty());
    Ok(requirements)
}

fn device_client_requirements(
    mut requirements: ConfigRequirementsToml,
) -> Result<ConfigRequirementsToml> {
    requirements.allowed_sandbox_modes = None;
    requirements.allowed_web_search_modes = None;
    requirements.computer_use = None;
    requirements.windows = None;
    let mut remaining = requirements.clone();
    remaining.allowed_login_methods = None;
    remaining.allowed_chatgpt_workspaces = None;
    remaining.cli_auth_credentials_store = None;
    // Compare command network settings across reloads. Client traffic needs a separate permit.
    remaining.clear_network();
    if !remaining.is_empty() {
        bail!("Cloud cannot enforce managed execution requirements");
    }
    Ok(requirements)
}

/// Checks managed policy for the same credential used by the Cloud connection.
pub async fn connect_cli(
    config: &Config,
    loader_overrides: LoaderOverrides,
    strict_config: bool,
    load_bundle: impl AsyncFnOnce(
        AuthConfig,
        &CodexAuth,
        &ConfigRequirementsToml,
    ) -> std::io::Result<CloudConfigBundleLoader>,
) -> Result<AppServerClient> {
    validate_cli_config(config)?;
    connect_with_policy(config, async |storage, auth| {
        let original = config.config_layer_stack.requirements_toml();
        let cloud_config_bundle = load_bundle(storage.clone(), auth, original).await?;
        let (current, layers) = codex_config::loader::load_managed_requirements_with_layers(
            codex_exec_server::LOCAL_FS.as_ref(),
            config.codex_home.as_path(),
            ConfigLoadOptions {
                loader_overrides,
                strict_config,
                cloud_config_bundle,
            },
        )
        .await?;
        let current = client_requirements(current)?;
        let device_layers = layers
            .into_iter()
            .filter(|layer| !layer.is_enterprise_managed());
        if let Some(device) = codex_config::compose_requirements(device_layers)? {
            device_client_requirements(device.into_toml())?;
        }
        if current != client_requirements(original.clone())? {
            bail!("Managed Cloud login requirements changed. Reopen Codex to reload them.");
        }
        Ok(())
    })
    .await
}

async fn connect_with_policy(
    config: &Config,
    check_policy: impl AsyncFnOnce(&AuthConfig, &CodexAuth) -> Result<()>,
) -> Result<AppServerClient> {
    // The preview borrows Local's policy without owning credential updates.
    let factory = config.http_client_factory();
    let policy = factory.network_policy().clone().for_current_account();
    let factory = factory.with_network_policy(policy);
    let storage = config.auth_config();
    let auth = storage
        .load_auth(/*enable_codex_api_key_env*/ false)
        .await?
        .ok_or_else(|| eyre!("Sign in with ChatGPT and reopen Codex to use Cloud."))?;
    if !auth.is_chatgpt_auth() || auth.is_fedramp_account() {
        bail!("This account is not supported by the cloud conversation preview.");
    }
    check_policy(&storage, &auth).await?;
    let account_id = auth
        .get_account_id()
        .ok_or_else(|| eyre!("Cloud requires a selected account."))?;
    let token = auth.get_token()?;
    if let Ok(Some(expires)) = parse_jwt_expiration(&token)
        && std::time::SystemTime::from(expires) <= std::time::SystemTime::now()
    {
        bail!("Your ChatGPT credential expired. Reopen Codex to reconnect.");
    }
    let origin = ORIGIN.parse()?;
    let permit = factory.network_policy().acquire(&origin)?;
    let credentials = cloud::Credentials::new(&token, &account_id)?;
    let client = cloud::Client::new(&factory, ORIGIN, credentials)?;
    let title_client = CloudTitleClient::new(
        factory,
        &auth,
        account_id.clone(),
        config.chatgpt_backend_url(),
    )
    .ok();
    Ok(start_worker(
        client,
        super::idle::Login {
            storage,
            mode: auth.api_auth_mode(),
            token,
            account: account_id,
            permit,
        },
        protocol::GetAccountResponse {
            user_id: auth.get_chatgpt_user_id(),
            account: Some(protocol::Account::Chatgpt {
                email: auth.get_account_email(),
                plan_type: auth.account_plan_type().unwrap_or(PlanType::Unknown),
                workspace_name: None,
            }),
            requires_openai_auth: true,
            workspace_routing: None,
        },
        title_client,
    ))
}
