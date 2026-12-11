use crate::catalog::SkillSourceKind;

pub(crate) const HOST_READ_INSTRUCTIONS: &str = "For `name` or `plugin:name`, read `SKILL.md` with `skills.read` using the listed name as `package`.";

pub(crate) const COMPACT_HOST_PATHS: &str = "For `name [r0]` or `plugin:name [r0]`, read `r0/name/SKILL.md`. For `file` entries, use the listed path. Expand each root alias using the skill roots table.";

const RESOURCE_ALIAS_INSTRUCTIONS: &str = "- Root aliases: Pass short package locators directly to `skills.read`; it resolves their matching alias from `### Skill roots`.";

/// Grouped listings explain discovery beside the rows, before these shared reading rules.
#[cfg(test)]
pub(crate) fn grouped_usage_instructions() -> String {
    source_usage_instructions("description", "")
}

fn source_usage_instructions(trigger: &str, direct_read: &str) -> String {
    format!(
        r###"- Trigger rules: If the user names a skill (with `$SkillName` or plain text) OR the task clearly matches a skill's {trigger} shown above, you must use that skill for that turn. Multiple mentions mean use them all. Do not carry skills across turns unless re-mentioned.
- Missing/blocked: If a named skill isn't in the list or its source can't be read, say so briefly and continue with the best fallback.
- How to use a skill (progressive disclosure):
  1) After deciding to use a skill, the main agent must read its `SKILL.md` completely before taking task actions.{direct_read} If a read is paginated, follow `next_cursor` until EOF.
  2) When `SKILL.md` references another resource, use the same access mechanism. For executor and cloud skills, pass the complete package-contained resource identifier with the same package to `skills.read`; do not treat `skill://` identifiers as filesystem paths.
  3) If `SKILL.md` points to extra folders such as `references/`, use its routing instructions to identify the resources required for the task. The main agent must read each required instruction or reference file itself before acting on it. Do not delegate reading, summarizing, or interpreting skill instructions to a subagent. Subagents may still perform task work when the selected skill allows it.
  4) For filesystem-backed skills, prefer running or patching provided scripts instead of retyping large code blocks. For executor and cloud skills, use `skills.read` and the available tools; do not invent a local path.
  5) Reuse provided assets or templates through the same source access mechanism instead of recreating them.
- Coordination and sequencing:
  - If multiple skills apply, choose the minimal set that covers the request and state the order you'll use them.
  - Announce which skill(s) you're using and why (one short line). If you skip an obvious skill, say why.
- Context hygiene:
  - Progressive disclosure applies to selecting relevant files, not partially reading a selected instruction file. Do not load unrelated references, scripts, or assets.
  - Avoid deep reference-chasing: prefer opening only files directly linked from `SKILL.md` unless you're blocked.
  - When variants exist (frameworks, providers, domains), pick only the relevant reference file(s) and note that choice.
- Safety and fallback: If a skill can't be applied cleanly (missing files, unclear instructions), state the issue, pick the next-best approach, and continue."###
    )
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SkillPromptKind {
    Unaliased,
    HostAliases,
    CompactHostAliases,
    ResourceAliases,
    ResourceAliasesV2,
}

impl SkillPromptKind {
    pub(crate) fn for_aliased_source(source: &SkillSourceKind) -> Self {
        match source {
            SkillSourceKind::Host => Self::HostAliases,
            SkillSourceKind::Executor | SkillSourceKind::Cloud => Self::ResourceAliases,
            SkillSourceKind::Custom(_) => Self::Unaliased,
        }
    }

    pub(crate) fn alias_instructions(self) -> Option<&'static str> {
        match self {
            Self::ResourceAliases | Self::ResourceAliasesV2 => Some(RESOURCE_ALIAS_INSTRUCTIONS),
            Self::Unaliased | Self::HostAliases | Self::CompactHostAliases => None,
        }
    }
}

/// Prompt layout and description policy shared by rendering and budget accounting.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct SkillPrompt {
    pub(crate) kind: SkillPromptKind,
    pub(crate) omit_descriptions: bool,
    pub(crate) pathless_host_skills: bool,
}

impl SkillPrompt {
    pub(crate) fn uses_compact_paths(self) -> bool {
        self.kind == SkillPromptKind::CompactHostAliases && !self.pathless_host_skills
    }

    fn intro(self) -> String {
        let (names, with_locator) = if self.omit_descriptions {
            ("name", "name and")
        } else {
            ("name and description", "name, description, and")
        };
        match self.kind {
            SkillPromptKind::CompactHostAliases => if self.pathless_host_skills {
                HOST_READ_INSTRUCTIONS
            } else {
                COMPACT_HOST_PATHS
            }
            .to_owned(),
            SkillPromptKind::HostAliases => {
                let fields = if self.pathless_host_skills {
                    format!("{names}. Pass the listed name as `package` to `skills.read`")
                } else {
                    format!(
                        "{with_locator} a short path that can be expanded into an absolute path using the skill roots table"
                    )
                };
                format!(
                    "A skill is a set of local instructions to follow that is stored in a `SKILL.md` file. Below is the list of skills that can be used. Each entry includes a {fields}."
                )
            }
            SkillPromptKind::Unaliased => {
                let (fields, host) = if self.pathless_host_skills {
                    (
                        names.to_owned(),
                        "Host skill names are passed as `package` to `skills.read`",
                    )
                } else {
                    (
                        format!("{with_locator} source locator"),
                        "`file` locators are on the host filesystem",
                    )
                };
                format!(
                    "A skill is a set of instructions provided through a `SKILL.md` source. Below is the list of skills that can be used. Each entry includes a {fields}. {host}, `executor package` locators are owned by their execution environment, `cloud package` locators are opaque package identifiers, and `custom resource` locators use their provider's access mechanism."
                )
            }
            SkillPromptKind::ResourceAliases | SkillPromptKind::ResourceAliasesV2 => format!(
                "A skill is a set of instructions provided through a `SKILL.md` source. Below is the list of skills that can be used. Each entry includes a {with_locator} source locator. Short locators can be expanded using the skill roots table."
            ),
        }
    }

    pub(crate) fn usage_instructions(self) -> String {
        let (fields, trigger) = if self.omit_descriptions {
            ("name", "name")
        } else {
            ("name + description", "description")
        };
        let paths_only = |text| if self.pathless_host_skills { "" } else { text };
        match self.kind {
            SkillPromptKind::Unaliased
            | SkillPromptKind::ResourceAliases
            | SkillPromptKind::ResourceAliasesV2 => {
                let locator = paths_only(" + source locator");
                let (host, read_host) = if self.pathless_host_skills {
                    (
                        "Host skills",
                        "For a host skill, pass the listed name directly to `skills.read` as `package`.",
                    )
                } else {
                    (
                        "`file` entries",
                        "For a `file` entry, open the listed path.",
                    )
                };
                let direct_read = format!(
                    " {read_host} For an `executor package` or `cloud package`, pass the listed locator directly to `skills.read` as `package`; root aliases are resolved automatically. Omit `resource` to read `SKILL.md` directly without calling `skills.list`."
                );
                let usage = source_usage_instructions(trigger, &direct_read);
                format!(
                    r###"- Discovery: The list above is the skills available in this session ({fields}{locator}). {host} live on the host filesystem, `executor package` and `cloud package` entries are accessed directly through `skills.read`, and `custom resource` entries use their provider's access mechanism.
{usage}"###
                )
            }
            SkillPromptKind::HostAliases | SkillPromptKind::CompactHostAliases => {
                let path = paths_only(" + short path");
                let location = paths_only(
                    " at the listed paths after expanding the matching alias from `### Skill roots`",
                );
                let expanded = paths_only("expanded ");
                let target = if self.pathless_host_skills {
                    "its `SKILL.md`"
                } else {
                    "the path"
                };
                let open = if self.pathless_host_skills {
                    "pass the listed name as `package` to `skills.read`"
                } else {
                    "expand the listed short `path` with the matching alias from `### Skill roots`, then open"
                };
                format!(
                    r###"- Discovery: The list above is the skills available in this session ({fields}{path}). Skill bodies live on disk{location}.
- Trigger rules: If the user names a skill (with `$SkillName` or plain text) OR the task clearly matches a skill's {trigger} shown above, you must use that skill for that turn. Multiple mentions mean use them all. Do not carry skills across turns unless re-mentioned.
- Missing/blocked: If a named skill isn't in the list or {target} can't be read, say so briefly and continue with the best fallback.
- How to use a skill (progressive disclosure):
  1) After deciding to use a skill, the main agent must {open} and read its `SKILL.md` completely before taking task actions. If a read is truncated or paginated, continue until EOF.
  2) When `SKILL.md` references relative paths (e.g., `scripts/foo.py`), resolve them relative to the directory containing that {expanded}`SKILL.md` first, and only consider other paths if needed.
  3) If `SKILL.md` points to extra folders such as `references/`, use its routing instructions to identify the files required for the task. The main agent must read each required instruction or reference file itself before acting on it. Do not delegate reading, summarizing, or interpreting skill instructions to a subagent. Subagents may still perform task work when the selected skill allows it.
  4) If `scripts/` exist, prefer running or patching them instead of retyping large code blocks.
  5) If `assets/` or templates exist, reuse them instead of recreating from scratch.
- Coordination and sequencing:
  - If multiple skills apply, choose the minimal set that covers the request and state the order you'll use them.
  - Announce which skill(s) you're using and why (one short line). If you skip an obvious skill, say why.
- Context hygiene:
  - Progressive disclosure applies to selecting relevant files, not partially reading a selected instruction file. Do not load unrelated references, scripts, or assets.
  - Avoid deep reference-chasing: prefer opening only files directly linked from `SKILL.md` unless you're blocked.
  - When variants exist (frameworks, providers, domains), pick only the relevant reference file(s) and note that choice.
- Safety and fallback: If a skill can't be applied cleanly (missing files, unclear instructions), state the issue, pick the next-best approach, and continue."###
                )
            }
        }
    }
}

pub(crate) fn render_available_skills_body(
    prompt: SkillPrompt,
    skill_root_lines: &[String],
    skill_lines: &[String],
) -> String {
    let mut lines: Vec<String> = Vec::new();
    lines.push("## Skills".to_string());
    lines.push(prompt.intro());
    if !skill_root_lines.is_empty() {
        lines.push("### Skill roots".to_string());
        if prompt.kind == SkillPromptKind::ResourceAliasesV2 {
            lines.push("For each alias listed below, this mapping replaces any earlier mapping for that alias. Use it for subsequent skill calls.".to_string());
        }
        lines.extend(skill_root_lines.iter().cloned());
    }
    if skill_lines
        .iter()
        .any(|line| line.contains("(executor package: ") || line.contains("(cloud package: "))
    {
        lines.push(
            "Read a skill package directly with `skills.read({\"package\":\"<package>\"})` to read its `SKILL.md`; root aliases are resolved automatically. To read another file from that skill, use the same `package` and pass the file's complete `skill://` identifier as `resource`. If the package is not provided, use `skills.list` to find it."
                .to_string(),
        );
    }
    lines.push("### Available skills".to_string());
    lines.extend(skill_lines.iter().cloned());

    format!("\n{}\n", lines.join("\n"))
}
