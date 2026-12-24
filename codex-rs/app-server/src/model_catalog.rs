//! Loads the model catalog for the current effective provider configuration.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use codex_app_server_protocol::Model;
use codex_app_server_protocol::ModelListChangedNotification;
use codex_app_server_protocol::ServerNotification;
use codex_config::ConfigLayerStack;
use codex_core::ThreadManager;
use codex_core::config::Config;
use codex_features::Feature;
use codex_model_provider_info::OPENAI_PROVIDER_ID;
use codex_models_manager::CatalogLookupPurpose;
use codex_models_manager::ModelOrigin;
use codex_models_manager::manager::RefreshStrategy;
use codex_models_manager::manager::SharedModelsManager;
use codex_protocol::openai_models::ModelPreset;
use codex_utils_absolute_path::AbsolutePathBuf;
use tokio::sync::Mutex;
use tokio::sync::watch;
use tokio_util::task::AbortOnDropHandle;

use crate::config_manager::ConfigManager;
use crate::config_manager::StartupConfig;
use crate::models::supported_models;
use crate::outgoing_message::OutgoingMessageSender;

/// Refreshes catalog routing without changing the routes retained by existing threads.
pub(crate) struct ModelCatalog {
    config_manager: ConfigManager,
    thread_manager: Arc<ThreadManager>,
    startup_cwd: Option<PathBuf>,
    state: Mutex<CatalogState>,
}

struct CatalogState {
    needs_reload: bool,
    config: Arc<Config>,
    models_manager: SharedModelsManager,
    list_watcher: Option<ModelListWatch>,
}

#[derive(PartialEq)]
struct ModelListSnapshot {
    provider_id: String,
    models: Vec<Model>,
}

struct ModelListWatch {
    source: watch::Sender<ModelListSource>,
    _task: AbortOnDropHandle<()>,
}

#[derive(Clone)]
struct ModelListSource {
    config: Arc<Config>,
    manager: SharedModelsManager,
    updates: Option<watch::Receiver<bool>>,
}

impl ModelCatalog {
    pub(crate) fn new(
        config_manager: ConfigManager,
        startup_cwd: Option<PathBuf>,
        config: Arc<Config>,
        thread_manager: Arc<ThreadManager>,
    ) -> Self {
        let models_manager = thread_manager.get_models_manager();
        Self {
            config_manager,
            thread_manager,
            startup_cwd,
            state: Mutex::new(CatalogState {
                needs_reload: false,
                config,
                models_manager,
                list_watcher: None,
            }),
        }
    }

    /// Loads the same startup context used to reload the catalog after account setup.
    pub(crate) async fn load_startup_config_layers(&self) -> std::io::Result<ConfigLayerStack> {
        let cwd = self
            .startup_cwd
            .as_deref()
            .map(AbsolutePathBuf::from_absolute_path)
            .transpose()?;
        self.config_manager.load_config_layers(cwd).await
    }

    /// Reloads catalog configuration on the next read.
    pub(crate) async fn invalidate(&self) {
        self.state.lock().await.needs_reload = true;
    }

    pub(crate) async fn invalidate_if_current_provider(&self, provider_id: &str) {
        let mut state = self.state.lock().await;
        if state.config.model_provider_id == provider_id {
            state.needs_reload = true;
        }
    }

    /// Reuses the active catalog when it can serve the named provider.
    pub(crate) async fn current_for_provider(
        &self,
        provider_id: &str,
    ) -> Option<(Arc<Config>, SharedModelsManager)> {
        {
            let state = self.state.lock().await;
            if !state.needs_reload {
                return (state.config.model_provider_id == provider_id)
                    .then(|| (Arc::clone(&state.config), Arc::clone(&state.models_manager)));
            }
        }
        // A failed reload must not prevent the caller from resolving its explicit provider.
        let (config, manager) = self.current().await.ok()?;
        (config.model_provider_id == provider_id).then_some((config, manager))
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "catalog reloads are serialized with account invalidation; model fetching holds no lock"
    )]
    pub(crate) async fn current(&self) -> std::io::Result<(Arc<Config>, SharedModelsManager)> {
        let mut state = self.state.lock().await;
        if state.needs_reload {
            // Keep the large config-loading future off callers' stacks.
            let config = Box::pin(
                self.config_manager
                    .load_startup_config(self.startup_cwd.clone()),
            )
            .await?;
            let StartupConfig {
                config,
                used_defaults,
            } = config;
            self.thread_manager.set_api_key_model_discovery_enabled(
                config.features.enabled(Feature::ApiKeyModelDiscovery),
            );
            let config = Arc::new(config);
            if config.model_provider_id != state.config.model_provider_id
                || config.model_provider != state.config.model_provider
                || config.model_catalog != state.config.model_catalog
                || config.features.enabled(Feature::RuntimeAgentInstances)
                    != state
                        .config
                        .features
                        .enabled(Feature::RuntimeAgentInstances)
                || config.runtime_auth_mode != state.config.runtime_auth_mode
            {
                state.models_manager = self.thread_manager.models_manager_for_config(&config);
                if let Some(watch) = &state.list_watcher {
                    watch
                        .source
                        .send_replace(ModelListSource::new(&config, &state.models_manager));
                }
            }
            state.config = config;
            // Try again on the next access so a temporary fallback cannot pin the provider.
            state.needs_reload = used_defaults;
        }
        Ok((Arc::clone(&state.config), Arc::clone(&state.models_manager)))
    }

    pub(crate) async fn list_models(
        &self,
        refresh_strategy: RefreshStrategy,
    ) -> std::io::Result<Vec<ModelPreset>> {
        let (config, models_manager) = self.current().await?;
        let models = self
            .list_models_from_snapshot(
                Arc::clone(&config),
                Arc::clone(&models_manager),
                refresh_strategy,
            )
            .await?;
        // The periodic worker also refreshes retained Work catalogs. Picker RPCs use
        // list_models_from_snapshot directly and do not wait on other originators.
        if refresh_strategy == RefreshStrategy::Online {
            models_manager
                .refresh_originator_catalogs(config.http_client_factory())
                .await;
        }
        Ok(models)
    }

    pub(crate) async fn list_models_from_snapshot(
        &self,
        config: Arc<Config>,
        models_manager: SharedModelsManager,
        refresh_strategy: RefreshStrategy,
    ) -> std::io::Result<Vec<ModelPreset>> {
        // Keep the existing policy check even for a warm catalog. A policy
        // edit alone must not make the retained provider silently permissible.
        self.config_manager
            .check_thread_model_provider(&config)
            .await?;
        Ok(Self::presets(&config, &models_manager, refresh_strategy).await)
    }

    async fn presets(
        config: &Config,
        models_manager: &SharedModelsManager,
        refresh_strategy: RefreshStrategy,
    ) -> Vec<ModelPreset> {
        let catalog = models_manager
            .model_catalog_with_origins(refresh_strategy, config.http_client_factory())
            .await;
        // The first-party catalog supplies picker rows in display order. Bundled,
        // configured and third-party catalogs rely on the manager's priority order.
        let use_catalog_order = config.model_provider_id == OPENAI_PROVIDER_ID
            && (config.model_provider.supports_codex_backend_routes()
                || config.model_provider.model_catalog_url.is_some())
            && catalog
                .iter()
                .all(|entry| entry.origin == ModelOrigin::Provider);
        let positions = use_catalog_order.then(|| {
            catalog
                .iter()
                .enumerate()
                .map(|(index, entry)| (entry.slug.clone(), index))
                .collect::<HashMap<_, _>>()
        });
        let models = catalog
            .into_iter()
            .map(|entry| Arc::unwrap_or_clone(entry.model))
            .collect();
        let mut presets = models_manager.build_available_models(models);
        if let Some(positions) = positions {
            // The manager has filtered the models and marked the default using priority.
            presets.sort_by_key(|preset| positions[&preset.model]);
        }
        presets
    }

    /// Start watching the default list after the first successful reply.
    pub(crate) async fn watch_model_list(
        &self,
        provider_id: &str,
        models: Vec<Model>,
        outgoing: &Arc<OutgoingMessageSender>,
    ) {
        let mut state = self.state.lock().await;
        if state.list_watcher.is_some() {
            return;
        }
        let reply = ModelListSnapshot {
            provider_id: provider_id.to_owned(),
            models,
        };
        state.list_watcher = Some(ModelListWatch::start(
            ModelListSource::new(&state.config, &state.models_manager),
            reply,
            Arc::clone(outgoing),
        ));
    }
}

impl ModelListWatch {
    fn start(
        mut active: ModelListSource,
        mut previous: ModelListSnapshot,
        outgoing: Arc<OutgoingMessageSender>,
    ) -> Self {
        let (source, mut source_changes) = watch::channel(active.clone());
        let task = tokio::spawn(async move {
            loop {
                // Check once before waiting in case the catalog changed during the first reply.
                active.notify_if_changed(&mut previous, &outgoing).await;
                tokio::select! {
                    biased;
                    changed = source_changes.changed() => {
                        if changed.is_err() {
                            return;
                        }
                        active = source_changes.borrow_and_update().clone();
                    }
                    // Static catalogs have no refresh stream. Keep watching for provider changes.
                    Some(()) = async { active.updates.as_mut()?.changed().await.ok() } => {}
                }
            }
        });
        Self {
            source,
            _task: AbortOnDropHandle::new(task),
        }
    }
}

impl ModelListSource {
    fn new(config: &Arc<Config>, manager: &SharedModelsManager) -> Self {
        Self {
            config: Arc::clone(config),
            manager: Arc::clone(manager),
            updates: manager.model_list_updates(),
        }
    }

    async fn notify_if_changed(
        &self,
        previous: &mut ModelListSnapshot,
        outgoing: &OutgoingMessageSender,
    ) {
        // A replacement manager can start with temporary bundled models. Wait
        // for its first result unless clients need to switch providers now.
        if self.config.model_provider_id == previous.provider_id
            && self.updates.as_ref().is_some_and(|ready| !*ready.borrow())
            && self.manager.needs_initialization()
        {
            return;
        }
        // Reuse the picker's ordering and filters without fetching the catalog again.
        let presets = CatalogLookupPurpose::Maintenance
            .scope(ModelCatalog::presets(
                &self.config,
                &self.manager,
                RefreshStrategy::InMemory,
            ))
            .await;
        let current = ModelListSnapshot {
            provider_id: self.config.model_provider_id.clone(),
            models: supported_models(presets),
        };
        if current == *previous {
            return;
        }
        *previous = current;
        outgoing
            .send_server_notification(ServerNotification::ModelListChanged(
                ModelListChangedNotification {
                    model_provider: self.config.model_provider_id.clone(),
                },
            ))
            .await;
    }
}
