mod auth;
mod auth_refresh;
mod catalog;
mod credential_export;
mod error;
mod mantle;
mod region;
mod runtime;
mod runtime_catalog;

use std::path::PathBuf;
use std::sync::Arc;

use codex_api::ApiError;
use codex_api::Provider;
use codex_api::SharedAuthProvider;
use codex_api::TransportError;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_model_provider_info::AMAZON_BEDROCK_GPT_5_6_LUNA_MODEL_ID;
use codex_model_provider_info::AMAZON_BEDROCK_GPT_5_6_TERRA_MODEL_ID;
use codex_model_provider_info::AMAZON_BEDROCK_RUNTIME_GLOBAL_GPT_5_6_LUNA_MODEL_ID;
use codex_model_provider_info::AMAZON_BEDROCK_RUNTIME_GLOBAL_GPT_5_6_TERRA_MODEL_ID;
use codex_model_provider_info::ModelProviderAwsAuthInfo;
use codex_model_provider_info::ModelProviderInfo;
use codex_models_manager::manager::SharedModelsManager;
use codex_models_manager::manager::StaticModelsManager;
use codex_protocol::account::ProviderAccount;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result;
use codex_protocol::models::ContentItem;
use codex_protocol::models::MessagePhase;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::ModelsResponse;

use crate::ProviderCapabilities;
use crate::RemoteCompactionSupport;
use crate::auth::auth_manager_for_provider;
use crate::auth::resolve_provider_auth as resolve_configured_provider_auth;
use crate::provider::ModelProvider;
use crate::provider::ModelProviderFuture;
use crate::provider::ProviderAccountResult;
use crate::provider::ProviderAccountState;
use crate::provider::ProviderAuthRecoveryMessages;
use crate::provider::ProviderUnauthorizedRecovery;
use crate::shared_state::process_shared_state;
use auth::resolve_provider_auth as resolve_bedrock_provider_auth;
pub(crate) use auth_refresh::AwsAuthRecovery;
use catalog::normalize_bedrock_catalog;
use catalog::static_gov_model_catalog;
pub(crate) use catalog::static_model_catalog;
pub(crate) use credential_export::AwsCredentialExport;
use mantle::bedrock_mantle_runtime_base_url;
pub use mantle::is_amazon_bedrock_gov_cloud_region;
pub use mantle::is_supported_amazon_bedrock_region;
pub use region::resolve_amazon_bedrock_region;
use runtime::bedrock_runtime_base_url;
use runtime_catalog::static_runtime_model_catalog;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BedrockEndpoint {
    Mantle,
    Runtime,
}

/// Runtime provider for Amazon Bedrock's OpenAI-compatible endpoints.
#[derive(Clone, Debug)]
pub(crate) struct AmazonBedrockModelProvider {
    http_client_factory: codex_http_client::HttpClientFactory,
    pub(crate) info: ModelProviderInfo,
    aws: ModelProviderAwsAuthInfo,
    endpoint: BedrockEndpoint,
    auth_manager: Option<Arc<AuthManager>>,
    credential_export: Option<Arc<AwsCredentialExport>>,
    auth_recovery: Option<Arc<AwsAuthRecovery>>,
}

impl AmazonBedrockModelProvider {
    pub(crate) fn new(
        provider_info: ModelProviderInfo,
        auth_manager: Option<Arc<AuthManager>>,
    ) -> Self {
        let endpoint = if provider_info.is_amazon_bedrock_runtime() {
            BedrockEndpoint::Runtime
        } else {
            BedrockEndpoint::Mantle
        };
        let aws = provider_info
            .aws
            .clone()
            .unwrap_or(ModelProviderAwsAuthInfo {
                profile: None,
                region: None,
                credential_export: None,
                auth_refresh: None,
            });
        let auth_source = auth::auth_source(&provider_info, auth_manager.as_deref(), std::env::var);
        let credential_export = if auth_source == auth::BedrockAuthSource::CredentialExport {
            process_shared_state().aws_credential_export(&aws)
        } else {
            None
        };
        let uses_aws_sdk_auth = matches!(
            auth_source,
            auth::BedrockAuthSource::CredentialExport
                | auth::BedrockAuthSource::ConfiguredAwsProfile
                | auth::BedrockAuthSource::AwsSdk
        );
        let auth_recovery = if uses_aws_sdk_auth && aws.auth_refresh.is_some() {
            process_shared_state().aws_auth_recovery(&aws)
        } else {
            None
        };
        let http_client_factory = auth_manager
            .as_ref()
            .map(|manager| {
                manager
                    .http_client_factory()
                    .with_network_policy(manager.application_network_policy())
            })
            .unwrap_or_else(|| {
                codex_http_client::HttpClientFactory::new(
                    codex_http_client::OutboundProxyPolicy::ReqwestDefault,
                )
            });
        let auth_manager = auth_manager_for_provider(auth_manager, &provider_info);
        Self {
            http_client_factory,
            info: provider_info,
            aws,
            endpoint,
            auth_manager,
            credential_export,
            auth_recovery,
        }
    }

    fn auth_source(&self) -> auth::BedrockAuthSource {
        auth::auth_source(&self.info, self.auth_manager.as_deref(), std::env::var)
    }

    fn managed_auth(&self) -> Option<CodexAuth> {
        let source = self.auth_source();
        self.auth_manager
            .as_deref()
            .and_then(AuthManager::auth_cached)
            .filter(|auth| {
                matches!(
                    (source, auth),
                    (
                        auth::BedrockAuthSource::ManagedBearerToken,
                        CodexAuth::BedrockApiKey(_)
                    ) | (
                        auth::BedrockAuthSource::ManagedAccessKeys,
                        CodexAuth::BedrockAccessKeys(_)
                    )
                )
            })
    }

    fn uses_aws_auth_recovery(&self) -> bool {
        let source = self.auth_source();
        source == auth::BedrockAuthSource::CredentialExport
            || (self.auth_recovery.is_some()
                && matches!(
                    source,
                    auth::BedrockAuthSource::ConfiguredAwsProfile | auth::BedrockAuthSource::AwsSdk
                ))
    }

    async fn auth(&self) -> Option<CodexAuth> {
        match self.auth_source() {
            auth::BedrockAuthSource::CommandBearerToken => match self.auth_manager.as_ref() {
                Some(auth_manager) => auth_manager.auth().await,
                None => None,
            },
            auth::BedrockAuthSource::ManagedBearerToken
            | auth::BedrockAuthSource::ManagedAccessKeys => self.managed_auth(),
            auth::BedrockAuthSource::CredentialExport
            | auth::BedrockAuthSource::ConfiguredAwsProfile
            | auth::BedrockAuthSource::EnvBearerToken
            | auth::BedrockAuthSource::EnvAwsCredentials
            | auth::BedrockAuthSource::AwsSdk => None,
        }
    }

    async fn api_provider(&self) -> Result<Provider> {
        let mut api_provider_info = self.info.clone();
        api_provider_info.base_url = self.runtime_base_url().await?;
        api_provider_info.to_api_provider(/*auth_mode*/ None)
    }

    async fn runtime_base_url(&self) -> Result<Option<String>> {
        if let Some(base_url) = self.info.base_url.clone() {
            return Ok(Some(base_url));
        }
        let http_client_factory = self.http_client_factory.clone().with_network_policy(
            self.http_client_factory
                .network_policy()
                .clone()
                .for_current_account(),
        );
        let auth_source = self.auth_source();
        let managed_auth = self.managed_auth();
        let base_url = match self.endpoint {
            BedrockEndpoint::Mantle => {
                bedrock_mantle_runtime_base_url(
                    auth_source,
                    managed_auth.as_ref(),
                    &self.aws,
                    &http_client_factory,
                )
                .await?
            }
            BedrockEndpoint::Runtime => {
                bedrock_runtime_base_url(
                    auth_source,
                    managed_auth.as_ref(),
                    &self.aws,
                    &http_client_factory,
                )
                .await?
            }
        };
        Ok(Some(base_url))
    }

    async fn api_auth(&self) -> Result<SharedAuthProvider> {
        let http_client_factory = self.http_client_factory.clone().with_network_policy(
            self.http_client_factory
                .network_policy()
                .clone()
                .for_current_account(),
        );
        let source = self.auth_source();
        if source == auth::BedrockAuthSource::CommandBearerToken {
            let auth = self.auth().await;
            return resolve_configured_provider_auth(auth.as_ref(), &self.info);
        }

        let managed_auth = self.managed_auth();
        resolve_bedrock_provider_auth(
            source,
            managed_auth.as_ref(),
            &self.aws,
            self.endpoint,
            &http_client_factory,
        )
        .await
    }

    fn default_model_catalog(&self) -> ModelsResponse {
        match self.endpoint {
            BedrockEndpoint::Mantle => {
                let endpoint = self
                    .info
                    .base_url
                    .as_deref()
                    .and_then(|base_url| url::Url::parse(base_url).ok());
                let is_govcloud =
                    endpoint
                        .as_ref()
                        .and_then(url::Url::host_str)
                        .is_some_and(|host| {
                            host.starts_with("bedrock-mantle.us-gov-") && host.ends_with(".api.aws")
                        });
                if is_govcloud {
                    static_gov_model_catalog()
                } else {
                    static_model_catalog()
                }
            }
            BedrockEndpoint::Runtime => static_runtime_model_catalog(),
        }
    }
}

impl ModelProvider for AmazonBedrockModelProvider {
    fn info(&self) -> &ModelProviderInfo {
        &self.info
    }

    fn normalize_completed_output_item(&self, item: &mut ResponseItem) {
        // Mantle's reasoning prefix omits empty annotations on commentary.
        // Capture that form before the first replay so the prefix stays stable.
        if self.endpoint == BedrockEndpoint::Mantle
            && let ResponseItem::Message {
                role,
                phase: Some(MessagePhase::Commentary),
                content,
                ..
            } = item
            && role == "assistant"
        {
            for part in content {
                if let ContentItem::OutputText { annotations, .. } = part
                    && annotations.as_ref().is_some_and(Vec::is_empty)
                {
                    *annotations = None;
                }
            }
        }
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            reasoning_summaries: true,
            image_generation: false,
            web_search: self.endpoint == BedrockEndpoint::Mantle,
            external_web_access: false,
            remote_compaction: RemoteCompactionSupport::V2,
        }
    }

    fn approval_review_preferred_model(&self) -> &'static str {
        match self.endpoint {
            BedrockEndpoint::Mantle => AMAZON_BEDROCK_GPT_5_6_LUNA_MODEL_ID,
            BedrockEndpoint::Runtime => AMAZON_BEDROCK_RUNTIME_GLOBAL_GPT_5_6_LUNA_MODEL_ID,
        }
    }

    fn memory_extraction_preferred_model(&self) -> &'static str {
        match self.endpoint {
            BedrockEndpoint::Mantle => AMAZON_BEDROCK_GPT_5_6_LUNA_MODEL_ID,
            BedrockEndpoint::Runtime => AMAZON_BEDROCK_RUNTIME_GLOBAL_GPT_5_6_LUNA_MODEL_ID,
        }
    }

    fn memory_consolidation_preferred_model(&self) -> &'static str {
        match self.endpoint {
            BedrockEndpoint::Mantle => AMAZON_BEDROCK_GPT_5_6_TERRA_MODEL_ID,
            BedrockEndpoint::Runtime => AMAZON_BEDROCK_RUNTIME_GLOBAL_GPT_5_6_TERRA_MODEL_ID,
        }
    }

    fn auth_manager(&self) -> Option<Arc<AuthManager>> {
        match self.auth_source() {
            auth::BedrockAuthSource::CommandBearerToken
            | auth::BedrockAuthSource::ManagedBearerToken
            | auth::BedrockAuthSource::ManagedAccessKeys => self.auth_manager.clone(),
            auth::BedrockAuthSource::CredentialExport
            | auth::BedrockAuthSource::ConfiguredAwsProfile
            | auth::BedrockAuthSource::EnvBearerToken
            | auth::BedrockAuthSource::EnvAwsCredentials
            | auth::BedrockAuthSource::AwsSdk => None,
        }
    }

    fn is_recoverable_auth_error(&self, error: &TransportError) -> bool {
        matches!(
            error,
            TransportError::Http { status, .. } if *status == http::StatusCode::UNAUTHORIZED
        ) || (self.uses_aws_auth_recovery() && error::is_refreshable_auth_error(error))
    }

    fn auth_recovery_messages(&self) -> Option<ProviderAuthRecoveryMessages> {
        self.uses_aws_auth_recovery()
            .then_some(ProviderAuthRecoveryMessages {
                started: "AWS session has expired. Reauthenticating...",
                succeeded: "Signed in with AWS.",
            })
    }

    fn recover_from_unauthorized(
        &self,
    ) -> ModelProviderFuture<'_, Result<ProviderUnauthorizedRecovery>> {
        Box::pin(async move {
            if !self.uses_aws_auth_recovery() {
                return Ok(ProviderUnauthorizedRecovery::NotConfigured);
            }

            // Hold the cache guard across both steps so concurrent callers share recovery.
            let export_refresh = if let Some(exporter) = &self.credential_export {
                let refresh = exporter.begin_refresh().await;
                if refresh.is_none() {
                    // Another caller completed recovery while we were waiting.
                    return Ok(ProviderUnauthorizedRecovery::Recovered);
                }
                refresh
            } else {
                None
            };
            let network_policy = self
                .http_client_factory
                .network_policy()
                .clone()
                .for_current_account();
            let permit = network_policy
                .acquire_for_unsupported_sdk()
                .map_err(|error| CodexErr::Fatal(error.to_string()))?;
            let result: std::io::Result<()> = permit
                .run(async {
                    if let Some(recovery) = &self.auth_recovery {
                        recovery.refresh().await?;
                    }
                    if let Some(exporter) = export_refresh {
                        exporter.refresh().await?;
                    }
                    Ok(())
                })
                .await
                .map_err(|error| CodexErr::Fatal(error.to_string()))?;
            result.map_err(|error| {
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::InvalidData
                        | std::io::ErrorKind::InvalidInput
                        | std::io::ErrorKind::NotFound
                        | std::io::ErrorKind::PermissionDenied
                ) {
                    CodexErr::InvalidRequest(error.to_string())
                } else {
                    CodexErr::Io(error)
                }
            })?;
            Ok(ProviderUnauthorizedRecovery::Recovered)
        })
    }

    fn auth(&self) -> ModelProviderFuture<'_, Option<CodexAuth>> {
        Box::pin(AmazonBedrockModelProvider::auth(self))
    }

    fn account_state(&self) -> ProviderAccountResult {
        Ok(ProviderAccountState {
            account: Some(ProviderAccount::AmazonBedrock {
                uses_codex_managed_credentials: matches!(
                    self.auth_source(),
                    auth::BedrockAuthSource::ManagedBearerToken
                        | auth::BedrockAuthSource::ManagedAccessKeys
                ),
            }),
            requires_openai_auth: false,
        })
    }

    fn map_api_error(&self, error: ApiError) -> CodexErr {
        error::map_api_error(error)
    }

    fn api_provider(&self) -> ModelProviderFuture<'_, Result<Provider>> {
        Box::pin(AmazonBedrockModelProvider::api_provider(self))
    }

    fn runtime_base_url(&self) -> ModelProviderFuture<'_, Result<Option<String>>> {
        Box::pin(AmazonBedrockModelProvider::runtime_base_url(self))
    }

    fn api_auth(&self) -> ModelProviderFuture<'_, Result<SharedAuthProvider>> {
        Box::pin(AmazonBedrockModelProvider::api_auth(self))
    }

    fn models_manager(
        &self,
        _codex_home: PathBuf,
        config_model_catalog: Option<ModelsResponse>,
    ) -> SharedModelsManager {
        let origin = if config_model_catalog.is_some() {
            codex_models_manager::ModelOrigin::ExplicitConfig
        } else {
            codex_models_manager::ModelOrigin::Provider
        };
        Arc::new(StaticModelsManager::new(
            /*auth_manager*/ None,
            config_model_catalog
                .map_or_else(|| self.default_model_catalog(), normalize_bedrock_catalog),
            origin,
        ))
    }

    fn models_manager_without_cache(
        &self,
        config_model_catalog: Option<ModelsResponse>,
    ) -> SharedModelsManager {
        self.models_manager(PathBuf::new(), config_model_catalog)
    }
}

#[cfg(test)]
#[path = "error_tests.rs"]
mod error_tests;

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;

    use codex_login::auth::BedrockAccessKeysAuth;
    use codex_login::auth::BedrockApiKeyAuth;
    use codex_model_provider_info::AwsAuthRefreshConfig;
    use codex_protocol::config_types::ModelProviderAuthInfo;
    use http::HeaderValue;
    use pretty_assertions::assert_eq;

    use super::*;

    fn command_auth_provider(base_url: Option<&str>) -> ModelProviderInfo {
        let mut provider = ModelProviderInfo::create_amazon_bedrock_provider(/*aws*/ None);
        provider.base_url = base_url.map(str::to_string);
        provider.auth = Some(ModelProviderAuthInfo {
            command: "token-fetcher".to_string(),
            args: vec!["fetch".into()],
            timeout_ms: NonZeroU64::new(5_000).expect("timeout should be non-zero"),
            refresh_interval_ms: 300_000,
            cwd: std::env::current_dir()
                .expect("current directory should be available")
                .try_into()
                .expect("current directory should be absolute"),
        });
        provider
    }

    #[test]
    fn api_provider_for_bedrock_bearer_token_uses_configured_region_endpoint() {
        let region = "eu-central-1";
        let mut api_provider_info =
            ModelProviderInfo::create_amazon_bedrock_provider(/*aws*/ None);
        api_provider_info.base_url = Some(mantle::base_url(region).expect("supported region"));
        let api_provider = api_provider_info
            .to_api_provider(/*auth_mode*/ None)
            .expect("api provider should build");

        assert_eq!(
            api_provider.base_url,
            "https://bedrock-mantle.eu-central-1.api.aws/openai/v1"
        );
    }

    #[tokio::test]
    async fn command_auth_resolves_configured_and_regional_base_urls() {
        let mut provider_info = command_auth_provider(Some("https://proxy.example.com/v1"));
        provider_info.aws = Some(ModelProviderAwsAuthInfo {
            profile: Some("aws-profile-that-should-not-be-loaded".to_string()),
            region: Some("us-west-2".to_string()),
            credential_export: None,
            auth_refresh: Some(AwsAuthRefreshConfig {
                command: "aws".to_string(),
                args: vec!["login".into()],
                timeout_ms: NonZeroU64::new(1_000).expect("timeout should be non-zero"),
            }),
        });
        let provider = AmazonBedrockModelProvider::new(provider_info, /*auth_manager*/ None);

        assert_eq!(
            provider
                .runtime_base_url()
                .await
                .expect("configured base URL should resolve"),
            Some("https://proxy.example.com/v1".to_string())
        );
        assert!(
            provider
                .auth_manager()
                .expect("command auth manager should be exposed")
                .has_external_auth()
        );
        assert_eq!(
            provider.account_state(),
            Ok(ProviderAccountState {
                account: Some(ProviderAccount::AmazonBedrock {
                    uses_codex_managed_credentials: false,
                }),
                requires_openai_auth: false,
            })
        );

        let mut regional_provider_info = command_auth_provider(/*base_url*/ None);
        regional_provider_info.aws = Some(ModelProviderAwsAuthInfo {
            profile: None,
            region: Some("us-west-2".to_string()),
            credential_export: None,
            auth_refresh: None,
        });
        let regional_provider =
            AmazonBedrockModelProvider::new(regional_provider_info, /*auth_manager*/ None);

        assert_eq!(
            regional_provider
                .runtime_base_url()
                .await
                .expect("configured AWS region should resolve for command auth"),
            Some("https://bedrock-mantle.us-west-2.api.aws/openai/v1".to_string())
        );
    }

    #[tokio::test]
    async fn configured_profile_takes_precedence_over_managed_auth() {
        let managed_auth = BedrockApiKeyAuth {
            api_key: "managed-bedrock-api-key".to_string(),
            region: "us-east-1".to_string(),
        };
        let auth_manager =
            AuthManager::from_auth_for_testing(CodexAuth::BedrockApiKey(managed_auth.clone()));
        let aws = ModelProviderAwsAuthInfo {
            profile: None,
            region: Some("us-west-2".to_string()),
            credential_export: None,
            auth_refresh: Some(AwsAuthRefreshConfig {
                command: "aws".to_string(),
                args: vec!["login".into()],
                timeout_ms: NonZeroU64::new(1_000).expect("timeout should be non-zero"),
            }),
        };
        let provider = AmazonBedrockModelProvider::new(
            ModelProviderInfo::create_amazon_bedrock_provider(Some(aws.clone())),
            Some(auth_manager.clone()),
        );

        assert!(Arc::ptr_eq(
            &provider
                .auth_manager()
                .expect("managed Bedrock auth manager should be exposed"),
            &auth_manager,
        ));
        assert_eq!(
            provider.auth().await,
            Some(CodexAuth::BedrockApiKey(managed_auth))
        );
        assert_eq!(
            provider.account_state(),
            Ok(ProviderAccountState {
                account: Some(ProviderAccount::AmazonBedrock {
                    uses_codex_managed_credentials: true,
                }),
                requires_openai_auth: false,
            })
        );
        assert_eq!(
            provider
                .runtime_base_url()
                .await
                .expect("managed Bedrock region should resolve"),
            Some("https://bedrock-mantle.us-east-1.api.aws/openai/v1".to_string())
        );
        assert_eq!(
            provider
                .api_auth()
                .await
                .expect("managed Bedrock auth should resolve")
                .to_auth_headers()
                .unwrap()
                .get(http::header::AUTHORIZATION),
            Some(&HeaderValue::from_static("Bearer managed-bedrock-api-key"))
        );
        assert!(!provider.uses_aws_auth_recovery());

        let access_keys_auth_manager = AuthManager::from_auth_for_testing(
            CodexAuth::BedrockAccessKeys(BedrockAccessKeysAuth {
                access_key_id: "managed-access-key-id".to_string(),
                secret_access_key: "managed-secret-access-key".to_string(),
                session_token: None,
            }),
        );

        for auth_manager in [auth_manager, access_keys_auth_manager] {
            let configured_profile_provider = AmazonBedrockModelProvider::new(
                ModelProviderInfo::create_amazon_bedrock_provider(Some(ModelProviderAwsAuthInfo {
                    profile: Some("configured-aws-profile".to_string()),
                    ..aws.clone()
                })),
                Some(auth_manager),
            );

            assert!(configured_profile_provider.auth_manager().is_none());
            assert_eq!(configured_profile_provider.auth().await, None);
            assert_eq!(
                configured_profile_provider.account_state(),
                Ok(ProviderAccountState {
                    account: Some(ProviderAccount::AmazonBedrock {
                        uses_codex_managed_credentials: false,
                    }),
                    requires_openai_auth: false,
                })
            );
            assert_eq!(
                configured_profile_provider
                    .runtime_base_url()
                    .await
                    .expect("configured AWS profile region should resolve"),
                Some("https://bedrock-mantle.us-west-2.api.aws/openai/v1".to_string())
            );
            assert!(
                configured_profile_provider
                    .api_auth()
                    .await
                    .expect("configured AWS profile auth should resolve")
                    .to_auth_headers()
                    .unwrap()
                    .get(http::header::AUTHORIZATION)
                    .is_none()
            );
            assert!(configured_profile_provider.uses_aws_auth_recovery());
        }
    }

    #[tokio::test]
    async fn openai_auth_is_not_exposed_to_bedrock() {
        let provider = AmazonBedrockModelProvider::new(
            ModelProviderInfo::create_amazon_bedrock_provider(/*aws*/ None),
            Some(AuthManager::from_auth_for_testing(CodexAuth::from_api_key(
                "openai-api-key",
            ))),
        );

        assert!(provider.auth_manager().is_none());
        assert_eq!(provider.auth().await, None);
        assert_eq!(
            provider.account_state(),
            Ok(ProviderAccountState {
                account: Some(ProviderAccount::AmazonBedrock {
                    uses_codex_managed_credentials: false,
                }),
                requires_openai_auth: false,
            })
        );
    }

    #[test]
    fn govcloud_mantle_keeps_its_existing_tool_and_responses_modes() {
        let mut info = ModelProviderInfo::create_amazon_bedrock_provider(/*aws*/ None);
        info.base_url = Some("https://bedrock-mantle.us-gov-west-1.api.aws/openai/v1".to_string());
        let provider = AmazonBedrockModelProvider::new(info, /*auth_manager*/ None);
        let catalog = provider.default_model_catalog();

        assert_eq!(
            catalog
                .models
                .iter()
                .map(|model| (
                    model.slug.as_str(),
                    model.tool_mode,
                    model.use_responses_lite,
                ))
                .collect::<Vec<_>>(),
            vec![
                ("openai.gpt-5.6-terra", None, false),
                ("openai.gpt-5.6-luna", None, false),
            ],
        );
    }

    #[test]
    fn capabilities_enable_web_search_but_disable_image_generation() {
        let provider = AmazonBedrockModelProvider::new(
            ModelProviderInfo::create_amazon_bedrock_provider(/*aws*/ None),
            /*auth_manager*/ None,
        );

        assert_eq!(
            provider.capabilities(),
            ProviderCapabilities {
                reasoning_summaries: true,
                image_generation: false,
                web_search: true,
                external_web_access: false,
                remote_compaction: RemoteCompactionSupport::V2,
            }
        );
    }

    #[test]
    fn runtime_capabilities_disable_web_search_and_support_v2_remote_compaction() {
        let provider = AmazonBedrockModelProvider::new(
            ModelProviderInfo::create_amazon_bedrock_runtime_provider(/*aws*/ None),
            /*auth_manager*/ None,
        );

        assert_eq!(
            provider.capabilities(),
            ProviderCapabilities {
                reasoning_summaries: true,
                image_generation: false,
                web_search: false,
                external_web_access: false,
                remote_compaction: RemoteCompactionSupport::V2,
            }
        );
    }

    #[tokio::test]
    async fn runtime_managed_auth_resolves_runtime_endpoint() {
        let managed_auth = BedrockApiKeyAuth {
            api_key: "managed-bedrock-api-key".to_string(),
            region: "eu-west-1".to_string(),
        };
        let auth_manager =
            AuthManager::from_auth_for_testing(CodexAuth::BedrockApiKey(managed_auth));
        let provider = AmazonBedrockModelProvider::new(
            ModelProviderInfo::create_amazon_bedrock_runtime_provider(/*aws*/ None),
            Some(auth_manager),
        );

        assert_eq!(
            provider
                .runtime_base_url()
                .await
                .expect("managed Bedrock Runtime region should resolve"),
            Some("https://bedrock-runtime.eu-west-1.amazonaws.com/openai/v1".to_string())
        );
    }

    #[test]
    fn preferred_background_models_match_bedrock_endpoint() {
        let mantle_provider = AmazonBedrockModelProvider::new(
            ModelProviderInfo::create_amazon_bedrock_provider(/*aws*/ None),
            /*auth_manager*/ None,
        );
        let runtime_provider = AmazonBedrockModelProvider::new(
            ModelProviderInfo::create_amazon_bedrock_runtime_provider(/*aws*/ None),
            /*auth_manager*/ None,
        );

        assert_eq!(
            (
                mantle_provider.approval_review_preferred_model(),
                mantle_provider.memory_extraction_preferred_model(),
                mantle_provider.memory_consolidation_preferred_model(),
            ),
            (
                AMAZON_BEDROCK_GPT_5_6_LUNA_MODEL_ID,
                AMAZON_BEDROCK_GPT_5_6_LUNA_MODEL_ID,
                AMAZON_BEDROCK_GPT_5_6_TERRA_MODEL_ID,
            )
        );
        assert_eq!(
            (
                runtime_provider.approval_review_preferred_model(),
                runtime_provider.memory_extraction_preferred_model(),
                runtime_provider.memory_consolidation_preferred_model(),
            ),
            (
                AMAZON_BEDROCK_RUNTIME_GLOBAL_GPT_5_6_LUNA_MODEL_ID,
                AMAZON_BEDROCK_RUNTIME_GLOBAL_GPT_5_6_LUNA_MODEL_ID,
                AMAZON_BEDROCK_RUNTIME_GLOBAL_GPT_5_6_TERRA_MODEL_ID,
            )
        );
    }
}
