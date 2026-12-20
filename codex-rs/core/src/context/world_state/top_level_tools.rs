//! Diffs the one-level Responses Lite catalog: namespaces of callable tools and built-ins.
//! Missing state starts a fresh catalog; this section does not migrate legacy history.
//! An incremental update sends the configured hint once before its first namespace declaration.
//! Tools that move to deferred discovery are listed separately from unavailable tools.
//! Only a complete withdrawn namespace with an identical retained declaration can return by name.
//! Metrics count rendered tool deltas and measure replacement description bytes.

use super::PreviousSectionState;
use super::SectionTransition;
use super::WorldStateHash;
use super::WorldStateSection;
use super::WorldStateSnapshot;
use super::WorldStateUpdate;
use super::WorldStateUpdateContent;
use crate::context::ContextualUserFragment;
use crate::context::DeveloperInstructions;
use crate::tools::router::ToolRouter;
use codex_code_mode::ExecDefinition;
use codex_code_mode::ExecDefinitions;
use codex_code_mode::PUBLIC_TOOL_NAME;
use codex_context_fragments::AnnotatedContent;
use codex_context_fragments::RenderedFragment;
use codex_extension_api::ExtensionData;
use codex_extension_api::ExtensionMetrics;
use codex_otel::EXEC_TOOL_ENTRY_UPDATES_METRIC;
use codex_otel::EXEC_TOOL_UPDATE_BYTES_METRIC;
use codex_otel::TOOL_INCREMENTAL_UPDATES_METRIC;
use codex_otel::TOOL_SPEC_DESCRIPTION_BYTES_METRIC;
use codex_otel::TOOL_SPEC_DESCRIPTION_BYTES_METRIC_BUCKETS;
use codex_prompts::ResolvedIncrementalToolMessages;
use codex_protocol::DEFAULT_FUNCTION_NAMESPACE;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::error::Result;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ContentItemKind;
use codex_protocol::models::ContentItemMetadata;
use codex_protocol::models::ResponseItem;
use codex_protocol::models::input_text;
use codex_protocol::protocol::TOOLS_CLOSE_TAG;
use codex_protocol::protocol::TOOLS_OPEN_TAG;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use codex_utils_cached_str::CodexCachedStr;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

const ACTION_ADDED: &str = "added";
const ACTION_REMOVED: &str = "removed";
const ACTION_SCHEMA_CHANGED: &str = "schema_changed";
const NAMESPACE_TOOL_TYPE: &str = "namespace";
const TOOL_TYPE_FIELD: &str = "type";
const WITHDRAWN_NAMESPACES_KEY: &str = "withdrawn";

/// A single turn-local entry. Only the ordered specs determine serialization and hashes.
/// Routes, metrics, and granular exec updates still come from each captured step.
struct ToolDeclarations {
    specs: Arc<[ToolSpec]>,
    definitions: Vec<Value>,
    hashes: BTreeMap<String, WorldStateHash>,
}

/// The exact serialized Responses Lite declarations visible in one captured step.
pub(crate) struct TopLevelToolsState {
    messages: ResolvedIncrementalToolMessages,
    declarations: Arc<ToolDeclarations>,
    tool_router: Option<Arc<ToolRouter>>,
    code_mode_available: bool,
    metrics: Option<Arc<dyn ExtensionMetrics>>,
    direct_tool_namespace_updates: bool,
    /// History matches belong to this step, indexed by the immutable cached definitions.
    retained_declarations: Vec<bool>,
    /// Whether this captured step uses granular exec catalog updates.
    incremental_exec_tools: bool,
    /// Diffable entries for the current CodeModeOnly catalog; absent in other tool modes.
    exec_definitions: Option<Arc<ExecDefinitions>>,
}

/// Keep the flat format unless exec entries or whole-namespace withdrawals need tracking.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum TopLevelToolsSnapshot {
    WithUpdates {
        tools: BTreeMap<String, WorldStateHash>,
        /// Digests of whole direct namespaces withdrawn in this window.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        withdrawn: BTreeMap<String, WorldStateHash>,
        /// A known exec baseline can be empty while exec is hidden. A withdrawal
        /// alone does not establish one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exec: Option<BTreeMap<String, WorldStateHash>>,
        /// Recorded only when exec is advertised, even if its helper list is empty.
        exec_helpers: Option<WorldStateHash>,
    },
    ToolsOnly(BTreeMap<String, WorldStateHash>),
}

impl ToolDeclarations {
    fn for_specs(specs: Arc<[ToolSpec]>, turn_data: &ExtensionData) -> Result<Arc<Self>> {
        if let Some(cached) = turn_data.get::<Self>()
            && (Arc::ptr_eq(&cached.specs, &specs) || cached.specs == specs)
        {
            return Ok(cached);
        }

        // Serialize and check collisions outside the attachment lock. A failed build
        // leaves the last valid entry intact.
        let definitions = codex_tools::create_tools_json_for_responses_lite(
            specs
                .iter()
                .filter(|tool| !matches!(tool, ToolSpec::WebSearch { .. })),
        )?;
        let declarations = Arc::new(Self::new(specs, definitions)?);
        turn_data.insert_arc(Arc::clone(&declarations));
        Ok(declarations)
    }

    #[expect(
        clippy::expect_used,
        reason = "the Responses Lite serializer emits objects"
    )]
    fn new(specs: Arc<[ToolSpec]>, definitions: Vec<Value>) -> Result<Self> {
        let mut hashes = BTreeMap::new();
        let mut insert_hash = |name: String, definition: &Value| -> Result<()> {
            let hash = WorldStateHash::from_json(definition);
            if hashes.insert(name.clone(), hash).is_some() {
                return Err(CodexErrorDetails::ToolCollision(name).into());
            }
            Ok(())
        };
        for definition in &definitions {
            let name = definition_name(definition);
            let Some(members) = definition["tools"].as_array() else {
                insert_hash(name.to_string(), definition)?;
                continue;
            };
            for tool in members {
                insert_hash(format!("{name}.{}", definition_name(tool)), tool)?;
            }
            // Hash the namespace separately without cloning all of its members.
            let header = definition
                .as_object()
                .expect("serialized namespace")
                .iter()
                .filter(|(key, _)| *key != "tools")
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect::<Value>();
            insert_hash(name.to_string(), &header)?;
        }
        Ok(Self {
            specs,
            definitions,
            hashes,
        })
    }
}

impl TopLevelToolsState {
    pub(crate) fn for_router(
        messages: ResolvedIncrementalToolMessages,
        router: Arc<ToolRouter>,
        code_mode_available: bool,
        turn_data: &ExtensionData,
        metrics: Arc<dyn ExtensionMetrics>,
    ) -> Result<Self> {
        let declarations = ToolDeclarations::for_specs(router.model_visible_specs(), turn_data)?;
        let exec_definitions = router.exec_definitions();
        Ok(Self {
            messages,
            declarations,
            tool_router: Some(router),
            code_mode_available,
            metrics: Some(metrics),
            direct_tool_namespace_updates: false,
            retained_declarations: Vec::new(),
            incremental_exec_tools: exec_definitions.is_some(),
            exec_definitions,
        })
    }

    /// Prefix replacement carries forward the live checkpoint. Drop fingerprints
    /// whose direct declarations did not survive in the rebuilt prefix or its suffix.
    pub(crate) fn prune_withdrawals<'a>(
        baseline: &mut WorldStateSnapshot,
        history: impl Iterator<Item = &'a ResponseItem>,
    ) {
        let Some(section) = baseline
            .sections
            .get_mut(Self::ID)
            .and_then(Value::as_object_mut)
        else {
            return;
        };
        let Some(withdrawn) = section
            .get_mut(WITHDRAWN_NAMESPACES_KEY)
            .and_then(Value::as_object_mut)
        else {
            return;
        };
        let declared = history
            .flat_map(|item| match item {
                ResponseItem::AdditionalTools { tools, .. } => tools.as_ref(),
                _ => &[],
            })
            .filter(|spec| spec[TOOL_TYPE_FIELD] == NAMESPACE_TOOL_TYPE)
            .filter_map(|spec| spec["name"].as_str())
            .collect::<BTreeSet<_>>();
        withdrawn.retain(|name, _| declared.contains(name.as_str()));
        if withdrawn.is_empty() {
            section.remove(WITHDRAWN_NAMESPACES_KEY);
        }
    }

    /// Check history once while it is available. The renderer separately checks
    /// that the entire namespace matches the withdrawal checkpoint.
    pub(crate) fn prepare_direct_tool_namespace_updates<'a>(
        &mut self,
        previous: Option<&WorldStateSnapshot>,
        history: impl DoubleEndedIterator<Item = &'a ResponseItem>,
    ) {
        self.direct_tool_namespace_updates = true;
        let Some(withdrawn) = previous
            .and_then(|state| state.section(Self::ID))
            .and_then(|section| section.get(WITHDRAWN_NAMESPACES_KEY))
            .and_then(Value::as_object)
        else {
            return;
        };
        let definitions = &self.declarations.definitions;
        let mut pending = BTreeMap::new();
        for (index, definition) in definitions.iter().enumerate() {
            let name = definition_name(definition);
            if withdrawn.contains_key(name) {
                pending.insert(name, index);
            }
        }
        if pending.is_empty() {
            return;
        }
        self.retained_declarations = vec![false; definitions.len()];
        for item in history.rev() {
            if pending.is_empty() {
                break;
            }
            let declarations = match item {
                ResponseItem::AdditionalTools { tools, .. } => tools.as_ref(),
                ResponseItem::ToolSearchOutput { tools, .. } => tools.as_slice(),
                _ => continue,
            };
            for prior in declarations.iter().rev() {
                if let Some(name) = prior["name"].as_str()
                    && let Some(index) = pending.remove(name)
                {
                    self.retained_declarations[index] =
                        matches!(item, ResponseItem::AdditionalTools { .. })
                            && &definitions[index] == prior;
                }
            }
        }
    }
}

// Include the header and every member, even if the last update only published a subset.
fn namespace_hash(name: &str, hashes: &BTreeMap<String, WorldStateHash>) -> WorldStateHash {
    let prefix = format!("{name}.");
    let members = hashes
        .range(prefix.clone()..)
        .take_while(|(key, _)| key.starts_with(&prefix))
        .collect::<BTreeMap<_, _>>();
    WorldStateHash::from_json(&serde_json::json!([hashes.get(name), members]))
}

// Input comes from create_tools_json_for_responses_lite: namespaces and their members have
// names; built-ins are identified by type. Namespace members cannot contain namespaces.
#[expect(
    clippy::expect_used,
    reason = "the Responses Lite serializer gives every declaration a name or type"
)]
fn definition_name(definition: &Value) -> &str {
    definition["name"].as_str().unwrap_or_else(|| {
        definition[TOOL_TYPE_FIELD]
            .as_str()
            .expect("serialized tool type")
    })
}

fn record_changed_tool_metrics(
    name: &str,
    definition: &Value,
    previous: Option<&BTreeMap<String, WorldStateHash>>,
    metrics: Option<&dyn ExtensionMetrics>,
) {
    const ACTION_TAG: &str = "action";
    const TOOL_TAG: &str = "tool";

    let (Some(previous), Some(metrics)) = (previous, metrics) else {
        return;
    };
    let action = if previous.contains_key(name) {
        ACTION_SCHEMA_CHANGED
    } else {
        ACTION_ADDED
    };
    metrics.counter(
        TOOL_INCREMENTAL_UPDATES_METRIC,
        /*inc*/ 1,
        &[(ACTION_TAG, action), (TOOL_TAG, name)],
    );
    if action == ACTION_SCHEMA_CHANGED
        && let Some(description) = definition["description"].as_str()
    {
        metrics.histogram_with_boundaries(
            TOOL_SPEC_DESCRIPTION_BYTES_METRIC,
            i64::try_from(description.len()).unwrap_or(i64::MAX),
            TOOL_SPEC_DESCRIPTION_BYTES_METRIC_BUCKETS.as_slice(),
            &[(TOOL_TAG, name)],
        );
    }
}

impl WorldStateSection for TopLevelToolsState {
    const ID: &'static str = "top_level_tools";
    type Snapshot = TopLevelToolsSnapshot;

    fn can_defer(&self) -> bool {
        false
    }

    fn render_diff(
        &self,
        previous: PreviousSectionState<'_, Self::Snapshot>,
    ) -> SectionTransition<Self::Snapshot> {
        let (previous, previous_exec, previous_exec_helpers, withdrawn) = match previous {
            PreviousSectionState::Known(TopLevelToolsSnapshot::WithUpdates {
                tools,
                exec,
                exec_helpers,
                withdrawn,
            }) => (
                Some(tools),
                exec.as_ref(),
                exec_helpers.as_ref(),
                Some(withdrawn),
            ),
            PreviousSectionState::Known(TopLevelToolsSnapshot::ToolsOnly(tools)) => {
                (Some(tools), None, None, None)
            }
            PreviousSectionState::Absent | PreviousSectionState::Unknown => {
                (None, None, None, None)
            }
        };
        // Only an advertised CodeModeOnly exec declaration gets granular updates.
        let exec_catalog = self.exec_definitions.as_deref().and_then(|definitions| {
            self.declarations.definitions.iter().find_map(|namespace| {
                if namespace[TOOL_TYPE_FIELD] != NAMESPACE_TOOL_TYPE
                    || namespace["name"] != DEFAULT_FUNCTION_NAMESPACE
                {
                    return None;
                }
                let exec = namespace["tools"].as_array()?.iter().find(|tool| {
                    tool[TOOL_TYPE_FIELD] == "custom" && tool["name"] == PUBLIC_TOOL_NAME
                })?;
                Some((namespace, exec, definitions))
            })
        });
        let manages_exec = exec_catalog.is_some();
        let mut withdrawn = withdrawn
            .filter(|_| self.direct_tool_namespace_updates)
            .cloned()
            .unwrap_or_default();
        let mut updates = self.render_declaration_updates(previous, &mut withdrawn, manages_exec);
        self.append_removed_tools(previous, &mut withdrawn, &mut updates);
        let exec_helpers = exec_catalog.map(|(_, _, definitions)| {
            WorldStateHash::from_json(&Value::String(definitions.helper_signatures.clone()))
        });
        let exec = self.incremental_exec_tools.then(|| {
            self.append_exec_updates(
                previous,
                previous_exec,
                previous_exec_helpers == exec_helpers.as_ref(),
                exec_catalog,
                &mut updates,
            )
        });
        let snapshot = if exec.is_some() || !withdrawn.is_empty() {
            TopLevelToolsSnapshot::WithUpdates {
                tools: self.declarations.hashes.clone(),
                withdrawn,
                exec,
                exec_helpers,
            }
        } else {
            TopLevelToolsSnapshot::ToolsOnly(self.declarations.hashes.clone())
        };
        // Exec and its siblings can arrive in separate declaration batches that share one hint.
        if previous.is_some()
            && !self.messages.tool_update_hint.is_empty()
            && let Some(index) = updates.iter().position(|update| {
                let WorldStateUpdateContent::Item(item) = &update.content else {
                    return false;
                };
                matches!(item.as_ref(), ResponseItem::AdditionalTools { tools, .. }
                    if tools.iter().any(|tool| tool[TOOL_TYPE_FIELD] == NAMESPACE_TOOL_TYPE))
            })
        {
            updates.insert(
                index,
                WorldStateUpdate::prefix_item(ContextualUserFragment::into(
                    IncrementalToolsUpdate(self.messages.tool_update_hint.as_cow()),
                )),
            );
        }
        // Persist empty catalogs as known comparison baselines.
        (Some(snapshot), updates)
    }
}

impl TopLevelToolsState {
    /// Render added or changed declarations and namespace instruction updates.
    fn render_declaration_updates(
        &self,
        previous: Option<&BTreeMap<String, WorldStateHash>>,
        withdrawn: &mut BTreeMap<String, WorldStateHash>,
        manages_exec: bool,
    ) -> Vec<WorldStateUpdate> {
        let changed = |name: &str| {
            previous.and_then(|previous| previous.get(name)) != self.declarations.hashes.get(name)
        };
        let mut namespace_updates = Vec::new();
        let mut added_namespaces = Vec::new();
        let mut tools = Vec::new();
        // Tool declarations: collect changed standalone tools and namespace members.
        for (index, definition) in self.declarations.definitions.iter().enumerate() {
            let name = definition_name(definition);
            let digest = withdrawn.remove(name);
            let Some(members) = definition["tools"].as_array() else {
                if changed(name) {
                    record_changed_tool_metrics(
                        name,
                        definition,
                        previous,
                        self.metrics.as_deref(),
                    );
                    tools.push(definition.clone());
                }
                continue;
            };
            let by_name = self.retained_declarations.get(index) == Some(&true)
                && digest
                    .is_some_and(|saved| saved == namespace_hash(name, &self.declarations.hashes));
            let mut changed_members = Vec::new();
            for tool in members {
                let tool_name = format!("{name}.{}", definition_name(tool));
                if manages_exec && previous.is_some() && tool_name == "functions.exec" {
                    continue;
                }
                if changed(&tool_name) {
                    record_changed_tool_metrics(
                        &tool_name,
                        tool,
                        previous,
                        self.metrics.as_deref(),
                    );
                    if !by_name {
                        changed_members.push(tool.clone());
                    }
                }
            }
            if by_name {
                added_namespaces.push(name.to_owned());
            } else if !changed_members.is_empty() {
                let mut namespace = definition.clone();
                namespace["tools"] = Value::Array(changed_members);
                tools.push(namespace);
            } else if changed(name) && (previous.is_some() || !manages_exec) {
                // Namespace instruction updates use text because declarations require a member.
                let instructions = definition["description"].as_str().unwrap_or_default();
                let text = if instructions.is_empty() {
                    self.messages
                        .namespace_instructions_cleared
                        .replace("{name}", name)
                } else {
                    let mut text = self
                        .messages
                        .namespace_instructions_prefix
                        .replace("{name}", name);
                    text.push_str(instructions);
                    text
                };
                if !text.is_empty() {
                    namespace_updates.push(WorldStateUpdate::fragment(
                        DeveloperInstructions::new(text).with_metadata(ContentItemMetadata::tool(
                            Some(name.to_string().into()),
                        )),
                    ));
                }
            }
        }
        let mut updates = Vec::new();
        if !tools.is_empty() {
            updates.push(WorldStateUpdate::prefix_item(
                ResponseItem::AdditionalTools {
                    id: None,
                    role: "developer".to_string(),
                    tools: Arc::from(tools),
                },
            ));
        }
        if !added_namespaces.is_empty() {
            updates.push(WorldStateUpdate::prefix_item(namespace_notice(
                IncrementalToolsUpdate::DIRECT_NAMESPACES_RESTORED,
                self.messages.added_direct_tool_namespaces_header.as_str(),
                &added_namespaces,
            )));
        }
        updates.extend(namespace_updates);
        updates
    }

    /// Group removals by namespace only when no direct or discoverable deferred member remains.
    fn append_removed_tools(
        &self,
        previous: Option<&BTreeMap<String, WorldStateHash>>,
        withdrawn: &mut BTreeMap<String, WorldStateHash>,
        updates: &mut Vec<WorldStateUpdate>,
    ) {
        if let Some(previous) = previous {
            // Removal notices: withdraw namespaces and tools absent from the current catalog.
            // Namespace and member names cannot contain dots. A qualified key identifies
            // its old namespace without changing the persisted header/member hash format.
            let mut namespaces = previous
                .keys()
                .filter_map(|key| key.split_once('.').map(|(namespace, _)| namespace))
                .filter(|namespace| {
                    previous.contains_key(*namespace)
                        && !self.declarations.hashes.contains_key(*namespace)
                })
                .collect::<BTreeSet<_>>();
            let mut tools = previous
                .keys()
                .filter(|key| !self.declarations.hashes.contains_key(*key))
                .filter(|key| !namespaces.contains(key.as_str()))
                .inspect(|name| {
                    // Count members even when the notice collapses their removed namespace.
                    if let Some(metrics) = self.metrics.as_deref() {
                        metrics.counter(
                            TOOL_INCREMENTAL_UPDATES_METRIC,
                            /*inc*/ 1,
                            &[("action", ACTION_REMOVED), ("tool", name.as_str())],
                        );
                    }
                })
                .cloned()
                .collect::<Vec<_>>();
            let deferred = self.separate_deferred_tools(&mut tools, &mut namespaces);
            tools.retain(|key| {
                !key.split_once('.')
                    .is_some_and(|(ns, _)| namespaces.contains(ns))
            });
            if self.direct_tool_namespace_updates {
                let mut removed = Vec::new();
                namespaces.retain(|name| {
                    if *name == DEFAULT_FUNCTION_NAMESPACE {
                        return true;
                    }
                    withdrawn.insert(name.to_string(), namespace_hash(name, previous));
                    removed.push(name.to_string());
                    false
                });
                if !removed.is_empty() {
                    updates.push(WorldStateUpdate::item(namespace_notice(
                        IncrementalToolsUpdate::DIRECT_NAMESPACES_REMOVED,
                        self.messages.removed_direct_tool_namespaces_header.as_str(),
                        &removed,
                    )));
                }
            }
            if !namespaces.is_empty() || !tools.is_empty() || !deferred.is_empty() {
                updates.push(
                    WorldStateUpdate::fragment(RemovedTools {
                        messages: self.messages.clone(),
                        namespaces: namespaces.into_iter().map(str::to_string).collect(),
                        tools,
                        deferred,
                    })
                    .standalone(),
                );
            }
        }
    }

    fn separate_deferred_tools(
        &self,
        tools: &mut Vec<String>,
        namespaces: &mut BTreeSet<&str>,
    ) -> BTreeMap<DeferredRoute, Vec<String>> {
        let mut deferred = BTreeMap::<_, Vec<_>>::new();
        if !tools.is_empty()
            && let Some(router) = &self.tool_router
        {
            let has_tool_search = router
                .model_visible_specs()
                .iter()
                .any(|spec| matches!(spec, ToolSpec::ToolSearch { .. }));
            let deferred_route = |name: &ToolName| {
                let tool = router
                    .registered_tool(name)
                    .filter(|tool| tool.exposure.is_deferred())?;
                let nested = codex_code_mode::normalize_code_mode_identifier(
                    &codex_tools::code_mode_name_for_tool_name(name),
                );
                // Check the exact exec binding because different tools can share a JS name.
                let route = if self.code_mode_available
                    && router
                        .code_mode_tool_names()
                        .get(&nested)
                        .is_some_and(|winner| winner.clone().with_default_namespace() == *name)
                {
                    DeferredRoute::Exec
                } else if has_tool_search
                    && (tool.runtime.immutable_spec().is_some()
                        || tool.runtime.search_info().is_some())
                {
                    DeferredRoute::ToolSearch
                } else {
                    return None;
                };
                Some((route, nested))
            };
            tools.retain(|qualified| {
                let Some((namespace, member)) = qualified.split_once('.') else {
                    return true;
                };
                let Some((route, nested)) =
                    deferred_route(&ToolName::namespaced(namespace, member))
                else {
                    return true;
                };
                if !route.header(&self.messages).is_empty() {
                    let label = match route {
                        DeferredRoute::Exec => format!("{qualified} → {nested}"),
                        DeferredRoute::ToolSearch => qualified.clone(),
                    };
                    deferred.entry(route).or_default().push(label);
                }
                // Keep the namespace off the removal list even when we suppress the notice.
                namespaces.remove(namespace);
                false
            });
            // Check deferred siblings that never appeared in the prior direct snapshot.
            if !namespaces.is_empty() {
                for tool in router.deferred_tools() {
                    let name = tool.runtime.tool_name().with_default_namespace();
                    if let Some(namespace) = name.namespace.as_deref()
                        && namespaces.contains(namespace)
                        && deferred_route(&name).is_some()
                    {
                        namespaces.remove(namespace);
                        if namespaces.is_empty() {
                            break;
                        }
                    }
                }
            }
        }
        deferred
    }

    /// Append exec catalog updates and return the matching comparison snapshot.
    fn append_exec_updates(
        &self,
        previous: Option<&BTreeMap<String, WorldStateHash>>,
        previous_exec: Option<&BTreeMap<String, WorldStateHash>>,
        helper_signatures_unchanged: bool,
        exec_catalog: Option<(&Value, &Value, &ExecDefinitions)>,
        updates: &mut Vec<WorldStateUpdate>,
    ) -> BTreeMap<String, WorldStateHash> {
        // Retain entry hashes while functions.exec is not advertised.
        // When it returns, send the full current catalog and withdraw removed entries.
        let mut exec = BTreeMap::new();
        if let Some((namespace, declaration, definitions)) = exec_catalog {
            let entries = &definitions.entries;
            exec = entries
                .iter()
                .map(|entry| {
                    (
                        entry.key.clone(),
                        WorldStateHash::from_json(&Value::String(entry.description.clone())),
                    )
                })
                .collect();
            if let Some(previous_exec) = previous_exec
                && helper_signatures_unchanged
            {
                // Incremental tool updates: append entries; the exec declaration stays frozen.
                let changed = entries
                    .iter()
                    .filter(|entry| previous_exec.get(&entry.key) != exec.get(&entry.key))
                    .collect::<Vec<_>>();
                if !changed.is_empty() {
                    let update =
                        render_exec_update(&changed, &self.messages.exec_tools_update_hint);
                    if let Some(metrics) = self.metrics.as_deref() {
                        let added = changed
                            .iter()
                            .filter(|entry| !previous_exec.contains_key(&entry.key))
                            .count();
                        for (action, count) in [
                            (ACTION_ADDED, added),
                            (ACTION_SCHEMA_CHANGED, changed.len() - added),
                        ] {
                            if count > 0 {
                                metrics.counter(
                                    EXEC_TOOL_ENTRY_UPDATES_METRIC,
                                    i64::try_from(count).unwrap_or(i64::MAX),
                                    &[("action", action)],
                                );
                            }
                        }
                        metrics.histogram_with_boundaries(
                            EXEC_TOOL_UPDATE_BYTES_METRIC,
                            i64::try_from(update.0.len()).unwrap_or(i64::MAX),
                            TOOL_SPEC_DESCRIPTION_BYTES_METRIC_BUCKETS.as_slice(),
                            &[],
                        );
                    }
                    updates.push(WorldStateUpdate::fragment(update).standalone());
                }
            } else if let Some(previous_tools) = previous {
                // When granular updates start, reuse the full declaration if it is already current.
                if previous_exec.is_none()
                    && previous_tools.get("functions.exec")
                        == self.declarations.hashes.get("functions.exec")
                {
                    return exec;
                }
                if previous_exec.is_some() {
                    record_changed_tool_metrics(
                        "functions.exec",
                        declaration,
                        previous,
                        self.metrics.as_deref(),
                    );
                }
                let mut namespace = namespace.clone();
                namespace["tools"] = Value::Array(vec![declaration.clone()]);
                updates.push(WorldStateUpdate::prefix_item(
                    ResponseItem::AdditionalTools {
                        id: None,
                        role: "developer".to_string(),
                        tools: Arc::from(vec![namespace]),
                    },
                ));
            }
            // Removal notices: include exec entries removed while it was unavailable.
            if let Some(previous) = previous_exec {
                let removed = previous
                    .keys()
                    .filter(|key| !exec.contains_key(*key))
                    .cloned()
                    .collect::<Vec<_>>();
                if !removed.is_empty() {
                    if let Some(metrics) = self.metrics.as_deref() {
                        metrics.counter(
                            EXEC_TOOL_ENTRY_UPDATES_METRIC,
                            i64::try_from(removed.len()).unwrap_or(i64::MAX),
                            &[("action", ACTION_REMOVED)],
                        );
                    }
                    updates.push(
                        WorldStateUpdate::fragment(RemovedExecDefinitions {
                            header: self.messages.exec_tools_removed_definitions_header.clone(),
                            names: removed,
                        })
                        .standalone(),
                    );
                }
            }
        } else if let Some(previous) = previous_exec {
            exec = previous.clone();
        }
        exec
    }
}

/// An appended catalog hint or exec definition update, retained or discarded with its baseline.
pub(crate) struct IncrementalToolsUpdate<'a>(pub(crate) Cow<'a, str>);

impl IncrementalToolsUpdate<'_> {
    pub(crate) const KIND: &str = "tools.incremental_update";
    pub(crate) const DIRECT_NAMESPACES_REMOVED: &str = "tools.direct_namespaces_removed";
    pub(crate) const DIRECT_NAMESPACES_RESTORED: &str = "tools.direct_namespaces_restored";
}

impl ContextualUserFragment for IncrementalToolsUpdate<'_> {
    fn role(&self) -> &'static str {
        "developer"
    }

    fn content_kind(&self) -> ContentItemKind {
        ContentItemKind(Self::KIND.to_string())
    }

    fn markers(&self) -> (&'static str, &'static str) {
        Self::type_markers()
    }

    fn type_markers() -> (&'static str, &'static str) {
        ("", "")
    }

    fn body(&self) -> ContentItem {
        input_text(self.0.as_ref())
    }
}

/// Keep the order of the lists independent of their model-catalog wording.
#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum DeferredRoute {
    Exec,
    ToolSearch,
}

impl DeferredRoute {
    fn header(self, messages: &ResolvedIncrementalToolMessages) -> &str {
        match self {
            Self::Exec => messages.deferred_tools_exec_header.as_str(),
            Self::ToolSearch => messages.deferred_tools_search_header.as_str(),
        }
    }
}

#[derive(Default)]
struct RemovedTools {
    messages: ResolvedIncrementalToolMessages,
    namespaces: Vec<String>,
    tools: Vec<String>,
    deferred: BTreeMap<DeferredRoute, Vec<String>>,
}

impl ContextualUserFragment for RemovedTools {
    fn role(&self) -> &'static str {
        "developer"
    }

    fn content_kind(&self) -> ContentItemKind {
        ContentItemKind("tools.removed_definition".to_string())
    }

    fn markers(&self) -> (&'static str, &'static str) {
        Self::type_markers()
    }

    fn type_markers() -> (&'static str, &'static str) {
        ("", "")
    }

    /// Distinguish changes to discovery from removals in one notice.
    fn body(&self) -> ContentItem {
        let sections = [
            (
                self.messages.removed_namespaces_header.as_str(),
                &self.namespaces,
            ),
            (self.messages.removed_tools_header.as_str(), &self.tools),
        ]
        .into_iter()
        .chain(
            self.deferred
                .iter()
                .map(|(route, names)| (route.header(&self.messages), names)),
        );
        let mut body = String::new();
        for (header, names) in sections {
            if names.is_empty() {
                continue;
            }
            if !body.is_empty() {
                body.push_str("\n\n");
            }
            body.push_str(header);
            for name in names {
                body.push_str("\n- ");
                body.push_str(name);
            }
        }
        input_text(body)
    }
}

fn namespace_notice(kind: &str, header: &str, names: &[String]) -> ResponseItem {
    let names = names.join("\n- ");
    let content = AnnotatedContent::text(
        format!("{TOOLS_OPEN_TAG}\n{header}\n- {names}\n{TOOLS_CLOSE_TAG}"),
        ContentItemKind(kind.to_string()),
        ContentItemMetadata::harness(),
    );
    RenderedFragment::new("developer", content).into()
}

/// Render a nonempty batch of complete replacement definitions with the exec update hint.
fn render_exec_update(
    definitions: &[&ExecDefinition],
    hint: &str,
) -> IncrementalToolsUpdate<'static> {
    let description = definitions
        .iter()
        .map(|entry| entry.description.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    let mut text = hint.to_owned();
    if !text.is_empty() {
        text.push_str("\n\n");
    }
    text.push_str("## Namespace: functions\n");
    text.push_str(&description);
    IncrementalToolsUpdate(Cow::Owned(text))
}

/// Removal notice containing the stable keys of withdrawn tools or namespace instructions.
struct RemovedExecDefinitions {
    /// Guidance preceding the removed keys; an empty header emits only the keys.
    header: CodexCachedStr,
    /// Stable entry keys that are no longer present in the current catalog.
    names: Vec<String>,
}

impl ContextualUserFragment for RemovedExecDefinitions {
    fn role(&self) -> &'static str {
        "developer"
    }

    fn content_kind(&self) -> ContentItemKind {
        ContentItemKind("tools.removed_definition".to_string())
    }

    fn markers(&self) -> (&'static str, &'static str) {
        Self::type_markers()
    }

    fn type_markers() -> (&'static str, &'static str) {
        ("", "")
    }

    fn body(&self) -> ContentItem {
        let mut text = self.header.to_string();
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str("- ");
        text.push_str(&self.names.join("\n- "));
        input_text(text)
    }
}

#[cfg(test)]
#[path = "top_level_tools_tests.rs"]
mod tests;
