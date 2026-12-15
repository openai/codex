//! Resolves step policy once and prepares immutable catalogs before tool construction.
//! Cache operations and live read-time authorization remain on the thread state.

use crate::HostSkillsSnapshot;
use crate::SkillsExtensionConfig;
use crate::catalog::SkillCatalog;
use crate::catalog::SkillSourceKind;
use crate::catalog::apply_plugin_denials;
use crate::provider::SkillListQuery;
use crate::provider::attribute_executor_plugins;
use crate::sources::SkillProviders;
use crate::state::SkillsSessionState;
use crate::state::SkillsThreadState;
use crate::step_state::CatalogStatus;
use crate::step_state::HostReads;
use crate::step_state::SkillsStepState;
use crate::tools::listed_name;
use codex_config::SkillCatalogLayout;
use codex_extension_api::StepPreparationInput;
use codex_protocol::openai_models::ModelInfo;
use codex_utils_plugins::mcp_connector::sanitize_slug;
use std::collections::HashMap;
use std::collections::HashSet;

pub(crate) async fn prepare_catalogs(
    thread_state: &SkillsThreadState,
    providers: &SkillProviders,
    input: &StepPreparationInput<'_>,
) -> SkillsStepState {
    let config = thread_state.config();
    let catalog_layout = config
        .catalog_layout
        .or_else(|| input.step_store.get::<ModelInfo>()?.skill_catalog_layout)
        .unwrap_or_default();
    let cloud_enabled = config.cloud_skill_enabled && thread_state.cloud_skills_available();
    let discovery_v2 = input.executor_capability_discovery_v2.is_some();
    let mut cloud = cloud_enabled
        .then(|| thread_state.available_cloud_catalog())
        .flatten();
    let (mut executor, host_catalog) = futures::join!(
        discover_executor_catalog(
            thread_state,
            providers,
            input,
            &config,
            catalog_layout,
            cloud_enabled
        ),
        discover_host_catalog(providers, input, &config),
    );
    if discovery_v2 {
        apply_plugin_denials(&mut executor, input.selected_plugins);
        if let Some(cloud) = &mut cloud {
            apply_plugin_denials(cloud, input.selected_plugins);
        }
    } else {
        attribute_executor_plugins(&mut executor, input.selected_plugins);
    }
    let cloud_status = if !providers.has_cloud_provider() {
        CatalogStatus::Unavailable
    } else if cloud_enabled {
        CatalogStatus::Enabled
    } else {
        CatalogStatus::Disabled
    };
    let mut catalog = thread_state.prepare_step_catalog(cloud, executor, discovery_v2);
    if catalog_layout.is_grouped() {
        // The grouped window and explicit mentions must see the same custom provider snapshot.
        let custom = providers
            .list_for_turn(SkillListQuery {
                turn_id: Some(input.turn_id.to_string()),
                executor_roots: Vec::new(),
                host_snapshot: HostSkillsSnapshot::for_step(input.step_store, input.turn_store),
                include_plugin_descriptions: false,
                include_host_skills: false,
                include_bundled_skills: config.bundled_skills_enabled,
                include_cloud_skills: false,
                mcp_resources: input
                    .session_store
                    .get::<SkillsSessionState>()
                    .and_then(|state| state.mcp_resources.clone()),
                executor_capability_discovery: None,
                executor_capability_discovery_v2: None,
            })
            .await;
        catalog.merged.extend(custom);
    }
    catalog.cloud_plugin_names = input
        .selected_plugins
        .hosted_plugin_display_names
        .iter()
        .filter(|(_, title)| title.contains(|c: char| c.is_ascii_alphanumeric()))
        .map(|(id, title)| (id.clone(), sanitize_slug(title)))
        .collect();
    set_cloud_prompt_names(&mut catalog.merged, &catalog.cloud_plugin_names);
    let tools_enabled =
        discovery_v2 || cloud_enabled || !input.ready_selected_capability_roots.is_empty();
    // A host-only step can add list and read without changing an existing V1 tool set.
    let host_only = !tools_enabled
        && host_catalog
            .as_ref()
            .is_some_and(|host| host.entries.iter().any(|entry| entry.enabled));
    let host_reads = input
        .step_store
        .get::<crate::HostSkillsRead>()
        .filter(|_| discovery_v2 || host_only)
        .map(|runtime| HostReads {
            runtime,
            snapshot: HostSkillsSnapshot::for_step(input.step_store, input.turn_store),
            settings: std::sync::OnceLock::new(),
        });
    SkillsStepState {
        catalog_layout,
        host_reads,
        discovery_v2,
        tools_enabled,
        catalog,
        host_catalog,
        cloud_status,
        config,
    }
}

/// Keep cloud labels distinct from each other and from names accepted by `skills.read`,
/// including exact names of unlisted skills and shortened names from `skills.list`.
fn set_cloud_prompt_names(catalog: &mut SkillCatalog, plugin_names: &HashMap<String, String>) {
    if plugin_names.is_empty() {
        return;
    }
    let mut candidates = HashMap::new();
    let mut names = HashSet::new();
    for (index, entry) in catalog.entries.iter().enumerate() {
        if !entry.enabled {
            continue;
        }
        names.insert(entry.name.as_str());
        if !entry.prompt_visible {
            continue;
        }
        names.insert(listed_name(&entry.name));
        if entry.authority.kind != SkillSourceKind::Cloud {
            continue;
        }
        let Some((prefix, skill)) = entry.name.split_once(':') else {
            continue;
        };
        let Some(("dev" | "app", suffix)) = prefix.split_once('-') else {
            continue;
        };
        if suffix.len() != 32 || !suffix.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let Some(plugin) = entry
            .remote_plugin_id
            .as_ref()
            .and_then(|id| plugin_names.get(id))
        else {
            continue;
        };
        let name = format!("{plugin}:{skill}");
        candidates
            .entry(name)
            .and_modify(|index| *index = None)
            .or_insert(Some(index));
    }
    candidates.retain(|name, _| !names.contains(name.as_str()));
    for (name, index) in candidates {
        if let Some(index) = index {
            catalog.entries[index].prompt_name = Some(name);
        }
    }
}

async fn discover_executor_catalog(
    thread_state: &SkillsThreadState,
    providers: &SkillProviders,
    input: &StepPreparationInput<'_>,
    config: &SkillsExtensionConfig,
    catalog_layout: SkillCatalogLayout,
    cloud_enabled: bool,
) -> SkillCatalog {
    let query = SkillListQuery {
        turn_id: Some(input.turn_id.to_string()),
        executor_roots: input.ready_selected_capability_roots.to_vec(),
        host_snapshot: None,
        include_plugin_descriptions: config.include_instructions && catalog_layout.is_grouped(),
        include_host_skills: false,
        include_bundled_skills: config.bundled_skills_enabled,
        include_cloud_skills: cloud_enabled,
        mcp_resources: input
            .session_store
            .get::<SkillsSessionState>()
            .and_then(|state| state.mcp_resources.clone()),
        executor_capability_discovery: input.executor_capability_discovery.cloned(),
        executor_capability_discovery_v2: input.executor_capability_discovery_v2.map(Vec::from),
    };
    thread_state
        .refresh_executor_catalog(providers, query)
        .await
}

#[tracing::instrument(name = "skills.host.discover_catalog", skip_all)]
async fn discover_host_catalog(
    providers: &SkillProviders,
    input: &StepPreparationInput<'_>,
    config: &SkillsExtensionConfig,
) -> Option<SkillCatalog> {
    let host_snapshot = HostSkillsSnapshot::for_step(input.step_store, input.turn_store)
        .filter(|_| providers.has_host_provider())?;
    if !config.include_instructions {
        return Some(SkillCatalog::default());
    }
    Some(
        providers
            .list_host_for_turn(SkillListQuery {
                turn_id: Some(input.turn_id.to_string()),
                executor_roots: Vec::new(),
                host_snapshot: Some(host_snapshot),
                include_plugin_descriptions: false,
                include_host_skills: true,
                include_bundled_skills: false,
                include_cloud_skills: false,
                mcp_resources: None,
                executor_capability_discovery: None,
                executor_capability_discovery_v2: None,
            })
            .await,
    )
}
