use std::collections::HashSet;

use codex_protocol::user_input::UserInput;
use codex_skills::extract_tool_mentions;

use crate::catalog::SkillAuthority;
use crate::catalog::SkillCatalog;
use crate::catalog::SkillCatalogEntry;
use crate::catalog::SkillPackageId;
use crate::catalog::SkillSourceLocation;

const SKILL_PATH_PREFIX: &str = "skill://";

#[tracing::instrument(
    level = "trace",
    skip_all,
    fields(
        input_count = inputs.len(),
        catalog_entry_count = catalog.entries.len()
    )
)]
pub(crate) fn collect_explicit_skill_mentions(
    inputs: &[UserInput],
    catalog: &SkillCatalog,
) -> Vec<(SkillCatalogEntry, SkillSourceLocation)> {
    let mut choices = Vec::new();
    let mut blocked_plain_names = HashSet::new();

    for input in inputs {
        match input {
            UserInput::Skill { name, path } => {
                blocked_plain_names.insert(name.clone());
                select_by_path(catalog, &path.to_string_lossy(), &mut choices);
            }
            UserInput::Mention { name, path } if path_is_skill(path) => {
                blocked_plain_names.insert(name.clone());
                select_by_path(catalog, path, &mut choices);
            }
            UserInput::Text { .. }
            | UserInput::Image { .. }
            | UserInput::LocalImage { .. }
            | UserInput::Audio { .. }
            | UserInput::LocalAudio { .. } => {}
            UserInput::Mention { .. } => {}
            _ => {}
        }
    }

    for input in inputs {
        let UserInput::Text { text, .. } = input else {
            continue;
        };

        let mentions = extract_tool_mentions(text);
        for path in mentions.paths() {
            if path_is_skill(path) {
                select_by_path(catalog, path, &mut choices);
            }
        }
        for name in mentions.plain_names() {
            if blocked_plain_names.contains(name) {
                continue;
            }
            if let Some(entry) = catalog
                .entries
                .iter()
                .find(|entry| entry.enabled && entry.name == name)
            {
                choices.push((entry, None));
            }
        }
    }

    // Only use a skill's default if no mention chose a specific copy, regardless of order.
    let mut chosen_skills: HashSet<_> = choices
        .iter()
        .filter(|(_, source)| source.is_some())
        .map(|(entry, _)| (&entry.authority, &entry.id))
        .collect();
    let mut seen = HashSet::new();
    let mut selected = Vec::new();
    for (entry, source) in choices {
        if source.is_none() && !chosen_skills.insert((&entry.authority, &entry.id)) {
            continue;
        }
        let source = source.unwrap_or_else(|| entry.primary_source());
        if seen.insert(SkillCatalogEntryKey::from(&source)) {
            selected.push((entry.clone(), source));
        }
    }
    selected
}

fn select_by_path<'a>(
    catalog: &'a SkillCatalog,
    path: &str,
    choices: &mut Vec<(&'a SkillCatalogEntry, Option<SkillSourceLocation>)>,
) {
    let normalized_path = normalize_skill_path(path);
    let mut matches = catalog
        .entries
        .iter()
        .filter(|entry| entry.enabled)
        .flat_map(|entry| {
            entry
                .source_locations()
                .filter(move |source| {
                    source.enabled
                        && [
                            Some(source.main_prompt.as_str()),
                            Some(source.package.0.as_str()),
                            source.display_path.as_deref(),
                        ]
                        .into_iter()
                        .flatten()
                        .any(|path| normalize_skill_path(path) == normalized_path)
                })
                .map(move |source| (entry, source))
        })
        .peekable();
    let Some((entry, source)) = matches.next() else {
        return;
    };
    if matches.peek().is_none() {
        choices.push((entry, Some(source)));
    } else {
        choices.push((entry, None));
        choices.extend(matches.map(|(entry, _)| (entry, None)));
    }
}

fn path_is_skill(path: &str) -> bool {
    path.starts_with(SKILL_PATH_PREFIX)
        || path
            .rsplit(['/', '\\'])
            .next()
            .is_some_and(|file_name| file_name.eq_ignore_ascii_case("SKILL.md"))
}

fn normalize_skill_path(path: &str) -> &str {
    path.strip_prefix(SKILL_PATH_PREFIX).unwrap_or(path)
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct SkillCatalogEntryKey {
    authority: SkillAuthority,
    package: SkillPackageId,
    environment_id: Option<String>,
}

impl From<&SkillSourceLocation> for SkillCatalogEntryKey {
    fn from(source: &SkillSourceLocation) -> Self {
        Self {
            authority: source.authority.clone(),
            package: source.package.clone(),
            environment_id: source.main_prompt.environment_id().map(str::to_owned),
        }
    }
}
