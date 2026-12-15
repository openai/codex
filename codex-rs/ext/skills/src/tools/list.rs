use codex_extension_api::FunctionCallError;
use codex_extension_api::ToolCall;
use codex_extension_api::ToolExecutor;
use codex_extension_api::ToolExecutorFuture;
use codex_extension_api::ToolName;
use codex_extension_api::ToolSpec;
use codex_tools::ToolExposure;
use codex_utils_string::take_bytes_at_char_boundary;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use std::collections::HashSet;

use crate::catalog::SkillCatalogEntry;
use crate::catalog::SkillSourceKind;
use crate::render::MAX_SKILL_NAME_BYTES;
use crate::render::truncate_catalog_skill_description;
use crate::warnings::bounded_warnings;

use super::MAX_HANDLE_BYTES;
use super::MAX_SKILL_RESPONSE_BYTES;
use super::SkillToolAuthority;
use super::SkillToolAuthoritySelector;
use super::SkillToolContext;
use super::is_bounded_handle;
use super::parse_args;
use super::parse_pagination_cursor;
use super::serialized_len;
use super::skill_function_tool;
use super::skill_json_output;
use super::skill_tool_name;
use super::value_fingerprint;

const TOOL_NAME: &str = "list";
const MAX_SKILLS_PER_PAGE: usize = 20;
const OVERSIZED_ENTRY_WARNING: &str =
    "Some skills were omitted because their metadata is too large.";

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, JsonSchema, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum HostAuthority {
    Host,
}

// Host packages use public read handles, outside the Cloud and executor alias system.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, JsonSchema, PartialEq, Serialize)]
#[serde(untagged)]
enum WithHost<T> {
    Host(HostAuthority),
    Provider(T),
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListArgs {
    authority: Option<WithHost<SkillToolAuthoritySelector>>,
    plugin: Option<String>,
    cursor: Option<String>,
}

#[derive(Clone, Debug, Eq, Hash, JsonSchema, PartialEq, Serialize)]
#[schemars(deny_unknown_fields)]
struct ListedSkill {
    authority: WithHost<SkillToolAuthority>,
    package: String,
    name: String,
    description: String,
    main_resource: String,
}

#[derive(Debug, Eq, JsonSchema, PartialEq, Serialize)]
#[schemars(deny_unknown_fields)]
struct ListResponse {
    skills: Vec<ListedSkill>,
    warnings: Vec<String>,
    next_cursor: Option<String>,
}

#[derive(Clone)]
pub(super) struct ListTool {
    pub(super) context: SkillToolContext,
}

impl ToolExecutor for ListTool {
    fn tool_name(&self) -> ToolName {
        skill_tool_name(TOOL_NAME)
    }

    fn exposure(&self) -> ToolExposure {
        self.context.exposure
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        skill_function_tool::<ListArgs, ListResponse>(
            TOOL_NAME,
            if self.context.short_descriptions {
                "List skills by owner (authority). Pass the returned package to skills.read."
            } else {
                "List skills, optionally filtered by plugin name or authority. Returns each skill's authority, package, and main_resource. Pass the package to skills.read, and pass next_cursor back as cursor to continue."
            },
        )
    }

    fn handle<'a>(&'a self, call: ToolCall<'a>) -> ToolExecutorFuture<'a> {
        Box::pin(async move {
            let args: ListArgs = parse_args(&call)?;
            let response_byte_budget = call.response_byte_budget(MAX_SKILL_RESPONSE_BYTES);
            let step = &self.context.step_state;
            let catalog = &step.catalog;
            let (kind, warnings) = match args.authority {
                None => (None, catalog.merged.warnings.as_slice()),
                Some(WithHost::Host(_)) if step.host_reads.is_some() => {
                    // Host loader diagnostics contain native filesystem paths.
                    (Some(SkillSourceKind::Host), &[][..])
                }
                Some(WithHost::Provider(selector)) if step.tools_enabled => (
                    Some(SkillSourceKind::from(selector)),
                    catalog.warnings_for(selector),
                ),
                _ => {
                    return Err(FunctionCallError::RespondToModel(
                        "skill authority is not available".to_string(),
                    ));
                }
            };
            let host = step
                .host_catalog
                .as_ref()
                .filter(|_| {
                    step.host_reads.is_some() && matches!(kind, None | Some(SkillSourceKind::Host))
                })
                .map_or(&[][..], |host| host.entries.as_slice());
            let qualified = if host.is_empty() {
                HashSet::new()
            } else {
                step.qualified_host_names(host)
            };
            let visible = catalog
                .merged
                .entries
                .iter()
                .filter(|entry| {
                    step.tools_enabled
                        && matches!(
                            entry.authority.kind,
                            SkillSourceKind::Cloud | SkillSourceKind::Executor
                        )
                })
                .chain(
                    host.iter()
                        .filter(|entry| entry.authority.kind == SkillSourceKind::Host),
                )
                .filter(|entry| {
                    kind.as_ref()
                        .is_none_or(|source| entry.authority.kind == *source)
                        && step.is_skill_visible(entry)
                });
            let mut selected = PluginMatch::All;
            if let Some(plugin) = args.plugin.as_deref() {
                let mut prefix = PluginMatch::Missing;
                let mut alias = PluginMatch::Missing;
                for entry in visible.clone() {
                    let Some(id) = plugin_identity(entry) else {
                        continue;
                    };
                    if entry
                        .name
                        .split_once(':')
                        .is_some_and(|(name, _)| name == plugin)
                    {
                        prefix.record(id);
                    } else if matches!(prefix, PluginMatch::Missing)
                        && entry.authority.kind == SkillSourceKind::Cloud
                        && entry.remote_plugin_id.is_some()
                        && catalog
                            .cloud_plugin_names
                            .get(id)
                            .is_some_and(|name| name == plugin)
                    {
                        alias.record(id);
                    }
                }
                // A later prefix match overrides even an ambiguous display name.
                selected = match prefix {
                    PluginMatch::Missing => alias,
                    _ => prefix,
                };
                if matches!(selected, PluginMatch::Ambiguous) {
                    return Err(FunctionCallError::RespondToModel(
                        "skills.list plugin name is ambiguous".to_string(),
                    ));
                }
            }
            let mut omitted_oversized_entry = false;
            let canonical_skills = visible
                .filter(|entry| match selected {
                    PluginMatch::All => true,
                    PluginMatch::Unique(id) => plugin_identity(entry) == Some(id),
                    PluginMatch::Missing | PluginMatch::Ambiguous => false,
                })
                .filter_map(|entry| {
                    let listed = listed_skill(entry, &qualified);
                    omitted_oversized_entry |= listed.is_none();
                    listed
                })
                .collect::<Vec<_>>();
            let scope = (&kind, &args.plugin, &canonical_skills);
            let (start, previous_byte_budget) = if let Some(cursor) = args.cursor.as_deref() {
                let invalid = || {
                    FunctionCallError::RespondToModel("skills.list cursor is invalid".to_string())
                };
                let (page, budget) = cursor.rsplit_once(':').ok_or_else(invalid)?;
                let start = parse_pagination_cursor(Some(page), &scope, "skills.list")?;
                if start > canonical_skills.len() {
                    return Err(invalid());
                }
                (start, budget.parse::<usize>().map_err(|_| invalid())?)
            } else {
                (0, 0)
            };
            let cursor_fingerprint = value_fingerprint(&scope);
            let cursor_at =
                |offset| format!("{cursor_fingerprint:016x}:{offset}:{response_byte_budget}");
            let mut skills = Vec::with_capacity(canonical_skills.len().saturating_sub(start));
            // The final retained skill needs no cursor, even if later entries are oversized.
            for (index, skill) in canonical_skills.iter().enumerate().skip(start).rev() {
                let next_cursor = (!skills.is_empty()).then(|| cursor_at(index.saturating_add(1)));
                if single_entry_response_is_bounded(skill, response_byte_budget, next_cursor) {
                    skills.push((index, skill));
                } else {
                    omitted_oversized_entry = true;
                }
            }
            skills.reverse();
            let mut provider_warnings = if args.cursor.is_none() && step.tools_enabled {
                bounded_warnings(warnings)
            } else {
                Vec::new()
            };
            let cloud_warnings = catalog.warnings_for(SkillToolAuthoritySelector::Cloud);
            if kind.is_none() {
                // Grouped catalogs append custom providers after Cloud and executor.
                // Their skills and diagnostics are outside the list tool's scope.
                let executor_warnings = catalog.warnings_for(SkillToolAuthoritySelector::Executor);
                provider_warnings.truncate(cloud_warnings.len() + executor_warnings.len());
            }
            // Cloud warnings come first and survive trimming from the back.
            let cloud_warning = !provider_warnings.is_empty() && !cloud_warnings.is_empty();
            let output = |response: &ListResponse| {
                // The output helper marks the whole page external if any Cloud data is present.
                let source = if let Some(source) = &kind {
                    source.clone()
                } else if cloud_warning
                    || response.skills.iter().any(|skill| {
                        matches!(
                            skill.authority,
                            WithHost::Provider(SkillToolAuthority::Cloud)
                        )
                    })
                {
                    SkillSourceKind::Cloud
                } else if response
                    .skills
                    .iter()
                    .any(|skill| matches!(skill.authority, WithHost::Host(_)))
                {
                    SkillSourceKind::Host
                } else {
                    SkillSourceKind::Executor
                };
                skill_json_output(response, source)
            };
            let omission_warning = (omitted_oversized_entry
                && previous_byte_budget != response_byte_budget)
                .then_some(OVERSIZED_ENTRY_WARNING);
            let mut end = MAX_SKILLS_PER_PAGE.min(skills.len());
            loop {
                let mut response = ListResponse {
                    skills: skills[..end]
                        .iter()
                        .map(|(_, skill)| (*skill).clone())
                        .collect(),
                    warnings: provider_warnings
                        .iter()
                        .cloned()
                        .chain(omission_warning.map(str::to_string))
                        .collect(),
                    next_cursor: (end < skills.len())
                        .then(|| cursor_at(skills[end.saturating_sub(1)].0.saturating_add(1))),
                };
                if serialized_len(&response)? <= response_byte_budget {
                    return output(&response);
                }
                if end > 1 {
                    end = end.saturating_sub(1);
                } else if provider_warnings.len() > 1 {
                    provider_warnings.pop();
                } else if !response.warnings.is_empty() {
                    response.skills.clear();
                    // Recording this budget acknowledges the omission warning, even when
                    // the next call resumes at the same canonical skill offset.
                    response.next_cursor = Some(cursor_at(start));
                    if serialized_len(&response)? <= response_byte_budget {
                        return output(&response);
                    }
                    if omission_warning.is_some() && !provider_warnings.is_empty() {
                        response.warnings = provider_warnings;
                        // Report discovery first without acknowledging an unshown omission.
                        // A zero budget leaves the omission pending at this offset.
                        response.next_cursor = Some(format!("{cursor_fingerprint:016x}:{start}:0"));
                        if serialized_len(&response)? <= response_byte_budget {
                            return output(&response);
                        }
                    }
                    // FunctionCallError cannot carry external-context metadata, so do not
                    // expose provider warnings through this path.
                    return Err(FunctionCallError::RespondToModel(
                        "skills.list response budget leaves no room for discovery warnings"
                            .to_string(),
                    ));
                } else {
                    return Err(FunctionCallError::RespondToModel(
                        "skill metadata is too large to list".to_string(),
                    ));
                }
            }
        })
    }
}

enum PluginMatch<'a> {
    All,
    Missing,
    Unique(&'a str),
    Ambiguous,
}

impl<'a> PluginMatch<'a> {
    fn record(&mut self, id: &'a str) {
        match self {
            Self::Missing => *self = Self::Unique(id),
            Self::Unique(previous) if *previous != id => *self = Self::Ambiguous,
            Self::All | Self::Unique(_) | Self::Ambiguous => {}
        }
    }
}

fn plugin_identity(entry: &SkillCatalogEntry) -> Option<&str> {
    entry
        .remote_plugin_id
        .as_deref()
        .or(entry.plugin_id.as_deref())
}

fn single_entry_response_is_bounded(
    skill: &ListedSkill,
    response_byte_budget: usize,
    next_cursor: Option<String>,
) -> bool {
    serialized_len(&ListResponse {
        skills: vec![skill.clone()],
        warnings: Vec::new(),
        next_cursor,
    })
    .is_ok_and(|size| size <= response_byte_budget)
}

pub(crate) fn listed_name(name: &str) -> &str {
    take_bytes_at_char_boundary(name, MAX_SKILL_NAME_BYTES)
}

fn listed_skill(entry: &SkillCatalogEntry, qualified: &HashSet<String>) -> Option<ListedSkill> {
    let locator = qualified
        .contains(&entry.name)
        .then(|| entry.read_locator());
    let (authority, package, resource) = if entry.authority.kind == SkillSourceKind::Host {
        // Native package and resource IDs are paths. Only expose the public read handle.
        let package = locator.as_deref().unwrap_or(&entry.name);
        (WithHost::Host(HostAuthority::Host), package, "SKILL.md")
    } else {
        let authority = SkillToolAuthority::from_authority(&entry.authority)?;
        (
            WithHost::Provider(authority),
            entry.id.0.as_str(),
            entry.main_prompt.as_str(),
        )
    };
    if !is_bounded_handle(&entry.authority.id, MAX_HANDLE_BYTES)
        || !is_bounded_handle(package, MAX_HANDLE_BYTES)
        || !is_bounded_handle(resource, MAX_HANDLE_BYTES)
    {
        return None;
    }

    Some(ListedSkill {
        authority,
        package: package.to_owned(),
        name: listed_name(&entry.name).to_owned(),
        description: truncate_catalog_skill_description(&entry.description).into_owned(),
        main_resource: resource.to_owned(),
    })
}
