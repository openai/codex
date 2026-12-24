use super::apps_processor::APP_READ_MAX_IDS;
use super::config_processor::reload_user_config;
use super::*;
use crate::error_code::internal_error;
use crate::error_code::invalid_request;
use codex_analytics::PluginEventMetadata;
use codex_analytics::PluginInstallSource;
use codex_app_server_protocol::PluginAvailability;
use codex_app_server_protocol::PluginSharePrincipalRole;
use codex_app_server_protocol::PluginShareTargetRole;
use codex_config::types::McpServerConfig;
use codex_config::types::OAuthCredentialsStoreMode;
use codex_config::types::PluginsConfigToml;
use codex_core::McpRefreshReason;
use codex_core_plugins::MarketplaceSources;
use codex_core_plugins::OPENAI_CURATED_MARKETPLACE_NAME;
use codex_core_plugins::PluginListBackgroundTaskOptions;
use codex_core_plugins::PluginMarketplaceContext;
use codex_core_plugins::RemotePluginInstallRequest;
use codex_core_plugins::RemotePluginOperationError;
use codex_core_plugins::RemotePluginOperationErrorKind;
use codex_core_plugins::is_openai_curated_marketplace_name;
use codex_core_plugins::loader::load_configured_plugin_mcp_servers;
use codex_core_plugins::manifest::is_agent_plugin_manifest;
use codex_core_plugins::remote::REMOTE_CREATED_BY_ME_MARKETPLACE_NAME;
use codex_core_plugins::remote::REMOTE_GLOBAL_MARKETPLACE_NAME;
use codex_core_plugins::remote::REMOTE_WORKSPACE_MARKETPLACE_NAME;
use codex_core_plugins::remote::REMOTE_WORKSPACE_SHARED_WITH_ME_MARKETPLACE_NAME;
use codex_core_plugins::remote::REMOTE_WORKSPACE_SHARED_WITH_ME_PRIVATE_MARKETPLACE_NAME;
use codex_core_plugins::remote::REMOTE_WORKSPACE_SHARED_WITH_ME_UNLISTED_MARKETPLACE_NAME;
use codex_core_plugins::remote::RemoteAppTemplateUnavailableReason;
use codex_core_plugins::remote::RemotePluginCatalogCacheMode;
use codex_core_plugins::remote::RemotePluginScope;
use codex_core_plugins::remote::is_valid_remote_plugin_id;
use codex_core_plugins::remote::validate_remote_plugin_id;
use codex_core_plugins::remote_bundle::PluginInstallTelemetry;
use codex_core_plugins::remote_bundle::RemotePluginBundleInstallError;
use codex_mcp::McpOAuthLoginSupport;
use codex_mcp::McpRuntimeContext;
use codex_mcp::oauth_login_support;
use codex_mcp::resolve_oauth_callback;
use codex_mcp::should_retry_without_scopes;
use codex_plugin::PluginId;
use codex_plugin::PluginTelemetryMetadata;
use codex_protocol::auth::AuthMode as DomainAuthMode;
use codex_rmcp_client::McpOAuthClientRegistration;
use codex_rmcp_client::OAuthDiscoveryTimeout;
use codex_rmcp_client::StreamableHttpRedirectMode;
use codex_rmcp_client::perform_oauth_login_silent;
use codex_utils_path_uri::LegacyAppPathString;
use codex_utils_path_uri::PathUri;

mod local;
mod reconcile;
mod search;

fn plugin_redirect_mode(plugin_root: &Path) -> StreamableHttpRedirectMode {
    if is_agent_plugin_manifest(plugin_root) {
        StreamableHttpRedirectMode::AgentPluginV1
    } else {
        StreamableHttpRedirectMode::Legacy
    }
}

#[derive(Clone)]
pub(crate) struct PluginRequestProcessor {
    auth_manager: Arc<AuthManager>,
    thread_manager: Arc<ThreadManager>,
    outgoing: Arc<OutgoingMessageSender>,
    analytics_events_client: AnalyticsEventsClient,
    config_manager: ConfigManager,
    on_effective_plugins_changed:
        Arc<dyn Fn(codex_core_plugins::EffectivePluginsChange) + Send + Sync>,
}

fn plugin_skills_to_info<'a>(
    skills: impl IntoIterator<Item = &'a codex_skills::SkillMetadata>,
    disabled_skill_paths: &HashSet<PathUri>,
) -> Vec<SkillSummary> {
    skills
        .into_iter()
        .map(|skill| SkillSummary {
            name: skill.name.clone(),
            description: skill.description.clone(),
            short_description: skill.short_description.clone(),
            interface: skill.interface.clone().map(|interface| {
                codex_app_server_protocol::SkillInterface {
                    display_name: interface.display_name,
                    short_description: interface.short_description,
                    icon_small: interface.icon_small,
                    icon_large: interface.icon_large,
                    icon_small_url: None,
                    icon_large_url: None,
                    brand_color: interface.brand_color,
                    default_prompt: interface.default_prompt,
                }
            }),
            path: Some(skill.path_to_skills_md.clone().into()),
            enabled: !disabled_skill_paths.contains(&skill.path_to_skills_md),
        })
        .collect()
}

fn local_plugin_interface_to_info(interface: PluginManifestInterface) -> PluginInterface {
    PluginInterface {
        display_name: interface.display_name,
        short_description: interface.short_description,
        long_description: interface.long_description,
        developer_name: interface.developer_name,
        category: interface.category,
        capabilities: interface.capabilities,
        website_url: interface.website_url,
        privacy_policy_url: interface.privacy_policy_url,
        terms_of_service_url: interface.terms_of_service_url,
        default_prompt: interface.default_prompt,
        brand_color: interface.brand_color,
        composer_icon: interface.composer_icon,
        composer_icon_url: None,
        logo: interface.logo,
        logo_dark: interface.logo_dark,
        logo_url: None,
        logo_url_dark: None,
        screenshots: interface.screenshots,
        screenshot_urls: Vec::new(),
    }
}

fn marketplace_plugin_source_to_info(source: MarketplacePluginSource) -> PluginSource {
    match source {
        MarketplacePluginSource::Local { path } => PluginSource::Local { path },
        MarketplacePluginSource::Git {
            url,
            path,
            ref_name,
            sha,
        } => PluginSource::Git {
            url,
            path,
            ref_name,
            sha,
        },
        MarketplacePluginSource::Npm {
            package,
            version,
            registry,
        } => PluginSource::Npm {
            package,
            version,
            registry,
        },
    }
}

fn load_shared_plugin_ids_by_local_path(
    config: &Config,
) -> Result<std::collections::BTreeMap<AbsolutePathBuf, String>, JSONRPCErrorError> {
    codex_core_plugins::remote::load_plugin_share_remote_ids_by_local_path(
        config.codex_home.as_path(),
    )
    .map_err(|err| {
        internal_error(format!(
            "failed to load plugin share local path mapping: {err}"
        ))
    })
}

fn remote_plugin_service_config(
    thread_manager: &ThreadManager,
    config: &Config,
) -> Result<RemotePluginServiceConfig, JSONRPCErrorError> {
    let _ = thread_manager
        .runtime_auth_for_config(config)
        .map_err(|error| internal_error(error.to_string()))?;
    Ok(thread_manager
        .plugins_manager()
        .remote_plugin_service_config(&config.plugins_config_input()))
}

fn share_context_for_source(
    source: &MarketplacePluginSource,
    shared_plugin_ids_by_local_path: &std::collections::BTreeMap<AbsolutePathBuf, String>,
) -> Option<PluginShareContext> {
    match source {
        MarketplacePluginSource::Local { path } => shared_plugin_ids_by_local_path
            .get(path)
            .cloned()
            .map(|remote_plugin_id| PluginShareContext {
                remote_plugin_id,
                remote_version: None,
                discoverability: None,
                share_url: None,
                creator_account_user_id: None,
                creator_name: None,
                share_principals: None,
                can_publish_to_workspace: None,
            }),
        MarketplacePluginSource::Git { .. } | MarketplacePluginSource::Npm { .. } => None,
    }
}

fn convert_configured_marketplace_plugin_to_plugin_summary(
    plugin: codex_core_plugins::ConfiguredMarketplacePlugin,
    manager: &codex_core_plugins::PluginsManager,
    shared_plugin_ids_by_local_path: &std::collections::BTreeMap<AbsolutePathBuf, String>,
) -> PluginSummary {
    let share_context = share_context_for_source(&plugin.source, shared_plugin_ids_by_local_path);
    PluginSummary {
        installed_path: manager
            .cached_plugin_path(&plugin.id, plugin.installed_version.as_deref())
            .map(Into::into),
        id: plugin.id,
        remote_plugin_id: None,
        version: None,
        local_version: plugin.installed_version.or(plugin.local_version),
        installed: plugin.installed,
        installed_at: None,
        enabled: plugin.enabled,
        name: plugin.name,
        share_context,
        source: marketplace_plugin_source_to_info(plugin.source),
        install_policy: plugin.policy.installation.into(),
        install_policy_source: None,
        must_show_installation_interstitial: None,
        auth_policy: plugin.policy.authentication.into(),
        availability: PluginAvailability::Available,
        disabled_reason: None,
        eligible_plan_types: None,
        interface: plugin.interface.map(local_plugin_interface_to_info),
        keywords: plugin.keywords,
    }
}

fn remote_installed_plugin_visible_marketplaces(
    config: &Config,
    catalog: MarketplaceSources,
) -> Vec<&'static str> {
    let mut marketplaces = Vec::new();
    marketplaces.extend(catalog.remote_marketplace());
    if config.features.enabled(Feature::RemotePlugin) {
        marketplaces.push(REMOTE_CREATED_BY_ME_MARKETPLACE_NAME);
    }
    marketplaces.push(REMOTE_WORKSPACE_MARKETPLACE_NAME);
    if config.features.enabled(Feature::PluginSharing) {
        marketplaces.push(REMOTE_WORKSPACE_SHARED_WITH_ME_MARKETPLACE_NAME);
        marketplaces.push(REMOTE_WORKSPACE_SHARED_WITH_ME_PRIVATE_MARKETPLACE_NAME);
        marketplaces.push(REMOTE_WORKSPACE_SHARED_WITH_ME_UNLISTED_MARKETPLACE_NAME);
    }
    marketplaces
}

fn filter_openai_curated_installed_conflicts(
    marketplaces: &mut Vec<PluginMarketplaceEntry>,
    catalog: MarketplaceSources,
) {
    let local_installed_plugin_names = marketplaces
        .iter()
        .filter(|marketplace| is_openai_curated_marketplace_name(&marketplace.name))
        .flat_map(|marketplace| installed_plugin_names(&marketplace.plugins))
        .collect::<HashSet<_>>();
    let remote_installed_plugin_names = marketplaces
        .iter()
        .find(|marketplace| marketplace.name == REMOTE_GLOBAL_MARKETPLACE_NAME)
        .map(|marketplace| installed_plugin_names(&marketplace.plugins))
        .unwrap_or_default();
    let conflicting_plugin_names = local_installed_plugin_names
        .intersection(&remote_installed_plugin_names)
        .cloned()
        .collect::<HashSet<_>>();
    if conflicting_plugin_names.is_empty() {
        return;
    }

    for marketplace in marketplaces.iter_mut() {
        if !catalog.shadows_installed(&marketplace.name) {
            continue;
        }
        marketplace
            .plugins
            .retain(|plugin| !plugin.installed || !conflicting_plugin_names.contains(&plugin.name));
    }
    marketplaces.retain(|marketplace| !marketplace.plugins.is_empty());
}

fn installed_plugin_names(plugins: &[PluginSummary]) -> HashSet<String> {
    plugins
        .iter()
        .filter(|plugin| plugin.installed)
        .map(|plugin| plugin.name.clone())
        .collect()
}

fn remote_plugin_share_discoverability(
    discoverability: PluginShareDiscoverability,
) -> codex_core_plugins::remote::RemotePluginShareDiscoverability {
    match discoverability {
        PluginShareDiscoverability::Listed => {
            codex_core_plugins::remote::RemotePluginShareDiscoverability::Listed
        }
        PluginShareDiscoverability::Unlisted => {
            codex_core_plugins::remote::RemotePluginShareDiscoverability::Unlisted
        }
        PluginShareDiscoverability::Private => {
            codex_core_plugins::remote::RemotePluginShareDiscoverability::Private
        }
    }
}

fn remote_plugin_share_update_discoverability(
    discoverability: PluginShareUpdateDiscoverability,
) -> codex_core_plugins::remote::RemotePluginShareUpdateDiscoverability {
    match discoverability {
        PluginShareUpdateDiscoverability::Listed => {
            codex_core_plugins::remote::RemotePluginShareUpdateDiscoverability::Listed
        }
        PluginShareUpdateDiscoverability::Unlisted => {
            codex_core_plugins::remote::RemotePluginShareUpdateDiscoverability::Unlisted
        }
        PluginShareUpdateDiscoverability::Private => {
            codex_core_plugins::remote::RemotePluginShareUpdateDiscoverability::Private
        }
    }
}

fn validate_client_plugin_share_targets(
    targets: &[PluginShareTarget],
) -> Result<(), JSONRPCErrorError> {
    if targets
        .iter()
        .any(|target| target.principal_type == PluginSharePrincipalType::Workspace)
    {
        return Err(invalid_request(
            "shareTargets cannot include workspace principals; use discoverability UNLISTED for workspace link access",
        ));
    }
    Ok(())
}

fn remote_plugin_share_target_role(
    role: PluginShareTargetRole,
) -> codex_core_plugins::remote::RemotePluginShareTargetRole {
    match role {
        PluginShareTargetRole::Reader => {
            codex_core_plugins::remote::RemotePluginShareTargetRole::Reader
        }
        PluginShareTargetRole::Editor => {
            codex_core_plugins::remote::RemotePluginShareTargetRole::Editor
        }
    }
}

fn plugin_share_principal_role_from_remote(
    role: codex_core_plugins::remote::RemotePluginSharePrincipalRole,
) -> PluginSharePrincipalRole {
    match role {
        codex_core_plugins::remote::RemotePluginSharePrincipalRole::Reader => {
            PluginSharePrincipalRole::Reader
        }
        codex_core_plugins::remote::RemotePluginSharePrincipalRole::Editor => {
            PluginSharePrincipalRole::Editor
        }
        codex_core_plugins::remote::RemotePluginSharePrincipalRole::Owner => {
            PluginSharePrincipalRole::Owner
        }
    }
}

fn remote_plugin_share_targets(
    targets: Vec<PluginShareTarget>,
) -> Vec<codex_core_plugins::remote::RemotePluginShareTarget> {
    targets
        .into_iter()
        .map(
            |target| codex_core_plugins::remote::RemotePluginShareTarget {
                principal_type: match target.principal_type {
                    PluginSharePrincipalType::User => {
                        codex_core_plugins::remote::RemotePluginSharePrincipalType::User
                    }
                    PluginSharePrincipalType::Group => {
                        codex_core_plugins::remote::RemotePluginSharePrincipalType::Group
                    }
                    PluginSharePrincipalType::Workspace => {
                        codex_core_plugins::remote::RemotePluginSharePrincipalType::Workspace
                    }
                },
                principal_id: target.principal_id,
                role: remote_plugin_share_target_role(target.role),
            },
        )
        .collect()
}

fn plugin_share_principal_from_remote(
    principal: codex_core_plugins::remote::RemotePluginSharePrincipal,
) -> PluginSharePrincipal {
    PluginSharePrincipal {
        principal_type: match principal.principal_type {
            codex_core_plugins::remote::RemotePluginSharePrincipalType::User => {
                PluginSharePrincipalType::User
            }
            codex_core_plugins::remote::RemotePluginSharePrincipalType::Group => {
                PluginSharePrincipalType::Group
            }
            codex_core_plugins::remote::RemotePluginSharePrincipalType::Workspace => {
                PluginSharePrincipalType::Workspace
            }
        },
        principal_id: principal.principal_id,
        role: plugin_share_principal_role_from_remote(principal.role),
        name: principal.name,
    }
}

impl PluginRequestProcessor {
    pub(crate) fn new(
        auth_manager: Arc<AuthManager>,
        thread_manager: Arc<ThreadManager>,
        outgoing: Arc<OutgoingMessageSender>,
        analytics_events_client: AnalyticsEventsClient,
        config_manager: ConfigManager,
        on_effective_plugins_changed: Arc<
            dyn Fn(codex_core_plugins::EffectivePluginsChange) + Send + Sync,
        >,
    ) -> Self {
        Self {
            auth_manager,
            thread_manager,
            outgoing,
            analytics_events_client,
            config_manager,
            on_effective_plugins_changed,
        }
    }

    pub(crate) async fn plugin_list(
        &self,
        params: PluginListParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.plugin_list_response(params)
            .await
            .map(|response| Some(response.into()))
    }

    pub(crate) async fn plugin_installed(
        &self,
        params: PluginInstalledParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.plugin_installed_response(params)
            .await
            .map(|response| Some(response.into()))
    }

    pub(crate) async fn plugin_read(
        &self,
        params: PluginReadParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.plugin_read_response(params)
            .await
            .map(|response| Some(response.into()))
    }

    pub(crate) async fn plugin_skill_read(
        &self,
        params: PluginSkillReadParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.plugin_skill_read_response(params)
            .await
            .map(|response| Some(response.into()))
    }

    pub(crate) async fn plugin_share_save(
        &self,
        params: PluginShareSaveParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.plugin_share_save_response(params)
            .await
            .map(|response| Some(response.into()))
    }

    pub(crate) async fn plugin_share_update_targets(
        &self,
        params: PluginShareUpdateTargetsParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.plugin_share_update_targets_response(params)
            .await
            .map(|response| Some(response.into()))
    }

    pub(crate) async fn plugin_share_list(
        &self,
        params: PluginShareListParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.plugin_share_list_response(params)
            .await
            .map(|response| Some(response.into()))
    }

    pub(crate) async fn plugin_share_checkout(
        &self,
        params: PluginShareCheckoutParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.plugin_share_checkout_response(params)
            .await
            .map(|response| Some(response.into()))
    }

    pub(crate) async fn plugin_share_delete(
        &self,
        params: PluginShareDeleteParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.plugin_share_delete_response(params)
            .await
            .map(|response| Some(response.into()))
    }

    pub(crate) async fn plugin_install(
        &self,
        params: PluginInstallParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.plugin_install_response(params)
            .await
            .map(|response| Some(response.into()))
    }

    pub(crate) async fn plugin_uninstall(
        &self,
        params: PluginUninstallParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.plugin_uninstall_response(params)
            .await
            .map(|response| Some(response.into()))
    }

    pub(crate) fn effective_plugins_changed_callback(
        &self,
    ) -> Arc<dyn Fn(codex_core_plugins::EffectivePluginsChange) + Send + Sync> {
        Arc::clone(&self.on_effective_plugins_changed)
    }

    async fn on_effective_plugins_changed(&self, reason: McpRefreshReason) {
        self.clear_plugin_related_caches();
        self.thread_manager
            .invalidate_mcp_runtimes_for(reason)
            .await;
        self.thread_manager.refresh_hook_runtimes().await;
    }

    fn clear_plugin_related_caches(&self) {
        self.thread_manager.plugins_manager().clear_cache();
        self.thread_manager.skills_service().clear_cache();
    }

    async fn load_latest_config(
        &self,
        fallback_cwd: Option<PathBuf>,
    ) -> Result<Config, JSONRPCErrorError> {
        self.config_manager
            .load_latest_config(fallback_cwd)
            .await
            .map_err(|err| internal_error(format!("failed to reload config: {err}")))
    }

    async fn plugin_list_response(
        &self,
        params: PluginListParams,
    ) -> Result<PluginListResponse, JSONRPCErrorError> {
        let plugins_manager = self.thread_manager.plugins_manager();
        let PluginListParams {
            cwds,
            marketplace_kinds,
            force_refetch,
        } = params;
        let roots = cwds.unwrap_or_default();
        let explicit_marketplace_kinds = marketplace_kinds.is_some();
        let marketplace_kinds =
            marketplace_kinds.unwrap_or_else(|| vec![PluginListMarketplaceKind::Local]);
        let include_local = marketplace_kinds.contains(&PluginListMarketplaceKind::Local);

        let config = self.load_catalog_config(&roots).await?;
        let context = if include_local {
            self.load_marketplace_context(roots, &config).await
        } else {
            PluginMarketplaceContext {
                global_config: config.plugins_config_input(),
                scopes: Vec::new(),
                load_errors: Vec::new(),
            }
        };
        let empty_response = || PluginListResponse {
            marketplaces: Vec::new(),
            marketplace_load_errors: Vec::new(),
            featured_plugin_ids: Vec::new(),
        };
        if !context.plugins_enabled() && context.load_errors.is_empty() {
            return Ok(empty_response());
        }
        let auth = self.auth_manager.auth().await;
        let auth_mode = auth.as_ref().map(CodexAuth::api_auth_mode);
        if include_local
            && force_refetch
            && plugins_manager
                .refresh_non_curated_plugin_cache_for_context(&context)
                .await
        {
            self.on_effective_plugins_changed(McpRefreshReason::NonCuratedPluginCacheRefreshed)
                .await;
        }
        let include_vertical = context.global_config.plugins_enabled
            && marketplace_kinds.contains(&PluginListMarketplaceKind::Vertical);
        let include_shared_with_me = context.global_config.plugins_enabled
            && marketplace_kinds.contains(&PluginListMarketplaceKind::SharedWithMe);
        let include_created_by_me_remote = context.remote_plugins_enabled()
            && marketplace_kinds.contains(&PluginListMarketplaceKind::CreatedByMeRemote);
        let include_global_remote = context.remote_plugins_enabled() && !explicit_marketplace_kinds;
        let catalog = plugins_manager.marketplace_sources(include_global_remote, auth_mode);
        let remote_plugin_service_config =
            remote_plugin_service_config(&self.thread_manager, &config)?;
        let remote_catalog_cache_mode = if force_refetch {
            RemotePluginCatalogCacheMode::ForceRefetch
        } else {
            RemotePluginCatalogCacheMode::PreferCache
        };
        let mut remote_catalog_cache_refresh_scopes = Default::default();
        let (mut data, marketplace_load_errors, local_marketplaces) = if include_local {
            let context_for_marketplace_listing = context.clone();
            let plugins_manager_for_marketplace_listing = plugins_manager.clone();
            let shared_plugin_ids_by_local_path = load_shared_plugin_ids_by_local_path(&config)?;
            match tokio::task::spawn_blocking(move || {
                let outcome = plugins_manager_for_marketplace_listing
                    .plugin_provider()
                    .list_marketplaces(
                        &plugins_manager_for_marketplace_listing,
                        &context_for_marketplace_listing,
                        catalog,
                    )?;
                let local_marketplaces = outcome.marketplaces.clone();
                Ok::<
                    (
                        Vec<PluginMarketplaceEntry>,
                        Vec<codex_app_server_protocol::MarketplaceLoadErrorInfo>,
                        Vec<codex_core_plugins::ConfiguredMarketplace>,
                    ),
                    MarketplaceError,
                >((
                    outcome
                        .marketplaces
                        .into_iter()
                        .map(|marketplace| PluginMarketplaceEntry {
                            name: marketplace.name,
                            path: Some(marketplace.path),
                            interface: marketplace.interface.map(|interface| {
                                MarketplaceInterface {
                                    display_name: interface.display_name,
                                }
                            }),
                            plugins: marketplace
                                .plugins
                                .into_iter()
                                .map(|plugin| {
                                    convert_configured_marketplace_plugin_to_plugin_summary(
                                        plugin,
                                        &plugins_manager_for_marketplace_listing,
                                        &shared_plugin_ids_by_local_path,
                                    )
                                })
                                .collect(),
                        })
                        .collect(),
                    outcome
                        .errors
                        .into_iter()
                        .map(|err| codex_app_server_protocol::MarketplaceLoadErrorInfo {
                            marketplace_path: err.path,
                            message: err.message,
                        })
                        .collect(),
                    local_marketplaces,
                ))
            })
            .await
            {
                Ok(Ok(outcome)) => outcome,
                Ok(Err(err)) => {
                    return Err(Self::marketplace_error(err, "list marketplace plugins"));
                }
                Err(err) => {
                    return Err(internal_error(format!(
                        "failed to list marketplace plugins: {err}"
                    )));
                }
            }
        } else {
            (Vec::new(), Vec::new(), Vec::new())
        };

        let mut remote_marketplaces = Vec::new();
        // TODO(remote plugins): Remove this once remote plugins are ready and vertical plugins are
        // served directly from the normal remote catalog.
        if include_vertical && !config.features.enabled(Feature::RemotePlugin) {
            match codex_core_plugins::remote::fetch_openai_curated_remote_collection_marketplace(
                &remote_plugin_service_config,
                auth.as_ref(),
                /*catalog_cache_root*/ None,
                RemotePluginCatalogCacheMode::ForceRefetch,
            )
            .await
            .map(|outcome| outcome.marketplace)
            {
                Ok(Some(remote_marketplace)) => {
                    remote_marketplaces.push(remote_marketplace);
                }
                Ok(None) => {}
                Err(RemotePluginCatalogError::UnsupportedAuthMode) => {}
                Err(err) if explicit_marketplace_kinds => {
                    return Err(remote_plugin_catalog_error_to_jsonrpc(
                        err,
                        "list OpenAI Curated remote plugin catalog",
                    ));
                }
                Err(RemotePluginCatalogError::AuthRequired) => {}
                Err(err) => {
                    warn!(
                        error = %err,
                        "plugin/list openai-curated-remote collection fetch failed; returning local marketplaces only"
                    );
                }
            }
        }

        let mut remote_sources = Vec::new();
        remote_sources.extend(catalog.remote_source());
        if include_created_by_me_remote {
            remote_sources.push(RemoteMarketplaceSource::CreatedByMeRemote);
        }
        if context.global_config.plugins_enabled
            && marketplace_kinds.contains(&PluginListMarketplaceKind::WorkspaceDirectory)
        {
            remote_sources.push(RemoteMarketplaceSource::WorkspaceDirectory);
        }
        if include_shared_with_me && config.features.enabled(Feature::PluginSharing) {
            remote_sources.push(RemoteMarketplaceSource::SharedWithMe);
        }
        let featured =
            plugins_manager.featured_plugin_ids_for_config(&context.global_config, auth.as_ref());
        tokio::pin!(featured);
        let mut featured_result = None;
        if !remote_sources.is_empty() {
            let marketplaces = codex_core_plugins::remote::fetch_remote_marketplaces(
                &remote_plugin_service_config,
                auth.as_ref(),
                &remote_sources,
                /*catalog_cache_root*/ Some(config.codex_home.as_path()),
                remote_catalog_cache_mode,
            );
            tokio::pin!(marketplaces);
            let outcome = tokio::select! {
                outcome = &mut marketplaces => outcome,
                ids = &mut featured, if remote_sources.contains(&RemoteMarketplaceSource::Global) => {
                    featured_result = Some(ids);
                    marketplaces.await
                }
            };
            match outcome {
                Ok(outcome) => {
                    remote_catalog_cache_refresh_scopes = outcome.catalog_cache_refresh_scopes;
                    remote_marketplaces.extend(outcome.marketplaces);
                }
                Err(
                    err @ (RemotePluginCatalogError::AuthRequired
                    | RemotePluginCatalogError::UnsupportedAuthMode),
                ) if explicit_marketplace_kinds => {
                    return Err(remote_plugin_catalog_error_to_jsonrpc(
                        err,
                        "list remote plugin catalog",
                    ));
                }
                Err(
                    RemotePluginCatalogError::AuthRequired
                    | RemotePluginCatalogError::UnsupportedAuthMode,
                ) => {}
                Err(err) if explicit_marketplace_kinds => {
                    return Err(remote_plugin_catalog_error_to_jsonrpc(
                        err,
                        "list remote plugin catalog",
                    ));
                }
                Err(err) => {
                    warn!(
                        error = %err,
                        "plugin/list remote plugin catalog fetch failed; returning local marketplaces only"
                    );
                }
            }
        }
        if include_local
            || include_created_by_me_remote
            || include_shared_with_me
            || include_global_remote
            || !remote_catalog_cache_refresh_scopes.is_empty()
        {
            plugins_manager.maybe_start_plugin_list_background_tasks(
                &context,
                auth.clone(),
                PluginListBackgroundTaskOptions {
                    local_marketplaces,
                    remote_catalog_cache_refresh_scopes,
                },
                Some(self.effective_plugins_changed_callback()),
            );
        }

        data.extend(
            self.convert_remote_marketplaces(remote_marketplaces, &config.plugins)
                .await?,
        );
        let featured_plugin_ids = if data.iter().any(|marketplace| {
            marketplace.name == OPENAI_CURATED_MARKETPLACE_NAME
                || marketplace.name == REMOTE_GLOBAL_MARKETPLACE_NAME
        }) {
            let result = match featured_result {
                Some(result) => result,
                None => featured.await,
            };
            match result {
                Ok(featured_plugin_ids) => featured_plugin_ids,
                Err(err) => {
                    warn!(
                        error = %err,
                        "plugin/list featured plugin fetch failed; returning empty featured ids"
                    );
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };

        Ok(PluginListResponse {
            marketplaces: data,
            marketplace_load_errors,
            featured_plugin_ids,
        })
    }

    async fn plugin_installed_response(
        &self,
        params: PluginInstalledParams,
    ) -> Result<PluginInstalledResponse, JSONRPCErrorError> {
        let plugins_manager = self.thread_manager.plugins_manager();
        let PluginInstalledParams {
            cwds,
            install_suggestion_plugin_names,
        } = params;
        let roots = cwds.unwrap_or_default();
        let install_suggestion_plugin_names = install_suggestion_plugin_names
            .unwrap_or_default()
            .into_iter()
            .collect::<HashSet<_>>();

        let empty_response = || PluginInstalledResponse {
            marketplaces: Vec::new(),
            marketplace_load_errors: Vec::new(),
        };
        let config = self.load_catalog_config(&roots).await?;
        let context = self.load_marketplace_context(roots, &config).await;
        if !context.plugins_enabled() && context.load_errors.is_empty() {
            return Ok(empty_response());
        }
        let auth = self.auth_manager.auth().await;
        let auth_mode = auth.as_ref().map(CodexAuth::api_auth_mode);

        let catalog =
            plugins_manager.marketplace_sources(context.remote_plugins_enabled(), auth_mode);
        let remote_installed_plugin_visible_marketplaces =
            remote_installed_plugin_visible_marketplaces(&config, catalog);
        plugins_manager.maybe_start_remote_installed_plugin_bundle_sync(
            &context.global_config,
            auth.clone(),
            Some(self.effective_plugins_changed_callback()),
            codex_core_plugins::InstalledPluginSyncSource::PluginInstalled,
        );

        let (mut data, marketplace_load_errors) = self
            .load_local_installed_and_suggested_plugins(
                plugins_manager.clone(),
                &config,
                &context,
                install_suggestion_plugin_names,
                catalog,
            )
            .await?;

        if context.global_config.plugins_enabled {
            let remote_marketplaces = self
                .load_remote_installed_plugins(
                    plugins_manager,
                    &context.global_config,
                    &remote_installed_plugin_visible_marketplaces,
                    auth.as_ref(),
                )
                .await;
            data.extend(
                self.convert_remote_marketplaces(remote_marketplaces, &config.plugins)
                    .await?,
            );
        }
        filter_openai_curated_installed_conflicts(&mut data, catalog);

        Ok(PluginInstalledResponse {
            marketplaces: data,
            marketplace_load_errors,
        })
    }

    /// Build remote plugin responses on a blocking task, where installed packages can be read.
    async fn convert_remote_plugins<T>(
        &self,
        plugin_policy: &PluginsConfigToml,
        convert: impl FnOnce(&codex_core_plugins::PluginsManager, &PluginsConfigToml) -> T
        + Send
        + 'static,
    ) -> Result<T, JSONRPCErrorError>
    where
        T: Send + 'static,
    {
        let manager = self.thread_manager.plugins_manager();
        let plugin_policy = plugin_policy.clone();
        tokio::task::spawn_blocking(move || convert(&manager, &plugin_policy))
            .await
            .map_err(|err| {
                internal_error(format!("failed to resolve local plugin versions: {err}"))
            })
    }

    async fn convert_remote_marketplaces(
        &self,
        marketplaces: Vec<RemoteMarketplace>,
        plugin_policy: &PluginsConfigToml,
    ) -> Result<Vec<PluginMarketplaceEntry>, JSONRPCErrorError> {
        if marketplaces.is_empty() {
            return Ok(Vec::new());
        }
        self.convert_remote_plugins(plugin_policy, move |manager, policy| {
            marketplaces
                .into_iter()
                .map(|marketplace| remote_marketplace_to_info(marketplace, policy, manager))
                .collect()
        })
        .await
    }

    async fn load_local_installed_and_suggested_plugins(
        &self,
        plugins_manager: Arc<codex_core_plugins::PluginsManager>,
        config: &Config,
        context: &PluginMarketplaceContext,
        install_suggestion_plugin_names: HashSet<String>,
        catalog: MarketplaceSources,
    ) -> Result<
        (
            Vec<PluginMarketplaceEntry>,
            Vec<codex_app_server_protocol::MarketplaceLoadErrorInfo>,
        ),
        JSONRPCErrorError,
    > {
        let shared_plugin_ids_by_local_path = load_shared_plugin_ids_by_local_path(config)?;
        let context = context.clone();
        match tokio::task::spawn_blocking(move || {
            let outcome = plugins_manager.plugin_provider().list_installed_plugins(
                &plugins_manager,
                &context,
                catalog,
            )?;
            Ok::<
                (
                    Vec<PluginMarketplaceEntry>,
                    Vec<codex_app_server_protocol::MarketplaceLoadErrorInfo>,
                ),
                MarketplaceError,
            >((
                outcome
                    .marketplaces
                    .into_iter()
                    .filter_map(|marketplace| {
                        let plugins = marketplace
                            .plugins
                            .into_iter()
                            .filter(|plugin| {
                                plugin.installed
                                    || install_suggestion_plugin_names.contains(&plugin.name)
                            })
                            .map(|plugin| {
                                convert_configured_marketplace_plugin_to_plugin_summary(
                                    plugin,
                                    &plugins_manager,
                                    &shared_plugin_ids_by_local_path,
                                )
                            })
                            .collect::<Vec<_>>();

                        (!plugins.is_empty()).then_some(PluginMarketplaceEntry {
                            name: marketplace.name,
                            path: Some(marketplace.path),
                            interface: marketplace.interface.map(|interface| {
                                MarketplaceInterface {
                                    display_name: interface.display_name,
                                }
                            }),
                            plugins,
                        })
                    })
                    .collect(),
                outcome
                    .errors
                    .into_iter()
                    .map(|err| codex_app_server_protocol::MarketplaceLoadErrorInfo {
                        marketplace_path: err.path,
                        message: err.message,
                    })
                    .collect(),
            ))
        })
        .await
        {
            Ok(Ok(outcome)) => Ok(outcome),
            Ok(Err(err)) => Err(Self::marketplace_error(
                err,
                "list installed and suggested marketplace plugins",
            )),
            Err(err) => Err(internal_error(format!(
                "failed to list installed and suggested plugins: {err}"
            ))),
        }
    }

    async fn load_remote_installed_plugins(
        &self,
        plugins_manager: Arc<codex_core_plugins::PluginsManager>,
        plugins_input: &codex_core_plugins::PluginsConfigInput,
        visible_marketplaces: &[&str],
        auth: Option<&CodexAuth>,
    ) -> Vec<RemoteMarketplace> {
        let remote_marketplaces = if let Some(remote_marketplaces) = plugins_manager
            .build_remote_installed_plugin_marketplaces_from_cache(visible_marketplaces)
        {
            Ok(remote_marketplaces)
        } else {
            plugins_manager
                .build_and_cache_remote_installed_plugin_marketplaces(
                    plugins_input,
                    auth,
                    visible_marketplaces,
                    Some(self.effective_plugins_changed_callback()),
                )
                .await
        };

        match remote_marketplaces {
            Ok(remote_marketplaces) => remote_marketplaces,
            Err(
                RemotePluginCatalogError::AuthRequired
                | RemotePluginCatalogError::UnsupportedAuthMode,
            ) => Vec::new(),
            Err(err) => {
                warn!(
                    error = %err,
                    "plugin/installed remote installed plugin fetch failed; returning local marketplaces only"
                );
                Vec::new()
            }
        }
    }

    async fn plugin_read_response(
        &self,
        params: PluginReadParams,
    ) -> Result<PluginReadResponse, JSONRPCErrorError> {
        let plugins_manager = self.thread_manager.plugins_manager();
        let PluginReadParams {
            marketplace_path,
            remote_marketplace_name,
            plugin_name,
        } = params;
        let read_source = match (marketplace_path, remote_marketplace_name) {
            (Some(marketplace_path), None) => Ok(marketplace_path),
            (None, Some(remote_marketplace_name)) => Err(remote_marketplace_name),
            (Some(_), Some(_)) | (None, None) => {
                return Err(invalid_request(
                    "plugin/read requires exactly one of marketplacePath or remoteMarketplaceName",
                ));
            }
        };
        let config_cwd = read_source.as_ref().ok().and_then(|marketplace_path| {
            marketplace_path.as_path().parent().map(Path::to_path_buf)
        });

        let mut config = self.load_latest_config(config_cwd).await?;
        let auth = match self.auth_manager.auth_with_http_client_factory().await {
            Some((auth, factory)) => {
                config.application_network_policy = factory.network_policy().clone();
                Some(auth)
            }
            None => None,
        };
        let plugins_input = config.plugins_config_input();

        let plugin = match read_source {
            Ok(marketplace_path) => {
                let request = PluginReadRequest {
                    plugin_name,
                    marketplace_path,
                };
                let outcome = plugins_manager
                    .read_plugin_for_config(&plugins_input, &request)
                    .await
                    .map_err(|err| Self::marketplace_error(err, "read plugin details"))?;
                let shared_plugin_ids_by_local_path =
                    load_shared_plugin_ids_by_local_path(&config)?;
                let share_context = share_context_for_source(
                    &outcome.plugin.source,
                    &shared_plugin_ids_by_local_path,
                );
                let share_context = match share_context {
                    Some(context) => {
                        let remote_plugin_service_config =
                            remote_plugin_service_config(&self.thread_manager, &config)?;
                        match codex_core_plugins::remote::fetch_remote_plugin_share_context(
                            &remote_plugin_service_config,
                            auth.as_ref(),
                            &context.remote_plugin_id,
                        )
                        .await
                        {
                            Ok(Some(remote_share_context)) => {
                                if remote_share_context.share_principals.is_some() {
                                    Some(remote_plugin_share_context_to_info(remote_share_context))
                                } else {
                                    let remote_version = remote_share_context.remote_version;
                                    let can_publish_to_workspace =
                                        remote_share_context.can_publish_to_workspace;
                                    let remote_plugin_id = context.remote_plugin_id.clone();
                                    warn!(
                                        remote_plugin_id = %remote_plugin_id,
                                        "remote shared plugin detail did not include share principals; returning local share mapping context with remote version"
                                    );
                                    Some(PluginShareContext {
                                        remote_version,
                                        can_publish_to_workspace,
                                        ..context
                                    })
                                }
                            }
                            Ok(None) => {
                                warn!(
                                    remote_plugin_id = %context.remote_plugin_id,
                                    "remote shared plugin detail did not include share context; returning local share mapping context"
                                );
                                Some(context)
                            }
                            Err(err) => {
                                warn!(
                                    remote_plugin_id = %context.remote_plugin_id,
                                    error = %err,
                                    "failed to hydrate local plugin share context; returning local share mapping context"
                                );
                                Some(context)
                            }
                        }
                    }
                    None => None,
                };
                let app_summaries = load_plugin_app_summaries(
                    &self.thread_manager,
                    &config,
                    auth.as_ref(),
                    &outcome.plugin.apps,
                    &outcome.plugin.app_category_by_id,
                )
                .await;
                let visible_skills = outcome.plugin.skills.iter().filter(|skill| {
                    skill.matches_product_restriction_for_product(
                        self.thread_manager.session_source().restriction_product(),
                    )
                });
                let skills =
                    plugin_skills_to_info(visible_skills, &outcome.plugin.disabled_skill_paths);
                let onboarding_skill = if outcome.plugin.enabled
                    && let Some(path) = outcome.plugin.onboarding_skill.as_ref()
                {
                    let path = PathUri::from_abs_path(path);
                    skills
                        .iter()
                        .find(|skill| {
                            skill.enabled
                                && skill
                                    .path
                                    .as_ref()
                                    .and_then(LegacyAppPathString::to_inferred_path_uri)
                                    .as_ref()
                                    == Some(&path)
                        })
                        .cloned()
                } else {
                    None
                };
                let plugin = &outcome.plugin;
                let cached_version = plugin.local_version.as_deref().filter(|_| plugin.installed);
                PluginDetail {
                    marketplace_name: outcome.marketplace_name,
                    marketplace_path: outcome.marketplace_path,
                    summary: PluginSummary {
                        installed_path: plugins_manager
                            .cached_plugin_path(&plugin.id, cached_version)
                            .map(Into::into),
                        id: outcome.plugin.id,
                        remote_plugin_id: None,
                        version: None,
                        local_version: outcome.plugin.local_version,
                        name: outcome.plugin.name,
                        share_context,
                        source: marketplace_plugin_source_to_info(outcome.plugin.source),
                        installed: outcome.plugin.installed,
                        installed_at: None,
                        enabled: outcome.plugin.enabled,
                        install_policy: outcome.plugin.policy.installation.into(),
                        install_policy_source: None,
                        must_show_installation_interstitial: None,
                        auth_policy: outcome.plugin.policy.authentication.into(),
                        availability: PluginAvailability::Available,
                        disabled_reason: None,
                        eligible_plan_types: None,
                        interface: outcome.plugin.interface.map(local_plugin_interface_to_info),
                        keywords: outcome.plugin.keywords,
                    },
                    share_url: None,
                    description: outcome.plugin.description,
                    skills,
                    onboarding_skill,
                    hooks: outcome
                        .plugin
                        .hooks
                        .into_iter()
                        .map(plugin_hook_summary_to_info)
                        .collect(),
                    apps: app_summaries,
                    app_templates: Vec::new(),
                    mcp_servers: outcome.plugin.mcp_server_names,
                    scheduled_tasks: None,
                }
            }
            Err(remote_marketplace_name) => {
                if !config.features.enabled(Feature::Plugins) {
                    return Err(invalid_request(format!(
                        "remote plugin read is not enabled for marketplace {remote_marketplace_name}"
                    )));
                }
                let remote_plugin_service_config =
                    remote_plugin_service_config(&self.thread_manager, &config)?;
                validate_remote_plugin_id(&plugin_name)?;
                let remote_detail = codex_core_plugins::remote::fetch_remote_plugin_detail(
                    &remote_plugin_service_config,
                    auth.as_ref(),
                    &remote_marketplace_name,
                    &plugin_name,
                )
                .await
                .map_err(|err| {
                    remote_plugin_catalog_error_to_jsonrpc(err, "read remote plugin details")
                })?;
                let plugin_apps = remote_detail
                    .app_ids
                    .iter()
                    .cloned()
                    .map(codex_plugin::AppConnectorId)
                    .collect::<Vec<_>>();
                let app_category_by_id = remote_detail
                    .app_manifest
                    .as_ref()
                    .map(plugin_app_category_by_id_from_value)
                    .unwrap_or_default();
                let app_summaries = load_plugin_app_summaries(
                    &self.thread_manager,
                    &config,
                    auth.as_ref(),
                    &plugin_apps,
                    &app_category_by_id,
                )
                .await;
                self.convert_remote_plugins(&config.plugins, move |manager, policy| {
                    remote_plugin_detail_to_info(remote_detail, app_summaries, policy, manager)
                })
                .await?
            }
        };

        Ok(PluginReadResponse { plugin })
    }

    async fn plugin_skill_read_response(
        &self,
        params: PluginSkillReadParams,
    ) -> Result<PluginSkillReadResponse, JSONRPCErrorError> {
        let PluginSkillReadParams {
            remote_marketplace_name,
            remote_plugin_id,
            skill_name,
        } = params;

        let config = self.load_latest_config(/*fallback_cwd*/ None).await?;
        if !config.features.enabled(Feature::Plugins) {
            return Err(invalid_request(format!(
                "remote plugin skill read is not enabled for marketplace {remote_marketplace_name}"
            )));
        }
        validate_remote_plugin_id(&remote_plugin_id)?;
        if skill_name.is_empty() {
            return Err(invalid_request(
                "invalid remote plugin skill name: cannot be empty",
            ));
        }

        let auth = self.auth_manager.auth().await;
        let remote_plugin_service_config =
            remote_plugin_service_config(&self.thread_manager, &config)?;
        let remote_skill_detail = codex_core_plugins::remote::fetch_remote_plugin_skill_detail(
            &remote_plugin_service_config,
            auth.as_ref(),
            &remote_marketplace_name,
            &remote_plugin_id,
            &skill_name,
        )
        .await
        .map_err(|err| {
            remote_plugin_catalog_error_to_jsonrpc(err, "read remote plugin skill details")
        })?;

        Ok(PluginSkillReadResponse {
            contents: remote_skill_detail.contents,
        })
    }

    async fn plugin_share_save_response(
        &self,
        params: PluginShareSaveParams,
    ) -> Result<PluginShareSaveResponse, JSONRPCErrorError> {
        let (config, auth) = self.load_plugin_share_config_and_auth().await?;
        if !config.features.enabled(Feature::PluginSharing) {
            return Err(invalid_request("plugin sharing is disabled"));
        }
        let PluginShareSaveParams {
            plugin_path,
            remote_plugin_id,
            discoverability,
            share_targets,
        } = params;
        if let Some(remote_plugin_id) = remote_plugin_id.as_ref()
            && (remote_plugin_id.is_empty() || !is_valid_remote_plugin_id(remote_plugin_id))
        {
            return Err(invalid_request("invalid remote plugin id"));
        }
        if remote_plugin_id.is_some() && (discoverability.is_some() || share_targets.is_some()) {
            return Err(invalid_request(
                "discoverability and shareTargets are only supported when creating a plugin share; use plugin/share/updateTargets to update share settings",
            ));
        }
        if discoverability == Some(PluginShareDiscoverability::Listed) {
            return Err(invalid_request(
                "discoverability LISTED is not supported for plugin/share/save; use UNLISTED or PRIVATE",
            ));
        }
        if let Some(share_targets) = share_targets.as_ref() {
            validate_client_plugin_share_targets(share_targets)?;
        }

        let remote_plugin_service_config =
            remote_plugin_service_config(&self.thread_manager, &config)?;
        let access_policy = codex_core_plugins::remote::RemotePluginShareAccessPolicy {
            discoverability: discoverability.map(remote_plugin_share_discoverability),
            share_targets: share_targets.map(remote_plugin_share_targets),
        };
        let result = codex_core_plugins::remote::save_remote_plugin_share(
            &remote_plugin_service_config,
            auth.as_ref(),
            config.codex_home.as_path(),
            &plugin_path,
            remote_plugin_id.as_deref(),
            access_policy,
        )
        .await
        .map_err(|err| remote_plugin_catalog_error_to_jsonrpc(err, "save remote plugin share"))?;
        codex_core_plugins::remote::invalidate_cached_remote_plugin_catalog_scopes(
            config.codex_home.as_path(),
            &remote_plugin_service_config,
            auth.as_ref(),
            &[RemotePluginScope::User, RemotePluginScope::Workspace],
        );
        let remote_plugin_id = result.remote_plugin_id;
        self.clear_plugin_related_caches();
        Ok(PluginShareSaveResponse {
            remote_plugin_id,
            share_url: result.share_url.unwrap_or_default(),
            can_publish_to_workspace: result.can_publish_to_workspace,
        })
    }

    async fn plugin_share_update_targets_response(
        &self,
        params: PluginShareUpdateTargetsParams,
    ) -> Result<PluginShareUpdateTargetsResponse, JSONRPCErrorError> {
        let (config, auth) = self.load_plugin_share_config_and_auth().await?;
        if !config.features.enabled(Feature::PluginSharing) {
            return Err(invalid_request("plugin sharing is disabled"));
        }
        let PluginShareUpdateTargetsParams {
            remote_plugin_id,
            discoverability,
            share_targets,
        } = params;
        if remote_plugin_id.is_empty() || !is_valid_remote_plugin_id(&remote_plugin_id) {
            return Err(invalid_request("invalid remote plugin id"));
        }
        validate_client_plugin_share_targets(&share_targets)?;

        let remote_plugin_service_config =
            remote_plugin_service_config(&self.thread_manager, &config)?;
        let result = codex_core_plugins::remote::update_remote_plugin_share_targets(
            &remote_plugin_service_config,
            auth.as_ref(),
            &remote_plugin_id,
            remote_plugin_share_targets(share_targets),
            remote_plugin_share_update_discoverability(discoverability),
        )
        .await
        .map_err(|err| {
            remote_plugin_catalog_error_to_jsonrpc(err, "update remote plugin share targets")
        })?;
        codex_core_plugins::remote::invalidate_cached_remote_plugin_catalog_scopes(
            config.codex_home.as_path(),
            &remote_plugin_service_config,
            auth.as_ref(),
            &[RemotePluginScope::User, RemotePluginScope::Workspace],
        );
        self.clear_plugin_related_caches();
        Ok(PluginShareUpdateTargetsResponse {
            principals: result
                .principals
                .into_iter()
                .map(plugin_share_principal_from_remote)
                .collect(),
            discoverability: remote_plugin_share_discoverability_to_info(result.discoverability),
        })
    }

    async fn plugin_share_list_response(
        &self,
        _params: PluginShareListParams,
    ) -> Result<PluginShareListResponse, JSONRPCErrorError> {
        let (config, auth) = self.load_plugin_share_config_and_auth().await?;
        let remote_plugin_service_config =
            remote_plugin_service_config(&self.thread_manager, &config)?;
        let shares = codex_core_plugins::remote::list_remote_plugin_shares(
            &remote_plugin_service_config,
            auth.as_ref(),
            config.codex_home.as_path(),
        )
        .await
        .map_err(|err| remote_plugin_catalog_error_to_jsonrpc(err, "list remote plugin shares"))?;
        if shares.is_empty() {
            return Ok(PluginShareListResponse { data: Vec::new() });
        }
        let data = self
            .convert_remote_plugins(&config.plugins, move |manager, policy| {
                shares
                    .into_iter()
                    .map(|share| PluginShareListItem {
                        plugin: installed_remote_plugin_summary_to_info(
                            share.summary,
                            policy,
                            manager,
                        ),
                        local_plugin_path: share.local_plugin_path,
                    })
                    .collect()
            })
            .await?;
        Ok(PluginShareListResponse { data })
    }

    async fn plugin_share_checkout_response(
        &self,
        params: PluginShareCheckoutParams,
    ) -> Result<PluginShareCheckoutResponse, JSONRPCErrorError> {
        let (config, auth) = self.load_plugin_share_config_and_auth().await?;
        if !config.features.enabled(Feature::PluginSharing) {
            return Err(invalid_request("plugin sharing is disabled"));
        }
        let PluginShareCheckoutParams { remote_plugin_id } = params;
        if remote_plugin_id.is_empty() || !is_valid_remote_plugin_id(&remote_plugin_id) {
            return Err(invalid_request("invalid remote plugin id"));
        }

        let remote_plugin_service_config =
            remote_plugin_service_config(&self.thread_manager, &config)?;
        let result = codex_core_plugins::remote::checkout_remote_plugin_share(
            &remote_plugin_service_config,
            auth.as_ref(),
            config.codex_home.as_path(),
            &remote_plugin_id,
        )
        .await
        .map_err(|err| remote_plugin_catalog_error_to_jsonrpc(err, "checkout plugin share"))?;
        self.clear_plugin_related_caches();
        Ok(PluginShareCheckoutResponse {
            remote_plugin_id: result.remote_plugin_id,
            plugin_id: result.plugin_id,
            plugin_name: result.plugin_name,
            plugin_path: result.plugin_path,
            marketplace_name: result.marketplace_name,
            marketplace_path: result.marketplace_path,
            remote_version: result.remote_version,
        })
    }

    async fn plugin_share_delete_response(
        &self,
        params: PluginShareDeleteParams,
    ) -> Result<PluginShareDeleteResponse, JSONRPCErrorError> {
        let (config, auth) = self.load_plugin_share_config_and_auth().await?;
        let PluginShareDeleteParams { remote_plugin_id } = params;
        if remote_plugin_id.is_empty() || !is_valid_remote_plugin_id(&remote_plugin_id) {
            return Err(invalid_request("invalid remote plugin id"));
        }

        let remote_plugin_service_config =
            remote_plugin_service_config(&self.thread_manager, &config)?;
        codex_core_plugins::remote::delete_remote_plugin_share(
            &remote_plugin_service_config,
            auth.as_ref(),
            config.codex_home.as_path(),
            &remote_plugin_id,
        )
        .await
        .map_err(|err| remote_plugin_catalog_error_to_jsonrpc(err, "delete remote plugin share"))?;
        codex_core_plugins::remote::invalidate_cached_remote_plugin_catalog_scopes(
            config.codex_home.as_path(),
            &remote_plugin_service_config,
            auth.as_ref(),
            &[RemotePluginScope::User, RemotePluginScope::Workspace],
        );
        self.clear_plugin_related_caches();
        Ok(PluginShareDeleteResponse {})
    }

    async fn load_plugin_share_config_and_auth(
        &self,
    ) -> Result<(Config, Option<CodexAuth>), JSONRPCErrorError> {
        let config = self.load_latest_config(/*fallback_cwd*/ None).await?;
        if !config.features.enabled(Feature::Plugins) {
            return Err(invalid_request("plugin sharing is not enabled"));
        }
        let auth = self.auth_manager.auth().await;
        Ok((config, auth))
    }

    async fn plugin_install_response(
        &self,
        params: PluginInstallParams,
    ) -> Result<PluginInstallResponse, JSONRPCErrorError> {
        let PluginInstallParams {
            marketplace_path,
            remote_marketplace_name,
            install_attempt_id,
            plugin_name,
        } = params;
        let marketplace_path = match (marketplace_path, remote_marketplace_name) {
            (Some(marketplace_path), None) => marketplace_path,
            (None, Some(remote_marketplace_name)) => {
                return self
                    .remote_plugin_install_response(
                        remote_marketplace_name,
                        plugin_name,
                        install_attempt_id,
                    )
                    .await;
            }
            (Some(_), Some(_)) | (None, None) => {
                return Err(invalid_request(
                    "plugin/install requires exactly one of marketplacePath or remoteMarketplaceName",
                ));
            }
        };
        let config_cwd = marketplace_path.as_path().parent().map(Path::to_path_buf);
        let mut config = self.load_latest_config(config_cwd.clone()).await?;
        let auth = match self.auth_manager.auth_with_http_client_factory().await {
            Some((auth, factory)) => {
                config.application_network_policy = factory.network_policy().clone();
                Some(auth)
            }
            None => None,
        };

        let plugins_manager = self.thread_manager.plugins_manager();
        let marketplace_display = marketplace_path.display().to_string();
        let plugin_name_for_log = plugin_name.clone();
        let request = PluginInstallRequest {
            plugin_name,
            marketplace_path,
        };

        let result = match plugins_manager
            .install_plugin(&config.config_layer_stack, request)
            .await
        {
            Ok(result) => result,
            Err(err) => {
                warn!(
                    marketplace = %marketplace_display,
                    plugin_name = %plugin_name_for_log,
                    "failed to install plugin: {err}"
                );
                return Err(Self::plugin_install_error(err));
            }
        };
        let config = match self.load_latest_config(config_cwd).await {
            Ok(mut reloaded_config) => {
                // Keep the policy captured with this installation's auth snapshot.
                reloaded_config.application_network_policy = config.application_network_policy;
                reloaded_config
            }
            Err(err) => {
                warn!(
                    "failed to reload config after plugin install, using current config: {err:?}"
                );
                config
            }
        };

        self.clear_plugin_related_caches();
        reload_user_config(&self.config_manager, &self.thread_manager).await;
        self.thread_manager
            .invalidate_mcp_runtimes_for(McpRefreshReason::PluginInstalled)
            .await;
        self.thread_manager.refresh_hook_runtimes().await;

        let plugin_mcp_servers = load_configured_plugin_mcp_servers(
            result.installed_path.as_path(),
            auth.as_ref().map(CodexAuth::auth_mode),
            &result.plugin_id,
            &config.config_layer_stack,
            config.codex_home.as_path(),
        )
        .await;
        if !plugin_mcp_servers.is_empty() {
            let redirect_mode = plugin_redirect_mode(result.installed_path.as_path());
            self.start_plugin_mcp_oauth_logins(
                &config,
                &result.plugin_id,
                plugin_mcp_servers,
                redirect_mode,
            )
            .await;
        }

        let plugin_app_declarations =
            load_plugin_apps(result.installed_path.as_path(), &result.plugin_id).await;
        let apps_needing_auth = self
            .plugin_apps_needing_auth_for_install(
                &config,
                auth.as_ref(),
                &result.plugin_id.as_key(),
                &plugin_app_declarations,
            )
            .await;

        Ok(PluginInstallResponse {
            auth_policy: result.auth_policy.into(),
            apps_needing_auth,
        })
    }

    async fn remote_plugin_install_response(
        &self,
        remote_marketplace_name: String,
        remote_plugin_id: String,
        install_attempt_id: Option<String>,
    ) -> Result<PluginInstallResponse, JSONRPCErrorError> {
        let mut config = self.load_latest_config(/*fallback_cwd*/ None).await?;
        let _ = self
            .thread_manager
            .runtime_auth_for_config(&config)
            .map_err(|error| internal_error(error.to_string()))?;
        let auth = match self.auth_manager.auth_with_http_client_factory().await {
            Some((auth, factory)) => {
                config.application_network_policy = factory.network_policy().clone();
                Some(auth)
            }
            None => None,
        };
        let plugins_manager = self.thread_manager.plugins_manager();
        let installation = plugins_manager
            .install_remote_plugin(
                &config.plugins_config_input(),
                auth.as_ref(),
                RemotePluginInstallRequest {
                    marketplace_name: remote_marketplace_name.clone(),
                    remote_plugin_id: remote_plugin_id.clone(),
                    install_attempt_id,
                },
                Some(self.effective_plugins_changed_callback()),
            )
            .await
            .map_err(|err| {
                let classification = match err.kind.as_ref() {
                    RemotePluginOperationErrorKind::Catalog { source, .. } => Some((
                        remote_plugin_catalog_error_type(source),
                        source.sub_error_type(),
                        PluginInstallTelemetry::default(),
                    )),
                    RemotePluginOperationErrorKind::Bundle { source, .. } => {
                        Some(remote_plugin_bundle_install_failure(source))
                    }
                    RemotePluginOperationErrorKind::DisabledByAdmin(_) => Some((
                        "remote_plugin_not_available",
                        Some("disabled_by_admin".to_string()),
                        PluginInstallTelemetry::default(),
                    )),
                    RemotePluginOperationErrorKind::NotAvailable(_) => Some((
                        "remote_plugin_not_available",
                        Some("install_policy_not_available".to_string()),
                        PluginInstallTelemetry::default(),
                    )),
                    RemotePluginOperationErrorKind::Sync { .. }
                    | RemotePluginOperationErrorKind::InvalidRequest(_)
                    | RemotePluginOperationErrorKind::Internal(_) => None,
                };
                if let Some((error_type, sub_error_type, install_telemetry)) = classification {
                    let marketplace = err
                        .plugin_id
                        .as_ref()
                        .map(|id| id.marketplace_name.as_str())
                        .unwrap_or(&remote_marketplace_name);
                    let catalog_plugin_id = match err.kind.as_ref() {
                        RemotePluginOperationErrorKind::Bundle {
                            catalog_plugin_id, ..
                        } => Some(catalog_plugin_id.as_str()),
                        _ => None,
                    };
                    let remote_plugin_id = PluginInstallTelemetry::remote_plugin_id(
                        &remote_plugin_id,
                        catalog_plugin_id,
                    );
                    self.track_plugin_install_failed_for_remote_plugin(
                        remote_plugin_id,
                        marketplace,
                        err.plugin_id.as_ref(),
                        (error_type, sub_error_type),
                        install_telemetry.with_plugin_scope(
                            err.plugin_scope.map(RemotePluginScope::telemetry_label),
                        ),
                        err.to_string(),
                    );
                }
                remote_plugin_operation_error_to_jsonrpc(err)
            })?;
        // Retain the installation outcome through OAuth/app setup: it protects the bundle from pruning.
        let remote_detail = installation.detail;
        let result = installation.installed;

        let plugin_metadata = self
            .thread_manager
            .plugins_manager()
            .telemetry_metadata_for_installed_plugin_with_remote_id(
                &result.plugin_id,
                PluginInstallTelemetry::remote_plugin_id(
                    &remote_plugin_id,
                    Some(&remote_detail.summary.remote_plugin_id),
                ),
            )
            .await;
        self.analytics_events_client
            .track_plugin_installed(PluginEventMetadata {
                plugin: plugin_metadata,
                install_telemetry: PluginInstallTelemetry::installed(
                    installation.archive_verification,
                ),
            });

        let config = match self.load_latest_config(/*fallback_cwd*/ None).await {
            Ok(mut reloaded_config) => {
                // Keep the policy captured with this installation's auth snapshot.
                reloaded_config.application_network_policy = config.application_network_policy;
                reloaded_config
            }
            Err(err) => {
                warn!(
                    "failed to reload config after remote plugin install, skipping auth setup: {err:?}"
                );
                return Ok(PluginInstallResponse {
                    auth_policy: remote_detail.summary.auth_policy,
                    apps_needing_auth: Vec::new(),
                });
            }
        };

        if !config.plugins.allows_plugin(&result.plugin_id.as_key()) {
            return Ok(PluginInstallResponse {
                auth_policy: remote_detail.summary.auth_policy,
                apps_needing_auth: Vec::new(),
            });
        }

        let plugin_mcp_servers = load_configured_plugin_mcp_servers(
            result.installed_path.as_path(),
            auth.as_ref().map(CodexAuth::auth_mode),
            &result.plugin_id,
            &config.config_layer_stack,
            config.codex_home.as_path(),
        )
        .await;
        if !plugin_mcp_servers.is_empty() {
            let redirect_mode = plugin_redirect_mode(result.installed_path.as_path());
            self.start_plugin_mcp_oauth_logins(
                &config,
                &result.plugin_id,
                plugin_mcp_servers,
                redirect_mode,
            )
            .await;
        }

        let is_chatgpt_auth = auth.as_ref().is_some_and(CodexAuth::is_chatgpt_auth);
        let apps_needing_auth =
            if let Some(app_ids_needing_auth) = installation.app_ids_needing_auth {
                if app_ids_needing_auth.is_empty()
                    || !config.features.apps_enabled_for_auth(is_chatgpt_auth)
                {
                    Vec::new()
                } else {
                    let plugin_apps = app_ids_needing_auth
                        .into_iter()
                        .map(codex_plugin::AppConnectorId)
                        .collect::<Vec<_>>();
                    let app_category_by_id = remote_detail
                        .app_manifest
                        .as_ref()
                        .map(plugin_app_category_by_id_from_value)
                        .unwrap_or_default();
                    load_plugin_app_summaries(
                        &self.thread_manager,
                        &config,
                        auth.as_ref(),
                        &plugin_apps,
                        &app_category_by_id,
                    )
                    .await
                }
            } else {
                let plugin_app_declarations =
                    load_plugin_apps(result.installed_path.as_path(), &result.plugin_id).await;
                self.plugin_apps_needing_auth_for_install(
                    &config,
                    auth.as_ref(),
                    &result.plugin_id.as_key(),
                    &plugin_app_declarations,
                )
                .await
            };

        Ok(PluginInstallResponse {
            auth_policy: remote_detail.summary.auth_policy,
            apps_needing_auth,
        })
    }

    fn track_plugin_install_failed_for_remote_plugin(
        &self,
        remote_plugin_id: &str,
        marketplace_name: &str,
        plugin_id: Option<&PluginId>,
        (error_type, sub_error_type): (&'static str, Option<String>),
        install_telemetry: PluginInstallTelemetry,
        error_message: String,
    ) {
        tracing::warn!(
            remote_plugin_id = %remote_plugin_id,
            marketplace_name = %marketplace_name,
            error_type = %error_type,
            sub_error_type = sub_error_type.as_deref(),
            error = %error_message,
            "remote plugin install failed"
        );
        let plugin = if let Some(plugin_id) = plugin_id {
            self.thread_manager
                .plugins_manager()
                .telemetry_metadata_for_plugin_id_with_remote_id(plugin_id, remote_plugin_id)
        } else {
            PluginTelemetryMetadata {
                plugin_id: None,
                remote_plugin_id: Some(remote_plugin_id.to_string()),
                capability_summary: None,
            }
        };
        self.analytics_events_client.track_plugin_install_failed(
            PluginEventMetadata {
                plugin,
                install_telemetry,
            },
            PluginInstallSource::Manual,
            error_type.to_string(),
            sub_error_type,
        );
    }

    async fn plugin_apps_needing_auth_for_install(
        &self,
        config: &Config,
        auth: Option<&CodexAuth>,
        plugin_id: &str,
        plugin_app_declarations: &[codex_plugin::AppDeclaration],
    ) -> Vec<AppSummary> {
        if plugin_app_declarations.is_empty()
            || !config
                .features
                .apps_enabled_for_auth(auth.is_some_and(CodexAuth::is_chatgpt_auth))
        {
            return Vec::new();
        }

        let plugin_apps =
            codex_plugin::app_connector_ids_from_declarations(plugin_app_declarations);
        let app_category_by_id = plugin_app_declarations
            .iter()
            .filter_map(|app| {
                app.category
                    .as_ref()
                    .map(|category| (app.connector_id.0.clone(), category.clone()))
            })
            .collect();
        let environment_manager = self.thread_manager.environment_manager();
        let (app_summaries, accessible_connectors_result) = tokio::join!(
            load_plugin_app_summaries(
                &self.thread_manager,
                config,
                auth,
                &plugin_apps,
                &app_category_by_id
            ),
            connectors::list_accessible_connectors_from_mcp_tools_with_mcp_manager(
                config,
                /*force_refetch*/ true,
                Arc::clone(&environment_manager),
                self.thread_manager.mcp_manager(),
            ),
        );

        let (accessible_connectors, codex_apps_ready) = match accessible_connectors_result {
            Ok(status) => (status.connectors, status.codex_apps_ready),
            Err(err) => {
                warn!(
                    plugin = plugin_id,
                    "failed to load accessible apps after plugin install: {err:#}"
                );
                (
                    connectors::list_cached_accessible_connectors_from_mcp_tools(config, auth)
                        .unwrap_or_default(),
                    false,
                )
            }
        };
        if !codex_apps_ready {
            warn!(
                plugin = plugin_id,
                "codex_apps MCP not ready after plugin install; skipping appsNeedingAuth check"
            );
            return Vec::new();
        }

        let accessible_ids = accessible_connectors
            .iter()
            .map(|connector| connector.id.as_str())
            .collect::<HashSet<_>>();
        app_summaries
            .into_iter()
            .filter(|app| !accessible_ids.contains(app.id.as_str()))
            .collect()
    }

    async fn start_plugin_mcp_oauth_logins(
        &self,
        config: &Config,
        plugin_id: &PluginId,
        mut plugin_mcp_servers: HashMap<String, McpServerConfig>,
        redirect_mode: StreamableHttpRedirectMode,
    ) {
        if config.mcp_oauth_credentials_store_mode == OAuthCredentialsStoreMode::Disabled {
            return;
        }
        let plugin_id = plugin_id.as_key();
        config.apply_plugin_mcp_server_requirements(&plugin_id, &mut plugin_mcp_servers);
        let runtime_context = McpRuntimeContext::new(
            self.thread_manager.environment_manager(),
            config.cwd.to_path_buf(),
        );
        for (name, server) in plugin_mcp_servers {
            // EMA uses the account's enterprise grant, never per-plugin OAuth fallback.
            if !server.enabled || matches!(server.auth, codex_config::types::McpServerAuth::EmaAuth)
            {
                continue;
            }
            if !server.is_local_environment() {
                warn!(
                    plugin = %plugin_id,
                    server = %name,
                    environment_id = %server.environment_id,
                    "skipping plugin MCP OAuth for an unowned environment"
                );
                continue;
            }
            let http_client = match runtime_context.resolve_http_client(&name, &server) {
                Ok(http_client) => http_client,
                Err(err) => {
                    warn!("failed to resolve MCP runtime for plugin install {name}: {err}");
                    continue;
                }
            };
            let login_support = oauth_login_support(
                &server.transport,
                Arc::clone(&http_client),
                OAuthDiscoveryTimeout::LOCAL,
                redirect_mode,
            )
            .await;
            let oauth_config = match login_support {
                McpOAuthLoginSupport::Supported(config) => config,
                McpOAuthLoginSupport::Unsupported => continue,
                McpOAuthLoginSupport::Unknown(err) => {
                    warn!(
                        "MCP server may or may not require login for plugin install {name}: {err}"
                    );
                    continue;
                }
            };

            let resolved_scopes = resolve_oauth_scopes(
                /*explicit_scopes*/ None,
                server.scopes.clone(),
                oauth_config.discovered_scopes.clone(),
            );

            let store_mode = config.mcp_oauth_credentials_store_mode;
            let keyring_backend_kind = config.auth_keyring_backend_kind();
            let callback_port = server.oauth_callback_port(config.mcp_oauth_callback_port);
            let callback_url = match resolve_oauth_callback(
                &server,
                &oauth_config.url,
                config.mcp_oauth_callback_url.as_deref(),
            ) {
                Ok(callback_url) => callback_url,
                Err(error) => {
                    warn!(
                        "failed to resolve MCP OAuth callback for plugin install {name}: {error}"
                    );
                    continue;
                }
            };
            let outgoing = Arc::clone(&self.outgoing);
            let notification_name = name.clone();
            let oauth_credential_name = server.oauth_credential_name(&name).into_owned();
            let thread_manager = Arc::clone(&self.thread_manager);
            let http_client = Arc::clone(&http_client);
            let global_callback_url = config.mcp_oauth_callback_url.clone();

            tokio::spawn(async move {
                let oauth_client_config = server.oauth.as_ref();
                let first_attempt = perform_oauth_login_silent(
                    &oauth_credential_name,
                    &oauth_config.url,
                    store_mode,
                    keyring_backend_kind,
                    oauth_config.http_headers.clone(),
                    oauth_config.env_http_headers.clone(),
                    &resolved_scopes.scopes,
                    oauth_client_config,
                    McpOAuthClientRegistration::Auto,
                    server.oauth_resource.as_deref(),
                    callback_port,
                    callback_url.as_deref(),
                    global_callback_url.as_deref(),
                    Arc::clone(&http_client),
                    redirect_mode,
                )
                .await;

                let final_result = match first_attempt {
                    Err(err) if should_retry_without_scopes(&resolved_scopes, &err) => {
                        perform_oauth_login_silent(
                            &oauth_credential_name,
                            &oauth_config.url,
                            store_mode,
                            keyring_backend_kind,
                            oauth_config.http_headers,
                            oauth_config.env_http_headers,
                            &[],
                            oauth_client_config,
                            McpOAuthClientRegistration::Auto,
                            server.oauth_resource.as_deref(),
                            callback_port,
                            callback_url.as_deref(),
                            global_callback_url.as_deref(),
                            http_client,
                            redirect_mode,
                        )
                        .await
                    }
                    result => result,
                };

                let (success, error) = match final_result {
                    Ok(()) => (true, None),
                    Err(err) => (false, Some(err.to_string())),
                };
                if success {
                    thread_manager
                        .invalidate_mcp_runtimes_for(McpRefreshReason::PluginOAuthLoginCompleted)
                        .await;
                }

                let notification = ServerNotification::McpServerOauthLoginCompleted(
                    McpServerOauthLoginCompletedNotification {
                        name: notification_name,
                        thread_id: None,
                        login_id: None,
                        success,
                        error,
                    },
                );
                outgoing.send_server_notification(notification).await;
            });
        }
    }

    async fn plugin_uninstall_response(
        &self,
        params: PluginUninstallParams,
    ) -> Result<PluginUninstallResponse, JSONRPCErrorError> {
        let PluginUninstallParams { plugin_id } = params;
        if codex_plugin::PluginId::parse(&plugin_id).is_err()
            && !is_valid_remote_plugin_id(&plugin_id)
        {
            return Err(invalid_request("invalid remote plugin id"));
        }
        if is_valid_remote_plugin_id(&plugin_id) {
            return self.remote_plugin_uninstall_response(plugin_id).await;
        }
        let plugins_manager = self.thread_manager.plugins_manager();

        plugins_manager
            .uninstall_plugin(plugin_id)
            .await
            .map_err(Self::plugin_uninstall_error)?;
        match self.load_latest_config(/*fallback_cwd*/ None).await {
            Ok(_) => {
                self.on_effective_plugins_changed(McpRefreshReason::PluginUninstalled)
                    .await
            }
            Err(err) => {
                warn!(
                    "failed to reload config after plugin uninstall, clearing plugin-related caches only: {err:?}"
                );
                self.clear_plugin_related_caches();
            }
        }
        Ok(PluginUninstallResponse {})
    }

    fn plugin_install_error(err: CorePluginInstallError) -> JSONRPCErrorError {
        if err.is_invalid_request() {
            return invalid_request(err.to_string());
        }

        match err {
            CorePluginInstallError::Marketplace(err) => {
                Self::marketplace_error(err, "install plugin")
            }
            CorePluginInstallError::Config(err) => {
                internal_error(format!("failed to persist installed plugin config: {err}"))
            }
            CorePluginInstallError::Remote(err) => {
                internal_error(format!("failed to enable remote plugin: {err}"))
            }
            CorePluginInstallError::Join(err) => {
                internal_error(format!("failed to install plugin: {err}"))
            }
            CorePluginInstallError::Store(err) => {
                internal_error(format!("failed to install plugin: {err}"))
            }
        }
    }

    fn plugin_uninstall_error(err: CorePluginUninstallError) -> JSONRPCErrorError {
        if err.is_invalid_request() {
            return invalid_request(err.to_string());
        }

        match err {
            CorePluginUninstallError::Config(err) => {
                internal_error(format!("failed to clear plugin config: {err}"))
            }
            CorePluginUninstallError::Remote(err) => {
                internal_error(format!("failed to uninstall remote plugin: {err}"))
            }
            CorePluginUninstallError::Join(err) => {
                internal_error(format!("failed to uninstall plugin: {err}"))
            }
            CorePluginUninstallError::Store(err) => {
                internal_error(format!("failed to uninstall plugin: {err}"))
            }
            CorePluginUninstallError::InvalidPluginId(_) => {
                unreachable!("invalid plugin ids are handled above");
            }
        }
    }

    fn marketplace_error(err: MarketplaceError, action: &str) -> JSONRPCErrorError {
        match err {
            MarketplaceError::MarketplaceNotFound { .. }
            | MarketplaceError::InvalidMarketplaceFile { .. }
            | MarketplaceError::PluginNotFound { .. }
            | MarketplaceError::PluginNotAvailable { .. }
            | MarketplaceError::PluginsDisabled
            | MarketplaceError::InvalidPlugin(_) => invalid_request(err.to_string()),
            MarketplaceError::Io { .. } => internal_error(format!("failed to {action}: {err}")),
        }
    }

    async fn remote_plugin_uninstall_response(
        &self,
        plugin_id: String,
    ) -> Result<PluginUninstallResponse, JSONRPCErrorError> {
        let config = self.load_latest_config(/*fallback_cwd*/ None).await?;
        let _ = self
            .thread_manager
            .runtime_auth_for_config(&config)
            .map_err(|error| internal_error(error.to_string()))?;
        let auth = self.auth_manager.auth().await;
        let outcome = self
            .thread_manager
            .plugins_manager()
            .uninstall_remote_plugin(
                &config.plugins_config_input(),
                auth.as_ref(),
                &plugin_id,
                Some(self.effective_plugins_changed_callback()),
            )
            .await
            .map_err(remote_plugin_operation_error_to_jsonrpc)?;
        self.analytics_events_client
            .track_plugin_uninstalled(outcome.telemetry);
        if outcome.effective_plugins_changed {
            self.on_effective_plugins_changed(McpRefreshReason::RemotePluginUninstalled)
                .await;
        }
        if let Some(err) = outcome.cache_removal_error {
            return Err(remote_plugin_catalog_error_to_jsonrpc(
                err,
                "uninstall remote plugin",
            ));
        }

        Ok(PluginUninstallResponse {})
    }
}

async fn load_plugin_app_summaries(
    thread_manager: &ThreadManager,
    config: &Config,
    auth: Option<&CodexAuth>,
    plugin_apps: &[codex_plugin::AppConnectorId],
    app_category_by_id: &HashMap<String, String>,
) -> Vec<AppSummary> {
    let mut seen_app_ids = HashSet::new();
    let app_ids = plugin_apps
        .iter()
        .map(|app| app.0.clone())
        .filter(|app_id| seen_app_ids.insert(app_id.clone()))
        .collect::<Vec<_>>();
    let mut metadata_by_id = HashMap::new();
    if let Some(auth) = auth.filter(|auth| {
        config
            .features
            .apps_enabled_for_auth(auth.uses_codex_backend())
    }) {
        metadata_by_id.extend(
            codex_connectors::ConnectorMetadataStore::new(
                config.chatgpt_base_url.clone(),
                auth.get_account_id(),
                auth.get_chatgpt_user_id(),
                auth.is_workspace_account(),
            )
            .fresh_records(&app_ids, /*include_tools*/ false),
        );
        let runtime = thread_manager.runtime_auth_for_config(config);
        for app_ids in app_ids.chunks(APP_READ_MAX_IDS) {
            let runtime = match &runtime {
                Ok(runtime) => runtime.as_ref(),
                Err(error) => {
                    warn!("failed to initialize app metadata authentication: {error}");
                    break;
                }
            };
            match connectors::read_connector_metadata(
                config, auth, runtime, app_ids, /*include_tools*/ false,
            )
            .await
            {
                Ok(result) => metadata_by_id.extend(
                    result
                        .apps
                        .into_iter()
                        .map(|metadata| (metadata.id.clone(), metadata)),
                ),
                Err(err) => {
                    warn!("failed to load app metadata for plugin: {err:#}");
                    break;
                }
            }
        }
    }

    app_ids
        .into_iter()
        .map(|app_id| {
            let (name, description) = metadata_by_id
                .remove(&app_id)
                .map(|metadata| (metadata.name, metadata.description))
                .unwrap_or_else(|| (app_id.clone(), None));
            let category = app_category_by_id.get(&app_id).cloned();
            AppSummary {
                install_url: Some(codex_connectors::metadata::connector_install_url(
                    &name, &app_id,
                )),
                id: app_id,
                name,
                description,
                category,
            }
        })
        .collect()
}

fn plugin_app_category_by_id_from_value(value: &serde_json::Value) -> HashMap<String, String> {
    codex_core_plugins::loader::plugin_app_declarations_from_value(value)
        .into_iter()
        .filter_map(|app| app.category.map(|category| (app.connector_id.0, category)))
        .collect()
}

fn remote_marketplace_to_info(
    marketplace: RemoteMarketplace,
    plugin_policy: &PluginsConfigToml,
    manager: &codex_core_plugins::PluginsManager,
) -> PluginMarketplaceEntry {
    PluginMarketplaceEntry {
        name: marketplace.name,
        path: None,
        interface: Some(MarketplaceInterface {
            display_name: Some(marketplace.display_name),
        }),
        plugins: marketplace
            .plugins
            .into_iter()
            .map(|summary| installed_remote_plugin_summary_to_info(summary, plugin_policy, manager))
            .collect(),
    }
}

fn installed_remote_plugin_summary_to_info(
    summary: RemoteCatalogPluginSummary,
    plugin_policy: &PluginsConfigToml,
    manager: &codex_core_plugins::PluginsManager,
) -> PluginSummary {
    let installation = if summary.installed {
        manager.matching_remote_installation(&summary.id, &summary.remote_plugin_id)
    } else {
        None
    };
    remote_plugin_summary_to_info(summary, plugin_policy, installation)
}

fn remote_plugin_summary_to_info(
    summary: RemoteCatalogPluginSummary,
    plugin_policy: &PluginsConfigToml,
    installation: Option<codex_core_plugins::store::ActivePluginInstallation>,
) -> PluginSummary {
    let enabled = summary.enabled && plugin_policy.allows_plugin(&summary.id);
    let (local_version, installed_path) = installation
        .map(|plugin| (plugin.version, plugin.root.into()))
        .unzip();
    PluginSummary {
        installed_path,
        id: summary.id,
        remote_plugin_id: Some(summary.remote_plugin_id),
        version: summary.version,
        local_version,
        name: summary.name,
        share_context: summary
            .share_context
            .map(remote_plugin_share_context_to_info),
        source: PluginSource::Remote,
        installed: summary.installed,
        installed_at: summary
            .installed_at
            .map(|installed_at| installed_at.timestamp()),
        enabled,
        install_policy: summary.install_policy,
        install_policy_source: summary.install_policy_source,
        must_show_installation_interstitial: summary.must_show_installation_interstitial,
        auth_policy: summary.auth_policy,
        availability: summary.availability,
        disabled_reason: summary.disabled_reason,
        eligible_plan_types: summary.eligible_plan_types,
        interface: summary.interface,
        keywords: summary.keywords,
    }
}

fn remote_plugin_share_context_to_info(
    context: RemoteCatalogPluginShareContext,
) -> PluginShareContext {
    PluginShareContext {
        remote_plugin_id: context.remote_plugin_id,
        remote_version: context.remote_version,
        discoverability: Some(remote_plugin_share_discoverability_to_info(
            context.discoverability,
        )),
        share_url: context.share_url,
        creator_account_user_id: context.creator_account_user_id,
        creator_name: context.creator_name,
        share_principals: context.share_principals.map(|principals| {
            principals
                .into_iter()
                .map(plugin_share_principal_from_remote)
                .collect()
        }),
        can_publish_to_workspace: context.can_publish_to_workspace,
    }
}

fn remote_plugin_share_discoverability_to_info(
    discoverability: codex_core_plugins::remote::RemotePluginShareDiscoverability,
) -> PluginShareDiscoverability {
    match discoverability {
        codex_core_plugins::remote::RemotePluginShareDiscoverability::Listed => {
            PluginShareDiscoverability::Listed
        }
        codex_core_plugins::remote::RemotePluginShareDiscoverability::Unlisted => {
            PluginShareDiscoverability::Unlisted
        }
        codex_core_plugins::remote::RemotePluginShareDiscoverability::Private => {
            PluginShareDiscoverability::Private
        }
    }
}

fn plugin_hook_summary_to_info(
    hook: codex_core_plugins::PluginHookSummary,
) -> codex_app_server_protocol::PluginHookSummary {
    codex_app_server_protocol::PluginHookSummary {
        key: hook.key,
        event_name: hook.event_name.into(),
    }
}

fn remote_plugin_detail_to_info(
    detail: RemoteCatalogPluginDetail,
    apps: Vec<AppSummary>,
    plugin_policy: &PluginsConfigToml,
    manager: &codex_core_plugins::PluginsManager,
) -> PluginDetail {
    let (installation, hooks) = if detail.summary.installed {
        manager.local_remote_plugin_details(&detail.summary.id, &detail.summary.remote_plugin_id)
    } else {
        (None, Vec::new())
    };
    let summary = remote_plugin_summary_to_info(detail.summary, plugin_policy, installation);
    let app_templates = detail
        .app_templates
        .into_iter()
        .map(|template| AppTemplateSummary {
            template_id: template.template_id,
            name: template.name,
            description: template.description,
            category: template.category,
            canonical_connector_id: template.canonical_connector_id,
            logo_url: template.logo_url,
            logo_url_dark: template.logo_url_dark,
            materialized_app_ids: template.materialized_app_ids,
            reason: template.reason.map(|reason| match reason {
                RemoteAppTemplateUnavailableReason::NotConfiguredForWorkspace => {
                    AppTemplateUnavailableReason::NotConfiguredForWorkspace
                }
                RemoteAppTemplateUnavailableReason::NoActiveWorkspace => {
                    AppTemplateUnavailableReason::NoActiveWorkspace
                }
            }),
        })
        .collect();

    let skills = detail
        .skills
        .into_iter()
        .map(|skill| SkillSummary {
            name: skill.name,
            description: skill.description,
            short_description: skill.short_description,
            interface: skill.interface,
            path: None,
            enabled: skill.enabled,
        })
        .collect::<Vec<_>>();
    let onboarding_skill = if summary.enabled
        && summary.availability == PluginAvailability::Available
        && let Some(name) = detail.onboarding_skill_name.as_ref()
    {
        skills
            .iter()
            .find(|skill| skill.enabled && &skill.name == name)
            .cloned()
    } else {
        None
    };

    PluginDetail {
        marketplace_name: detail.marketplace_name,
        marketplace_path: None,
        summary,
        share_url: detail.share_url,
        description: detail.description,
        skills,
        onboarding_skill,
        hooks: hooks.into_iter().map(plugin_hook_summary_to_info).collect(),
        apps,
        app_templates,
        mcp_servers: detail.mcp_servers,
        scheduled_tasks: detail.scheduled_tasks,
    }
}

fn remote_plugin_catalog_error_type(err: &RemotePluginCatalogError) -> &'static str {
    match err {
        RemotePluginCatalogError::AuthRequired => "remote_catalog_auth_required",
        RemotePluginCatalogError::UnsupportedAuthMode => "remote_catalog_unsupported_auth_mode",
        RemotePluginCatalogError::AuthToken(_) => "remote_catalog_auth_token",
        RemotePluginCatalogError::Request { .. } => "remote_catalog_request",
        RemotePluginCatalogError::UnexpectedStatus { .. } => "remote_catalog_unexpected_status",
        RemotePluginCatalogError::Decode { .. } => "remote_catalog_decode",
        RemotePluginCatalogError::InvalidBaseUrl(_) => "remote_catalog_invalid_base_url",
        RemotePluginCatalogError::InvalidBaseUrlPath => "remote_catalog_invalid_base_url_path",
        RemotePluginCatalogError::UnknownMarketplace { .. } => "remote_catalog_unknown_marketplace",
        RemotePluginCatalogError::UnexpectedPluginId { .. } => {
            "remote_catalog_unexpected_plugin_id"
        }
        RemotePluginCatalogError::UnexpectedSkillName { .. } => {
            "remote_catalog_unexpected_skill_name"
        }
        RemotePluginCatalogError::UnexpectedEnabledState { .. } => {
            "remote_catalog_unexpected_enabled_state"
        }
        RemotePluginCatalogError::InvalidPluginPath { .. } => "remote_catalog_invalid_plugin_path",
        RemotePluginCatalogError::PluginShareCheckoutNotAvailable { .. } => {
            "remote_catalog_plugin_share_checkout_not_available"
        }
        RemotePluginCatalogError::Archive { .. } => "remote_catalog_archive",
        RemotePluginCatalogError::ArchiveJoin(_) => "remote_catalog_archive_join",
        RemotePluginCatalogError::ArchiveTooLarge { .. } => "remote_catalog_archive_too_large",
        RemotePluginCatalogError::MissingUploadEtag => "remote_catalog_missing_upload_etag",
        RemotePluginCatalogError::UnexpectedResponse(_) => "remote_catalog_unexpected_response",
        RemotePluginCatalogError::InstalledPluginsFetchTimeout => "remote_catalog_timeout",
        RemotePluginCatalogError::CacheRemove(_) => "remote_catalog_cache_remove",
    }
}

fn remote_plugin_bundle_install_failure(
    err: &RemotePluginBundleInstallError,
) -> (&'static str, Option<String>, PluginInstallTelemetry) {
    let error_type = match err {
        RemotePluginBundleInstallError::MissingReleaseVersion { .. } => {
            "remote_bundle_missing_release_version"
        }
        RemotePluginBundleInstallError::InvalidReleaseVersion { .. } => {
            "remote_bundle_invalid_release_version"
        }
        RemotePluginBundleInstallError::MissingBundleDownloadUrl {
            reason,
            plugin_release_id,
            ..
        } => {
            return (
                "remote_bundle_missing_download_url",
                None,
                PluginInstallTelemetry::missing_download_url(*reason, plugin_release_id.clone()),
            );
        }
        RemotePluginBundleInstallError::InvalidBundleDownloadUrl { .. } => {
            "remote_bundle_invalid_download_url"
        }
        RemotePluginBundleInstallError::UnsupportedBundleDownloadUrlScheme { .. } => {
            "remote_bundle_unsupported_download_url_scheme"
        }
        RemotePluginBundleInstallError::InvalidPluginId { .. } => "remote_bundle_invalid_plugin_id",
        RemotePluginBundleInstallError::DownloadRequest { .. } => "remote_bundle_download_request",
        RemotePluginBundleInstallError::DownloadStatus { .. } => "remote_bundle_download_status",
        RemotePluginBundleInstallError::DownloadBody { .. } => "remote_bundle_download_body",
        RemotePluginBundleInstallError::DownloadTooLarge { .. } => {
            "remote_bundle_download_too_large"
        }
        RemotePluginBundleInstallError::UnsupportedBundleDownloadFinalUrl { .. } => {
            "remote_bundle_unsupported_download_final_url"
        }
        RemotePluginBundleInstallError::ArchiveVerification {
            plugin_release_id,
            source,
            ..
        } => {
            return PluginInstallTelemetry::archive_failed(*source, plugin_release_id.clone());
        }
        RemotePluginBundleInstallError::ExtractedBundleTooLarge { .. } => {
            "remote_bundle_extracted_too_large"
        }
        RemotePluginBundleInstallError::Io { .. } => "remote_bundle_io",
        RemotePluginBundleInstallError::InvalidBundle(_) => "remote_bundle_invalid_bundle",
        RemotePluginBundleInstallError::Store(_) => "remote_bundle_store",
    };
    (
        error_type,
        err.sub_error_type(),
        PluginInstallTelemetry::default(),
    )
}

fn remote_plugin_catalog_error_to_jsonrpc(
    err: RemotePluginCatalogError,
    context: &str,
) -> JSONRPCErrorError {
    let message = format!("{context}: {err}");
    match &err {
        RemotePluginCatalogError::AuthRequired | RemotePluginCatalogError::UnsupportedAuthMode => {
            invalid_request(message)
        }
        RemotePluginCatalogError::UnexpectedStatus { status, .. } if status.as_u16() == 404 => {
            invalid_request(message)
        }
        RemotePluginCatalogError::InvalidPluginPath { .. }
        | RemotePluginCatalogError::PluginShareCheckoutNotAvailable { .. }
        | RemotePluginCatalogError::ArchiveTooLarge { .. }
        | RemotePluginCatalogError::UnknownMarketplace { .. } => invalid_request(message),
        RemotePluginCatalogError::AuthToken(_)
        | RemotePluginCatalogError::Request { .. }
        | RemotePluginCatalogError::UnexpectedStatus { .. }
        | RemotePluginCatalogError::Decode { .. }
        | RemotePluginCatalogError::InvalidBaseUrl(_)
        | RemotePluginCatalogError::InvalidBaseUrlPath
        | RemotePluginCatalogError::UnexpectedPluginId { .. }
        | RemotePluginCatalogError::UnexpectedSkillName { .. }
        | RemotePluginCatalogError::UnexpectedEnabledState { .. }
        | RemotePluginCatalogError::Archive { .. }
        | RemotePluginCatalogError::ArchiveJoin(_)
        | RemotePluginCatalogError::MissingUploadEtag
        | RemotePluginCatalogError::UnexpectedResponse(_)
        | RemotePluginCatalogError::InstalledPluginsFetchTimeout
        | RemotePluginCatalogError::CacheRemove(_) => internal_error(message),
    }
}

fn remote_plugin_bundle_install_error_to_jsonrpc(
    err: codex_core_plugins::remote_bundle::RemotePluginBundleInstallError,
) -> JSONRPCErrorError {
    internal_error(format!("install remote plugin bundle: {err}"))
}

fn remote_plugin_operation_error_to_jsonrpc(err: RemotePluginOperationError) -> JSONRPCErrorError {
    match *err.kind {
        RemotePluginOperationErrorKind::Catalog { context, source } => {
            remote_plugin_catalog_error_to_jsonrpc(source, context)
        }
        RemotePluginOperationErrorKind::Bundle { source, .. } => {
            remote_plugin_bundle_install_error_to_jsonrpc(source)
        }
        RemotePluginOperationErrorKind::Sync { context, source } => {
            internal_error(format!("{context}: {source}"))
        }
        err @ (RemotePluginOperationErrorKind::DisabledByAdmin(_)
        | RemotePluginOperationErrorKind::NotAvailable(_)
        | RemotePluginOperationErrorKind::InvalidRequest(_)) => invalid_request(err.to_string()),
        RemotePluginOperationErrorKind::Internal(message) => internal_error(message),
    }
}
