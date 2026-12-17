//! Opens the internal Cloud preview with the selected ChatGPT credentials and local transport policy.

use super::AccountPluginCatalog;
use super::CloudRecoverySignInChanged;
use super::CloudTitleClient;
use super::start_worker;
use super::thread_title::resolve_backend_url;
use crate::AppServerClient;
use crate::RequestResult;
use crate::legacy_core::config::Config;
use codex_app_server_protocol as protocol;
use codex_cloud_client as cloud;
use codex_config::CloudConfigBundleLoader;
use codex_config::ConfigLayerSource;
use codex_config::ConfigLoadOptions;
use codex_config::ConfigRequirementsToml;
use codex_config::LoaderOverrides;
use codex_login::AuthConfig;
use codex_login::CodexAuth;
use codex_login::token_data::parse_jwt_expiration;
use codex_protocol::account::PlanType;
use codex_protocol::auth::AuthMode;
use color_eyre::eyre::Result;
use color_eyre::eyre::bail;
use color_eyre::eyre::eyre;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

const ORIGIN: &str = "https://codex-cloud-backend.chatgpt.com";

/// Reads account installations against the same selected identity as the Cloud thread.
pub(crate) struct CloudPluginCatalog {
    pub(super) login: Arc<super::idle::Login>,
    auth: CodexAuth,
    catalog: Option<AccountPluginCatalog>,
}

impl CloudPluginCatalog {
    pub(crate) async fn uploaded_skills(
        &self,
    ) -> Result<codex_core_plugins::remote::AccountSkillCatalog> {
        let account_changed =
            |_| eyre!("Your ChatGPT sign-in changed. Reopen Cloud to load skills.");
        let catalog = self
            .catalog
            .as_ref()
            .ok_or_else(|| eyre!("Could not load your ChatGPT account skills."))?;
        let auth = self.current_auth().await.map_err(account_changed)?;
        let response = catalog.uploaded_skills(&auth).await;
        self.current_auth().await.map_err(account_changed)?;
        Ok(response
            .inspect_err(|_| tracing::warn!("Cloud skill discovery failed"))
            .unwrap_or_default())
    }

    pub(crate) fn supports_recovery(&self) -> bool {
        self.login.supports_recovery()
    }

    /// Preview clients remain bound to their original token even when the independent
    /// plugin catalog can use refreshed credentials for the same account.
    pub(crate) async fn bound_login_is_current(&self) -> bool {
        self.current_token_matches(&self.login.token).await
    }

    /// Require the exact saved credential, including after a refresh for the same login.
    pub(crate) async fn current_token_matches(&self, token: &str) -> bool {
        self.current_token().await.is_ok_and(|saved| saved == token)
    }

    pub(super) async fn current_token(&self) -> Result<String> {
        self.login.permit.check()?;
        let token = self.current_auth().await?.get_token()?;
        self.login.permit.check()?;
        Ok(token)
    }

    pub(super) async fn builtin_skill_files(&self, uris: &[String]) -> Result<Vec<String>> {
        let changed = |_| {
            super::PreflightRejection(
                "Reopen Cloud to load skills with your current ChatGPT sign-in.",
            )
        };
        let catalog = self.catalog.as_ref().ok_or(super::PreflightRejection(
            "Could not load your ChatGPT account skills.",
        ))?;
        let auth = self.current_auth().await.map_err(changed)?;
        let files = catalog.builtin_skill_files(&auth, uris).await;
        self.current_auth().await.map_err(changed)?;
        files.map_err(|_| {
            super::PreflightRejection(
            "Could not load the selected ChatGPT skill as text. Try again or remove the mention.",
        ).into()
        })
    }

    async fn current_auth(&self) -> io::Result<CodexAuth> {
        let changed = || io::Error::other(CloudRecoverySignInChanged);
        let auth = self
            .login
            .storage
            .load_auth_with_cached_auth(
                /*enable_codex_api_key_env*/ false,
                Some(&[self.login.mode]),
                Some(&self.auth),
            )
            .await
            .map_err(|_| io::Error::other("Could not read your ChatGPT sign-in."))?
            .ok_or_else(changed)?;
        let token = auth.get_token().map_err(|_| changed())?;
        if matches!(
            self.login.mode,
            AuthMode::Chatgpt | AuthMode::ChatgptAuthTokens
        ) && self
            .auth
            .get_token_data()
            .map_err(|_| changed())?
            .login_owner_id
            != auth.get_token_data().map_err(|_| changed())?.login_owner_id
        {
            return Err(changed());
        }
        let same_login = token == self.login.token
            || (matches!(
                self.login.mode,
                AuthMode::Chatgpt | AuthMode::ChatgptAuthTokens
            ) && self.auth.get_chatgpt_user_id().is_some_and(|user| {
                !user.trim().is_empty() && auth.get_chatgpt_user_id() == Some(user)
            }));
        (auth.is_chatgpt_auth()
            && !auth.is_fedramp_account()
            && auth.get_account_id().as_deref() == Some(self.login.account.as_str())
            && same_login
            && match parse_jwt_expiration(&token) {
                Ok(expiry) => {
                    expiry.is_none_or(|expiry| SystemTime::from(expiry) > SystemTime::now())
                }
                Err(_) => self.login.mode == AuthMode::PersonalAccessToken,
            })
        .then_some(auth)
        .ok_or_else(changed)
    }

    pub(crate) async fn installed(&self) -> io::Result<RequestResult> {
        use super::account_plugins::internal_error as invalid;

        let Some(catalog) = &self.catalog else {
            return Ok(Err(invalid("Could not load your ChatGPT account plugins.")));
        };
        let auth = self.current_auth().await?;
        let response = catalog.installed(&auth).await;
        self.current_auth().await?;
        Ok(response.and_then(|plugins| {
            serde_json::to_value(plugins)
                .map_err(|_| invalid("Invalid Cloud plugin catalog response."))
        }))
    }
}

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
    requirements.additional_developer_instructions = None;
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
    // Cloud rejects workload identity. Local grant routes cannot affect its login.
    requirements.workload_grants = None;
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
    let user_config_files = config
        .config_layer_stack
        .layers_low_to_high()
        .filter_map(|layer| match &layer.name {
            ConfigLayerSource::User { file, .. } if !loader_overrides.ignore_user_config => {
                Some(file.to_path_buf())
            }
            _ => None,
        })
        .collect();
    connect_with_policy(config, user_config_files, async |storage, auth| {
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
    user_config_files: Vec<PathBuf>,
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
    let backend_url = config.chatgpt_backend_url();
    let title_client =
        CloudTitleClient::new(factory.clone(), &auth, account_id.clone(), &backend_url).ok();
    let catalog = resolve_backend_url(&auth, &backend_url).ok().map(|url| {
        AccountPluginCatalog::new(url.into(), factory, config.apps_mcp_product_sku.clone())
    });
    Ok(start_worker(
        client,
        CloudPluginCatalog {
            login: Arc::new(super::idle::Login {
                storage,
                mode: auth.api_auth_mode(),
                token,
                account: account_id,
                permit,
            }),
            auth: auth.clone(),
            catalog,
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
        user_config_files,
    ))
}

#[cfg(test)]
#[path = "auth_tests.rs"]
pub(super) mod tests;
