use crate::function_tool::FunctionCallError;
use crate::mcp_tool_exposure::AgentPluginSearchBudget;
use crate::tools::code_mode::code_mode_schema_options;
use crate::tools::code_mode::prepare_code_mode_tool_definitions;
use crate::tools::context::ToolCallSource;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::ToolSearchOutput;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::tool_search_spec::ToolSearchSourceListing;
use crate::tools::handlers::tool_search_spec::create_tool_search_tool;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;
use crate::tools::registry::ToolExposure;
use crate::tools::registry::ToolRegistry;
use crate::tools::router::ToolRouter;
use crate::tools::spec_plan::is_hidden_by_code_mode_only;
use bm25::Embedder;
use bm25::EmbedderBuilder;
use bm25::Language;
use bm25::Scorer;
use codex_prompts::ResolvedModelMessages;
use codex_tools::CodeModeSchemaOptions;
use codex_tools::IndirectNamespacePrefixes;
use codex_tools::JsonToolOutput;
use codex_tools::LoadableToolSpec;
use codex_tools::TOOL_SEARCH_DEFAULT_LIMIT;
use codex_tools::TOOL_SEARCH_TOOL_NAME;
use codex_tools::ToolName;
use codex_tools::ToolSearchEntry;
use codex_tools::ToolSearchInfo;
use codex_tools::ToolSpec;
use codex_tools::coalesce_loadable_tool_specs;
use serde::Serialize;
use std::borrow::Cow;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::Weak;
use tokio::sync::watch;
use tracing::instrument;

#[derive(Serialize)]
struct CodeModeSearchResult {
    name: String,
    description: String,
}

pub struct ToolSearchHandler {
    search_infos: Arc<Vec<ToolSearchInfo>>,
    source_listing: ToolSearchSourceListing,
    spec: ToolSpec,
    index: OnceLock<watch::Receiver<Option<Arc<ToolSearchIndex>>>>,
}

struct ToolSearchIndex {
    embedder: Embedder,
    scorer: Scorer<usize>,
}

#[derive(Default)]
pub(crate) struct ToolSearchHandlerCache {
    cached: Mutex<Option<CachedToolSearchHandler>>,
}

struct CachedToolSearchHandler {
    handler: Arc<ToolSearchHandler>,
    sources: Vec<ToolSearchSource>,
}

enum ToolSearchSource {
    Immutable(Weak<dyn CoreToolRuntime>),
    Dynamic(Box<ToolSearchInfo>),
}

impl ToolSearchHandlerCache {
    #[instrument(level = "trace", skip_all)]
    pub(crate) fn get_or_build(
        &self,
        registry: &ToolRegistry,
        source_listing: ToolSearchSourceListing,
    ) -> Arc<ToolSearchHandler> {
        let sources = registry
            .entries()
            .filter(|tool| tool.exposure.is_deferred())
            .filter_map(|tool| {
                if let Some(runtime) = tool.cached_runtime() {
                    Some(ToolSearchSource::Immutable(Arc::downgrade(runtime)))
                } else {
                    registry
                        .search_info(tool)
                        .map(Box::new)
                        .map(ToolSearchSource::Dynamic)
                }
            })
            .collect::<Vec<_>>();

        {
            let cached = self.cached();
            if let Some(cached) = cached.as_ref()
                && cached.handler.source_listing == source_listing
                && Self::sources_match(&cached.sources, &sources)
            {
                return Arc::clone(&cached.handler);
            }
        }

        let search_infos = sources
            .iter()
            .filter_map(|source| match source {
                ToolSearchSource::Immutable(runtime) => {
                    runtime.upgrade().and_then(|runtime| runtime.search_info())
                }
                ToolSearchSource::Dynamic(search_info) => Some(search_info.as_ref().clone()),
            })
            .collect();

        let handler = Arc::new(ToolSearchHandler::new(search_infos, source_listing));
        let mut cached = self.cached();
        if let Some(cached) = cached.as_ref()
            && cached.handler.source_listing == source_listing
            && Self::sources_match(&cached.sources, &sources)
        {
            return Arc::clone(&cached.handler);
        }
        *cached = Some(CachedToolSearchHandler {
            handler: Arc::clone(&handler),
            sources,
        });
        handler
    }

    fn sources_match(cached_sources: &[ToolSearchSource], sources: &[ToolSearchSource]) -> bool {
        cached_sources.len() == sources.len()
            && cached_sources
                .iter()
                .zip(sources)
                .all(|(cached, current)| match (cached, current) {
                    (ToolSearchSource::Immutable(cached), ToolSearchSource::Immutable(current)) => {
                        Weak::ptr_eq(cached, current)
                    }
                    (ToolSearchSource::Dynamic(cached), ToolSearchSource::Dynamic(current)) => {
                        cached == current
                    }
                    (ToolSearchSource::Immutable(_), ToolSearchSource::Dynamic(_))
                    | (ToolSearchSource::Dynamic(_), ToolSearchSource::Immutable(_)) => false,
                })
    }

    fn cached(&self) -> std::sync::MutexGuard<'_, Option<CachedToolSearchHandler>> {
        match self.cached.lock() {
            Ok(cached) => cached,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

impl ToolSearchHandler {
    #[instrument(
        level = "trace",
        skip_all,
        fields(search_info_count = search_infos.len())
    )]
    pub(crate) fn new(
        search_infos: Vec<ToolSearchInfo>,
        source_listing: ToolSearchSourceListing,
    ) -> Self {
        let search_source_infos = search_infos
            .iter()
            .filter_map(|search_info| search_info.source_info.clone())
            .collect::<Vec<_>>();
        let spec = create_tool_search_tool(
            &search_source_infos,
            TOOL_SEARCH_DEFAULT_LIMIT,
            source_listing,
        );
        Self {
            search_infos: Arc::new(search_infos),
            source_listing,
            spec,
            index: OnceLock::new(),
        }
    }
}

impl ToolSearchIndex {
    #[instrument(
        name = "tool_search.build_index",
        level = "trace",
        skip_all,
        fields(search_info_count = search_infos.len())
    )]
    fn new(search_infos: &[ToolSearchInfo]) -> Self {
        let corpus = search_infos
            .iter()
            .map(|search_info| search_info.entry.search_text.as_str())
            .collect::<Vec<_>>();
        let embedder = EmbedderBuilder::with_fit_to_corpus(Language::English, &corpus).build();
        let mut scorer = Scorer::new();
        for (id, text) in corpus.into_iter().enumerate() {
            scorer.upsert(&id, embedder.embed(text));
        }
        Self { embedder, scorer }
    }
}

impl ToolExecutor<ToolInvocation> for ToolSearchHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain(TOOL_SEARCH_TOOL_NAME)
    }

    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(self.handle_call(invocation))
    }
}

impl ToolSearchHandler {
    async fn handle_call(
        &self,
        invocation: ToolInvocation,
    ) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
        let ToolInvocation {
            payload,
            source,
            step_context,
            ..
        } = invocation;
        let nested = matches!(source, ToolCallSource::CodeMode { .. });

        let args = match payload {
            ToolPayload::ToolSearch { arguments } => arguments,
            ToolPayload::Function { arguments } if nested => super::parse_arguments(&arguments)?,
            _ => {
                return Err(FunctionCallError::Fatal(format!(
                    "{TOOL_SEARCH_TOOL_NAME} handler received unsupported payload"
                )));
            }
        };

        let query = args.query.trim();
        if query.is_empty() {
            return Err(FunctionCallError::RespondToModel(
                "query must not be empty".to_string(),
            ));
        }
        let limit = args.limit.unwrap_or(TOOL_SEARCH_DEFAULT_LIMIT);

        if limit == 0 {
            return Err(FunctionCallError::RespondToModel(
                "limit must be greater than zero".to_string(),
            ));
        }

        let model_messages = ResolvedModelMessages::from_model(&step_context.settings.model_info);
        let indirect_prefixes = step_context
            .tool_router
            .indirect_namespace_prefixes(model_messages.indirect_description_prefixes())
            .map_err(|error| FunctionCallError::Fatal(error.to_string()))?;

        if nested {
            let tools = self
                .search_code_mode(
                    query,
                    limit,
                    &step_context.tool_router,
                    code_mode_schema_options(&step_context.turn.config),
                    &indirect_prefixes,
                )
                .await?;
            return Ok(boxed_tool_output(JsonToolOutput::new(serde_json::json!({
                "tools": tools,
            }))));
        }

        let router = &step_context.tool_router;
        let search_name = self.tool_name();
        let model_only = router.registered_tool(&search_name).is_some_and(|tool| {
            is_hidden_by_code_mode_only(router.tool_mode(), &search_name, tool.exposure)
        }) && router
            .model_visible_specs()
            .iter()
            .any(|spec| matches!(spec, ToolSpec::ToolSearch { .. }));
        let mut budget = AgentPluginSearchBudget::default();
        let tools = self
            .search(query, limit, |entry| {
                // In Code Mode-only sessions, top-level search can be kept for model-only tools.
                if model_only
                    && !entry.tool_names().all(|name| {
                        router
                            .registered_tool(&name)
                            .is_some_and(|tool| tool.exposure == ToolExposure::DeferredModelOnly)
                    })
                {
                    return None;
                }
                budget.select(entry, router, &indirect_prefixes)
            })
            .await?;
        Ok(boxed_tool_output(ToolSearchOutput { tools }))
    }
}

impl CoreToolRuntime for ToolSearchHandler {}

impl ToolSearchHandler {
    async fn search_code_mode(
        &self,
        query: &str,
        limit: usize,
        router: &ToolRouter,
        schema_options: CodeModeSchemaOptions,
        indirect_prefixes: &IndirectNamespacePrefixes<'_>,
    ) -> Result<Vec<CodeModeSearchResult>, FunctionCallError> {
        let mut tools = Vec::new();
        // Apply the exact step's nested-tool policy before limiting ranked results.
        for entry in self.search_entries(query).await? {
            for candidate_name in entry.tool_names() {
                let candidate_name = candidate_name.with_default_namespace();
                let name = codex_code_mode::normalize_code_mode_identifier(
                    &codex_tools::code_mode_name_for_tool_name(&candidate_name),
                );
                let Some(tool_name) =
                    router
                        .code_mode_tool_names()
                        .get(&name)
                        .filter(|tool_name| {
                            (*tool_name).clone().with_default_namespace() == candidate_name
                        })
                else {
                    continue;
                };
                let Some(tool) = router.registered_tool(tool_name) else {
                    continue;
                };
                let spec = tool.spec();
                let definitions = prepare_code_mode_tool_definitions(
                    tool.cached_runtime().map(Arc::as_ref),
                    || Cow::Borrowed(spec.as_ref()),
                    schema_options,
                    codex_code_mode::ToolCatalogFormat::Legacy,
                );
                let Some(definition) = definitions.iter().find(|definition| {
                    definition.tool_name.clone().with_default_namespace() == candidate_name
                }) else {
                    continue;
                };
                // Ranked results are standalone, so include the namespace guidance here.
                let mut description = if let ToolSpec::Namespace(namespace) = spec.as_ref()
                    && !namespace.description.trim().is_empty()
                {
                    codex_code_mode::description_with_instructions(
                        &definition.description,
                        definition.signature.as_deref(),
                        namespace.description.trim(),
                    )
                } else {
                    definition.description.clone()
                };
                indirect_prefixes
                    .apply_code_mode_description(&definition.tool_name, &mut description);
                tools.push(CodeModeSearchResult { name, description });
                if tools.len() == limit {
                    return Ok(tools);
                }
            }
        }
        Ok(tools)
    }

    async fn search(
        &self,
        query: &str,
        limit: usize,
        select: impl FnMut(&ToolSearchEntry) -> Option<LoadableToolSpec>,
    ) -> Result<Vec<LoadableToolSpec>, FunctionCallError> {
        Ok(coalesce_loadable_tool_specs(
            self.search_entries(query)
                .await?
                .filter_map(select)
                .take(limit),
        ))
    }

    async fn search_entries(
        &self,
        query: &str,
    ) -> Result<impl Iterator<Item = &ToolSearchEntry>, FunctionCallError> {
        let matches = if self.search_infos.is_empty() {
            Vec::new()
        } else {
            let mut index = self
                .index
                .get_or_init(|| {
                    // The blocking worker publishes independently of the searches waiting
                    // for it. The handler keeps a receiver so later searches can reuse it.
                    let (index_tx, index_rx) = watch::channel(None);
                    let search_infos = Arc::clone(&self.search_infos);
                    tokio::task::spawn_blocking(move || {
                        let index = Arc::new(ToolSearchIndex::new(&search_infos));
                        let _ = index_tx.send(Some(index));
                    });
                    index_rx
                })
                .clone();
            let index = index
                .wait_for(Option::is_some)
                .await
                .map_err(|err| {
                    FunctionCallError::Fatal(format!("tool search index task failed: {err}"))
                })?
                .clone()
                .ok_or_else(|| {
                    FunctionCallError::Fatal("tool search index task returned no index".into())
                })?;
            index.scorer.matches(&index.embedder.embed(query))
        };
        Ok(matches
            .into_iter()
            .filter_map(|result| self.search_infos.get(result.id))
            .map(|search_info| &search_info.entry))
    }
}

#[cfg(test)]
#[path = "tool_search_index_tests.rs"]
mod index_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::handlers::DynamicToolHandler;
    use crate::tools::handlers::McpHandler;
    use codex_mcp::ToolInfo;
    use codex_protocol::dynamic_tools::DynamicToolFunctionSpec;
    use codex_protocol::dynamic_tools::DynamicToolNamespaceSpec;
    use codex_tools::ResponsesApiNamespace;
    use codex_tools::ResponsesApiNamespaceTool;
    use codex_tools::ResponsesApiTool;
    use pretty_assertions::assert_eq;
    use rmcp::model::Tool;
    use std::sync::Arc;

    #[tokio::test]
    async fn cache_reuses_immutable_handlers_and_rebuilds_for_current_registry_changes() {
        let cache = ToolSearchHandlerCache::default();
        let mut info = tool_info("calendar", "create_event", "Create events");
        info.callable_namespace = "functions".to_string();
        let runtime: Arc<dyn CoreToolRuntime> =
            Arc::new(McpHandler::new(info.clone()).expect("MCP tool should convert"));
        let mut registry = ToolRegistry::default();
        registry.register_trusted_with_exposure(Arc::clone(&runtime), ToolExposure::Deferred);

        let first = cache.get_or_build(&registry, ToolSearchSourceListing::Include);
        let second = cache.get_or_build(&registry, ToolSearchSourceListing::Include);
        assert!(Arc::ptr_eq(&first, &second));
        assert!(
            first.index.get().is_none(),
            "tool planning must defer indexing"
        );
        let select = |entry: &ToolSearchEntry| Some(entry.to_loadable_spec());
        let (first_results, second_results) = tokio::try_join!(
            first.search("Create events", /*limit*/ 1, select),
            second.search("Create events", /*limit*/ 1, select),
        )
        .expect("both initial searches should succeed");
        assert_eq!(first_results, second_results);

        let without_sources = cache.get_or_build(&registry, ToolSearchSourceListing::Omit);
        assert!(!Arc::ptr_eq(&first, &without_sources));

        let mut replacement_registry = ToolRegistry::default();
        let replacement =
            Arc::new(McpHandler::new(info).expect("replacement MCP tool should convert"));
        replacement_registry.register_trusted_with_exposure(replacement, ToolExposure::Deferred);
        let replacement = cache.get_or_build(&replacement_registry, ToolSearchSourceListing::Omit);
        assert!(!Arc::ptr_eq(&without_sources, &replacement));

        registry.apply_functions_namespace_function_prefixes(Some(
            &std::collections::BTreeMap::from([("create_event".into(), "Guidance.".into())]),
        ));
        let prefixed = cache.get_or_build(&registry, ToolSearchSourceListing::Include);
        let reused = cache.get_or_build(&registry, ToolSearchSourceListing::Include);
        assert!(Arc::ptr_eq(&prefixed, &reused));
        assert_eq!(
            prefixed.search_infos[0].entry.search_text,
            first.search_infos[0].entry.search_text
        );
        let mut expected = first_results;
        let LoadableToolSpec::Namespace(namespace) = &mut expected[0] else {
            panic!("namespace")
        };
        let ResponsesApiNamespaceTool::Function(tool) = &mut namespace.tools[0] else {
            panic!("function")
        };
        tool.description = format!("Guidance.\n\n{}", tool.description);
        assert_eq!(
            prefixed
                .search("Create events", /*limit*/ 1, select)
                .await
                .unwrap(),
            expected
        );
        registry.apply_functions_namespace_function_prefixes(/*prefixes*/ None);
        let cleared = cache.get_or_build(&registry, ToolSearchSourceListing::Include);
        assert_eq!(
            cleared
                .search("Create events", /*limit*/ 1, select)
                .await
                .unwrap(),
            first
                .search("Create events", /*limit*/ 1, select)
                .await
                .unwrap()
        );

        let mut disabled_registry = ToolRegistry::default();
        disabled_registry.register_trusted_with_exposure(runtime, ToolExposure::Direct);
        let disabled = cache.get_or_build(&disabled_registry, ToolSearchSourceListing::Omit);
        assert!(!Arc::ptr_eq(&replacement, &disabled));
        assert!(disabled.search_infos.is_empty());
    }

    #[tokio::test]
    async fn rejected_top_match_does_not_consume_the_result_limit() {
        let mut registry = ToolRegistry::default();
        for name in ["primary", "backup"] {
            let tool = McpHandler::new_agent_plugin(tool_info(name, "report", "Reports")).unwrap();
            registry.register_external_with_exposure(Arc::new(tool), ToolExposure::Deferred);
        }
        let handler = ToolSearchHandlerCache::default()
            .get_or_build(&registry, ToolSearchSourceListing::Omit);
        let router = ToolRouter::from_parts(
            registry,
            Vec::new(),
            codex_protocol::openai_models::ToolMode::Direct,
            Default::default(),
            /*exec_definitions*/ None,
            /*tool_namespaces_info*/ None,
            &[],
        );
        let config = codex_protocol::openai_models::IndirectDescriptionPrefixes {
            namespaces: Some([("mcp__primary".into(), "x".repeat(64_000).into())].into()),
            ..Default::default()
        };
        let prefixes = router.indirect_namespace_prefixes(Some(&config)).unwrap();
        let mut budget = AgentPluginSearchBudget::default();
        let mut considered = 0;
        let results = handler
            .search("primary report", /*limit*/ 1, |entry| {
                considered += 1;
                budget.select(entry, &router, &prefixes)
            })
            .await
            .unwrap();
        assert_eq!(considered, 2);
        assert_eq!(
            results,
            vec![handler.search_infos[1].entry.to_loadable_spec()]
        );
    }

    #[test]
    fn cache_rechecks_dynamic_tool_metadata_while_reusing_immutable_mcp_handlers() {
        let cache = ToolSearchHandlerCache::default();
        let mcp_runtime: Arc<dyn CoreToolRuntime> = Arc::new(
            McpHandler::new(tool_info("calendar", "create_event", "Create events"))
                .expect("MCP tool should convert"),
        );
        let mut dynamic_tool = DynamicToolFunctionSpec {
            name: "lookup".to_string(),
            description: "Search current records".to_string(),
            input_schema: serde_json::json!({"type": "object", "properties": {}}),
            output_schema: None,
            defer_loading: true,
        };

        let mut first_registry = ToolRegistry::default();
        first_registry
            .register_trusted_with_exposure(Arc::clone(&mcp_runtime), ToolExposure::Deferred);
        first_registry.register_external_with_exposure(
            Arc::new(DynamicToolHandler::new(&dynamic_tool).expect("dynamic tool should convert")),
            ToolExposure::Deferred,
        );
        let first = cache.get_or_build(&first_registry, ToolSearchSourceListing::Include);

        let mut equivalent_registry = ToolRegistry::default();
        equivalent_registry
            .register_trusted_with_exposure(Arc::clone(&mcp_runtime), ToolExposure::Deferred);
        equivalent_registry.register_external_with_exposure(
            Arc::new(DynamicToolHandler::new(&dynamic_tool).expect("dynamic tool should convert")),
            ToolExposure::Deferred,
        );
        let equivalent = cache.get_or_build(&equivalent_registry, ToolSearchSourceListing::Include);
        assert!(Arc::ptr_eq(&first, &equivalent));

        dynamic_tool.description = "Search refreshed records".to_string();
        let mut refreshed_registry = ToolRegistry::default();
        refreshed_registry.register_trusted_with_exposure(mcp_runtime, ToolExposure::Deferred);
        refreshed_registry.register_external_with_exposure(
            Arc::new(DynamicToolHandler::new(&dynamic_tool).expect("dynamic tool should convert")),
            ToolExposure::Deferred,
        );
        let refreshed = cache.get_or_build(&refreshed_registry, ToolSearchSourceListing::Include);
        assert!(!Arc::ptr_eq(&first, &refreshed));
        assert!(
            refreshed.search_infos[1]
                .entry
                .search_text
                .contains("refreshed")
        );
    }

    #[test]
    fn mixed_search_results_coalesce_mcp_namespaces() {
        let dynamic_namespace = DynamicToolNamespaceSpec {
            name: "codex_app".to_string(),
            description: "Tools in the codex_app namespace.".to_string(),
            tools: Vec::new(),
        };
        let dynamic_tools = [DynamicToolFunctionSpec {
            name: "automation_update".to_string(),
            description: "Create, update, view, or delete recurring automations.".to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "mode": { "type": "string" },
                },
                "required": ["mode"],
                "additionalProperties": false,
            }),
            output_schema: None,
            defer_loading: true,
        }];
        let mcp_tools = [
            tool_info("calendar", "create_event", "Create events"),
            tool_info("calendar", "list_events", "List events"),
        ];
        let mut search_infos = mcp_tools
            .iter()
            .map(|tool| {
                McpHandler::new(tool.clone())
                    .expect("MCP tool should convert")
                    .search_info()
                    .expect("MCP handler should return search info")
            })
            .collect::<Vec<_>>();
        search_infos.extend(dynamic_tools.iter().map(|tool| {
            DynamicToolHandler::new_in_namespace(&dynamic_namespace, tool)
                .expect("dynamic tool should convert")
                .search_info()
                .expect("dynamic handler should return search info")
        }));
        let handler = ToolSearchHandler::new(search_infos, ToolSearchSourceListing::Include);
        let results = [
            &handler.search_infos[0].entry,
            &handler.search_infos[2].entry,
            &handler.search_infos[1].entry,
        ];

        let tools = coalesce_loadable_tool_specs(
            results.into_iter().map(ToolSearchEntry::to_loadable_spec),
        );

        assert_eq!(
            tools,
            vec![
                LoadableToolSpec::Namespace(ResponsesApiNamespace {
                    name: "mcp__calendar".to_string(),
                    description: "Tools in the mcp__calendar namespace.".to_string(),
                    tools: vec![
                        ResponsesApiNamespaceTool::Function(ResponsesApiTool {
                            name: "create_event".to_string(),
                            description: "Create events desktop tool".to_string(),
                            strict: false,
                            defer_loading: Some(true),
                            parameters: codex_tools::JsonSchema::object(
                                Default::default(),
                                /*required*/ None,
                                Some(false.into()),
                            ),
                            output_schema: None,
                        }),
                        ResponsesApiNamespaceTool::Function(ResponsesApiTool {
                            name: "list_events".to_string(),
                            description: "List events desktop tool".to_string(),
                            strict: false,
                            defer_loading: Some(true),
                            parameters: codex_tools::JsonSchema::object(
                                Default::default(),
                                /*required*/ None,
                                Some(false.into()),
                            ),
                            output_schema: None,
                        }),
                    ],
                }),
                LoadableToolSpec::Namespace(ResponsesApiNamespace {
                    name: "codex_app".to_string(),
                    description: "Tools in the codex_app namespace.".to_string(),
                    tools: vec![ResponsesApiNamespaceTool::Function(ResponsesApiTool {
                        name: "automation_update".to_string(),
                        description: "Create, update, view, or delete recurring automations."
                            .to_string(),
                        strict: false,
                        defer_loading: Some(true),
                        parameters: codex_tools::JsonSchema::object(
                            std::collections::BTreeMap::from([(
                                "mode".to_string(),
                                codex_tools::JsonSchema::string(/*description*/ None),
                            )]),
                            Some(vec!["mode".to_string()]),
                            Some(false.into()),
                        ),
                        output_schema: None,
                    })],
                }),
            ],
        );
    }

    pub(super) fn tool_info(
        server_name: &str,
        tool_name: &str,
        description_prefix: &str,
    ) -> ToolInfo {
        ToolInfo {
            server_key: codex_mcp::McpServerKey::unscoped(server_name),
            supports_parallel_tool_calls: false,
            server_origin: None,
            callable_name: tool_name.to_string(),
            callable_namespace: format!("mcp__{server_name}"),
            namespace_description: None,
            tool: Tool::new(
                tool_name.to_string(),
                format!("{description_prefix} desktop tool"),
                Arc::new(rmcp::model::object(serde_json::json!({
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false,
                }))),
            ),
            openai_file_input_optional_fields: Default::default(),
            connector_id: None,
            connector_name: None,
            plugin_display_names: Vec::new(),
        }
    }
}
