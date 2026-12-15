//! Fits whole entry names and read locations before allocating space for descriptions and child names.

use super::ENTRY_TOKENS;
use super::Entry;
use super::SkillCatalogLayout;
use crate::catalog_prompt::grouped_usage_instructions;
use crate::render::SkillMetadataBudget;
use crate::render::SkillRenderReport;
use codex_protocol::protocol::SKILLS_INSTRUCTIONS_CLOSE_TAG;
use codex_protocol::protocol::SKILLS_INSTRUCTIONS_OPEN_TAG;
use codex_utils_string::approx_bytes_for_tokens;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ops::Range;

const NAME_AND_DESCRIPTION_TOKENS: usize = 64;
const ROOTS_HEADING: &str = "\n### Skill roots\n";
const ENTRIES_HEADING: &str = "\n### Available plugins and skills\n";
const ELLIPSIS: &str = "...";

/// Count exact bytes in token mode so partial tokens can be shared across rows.
/// The tags are ASCII and are paid once per fragment in either budget unit.
pub(super) fn body_budget(budget: SkillMetadataBudget) -> (usize, fn(&str) -> usize) {
    let tags = SKILLS_INSTRUCTIONS_OPEN_TAG.len() + SKILLS_INSTRUCTIONS_CLOSE_TAG.len();
    match budget {
        SkillMetadataBudget::Tokens(tokens) => (
            approx_bytes_for_tokens(tokens).saturating_sub(tags),
            str::len,
        ),
        SkillMetadataBudget::Characters(chars) => {
            (chars.saturating_sub(tags), |s| s.chars().count())
        }
    }
}

#[derive(Default)]
pub(super) struct Listing<'a> {
    pub body: Option<String>,
    pub report: SkillRenderReport,
    pub shown: BTreeMap<&'a str, Range<usize>>,
    pub plugin_rows: usize,
    pub printed_names: usize,
    pub ceiling: usize,
}

pub(super) fn render(
    entries: &[Entry],
    layout: SkillCatalogLayout,
    budget: SkillMetadataBudget,
    include_usage: bool,
) -> Listing<'_> {
    let total_count = entries
        .iter()
        .map(|entry| (entry.children().len() + entry.omitted_children).max(1))
        .sum();
    let empty = || Listing {
        report: SkillRenderReport {
            total_count,
            omitted_count: total_count,
            ..Default::default()
        },
        ceiling: ENTRY_TOKENS,
        ..Default::default()
    };
    let mut header = String::from(concat!(
        "\n## Skills\n",
        "Skills provide instructions in SKILL.md. Plugins group related skills.\n",
        "To discover and read skills, use the listed filesystem paths or `skills.list` and `skills.read`.\n",
    ));
    let (capacity, size) = body_budget(budget);
    let footer = if include_usage {
        format!(
            "\n### How to use skills\n{}\n",
            grouped_usage_instructions()
        )
    } else {
        String::new()
    };
    let mut cost = size(&header) + size(ENTRIES_HEADING) + size(&footer);
    let mut rows = Vec::new();
    let mut ceiling = ENTRY_TOKENS;
    let mut roots = BTreeMap::new();
    for entry in entries {
        let row = Row::new(entry);
        if row.minimum.len() > approx_bytes_for_tokens(ENTRY_TOKENS) {
            // No allocation can represent this entry intact. It must not hide later entries.
            continue;
        }
        let mut extra_roots = entry
            .roots
            .iter()
            .filter(|(alias, _)| !roots.contains_key(*alias))
            .map(|(name, path)| size(&format!("- `{name}` = `{path}`\n")))
            .sum::<usize>();
        if roots.is_empty() && extra_roots > 0 {
            extra_roots += size(ROOTS_HEADING);
        }
        let minimum = size(&row.minimum) + extra_roots;
        if cost.saturating_add(minimum) > capacity {
            // Even minimum rows overflow: retain just the names, locations and counts of the prefix.
            ceiling = 0;
            break;
        }
        cost += minimum;
        roots.extend(entry.roots.iter());
        rows.push(row);
    }
    if rows.is_empty() {
        return empty();
    }
    if !roots.is_empty() {
        header.push_str(ROOTS_HEADING);
    }
    for (name, path) in roots {
        header.push_str(&format!("- `{name}` = `{path}`\n"));
    }
    header.push_str(ENTRIES_HEADING);
    let block = |ceiling| {
        let mut body = header.clone();
        let mut listing = Listing { ceiling, ..empty() };
        for row in &rows {
            let start = body.len();
            listing.printed_names += row.write(&mut body, layout, ceiling, &mut listing.report);
            listing.plugin_rows += usize::from(!row.children.is_empty());
            listing
                .shown
                .insert(row.entry.id.as_str(), start..body.len());
        }
        body.push_str(&footer);
        listing.report.omitted_count = total_count - listing.report.included_count;
        listing.body = Some(body);
        listing
    };
    // All minimum rows and their roots have already been reserved.
    fit(ceiling, block, |listing| {
        listing
            .body
            .as_deref()
            .is_some_and(|body| size(body) <= capacity)
    })
    .unwrap_or_else(empty)
}

/// Use the same common cap for a full listing or a single addition. At zero,
/// the name, locations and child count must still fit intact.
pub(super) fn fit<T>(
    cap: usize,
    render: impl Fn(usize) -> T,
    fits: impl Fn(&T) -> bool,
) -> Option<T> {
    let full = render(cap);
    if fits(&full) {
        return Some(full);
    }
    let mut low = 0;
    let mut high = cap.checked_sub(1)?;
    let mut best = render(low);
    if !fits(&best) {
        return None;
    }
    while low < high {
        let mid = (low + high).div_ceil(2);
        let candidate = render(mid);
        if fits(&candidate) {
            low = mid;
            best = candidate;
        } else {
            high = mid - 1;
        }
    }
    Some(best)
}

pub(super) struct Row<'a> {
    entry: &'a Entry,
    children: BTreeSet<&'a str>,
    minimum: String,
    description_chars: usize,
    // Includes the leading " | " and the separators between names.
    names_bytes: usize,
}

impl<'a> Row<'a> {
    pub(super) fn new(entry: &'a Entry) -> Self {
        Self::from_membership(
            entry,
            entry.children(),
            entry.routes.keys().map(String::as_str),
            entry.omitted_children,
        )
    }

    pub(super) fn from_membership(
        entry: &'a Entry,
        children: BTreeSet<&'a str>,
        routes: impl Iterator<Item = &'a str>,
        omitted_children: usize,
    ) -> Self {
        let routes = routes
            .filter(|route| super::show_route(route, entry.ambiguous_name))
            .collect::<Vec<_>>()
            .join(", ");
        let locations = if routes.is_empty() {
            String::new()
        } else {
            format!(" [{routes}]")
        };
        let label = super::plugin_label(children.len() + omitted_children);
        Self {
            entry,
            minimum: format!("- {}{locations}{label}\n", entry.name),
            description_chars: entry.description.chars().count(),
            names_bytes: children.iter().map(|name| name.len() + 2).sum::<usize>() + 1,
            children,
        }
    }

    pub(super) fn line(&self, layout: SkillCatalogLayout, ceiling: usize) -> String {
        let mut line = String::new();
        self.write(
            &mut line,
            layout,
            ceiling,
            &mut SkillRenderReport::default(),
        );
        line
    }

    fn write(
        &self,
        body: &mut String,
        layout: SkillCatalogLayout,
        ceiling: usize,
        report: &mut SkillRenderReport,
    ) -> usize {
        let mut printed_names = 0;
        let start = body.len();
        body.push_str(self.minimum.trim_end_matches('\n'));
        let remaining = approx_bytes_for_tokens(ceiling).saturating_sub(self.minimum.len());
        let show_children =
            layout == SkillCatalogLayout::DescriptionsAndNames && !self.children.is_empty();
        let desc = &self.entry.description;
        let allowed = if show_children {
            let cap = approx_bytes_for_tokens(NAME_AND_DESCRIPTION_TOKENS);
            desc.floor_char_boundary(
                desc.len()
                    .min(cap.saturating_sub(self.entry.name.len() + 3)),
            )
        } else {
            desc.len()
        };
        let space = allowed.min(remaining.saturating_sub(3));
        let clipped = space < desc.len();
        let end = if clipped {
            desc.floor_char_boundary(space.saturating_sub(ELLIPSIS.len()))
        } else {
            desc.len()
        };
        if end > 0 {
            body.push_str(" - ");
            body.push_str(&desc[..end]);
            if clipped {
                body.push_str(ELLIPSIS);
            }
        }
        if end < desc.len() {
            report.truncated_description_count += 1;
            report.truncated_description_chars +=
                self.description_chars - desc[..end].chars().count();
        }
        report.included_count += self.children.len().max(1);
        if show_children && space == allowed {
            let mut room = approx_bytes_for_tokens(ceiling).saturating_sub(body.len() - start + 1);
            let list_all = self.names_bytes <= room;
            let mut suffix = String::new();
            for (idx, name) in self.children.iter().enumerate() {
                let separator = if idx == 0 { " | " } else { ", " };
                let more = if list_all {
                    String::new()
                } else {
                    let left = self.children.len() - idx - 1;
                    format!(" (+{left} more)")
                };
                let cost = separator.len() + name.len();
                if cost + more.len() > room {
                    break;
                }
                body.push_str(separator);
                body.push_str(name);
                room -= cost;
                suffix = more;
                printed_names += 1;
            }
            body.push_str(&suffix);
        }
        body.push('\n');
        printed_names
    }
}
