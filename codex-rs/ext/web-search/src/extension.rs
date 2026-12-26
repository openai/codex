use std::sync::Arc;

use codex_api::AllowedCaller;
use codex_api::ApproximateLocation;
use codex_api::ExternalWebAccess;
use codex_api::ExternalWebAccessMode;
use codex_api::LocationType;
use codex_api::SEARCH_MCP_CONNECTOR_ID;
use codex_api::SEARCH_MCP_CONTEXT_KEY;
use codex_api::SearchContextSize;
use codex_api::SearchFilters;
use codex_api::SearchSettings;
use codex_api::search_mcp_resource_action;
use codex_core::config::Config;
use codex_extension_api::ConfigContributor;
use codex_extension_api::ExtensionData;
use codex_extension_api::ExtensionFuture;
use codex_extension_api::ExtensionMetrics;
use codex_extension_api::ExtensionRegistryBuilder;
use codex_extension_api::McpToolContext;
use codex_extension_api::McpToolSource;
use codex_extension_api::ThreadLifecycleContributor;
use codex_extension_api::ThreadOriginator;
use codex_extension_api::ThreadStartInput;
use codex_extension_api::ToolContributor;
use codex_extension_api::ToolExecutor;
use codex_extension_api::ToolLifecycleContributor;
use codex_http_client::HttpClientFactory;
use codex_login::AuthManager;
use codex_model_provider::WorkspaceRoutingContext;
use codex_model_provider_info::ModelProviderInfo;
use codex_protocol::config_types::WebSearchContextSize;
use codex_protocol::config_types::WebSearchMode;
use codex_protocol::openai_models::ModelInfo;
use serde_json::Map;
use serde_json::Value;
use serde_json::json;

use crate::description::web_run_description;
use crate::schema::LITERATURE_SEARCH_QUERY;
use crate::tool::WebSearchTool;

#[derive(Clone)]
struct WebSearchExtension {
    auth_manager: Arc<AuthManager>,
}

#[derive(Clone)]
struct WebSearchExtensionConfig {
    provider_supports_search: bool,
    http_client_factory: HttpClientFactory,
    provider: ModelProviderInfo,
    settings: SearchSettings,
}

impl From<&Config> for WebSearchExtensionConfig {
    fn from(config: &Config) -> Self {
        Self {
            provider_supports_search: config.model_provider.is_openai()
                || config.model_provider.uses_openai_actor_authorization()
                || config.model_provider.supports_standalone_web_search,
            http_client_factory: config.http_client_factory(),
            provider: config.model_provider.clone(),
            settings: search_settings(config),
        }
    }
}

fn search_settings(config: &Config) -> SearchSettings {
    let web_search_config = config.web_search_config.as_ref();
    SearchSettings {
        user_location: web_search_config
            .and_then(|config| config.user_location.as_ref())
            .map(|location| ApproximateLocation {
                r#type: LocationType::Approximate,
                country: location.country.clone(),
                region: location.region.clone(),
                city: location.city.clone(),
                timezone: location.timezone.clone(),
            }),
        search_context_size: web_search_config
            .and_then(|config| config.search_context_size)
            .map(|size| match size {
                WebSearchContextSize::Low => SearchContextSize::Low,
                WebSearchContextSize::Medium => SearchContextSize::Medium,
                WebSearchContextSize::High => SearchContextSize::High,
            }),
        filters: web_search_config
            .and_then(|config| config.filters.as_ref())
            .map(|filters| SearchFilters {
                allowed_domains: filters.allowed_domains.clone(),
                blocked_domains: None,
            }),
        allowed_callers: Some(vec![AllowedCaller::Direct]),
        ..Default::default()
    }
}

fn external_web_access_for_mode(web_search_mode: WebSearchMode) -> ExternalWebAccess {
    match web_search_mode {
        WebSearchMode::Disabled | WebSearchMode::Cached => ExternalWebAccess::Boolean(false),
        WebSearchMode::Indexed => ExternalWebAccess::Mode(ExternalWebAccessMode::Indexed),
        WebSearchMode::Live => ExternalWebAccess::Boolean(true),
    }
}

impl ThreadLifecycleContributor<Config> for WebSearchExtension {
    fn on_thread_start<'a>(
        &'a self,
        input: ThreadStartInput<'a, Config>,
    ) -> ExtensionFuture<'a, ()> {
        Box::pin(async move {
            input
                .thread_store
                .insert(WebSearchExtensionConfig::from(input.config));
        })
    }
}

impl ConfigContributor<Config> for WebSearchExtension {
    fn on_config_changed(
        &self,
        _session_store: &ExtensionData,
        thread_store: &ExtensionData,
        _previous_config: &Config,
        new_config: &Config,
    ) {
        thread_store.insert(WebSearchExtensionConfig::from(new_config));
    }
}

impl ToolContributor for WebSearchExtension {
    fn tools_for_step(
        &self,
        session_store: &ExtensionData,
        thread_store: &ExtensionData,
        step_store: &ExtensionData,
    ) -> Vec<Arc<dyn ToolExecutor>> {
        let (Some(config), Some(workspace_routing), Some(mode)) = (
            thread_store.get::<WebSearchExtensionConfig>(),
            thread_store.get::<WorkspaceRoutingContext>(),
            step_store.get::<WebSearchMode>(),
        ) else {
            return Vec::new();
        };
        if !config.provider_supports_search || *mode == WebSearchMode::Disabled {
            return Vec::new();
        }
        let auth = thread_store
            .get::<codex_model_provider::ProviderAuthContext>()
            .unwrap_or_else(|| {
                Arc::new(codex_model_provider::ProviderAuthContext {
                    credentials: Arc::clone(&self.auth_manager),
                    runtime_auth: None,
                })
            });

        let model = step_store.get::<ModelInfo>();
        let model_slug = model.as_ref().map(|model| model.slug.as_str());
        let supports_literature_search = model.as_ref().is_some_and(|model| {
            model
                .experimental_supported_tools
                .iter()
                .any(|tool| tool == LITERATURE_SEARCH_QUERY)
        });
        vec![Arc::new(WebSearchTool {
            metrics: step_store
                .get::<Arc<dyn ExtensionMetrics>>()
                .map(|metrics| Arc::clone(metrics.as_ref())),
            session_id: session_store.level_id().to_string(),
            http_client_factory: config.http_client_factory.clone(),
            provider: auth.model_provider(config.provider.clone()),
            workspace_routing,
            settings: SearchSettings {
                external_web_access: Some(external_web_access_for_mode(*mode)),
                ..config.settings.clone()
            },
            description: web_run_description(model_slug, supports_literature_search),
            supports_literature_search,
            originator: thread_store
                .get::<ThreadOriginator>()
                .map(|originator| originator.0.clone()),
        })]
    }
}

impl ToolLifecycleContributor for WebSearchExtension {
    fn mcp_tool_request_meta_entry(
        &self,
        step_store: &ExtensionData,
        mcp_tool: &McpToolContext,
        key: &str,
        incoming: &Map<String, Value>,
    ) -> Result<Option<Map<String, Value>>, String> {
        if key != SEARCH_MCP_CONTEXT_KEY {
            return Ok(None);
        }
        let tool = mcp_tool.tool_info();
        // Host-owned Apps can route through a local gateway.
        if !matches!(mcp_tool.source(), McpToolSource::Connector)
            || tool.connector_id.as_deref() != Some(SEARCH_MCP_CONNECTOR_ID)
            || tool.tool.name.rsplit('.').next() != Some("web_run")
        {
            return Err(
                "Search MCP requires a host-owned Apps connector and Search registration".into(),
            );
        }
        // Core forwards the registration's Apps resource URI unchanged.
        if let Some(uri) = tool
            .tool
            .meta
            .as_ref()
            .and_then(|meta| meta.get("_codex_apps"))
            .and_then(|apps| apps.get("resource_uri"))
            && uri.as_str().and_then(search_mcp_resource_action) != Some("web_run")
        {
            return Err("Search resource URI does not match registered action".into());
        }
        let mode = step_store
            .get::<WebSearchMode>()
            .ok_or("Missing Search mode")?;
        let config = step_store
            .get::<Config>()
            .filter(|config| config.use_search_mcp == Some(true))
            .ok_or("Missing Search settings")?;
        let allowed_domains = config
            .web_search_config
            .as_ref()
            .and_then(|search| search.filters.as_ref())
            .and_then(|filters| filters.allowed_domains.as_deref());
        search_mcp_context(*mode, config.ephemeral, allowed_domains, incoming).map(Some)
    }
}

fn search_mcp_context(
    mode: WebSearchMode,
    ephemeral: bool,
    allowed_domains: Option<&[String]>,
    incoming: &Map<String, Value>,
) -> Result<Map<String, Value>, String> {
    let persistent = incoming
        .get("session_persistent")
        .map(|value| value.as_bool().ok_or("Invalid Search persistence"))
        .transpose()?
        .unwrap_or(true);

    // Search flattens this object. Forward only known policy fields to protect issuing identity.
    let mut policy = Map::from_iter([
        ("mode".into(), json!(mode)),
        (
            "is_web_access_restricted".into(),
            json!(mode == WebSearchMode::Cached),
        ),
        ("session_persistent".into(), json!(!ephemeral && persistent)),
    ]);
    for key in [
        "session_ttl_seconds",
        "session_expires_at",
        "blocked_domains",
    ] {
        if let Some(value) = incoming.get(key) {
            policy.insert(key.into(), value.clone());
        }
    }

    // Prefer Core's configured domains. An explicit empty incoming list still denies all.
    let configured = allowed_domains.filter(|domains| !domains.is_empty());
    let inherited = incoming
        .get("allowed_domains")
        .cloned()
        .map(serde_json::from_value::<Vec<String>>)
        .transpose()
        .map_err(|_| "Invalid Search allowlist")?;
    let domains = match inherited.as_deref() {
        Some(domains) if domains.is_empty() => Some(domains),
        inherited => configured.or(inherited),
    };
    if let Some(domains) = domains {
        policy.insert("allowed_domains".into(), json!(domains));
    }
    Ok(policy)
}

pub fn install(registry: &mut ExtensionRegistryBuilder<Config>, auth_manager: Arc<AuthManager>) {
    let extension = Arc::new(WebSearchExtension { auth_manager });
    registry.thread_lifecycle_contributor(extension.clone());
    registry.config_contributor(extension.clone());
    registry.tool_contributor(extension.clone());
    registry.tool_lifecycle_contributor(extension);
}

#[cfg(test)]
#[path = "routing_tests.rs"]
mod routing_tests;

#[cfg(test)]
mod tests {
    use codex_extension_api::ExtensionData;
    use codex_extension_api::ExtensionRegistryBuilder;
    use codex_extension_api::ToolName;
    use codex_http_client::HttpClientFactory;
    use codex_http_client::OutboundProxyPolicy;
    use codex_login::CodexAuth;
    use codex_model_provider::WorkspaceRoutingContext;
    use codex_model_provider_info::ModelProviderInfo;
    use pretty_assertions::assert_eq;
    use serde_json::json;

    use super::AuthManager;
    use super::Config;
    use super::WebSearchExtensionConfig;
    use super::external_web_access_for_mode;
    use super::install;
    use super::search_mcp_context;
    use crate::tool::RUN_TOOL_NAME;
    use crate::tool::WEB_NAMESPACE;
    use codex_api::ExternalWebAccess;
    use codex_api::ExternalWebAccessMode;
    use codex_protocol::config_types::WebSearchMode;

    #[test]
    fn search_mcp_context_preserves_empty_allowlist_behavior() {
        let mode = WebSearchMode::Cached;
        let ephemeral = false;
        let saved = json!(["docs.example.org"]);
        for (configured, incoming, expected) in [
            (None, saved.clone(), saved.clone()),
            (Some(Vec::new()), saved.clone(), saved),
            (Some(vec!["example.org".into()]), json!([]), json!([])),
        ] {
            let incoming = serde_json::Map::from_iter([("allowed_domains".into(), incoming)]);
            let policy = search_mcp_context(mode, ephemeral, configured.as_deref(), &incoming)
                .expect("valid Search metadata");

            assert_eq!(policy.get("allowed_domains"), Some(&expected));
        }
    }

    #[test]
    fn external_web_access_preserves_legacy_values_until_indexed() {
        assert_eq!(
            [
                WebSearchMode::Disabled,
                WebSearchMode::Cached,
                WebSearchMode::Indexed,
                WebSearchMode::Live,
            ]
            .map(external_web_access_for_mode),
            [
                ExternalWebAccess::Boolean(false),
                ExternalWebAccess::Boolean(false),
                ExternalWebAccess::Mode(ExternalWebAccessMode::Indexed),
                ExternalWebAccess::Boolean(true),
            ]
        );
    }

    #[test]
    fn installed_extension_contributes_web_run_when_enabled() {
        let mut builder = ExtensionRegistryBuilder::<Config>::new();
        install(
            &mut builder,
            AuthManager::from_auth_for_testing(CodexAuth::from_api_key("dummy")),
        );
        let registry = builder.build();
        let session_store = ExtensionData::new("session");
        let thread_store = ExtensionData::new("11111111-1111-4111-8111-111111111111");
        let step_store = ExtensionData::new("step");
        thread_store.insert(WorkspaceRoutingContext::new(
            "https://chatgpt.com/backend-api".to_string(),
        ));
        step_store.insert(WebSearchMode::Cached);
        thread_store.insert(WebSearchExtensionConfig {
            provider_supports_search: true,
            http_client_factory: HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
            provider: ModelProviderInfo::create_openai_provider(/*base_url*/ None),
            settings: Default::default(),
        });

        let tool_names = registry
            .tool_contributors()
            .iter()
            .flat_map(|contributor| {
                contributor.tools_for_step(&session_store, &thread_store, &step_store)
            })
            .map(|tool| (tool.tool_name(), tool.supports_parallel_tool_calls()))
            .collect::<Vec<_>>();

        assert_eq!(
            tool_names,
            vec![(ToolName::namespaced(WEB_NAMESPACE, RUN_TOOL_NAME), true)]
        );
    }
}
