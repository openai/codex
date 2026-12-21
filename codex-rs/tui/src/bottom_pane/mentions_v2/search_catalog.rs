use std::collections::HashSet;

use codex_app_server_protocol::SkillMetadata;
use codex_plugin::PluginCapabilitySummary;

use crate::skills_helpers::skill_description;
use crate::skills_helpers::skill_display_name;
use crate::task_mentions::MAX_TASK_TITLE_CHARS;
use crate::task_mentions::TaskMention;
use crate::thread_label::ThreadLabelStyle;

use super::candidate::Candidate;
use super::candidate::MentionType;
use super::candidate::Selection;

pub(crate) fn build_search_catalog(
    skills: Option<&[SkillMetadata]>,
    plugins: Option<&[PluginCapabilitySummary]>,
    tasks: &[TaskMention],
) -> Vec<Candidate> {
    let plugin_ids: HashSet<_> = plugins
        .into_iter()
        .flatten()
        .map(|plugin| plugin.config_name.as_str())
        .collect();
    let mut candidates = Vec::new();
    if let Some(skills) = skills {
        // Keep skills visible when older servers omit plugin ownership.
        candidates.extend(
            skills
                .iter()
                .filter(|skill| {
                    !skill
                        .plugin_id
                        .as_deref()
                        .is_some_and(|plugin_id| plugin_ids.contains(plugin_id))
                })
                .map(skill_candidate),
        );
    }

    if let Some(plugins) = plugins {
        candidates.extend(plugins.iter().map(plugin_candidate));
    }

    candidates.extend(tasks.iter().map(|task| {
        let title = task.title.split_whitespace().collect::<Vec<_>>().join(" ");
        let title: String = title.chars().take(MAX_TASK_TITLE_CHARS).collect();
        // A truncated title can end on a space the composer trims on submission.
        // Cloud titles must also stay inert during skill detection and replay.
        let (prefix, insert_text) = if task.label_style == ThreadLabelStyle::Cloud {
            let title = crate::task_mentions::inert_title(title.trim_end());
            (
                crate::task_mentions::CLOUD_THREAD_PREFIX,
                format!("@{title}"),
            )
        } else {
            ("thread://", format!("@{title}"))
        };
        Candidate {
            display_name: title,
            description: (!task.cwd.is_empty()).then(|| task.cwd.clone()),
            search_terms: Vec::new(),
            mention_type: MentionType::Task,
            label_style: task.label_style,
            selection: Selection::Tool {
                insert_text,
                path: Some(format!("{prefix}{}", task.thread_id)),
            },
        }
    }));

    candidates
}

fn skill_candidate(skill: &SkillMetadata) -> Candidate {
    let display_name = skill_display_name(skill);
    let description = optional_skill_description(skill);
    let skill_name = skill.name.clone();
    let search_terms = if display_name == skill.name {
        vec![skill_name.clone()]
    } else {
        vec![skill_name.clone(), display_name.clone()]
    };
    Candidate {
        display_name,
        description,
        search_terms,
        mention_type: MentionType::Skill,
        label_style: ThreadLabelStyle::Plain,
        selection: Selection::Tool {
            insert_text: format!("${skill_name}"),
            path: Some(skill.path.as_str().to_owned()),
        },
    }
}

fn plugin_candidate(plugin: &PluginCapabilitySummary) -> Candidate {
    let (plugin_name, marketplace_name) = plugin_name_and_marketplace(plugin);
    let mention_name = plugin_mention_name(plugin_name, &plugin.display_name);
    let mut search_terms = vec![plugin_name.to_string(), plugin.config_name.clone()];
    if plugin.display_name != plugin_name {
        search_terms.push(plugin.display_name.clone());
    }
    if !marketplace_name.is_empty() {
        search_terms.push(marketplace_name.to_string());
    }

    Candidate {
        display_name: plugin.display_name.clone(),
        description: plugin_description(plugin),
        search_terms,
        mention_type: MentionType::Plugin,
        label_style: ThreadLabelStyle::Plain,
        selection: Selection::Tool {
            insert_text: format!("@{mention_name}"),
            path: Some(format!("plugin://{}", plugin.config_name)),
        },
    }
}

pub(crate) fn plugin_name_and_marketplace(plugin: &PluginCapabilitySummary) -> (&str, &str) {
    plugin.config_name.split_once('@').unwrap_or_else(|| {
        (
            plugin
                .plugin_namespace
                .as_deref()
                .unwrap_or(&plugin.config_name),
            "",
        )
    })
}

pub(crate) fn plugin_mention_name(plugin_name: &str, display_name: &str) -> String {
    let plugin_segments = split_plugin_name_segments(plugin_name);
    let display_segments = split_display_name_segments(display_name);

    if plugin_segments.len() == display_segments.len()
        && plugin_segments.iter().zip(&display_segments).all(
            |((plugin_segment, _), display_segment)| {
                plugin_segment.eq_ignore_ascii_case(display_segment.as_str())
            },
        )
    {
        let mut result = String::new();
        for ((_, separator), display_segment) in plugin_segments.into_iter().zip(display_segments) {
            result.push_str(display_segment.as_str());
            if let Some(separator) = separator {
                result.push(separator);
            }
        }
        return result;
    }

    // Generated app IDs have no useful words to title-case; use a bounded mention label instead.
    if let Some(app_id) = plugin_name.strip_prefix("app-")
        && app_id.len() == 32
        && app_id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        && (1..=64).contains(&display_name.len())
        && display_name
            .bytes()
            .all(crate::mention_codec::is_mention_name_char)
        && !crate::mention_codec::is_common_env_var(display_name)
    {
        return display_name.to_owned();
    }

    title_case_plugin_name(plugin_name)
}

fn split_plugin_name_segments(plugin_name: &str) -> Vec<(String, Option<char>)> {
    let mut segments = Vec::new();
    let mut current = String::new();

    for ch in plugin_name.chars() {
        if matches!(ch, '-' | '_') {
            if !current.is_empty() {
                segments.push((std::mem::take(&mut current), Some(ch)));
            }
        } else {
            current.push(ch);
        }
    }

    if !current.is_empty() {
        segments.push((current, None));
    }

    segments
}

fn split_display_name_segments(display_name: &str) -> Vec<String> {
    display_name
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|segment| !segment.is_empty())
        .map(ToString::to_string)
        .collect()
}

fn title_case_plugin_name(plugin_name: &str) -> String {
    let mut result = String::with_capacity(plugin_name.len());
    let mut capitalize_next = true;

    for ch in plugin_name.chars() {
        if matches!(ch, '-' | '_') {
            capitalize_next = true;
            result.push(ch);
            continue;
        }

        if capitalize_next && ch.is_ascii_alphabetic() {
            result.push(ch.to_ascii_uppercase());
            capitalize_next = false;
        } else {
            result.push(ch);
            capitalize_next = false;
        }
    }

    result
}

fn plugin_description(plugin: &PluginCapabilitySummary) -> Option<String> {
    let capability_labels = plugin_capability_labels(plugin);
    plugin.description.clone().or_else(|| {
        Some(if capability_labels.is_empty() {
            "Plugin".to_string()
        } else {
            format!("Plugin - {}", capability_labels.join(" - "))
        })
    })
}

fn plugin_capability_labels(plugin: &PluginCapabilitySummary) -> Vec<String> {
    let mut labels = Vec::new();
    if plugin.has_skills {
        labels.push("skills".to_string());
    }
    if !plugin.mcp_server_names.is_empty() {
        let mcp_server_count = plugin.mcp_server_names.len();
        labels.push(if mcp_server_count == 1 {
            "1 MCP server".to_string()
        } else {
            format!("{mcp_server_count} MCP servers")
        });
    }
    if !plugin.app_connector_ids.is_empty() {
        let app_count = plugin.app_connector_ids.len();
        labels.push(if app_count == 1 {
            "1 app".to_string()
        } else {
            format!("{app_count} apps")
        });
    }
    labels
}

fn optional_skill_description(skill: &SkillMetadata) -> Option<String> {
    let description = skill_description(skill).trim();
    (!description.is_empty()).then(|| description.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn cloud_task_mention_matches_the_original_title_and_inserts_safe_text() {
        let tasks =
            [ThreadLabelStyle::Plain, ThreadLabelStyle::Cloud].map(|label_style| TaskMention {
                thread_id: format!("{label_style:?}"),
                title: "Budget$50".into(),
                label_style,
                cwd: String::new(),
            });
        let candidates = build_search_catalog(/*skills*/ None, /*plugins*/ None, &tasks);
        let mut popup = super::super::MentionV2Popup::new(candidates, "Budget");
        popup.move_down();
        popup.set_query("Budget$50");
        assert_eq!(
            popup.selected(),
            Some(Selection::Tool {
                insert_text: "@Budget＄50".into(),
                path: Some("thread://cloud/Cloud".into())
            })
        );
    }

    #[test]
    fn plugin_mention_name_uses_display_segments_when_they_match_plugin_name() {
        assert_eq!(
            plugin_mention_name("mcp-search", "MCP Search"),
            "MCP-Search"
        );
        assert_eq!(
            plugin_mention_name("google_calendar", "Google Calendar"),
            "Google_Calendar"
        );
        assert_eq!(
            plugin_mention_name(
                "app-6a6b12e06c5c8191ac5d5252fa5f92c8",
                "app_6a6b12e06c5c8191ac5d5252fa5f92c8"
            ),
            "app-6a6b12e06c5c8191ac5d5252fa5f92c8"
        );
    }

    #[test]
    fn generated_app_mentions_use_bounded_display_names() {
        let plugin_name = "app-6a6b12e06c5c8191ac5d5252fa5f92c8";
        for display_name in ["Postman", "foo-bar_baz", &"a".repeat(64)] {
            assert_eq!(plugin_mention_name(plugin_name, display_name), display_name);
        }
        for display_name in [
            "",
            "Foo Bar",
            "Café",
            "PATH",
            "XDG_CONFIG_HOME",
            &"a".repeat(65),
        ] {
            assert_eq!(
                plugin_mention_name(plugin_name, display_name),
                "App-6a6b12e06c5c8191ac5d5252fa5f92c8"
            );
        }
    }

    #[test]
    fn plugin_mention_name_falls_back_to_title_cased_plugin_name() {
        assert_eq!(plugin_mention_name("sample", "Sample Plugin"), "Sample");
        assert_eq!(
            plugin_mention_name("browser-use", "Browser Use"),
            "Browser-Use"
        );
        for (plugin_name, expected) in [
            ("1vault", "1vault"),
            ("app-short", "App-Short"),
            (
                "app-6a6b12e06c5c8191ac5d5252fa5f92cg",
                "App-6a6b12e06c5c8191ac5d5252fa5f92cg",
            ),
            (
                "app-6A6B12E06C5C8191AC5D5252FA5F92C8",
                "App-6A6B12E06C5C8191AC5D5252FA5F92C8",
            ),
        ] {
            assert_eq!(plugin_mention_name(plugin_name, "Vault"), expected);
        }
    }
}
