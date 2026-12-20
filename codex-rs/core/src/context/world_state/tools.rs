//! Bounded deferred namespace summaries that reserve names before descriptions.
//! Names-only snapshots distinguish omitted names from names shown without descriptions.

use self::budget::DESCRIPTION_TRUNCATION_SUFFIX;
use self::budget::render_compact_rows;
use self::budget::truncate_namespace_rows;
use super::PreviousSectionState;
use super::SectionTransition;
use super::WorldStateContextFragment;
use super::WorldStateSection;
use super::WorldStateUpdate;
use crate::context::ContextualUserFragment;
use codex_extension_api::ExtensionMetrics;
use codex_extension_api::RenderedWorldStateFragment;
use codex_otel::THREAD_TOOLS_FRAGMENT_BYTES_METRIC;
use codex_otel::THREAD_TOOLS_METRIC_BUCKETS;
use codex_otel::THREAD_TOOLS_NAMESPACES_TOTAL_METRIC;
use codex_protocol::models::ContentItemKind;
use codex_protocol::models::ContentItemMetadata;
use codex_protocol::models::ContentItemNamespace;
use codex_protocol::models::input_text;
use codex_protocol::protocol::TOOLS_CLOSE_TAG;
use codex_protocol::protocol::TOOLS_OPEN_TAG;
use std::collections::BTreeMap;
use std::sync::Arc;

#[path = "tools_budget.rs"]
mod budget;

const MAX_RENDERED_FRAGMENT_BYTES: usize = 4 * 1024;
const MAX_NAMES_ONLY_FRAGMENT_BYTES: usize = 1024;
const MAX_NAMESPACE_DESCRIPTION_CHARS: usize = 250;
const OMITTED_LINE_RESERVE_BYTES: usize = 64;
const NO_NAMESPACES_REMAIN: &str = "No deferred tool namespaces remain.\n";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum NamespaceFormat {
    WithDescriptions,
    NamesOnly,
}

impl NamespaceFormat {
    fn max_bytes(self) -> usize {
        match self {
            Self::WithDescriptions => MAX_RENDERED_FRAGMENT_BYTES,
            Self::NamesOnly => MAX_NAMES_ONLY_FRAGMENT_BYTES,
        }
    }
}

// Older clients read the checkpoint as a string map and can show its values
// in removal notices. Use readable markers with a leading space, which cannot
// occur in a normalized description. Visibility and the last budget tried
// are independent: omitting a description update cannot unlist a name.
const LISTED_NAMES_ONLY: &str = " (listed by name)";
const OMITTED_NAMES_ONLY: &str = " (omitted from the names-only hint)";
const LISTED_ON_RESTORE: &str = " (listed earlier, description omitted)";
const OMITTED_ON_RESTORE: &str = " (omitted from the expanded hint)";

fn was_omitted(description: &str) -> bool {
    matches!(description, OMITTED_NAMES_ONLY | OMITTED_ON_RESTORE)
}

fn is_hint_marker(value: &str) -> bool {
    was_omitted(value) || matches!(value, LISTED_NAMES_ONLY | LISTED_ON_RESTORE)
}

fn already_shown(old: &str, description: &str) -> bool {
    old == description
        || (description.is_empty() && matches!(old, LISTED_NAMES_ONLY | LISTED_ON_RESTORE))
}

fn omitted_checkpoint(format: NamespaceFormat, old: Option<&String>) -> &'static str {
    match format {
        NamespaceFormat::NamesOnly => OMITTED_NAMES_ONLY,
        NamespaceFormat::WithDescriptions if old.is_some_and(|value| !was_omitted(value)) => {
            LISTED_ON_RESTORE
        }
        NamespaceFormat::WithDescriptions => OMITTED_ON_RESTORE,
    }
}

/// Deferred tool namespaces visible to the model for one sampling step.
pub(crate) struct ToolsState {
    deferred_namespaces: BTreeMap<String, String>,
    format: NamespaceFormat,
    metrics: Arc<dyn ExtensionMetrics>,
}

struct FragmentSize {
    namespaces: usize,
    bytes: usize,
}

struct RenderedNamespaces {
    body: String,
    before: FragmentSize,
    after: FragmentSize,
}

impl RenderedNamespaces {
    fn new(body: String, before: FragmentSize, kept: usize) -> Self {
        let after = FragmentSize {
            namespaces: kept,
            bytes: TOOLS_OPEN_TAG.len() + body.len() + TOOLS_CLOSE_TAG.len(),
        };
        Self {
            body,
            before,
            after,
        }
    }
}

impl ToolsState {
    pub(crate) fn new(
        deferred_namespaces: impl IntoIterator<Item = (String, String)>,
        format: NamespaceFormat,
        metrics: Arc<dyn ExtensionMetrics>,
    ) -> Self {
        Self {
            deferred_namespaces: deferred_namespaces
                .into_iter()
                .map(|(namespace, description)| {
                    if format == NamespaceFormat::NamesOnly {
                        return (namespace, String::new());
                    }
                    let mut characters = description
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .trim()
                        .chars();
                    let mut description = characters
                        .by_ref()
                        .take(MAX_NAMESPACE_DESCRIPTION_CHARS)
                        .collect::<String>();
                    if characters.next().is_some() {
                        let prefix_bytes = description
                            .char_indices()
                            .nth(
                                MAX_NAMESPACE_DESCRIPTION_CHARS
                                    - DESCRIPTION_TRUNCATION_SUFFIX.len(),
                            )
                            .map_or(description.len(), |(index, _)| index);
                        description.truncate(prefix_bytes);
                        description.push_str(DESCRIPTION_TRUNCATION_SUFFIX);
                    }
                    (namespace, description)
                })
                .collect(),
            format,
            metrics,
        }
    }
}

impl WorldStateSection for ToolsState {
    const ID: &'static str = "tools";
    // Object-valued entries let RFC 7386 patches add and remove namespaces individually.
    type Snapshot = BTreeMap<String, String>;

    fn can_defer(&self) -> bool {
        false
    }

    fn should_persist(&self) -> bool {
        !self.deferred_namespaces.is_empty()
    }

    fn render_diff(
        &self,
        previous: PreviousSectionState<'_, Self::Snapshot>,
    ) -> SectionTransition<Self::Snapshot> {
        let prior = match previous {
            PreviousSectionState::Known(namespaces) => Some(namespaces),
            PreviousSectionState::Absent | PreviousSectionState::Unknown => None,
        };
        // Retry omitted names when the catalog changes or the budget grows.
        // A steady catalog must not append the same omission notice every turn.
        if let Some(previous) = prior
            && previous.len() == self.deferred_namespaces.len()
            && previous.iter().all(|(name, old)| {
                self.deferred_namespaces
                    .get(name)
                    .is_some_and(|description| {
                        self.format == NamespaceFormat::NamesOnly
                            || already_shown(old, description)
                            || matches!(old.as_str(), LISTED_ON_RESTORE | OMITTED_ON_RESTORE)
                    })
            })
        {
            return (Some(previous.clone()), Vec::new());
        }
        let mut current = self.deferred_namespaces.clone();
        let rendered = match prior {
            None if current.is_empty() => return (Some(current), Vec::new()),
            None => render_namespace_groups(
                &[("Deferred tool namespaces", &self.deferred_namespaces)],
                &mut current,
                prior,
                self.format,
            ),
            Some(previous) => {
                // Earlier descriptions are still visible in this window.
                if self.format == NamespaceFormat::NamesOnly {
                    for (name, description) in &mut current {
                        if let Some(old) = previous.get(name)
                            && !was_omitted(old)
                        {
                            description.clone_from(old);
                        }
                    }
                }
                let added = current
                    .iter()
                    .filter(|(namespace, description)| {
                        !previous
                            .get(*namespace)
                            .is_some_and(|old| already_shown(old, description))
                    })
                    .map(|(namespace, description)| (namespace.clone(), description.clone()))
                    .collect::<BTreeMap<_, _>>();
                let removed = previous
                    .iter()
                    .filter(|(namespace, _)| !current.contains_key(*namespace))
                    .map(|(namespace, description)| {
                        let description = if self.format == NamespaceFormat::NamesOnly
                            || is_hint_marker(description)
                        {
                            String::new()
                        } else {
                            description.clone()
                        };
                        (namespace.clone(), description)
                    })
                    .collect::<BTreeMap<_, _>>();
                let mut groups = [
                    ("Added deferred tool namespaces", &added),
                    ("Removed deferred tool namespaces", &removed),
                ];
                // Preserve the ordinary default order for histories that have
                // never used the smaller hint. Tracked updates put removals first.
                let tracked = (self.format == NamespaceFormat::NamesOnly
                    || previous.values().any(|old| is_hint_marker(old)))
                .then_some(previous);
                if tracked.is_some() {
                    groups.reverse();
                }
                render_namespace_groups(&groups, &mut current, tracked, self.format)
            }
        };
        if self.format == NamespaceFormat::NamesOnly {
            for value in current.values_mut().filter(|value| value.is_empty()) {
                LISTED_NAMES_ONLY.clone_into(value);
            }
        }
        record_fragment_metrics(self.metrics.as_ref(), previous, &rendered);
        (
            Some(current),
            vec![WorldStateUpdate::fragment(
                WorldStateContextFragment {
                    fragment: RenderedWorldStateFragment::new(
                        "developer",
                        (TOOLS_OPEN_TAG, TOOLS_CLOSE_TAG),
                        input_text(rendered.body),
                    ),
                    content_kind: ContentItemKind("tools.deferred_namespaces".to_string()),
                }
                .with_metadata(ContentItemMetadata::tool(Some(
                    ContentItemNamespace::ToolSearch,
                ))),
            )],
        )
    }
}

fn render_namespace_groups(
    groups: &[(&'static str, &BTreeMap<String, String>)],
    current: &mut BTreeMap<String, String>,
    tracked: Option<&BTreeMap<String, String>>,
    format: NamespaceFormat,
) -> RenderedNamespaces {
    let empty_state = current.is_empty().then_some(NO_NAMESPACES_REMAIN);
    let framing =
        TOOLS_OPEN_TAG.len() + TOOLS_CLOSE_TAG.len() + 1 + empty_state.map_or(0, str::len);
    let mut fixed_bytes = framing;
    let mut omission_reserve_bytes = 0;
    let mut namespaces_total = 0;
    let mut name_bytes = 0;
    let mut description_bytes = 0;
    for (label, namespaces) in groups {
        if namespaces.is_empty() {
            continue;
        }
        fixed_bytes += label.len() + ":\n".len();
        omission_reserve_bytes += OMITTED_LINE_RESERVE_BYTES;
        namespaces_total += namespaces.len();
        for (name, description) in *namespaces {
            name_bytes += "- ".len() + name.len() + "\n".len();
            if !description.is_empty() {
                description_bytes += ": ".len() + description.len();
            }
        }
    }
    let before = FragmentSize {
        namespaces: namespaces_total,
        bytes: fixed_bytes + name_bytes + description_bytes,
    };
    let mut entry_budget = format.max_bytes().saturating_sub(fixed_bytes);
    // Try shorter headings first. If all names now fit, spend the remaining
    // space on descriptions during rollback.
    let compact;
    let (groups, entries) = if name_bytes > entry_budget
        && let Some(previous) = tracked
        && let [(_, removed), (_, added)] = groups
        && (format == NamespaceFormat::NamesOnly || !removed.is_empty())
    {
        compact = [("Removed", *removed), ("Added", *added)];
        let headings = compact
            .iter()
            .filter(|(_, names)| !names.is_empty())
            .map(|(label, _)| label.len() + ":\n".len())
            .sum::<usize>();
        entry_budget = format.max_bytes().saturating_sub(framing + headings);
        if name_bytes > entry_budget {
            return render_compact_changes(
                previous,
                added.keys().collect(),
                current,
                format,
                before,
            );
        }
        (
            &compact[..],
            render_compact_rows(&compact, entry_budget - name_bytes),
        )
    } else {
        (
            groups,
            truncate_namespace_rows(groups, entry_budget, omission_reserve_bytes),
        )
    };

    let mut entries = entries.into_iter();
    let mut rendered = "\n".to_string();
    let mut kept = 0;

    for (label, namespaces) in groups {
        if namespaces.is_empty() {
            continue;
        }
        rendered.push_str(label);
        rendered.push_str(":\n");
        let mut omitted = 0usize;
        for (namespace, entry) in namespaces.keys().zip(entries.by_ref()) {
            if let Some(entry) = entry {
                rendered.push_str(&entry);
            } else {
                omitted += 1;
                if (format == NamespaceFormat::NamesOnly || tracked.is_some())
                    && let Some(checkpoint) = current.get_mut(namespace)
                {
                    let old = tracked.and_then(|names| names.get(namespace));
                    omitted_checkpoint(format, old).clone_into(checkpoint);
                }
            }
        }
        kept += namespaces.len() - omitted;
        if omitted > 0 {
            rendered.push_str("... ");
            rendered.push_str(&omitted.to_string());
            rendered.push_str(" additional namespaces omitted.\n");
        }
    }
    if let Some(empty_state) = empty_state {
        rendered.push_str(empty_state);
    }
    RenderedNamespaces::new(rendered, before, kept)
}

fn render_compact_changes(
    previous: &BTreeMap<String, String>,
    added: Vec<&String>,
    current: &mut BTreeMap<String, String>,
    format: NamespaceFormat,
    before: FragmentSize,
) -> RenderedNamespaces {
    // Search can expose even an omitted namespace. Report its removal too,
    // but give names previously shown in the hint first claim on space.
    let mut removed = previous
        .keys()
        .filter(|name| !current.contains_key(*name))
        .collect::<Vec<_>>();
    removed.sort_by_key(|name| was_omitted(&previous[*name]));

    let footer = if current.is_empty() {
        NO_NAMESPACES_REMAIN
    } else {
        ""
    };
    let mut body = "\n".to_string();
    let framing = TOOLS_OPEN_TAG.len() + TOOLS_CLOSE_TAG.len() + footer.len();
    let max_bytes = format.max_bytes();
    let row_bytes = |name: &str| "- ".len() + name.len() + "\n".len();
    // Removal rows take priority over either count. Once a name leaves
    // the checkpoint we cannot report its disconnection on a later turn.
    let mut kept = 0;
    for (verb, names) in [("Removed", removed), ("Added", added)] {
        if names.is_empty() {
            continue;
        }
        let heading = format!("{verb}:\n");
        let notice = |count| format!("{count} more {}\n", verb.to_ascii_lowercase());
        let available = max_bytes - framing - body.len();
        let mut remaining = available.saturating_sub(heading.len());
        if verb == "Added" && names.iter().map(|name| row_bytes(name)).sum::<usize>() > remaining {
            remaining = remaining.saturating_sub(notice(names.len()).len());
        }
        let mut first = true;
        let mut omitted = 0;
        for name in names {
            let bytes = row_bytes(name);
            if bytes <= remaining {
                if first {
                    body.push_str(&heading);
                    first = false;
                }
                body.push_str("- ");
                body.push_str(name);
                body.push('\n');
                remaining -= bytes;
                kept += 1;
            } else {
                omitted += 1;
                if let Some(checkpoint) = current.get_mut(name) {
                    omitted_checkpoint(format, previous.get(name)).clone_into(checkpoint);
                }
            }
        }
        if omitted > 0 {
            let notice = notice(omitted);
            if framing + body.len() + notice.len() <= max_bytes {
                body.push_str(&notice);
            }
        }
    }
    body.push_str(footer);
    RenderedNamespaces::new(body, before, kept)
}

// Measures the rendered namespace block before/after the byte cap, after description normalization.
fn record_fragment_metrics(
    metrics: &dyn ExtensionMetrics,
    previous: PreviousSectionState<'_, BTreeMap<String, String>>,
    rendered: &RenderedNamespaces,
) {
    let kind = match previous {
        PreviousSectionState::Absent | PreviousSectionState::Unknown => "snapshot",
        PreviousSectionState::Known(_) => "delta",
    };
    for (stage, size) in [("before", &rendered.before), ("after", &rendered.after)] {
        let tags = [("stage", stage), ("kind", kind)];
        metrics.histogram_with_boundaries(
            THREAD_TOOLS_NAMESPACES_TOTAL_METRIC,
            i64::try_from(size.namespaces).unwrap_or(i64::MAX),
            THREAD_TOOLS_METRIC_BUCKETS.as_slice(),
            &tags,
        );
        metrics.histogram_with_boundaries(
            THREAD_TOOLS_FRAGMENT_BYTES_METRIC,
            i64::try_from(size.bytes).unwrap_or(i64::MAX),
            THREAD_TOOLS_METRIC_BUCKETS.as_slice(),
            &tags,
        );
    }
}

#[cfg(test)]
#[path = "tools_tests.rs"]
mod tests;
