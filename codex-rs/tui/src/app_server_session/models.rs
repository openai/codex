//! Fetch picker models without blocking the event loop and keep new-thread defaults in sync.

use super::AppServerSession;
use super::ThreadParamsMode;
use super::model_preset_from_api_model;
use crate::app_event::AppEvent;
use crate::app_event_sender::AppEventSender;
use crate::model_catalog::ModelCatalog;
use codex_app_server_client::AppServerRequestHandle;
use codex_app_server_client::TypedRequestError;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::ModelListParams;
use codex_app_server_protocol::ModelListResponse;
use codex_app_server_protocol::RequestId;
use codex_protocol::openai_models::ModelPreset;
use uuid::Uuid;

#[derive(Default)]
pub(super) struct StartupModels {
    pub(super) provider: Option<String>,
    pub(super) models: Vec<ModelPreset>,
}

pub(super) async fn startup_list(
    mode: ThreadParamsMode,
    handle: AppServerRequestHandle,
    request_id: RequestId,
    server_version: Option<&str>,
    launch_provider: Option<String>,
) -> Result<StartupModels, TypedRequestError> {
    if mode == ThreadParamsMode::Cloud {
        // Cloud supplies the model on activation. Discover choices after activation.
        return Ok(StartupModels::default());
    }
    // Bind the list to the ID from this bootstrap, even if the default changes mid-request.
    let explicit = launch_provider.is_some();
    if let Some(provider) = startup_catalog_provider(&handle, server_version, launch_provider).await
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
        provider: None,
        models,
    })
}

async fn startup_catalog_provider(
    handle: &AppServerRequestHandle,
    server_version: Option<&str>,
    launch_provider: Option<String>,
) -> Option<String> {
    // Older remote servers (including local daemons) silently ignore modelProvider.
    // Even 0.168 supports modelProvider/list without supporting the selector.
    let version = semver::Version::parse(server_version?).ok()?;
    if version < semver::Version::new(0, 169, 0) {
        return None;
    }
    if launch_provider.is_some() {
        return launch_provider;
    }
    let page = tokio::time::timeout(
        std::time::Duration::from_secs(/*secs*/ 2),
        crate::app::provider::rpc::list_providers(handle),
    )
    .await
    .ok()?
    .ok()?;
    Some(page.default_provider_id)
}

impl AppServerSession {
    pub(crate) fn persistent_available_for_new_chat(
        &self,
        config: &super::Config,
        provider: &str,
        model: Option<&str>,
        catalog: Option<&crate::model_catalog::ModelCatalog>,
    ) -> bool {
        if self.thread_params_mode == ThreadParamsMode::Cloud
            || self.catalog_override.as_deref() != config.model_catalog.as_ref()
        {
            return false;
        }
        // The session only tracks the bootstrap provider. The picker also caches
        // models for other providers visited on this backend.
        let (models, default_model) = if self.catalog_provider.as_deref() == Some(provider) {
            (
                self.available_models.as_slice(),
                self.default_model.as_deref(),
            )
        } else if let Some(catalog) = catalog
            && catalog.backend == Some(self.backend_id())
        {
            let models = catalog.models_for(&Some(provider.to_owned()));
            let default = models.iter().find(|m| m.is_default).or(models.first());
            (models, default.map(|m| m.model.as_str()))
        } else {
            return false;
        };
        crate::model_catalog::migrate_goals_for_new_chat(models, model.or(default_model))
    }

    pub(crate) fn set_available_models(&mut self, models: Vec<ModelPreset>) {
        self.default_model = models
            .iter()
            .find(|model| model.is_default)
            .or(models.first())
            .map(|model| model.model.clone());
        self.available_models = models;
    }

    pub(crate) fn fetch_models(
        &mut self,
        request_id: Uuid,
        catalog: &ModelCatalog,
        timeout: Option<std::time::Duration>,
        app_event_tx: AppEventSender,
    ) {
        let provider = catalog.provider();
        // Account updates invalidate the session's new-chat defaults. During a routing
        // refresh only the selected provider's cache survives, and it may not be ours.
        if self.available_models.is_empty()
            && provider.is_some()
            && provider == self.catalog_provider.as_deref()
            && catalog.backend == Some(self.backend_id())
            && !catalog.models().is_empty()
            && !catalog.provider_may_have_changed()
        {
            self.set_available_models(catalog.models().to_vec());
        }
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
        tokio::spawn(async move {
            let result = async { models.await.map_err(|err| err.to_string()) };
            let result = match timeout {
                Some(timeout) => tokio::time::timeout(timeout, result)
                    .await
                    .unwrap_or_else(|_| Err("Model discovery timed out".into())),
                None => result.await,
            };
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
