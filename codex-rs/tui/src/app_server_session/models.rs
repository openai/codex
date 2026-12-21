//! Fetch models on demand for the provider used by a thread or a new chat.

use super::AppServerSession;
use super::ThreadParamsMode;
use super::model_preset_from_api_model;
use crate::app_event::AppEvent;
use crate::app_event_sender::AppEventSender;
use crate::chatwidget::ChatWidget;
use crate::model_catalog::ModelCatalog;
use crate::model_catalog::ModelListWarning;
use codex_app_server_client::AppServerRequestHandle;
use codex_app_server_client::TypedRequestError;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::ModelListParams;
use codex_app_server_protocol::ModelListResponse;
use codex_app_server_protocol::RequestId;
use codex_model_provider_info::ModelProviderInfo;
use codex_model_provider_info::OPENAI_PROVIDER_ID;
use codex_protocol::openai_models::ModelPreset;
use codex_protocol::openai_models::ModelsResponse;
use std::sync::Arc;
use uuid::Uuid;

#[derive(Default)]
pub(super) struct StartupModels {
    pub(super) provider: Option<String>,
    pub(super) definition: Option<ModelProviderInfo>,
    pub(super) models: Vec<ModelPreset>,
}

pub(super) async fn startup_list(
    mode: ThreadParamsMode,
    handle: AppServerRequestHandle,
    request_id: RequestId,
    server_version: Option<&str>,
    launch_provider: Option<String>,
    cwd: &super::AbsolutePathBuf,
) -> Result<StartupModels, TypedRequestError> {
    if mode == ThreadParamsMode::Cloud {
        // Cloud supplies the model on activation. Discover choices after activation.
        return Ok(StartupModels::default());
    }
    // Bind the list to the ID from this bootstrap, even if the default changes mid-request.
    let explicit = launch_provider.is_some();
    if let Some((provider, definition)) =
        startup_catalog_provider(&handle, server_version, launch_provider, cwd).await
    {
        match list(
            mode,
            handle.clone(),
            request_id.clone(),
            Some(provider.clone()),
        )
        .await
        {
            Ok(models) => {
                return Ok(StartupModels {
                    provider: Some(provider),
                    definition,
                    models,
                });
            }
            Err(TypedRequestError::Server { source, .. }) if source.code == -32602 => {}
            Err(err) => return Err(err),
        }
    }
    // An unscoped catalog may belong to a different provider. OSS launches
    // already carry a model, so they can start without catalog metadata.
    if explicit {
        return Ok(StartupModels::default());
    }
    let models = list(mode, handle, request_id, /*model_provider*/ None).await?;
    Ok(StartupModels {
        models,
        ..Default::default()
    })
}

async fn startup_catalog_provider(
    handle: &AppServerRequestHandle,
    server_version: Option<&str>,
    launch_provider: Option<String>,
    cwd: &super::AbsolutePathBuf,
) -> Option<(String, Option<ModelProviderInfo>)> {
    // Older remote servers (including local daemons) silently ignore modelProvider.
    // Even 0.168 supports modelProvider/list without supporting the selector.
    let version = semver::Version::parse(server_version?).ok()?;
    if version < semver::Version::new(0, 169, 0) {
        return None;
    }
    if let Some(id) = launch_provider {
        return Some((id, None));
    }
    // Like model/list, this read is independent of the project. The provider
    // summary omits catalog URLs and credentials needed to verify the source.
    let defaults = tokio::time::timeout(
        std::time::Duration::from_secs(/*secs*/ 2),
        crate::config_update::read_effective_config_with_optional_layers(
            handle, /*cwd*/ None, /*include_layers*/ false,
        ),
    )
    .await
    .ok()?
    .ok()?;
    let id = defaults
        .config
        .model_provider
        .as_deref()
        .unwrap_or(OPENAI_PROVIDER_ID);
    let definition = crate::app::server_provider(&defaults.config, id, cwd);
    Some((id.to_owned(), definition))
}

fn has_configured_catalog(config: &super::Config, id: &str, provider: &ModelProviderInfo) -> bool {
    config.model_catalog.is_some()
        || id == OPENAI_PROVIDER_ID
        || provider.model_catalog_url.is_some()
        || provider.is_amazon_bedrock()
        || provider.is_gcp()
}

fn supports_gateway_discovery(url: &str) -> bool {
    url.starts_with("https://") && !url.contains('?')
}

fn only_bundled_models(models: &[ModelPreset], bundled: &ModelsResponse) -> bool {
    models.iter().all(|preset| {
        bundled
            .models
            .iter()
            .any(|model| model.slug == preset.model)
    })
}

/// Optional gateway discovery can return the full bundled API list on failure.
/// A real gateway can share individual slugs with that list, including its default.
fn has_provider_inventory(config: &super::Config, id: &str, models: &[ModelPreset]) -> bool {
    if models.is_empty() {
        return false;
    }
    let Some(provider) = config.model_providers.get(id) else {
        return false;
    };
    // An explicit catalog can legitimately contain only bundled model IDs.
    if has_configured_catalog(config, id, provider) {
        return true;
    }
    codex_models_manager::bundled_models_response().is_ok_and(|bundled| {
        !only_bundled_models(models, &bundled)
            || bundled
                .models
                .iter()
                .filter(|m| m.supported_in_api)
                .any(|model| !models.iter().any(|preset| preset.model == model.slug))
    })
}

impl AppServerSession {
    pub(super) fn models_for_provider(&self, provider: &str) -> Arc<[ModelPreset]> {
        let key = self
            .catalogs
            .bootstrap_provider
            .as_ref()
            .map(|_| provider.to_owned());
        self.catalogs.models(&key)
    }

    /// Resolve the destination independently of the visible thread or who changed the default.
    pub(crate) async fn ensure_provider_models(
        &self,
        config: &super::Config,
        fallback: Option<&codex_app_server_protocol::Config>,
    ) -> Option<ModelListWarning> {
        let id = &config.model_provider_id;
        let definition = config.model_providers.get(id)?;
        self.catalogs.bootstrap_provider.as_ref()?;
        let would_replace = |models: &[ModelPreset]| {
            fallback.is_some_and(|defaults| {
                self.eligible_default(config, id, defaults, models)
                    .is_some()
            })
        };
        // An unchanged gateway may have added a model since we last listed it.
        // Recheck only if the cached default would replace the saved model.
        if let Some(models) = self.catalogs.current(id, definition)
            && has_provider_inventory(config, id, &models)
            && (config.model_catalog.is_some() || !would_replace(&models))
        {
            return None;
        }
        let request = list(
            self.thread_params_mode,
            self.request_handle(),
            RequestId::String(format!("model-list-{}", Uuid::new_v4())),
            Some(id.to_owned()),
        );
        // A slow or unavailable catalog must not prevent a new thread from
        // starting with a configured model, including private gateway aliases.
        let mut models = tokio::time::timeout(std::time::Duration::from_secs(5), request)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default();
        if !has_provider_inventory(config, id, &models) {
            // Optional discovery can return bundled rows. That doesn't establish a failure.
            let unavailable = models.is_empty()
                && (has_configured_catalog(config, id, definition)
                    || definition
                        .base_url
                        .as_deref()
                        .is_some_and(supports_gateway_discovery));
            self.catalogs
                .insert(Some(id.clone()), Vec::new(), /*definition*/ None);
            return unavailable.then_some(ModelListWarning::Unavailable);
        }

        self.server_service_tiers.constrain(&mut models);
        // An external edit can leave the server returning the previous endpoint's
        // or account's default by ID. Keep that result unverified even on retry.
        if let Some(default) = models.iter().find(|model| model.is_default)
            && self
                .catalogs
                .repeats_previous_default(id, definition, &default.model)
        {
            let would_replace = would_replace(&models);
            if would_replace {
                models.clear();
            }
            self.catalogs
                .insert(Some(id.clone()), models, /*definition*/ None);
            return would_replace.then_some(ModelListWarning::SourceChanged);
        }
        self.catalogs
            .insert(Some(id.clone()), models, Some(definition));
        None
    }

    /// A catalog can populate the picker without being authoritative enough to replace a pin.
    pub(crate) fn provider_fallback(
        &self,
        config: &super::Config,
        provider: &str,
        defaults: &codex_app_server_protocol::Config,
    ) -> Option<ModelPreset> {
        let models = self
            .catalogs
            .current(provider, config.model_providers.get(provider)?)?;
        self.eligible_default(config, provider, defaults, &models)
    }

    fn eligible_default(
        &self,
        config: &super::Config,
        provider: &str,
        defaults: &codex_app_server_protocol::Config,
        models: &[ModelPreset],
    ) -> Option<ModelPreset> {
        let saved = config.model.as_deref()?;
        let definition = config.model_providers.get(provider)?;
        if self.catalog_override.as_deref() != config.model_catalog.as_ref()
            || models.iter().any(|preset| preset.model == saved)
            || !has_provider_inventory(config, provider, models)
        {
            return None;
        }
        let default = models
            .iter()
            .find(|preset| preset.is_default && !preset.model.trim().is_empty())?;

        // model/list has no working directory. Only an embedded session can verify
        // the saved model and proposed replacement against the destination's file.
        if let Some(catalog) = &config.model_catalog {
            return (self.thread_params_mode == ThreadParamsMode::Embedded
                && !catalog
                    .models
                    .iter()
                    .any(|m| m.slug == saved && m.supported_in_api)
                && catalog.models.iter().any(|m| m.slug == default.model))
            .then(|| default.clone());
        }
        if defaults
            .additional
            .get("model_catalog_json")
            .is_some_and(|path| !path.is_null())
        {
            return None;
        }

        let local = matches!(self.request_handle, AppServerRequestHandle::InProcess(_));
        if provider == OPENAI_PROVIDER_ID {
            let url = defaults
                .additional
                .get("openai_base_url")
                .and_then(serde_json::Value::as_str)
                .or_else(|| definition.base_url.as_deref().filter(|_| local));
            // Custom inference endpoints and bundled offline rows can omit private aliases.
            if url
                .and_then(ChatWidget::custom_inference_endpoint)
                .is_some()
                || (definition.model_catalog_url.is_none()
                    && codex_models_manager::bundled_models_response()
                        .is_ok_and(|bundled| only_bundled_models(models, &bundled)))
            {
                return None;
            }
        } else if definition.model_catalog_url.is_none()
            && !definition.is_amazon_bedrock()
            && !definition.is_gcp()
        {
            // Recognizing an implicit gateway fallback requires a matching bundle
            // and a URL that supports discovery.
            let url = definition.base_url.as_deref()?;
            if !supports_gateway_discovery(url)
                || (!local && self.server_version() != Some(crate::version::CODEX_CLI_VERSION))
            {
                return None;
            }
        }
        Some(default.clone())
    }

    pub(crate) fn persistent_available_for_new_chat(
        &self,
        config: &super::Config,
        provider: &str,
        model: Option<&str>,
    ) -> bool {
        if self.thread_params_mode == ThreadParamsMode::Cloud
            || self.catalog_override.as_deref() != config.model_catalog.as_ref()
        {
            return false;
        }
        // An unscoped picker list may belong to a different provider.
        let models = self.catalogs.models(&Some(provider.to_owned()));
        let default = models.iter().find(|m| m.is_default).or(models.first());
        crate::model_catalog::migrate_goals_for_new_chat(
            &models,
            model.or_else(|| default.map(|m| m.model.as_str())),
        )
    }

    pub(crate) fn fetch_models(
        &mut self,
        request_id: Uuid,
        catalog: &ModelCatalog,
        timeout: Option<std::time::Duration>,
        app_event_tx: AppEventSender,
    ) {
        let provider = catalog.provider();
        if self.has_daemon_provider_override() && provider.is_none() {
            app_event_tx.send(AppEvent::ModelsLoaded {
                request_id,
                result: Ok(Vec::new()),
            });
            return;
        }
        let models = list(
            self.thread_params_mode,
            self.request_handle(),
            RequestId::String(format!("model-list-{request_id}")),
            provider
                .filter(|_| self.thread_params_mode != ThreadParamsMode::Cloud)
                .map(str::to_owned),
        );
        let tiers = self.server_service_tiers;
        tokio::spawn(async move {
            let result = async { models.await.map_err(|err| err.to_string()) };
            let mut result = match timeout {
                Some(timeout) => tokio::time::timeout(timeout, result)
                    .await
                    .unwrap_or_else(|_| Err("Model discovery timed out".into())),
                None => result.await,
            };
            if let Ok(models) = &mut result {
                tiers.constrain(models);
            }
            app_event_tx.send(AppEvent::ModelsLoaded { request_id, result });
        });
    }
}

async fn list(
    mode: ThreadParamsMode,
    request_handle: AppServerRequestHandle,
    request_id: RequestId,
    model_provider: Option<String>,
) -> Result<Vec<ModelPreset>, TypedRequestError> {
    let response: ModelListResponse = match request_handle
        .request_typed(ClientRequest::ModelList {
            request_id,
            params: ModelListParams {
                cursor: None,
                limit: None,
                include_hidden: Some(true),
                model_provider,
            },
        })
        .await
    {
        Ok(response) => response,
        // Older Cloud servers do not expose model discovery. Preserve their startup behavior.
        Err(TypedRequestError::Server { source, .. })
            if mode == ThreadParamsMode::Cloud && source.code == -32601 =>
        {
            return Ok(Vec::new());
        }
        Err(error) => return Err(error),
    };
    Ok(response
        .data
        .into_iter()
        .map(model_preset_from_api_model)
        .collect())
}

#[cfg(test)]
#[path = "models_tests.rs"]
mod tests;
