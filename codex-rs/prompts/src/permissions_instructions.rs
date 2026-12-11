//! Composes selected permission text and prepared runtime facts into a stored fragment body.
//! Remote paths use executor context; the local adapter retains host filesystem resolution.
//! Displayed paths share a byte budget and are omitted only at whole-entry boundaries.
//! Catalog text uses literal substitution; bundled sandbox templates are parsed and cached here.

use crate::ResolvedMessage;
use crate::ResolvedModelMessages;
use crate::model_messages::permissions::DANGER_FULL_ACCESS_TEMPLATE;
use crate::model_messages::permissions::READ_ONLY_TEMPLATE;
use crate::model_messages::permissions::ResolvedApprovalMessages;
use crate::model_messages::permissions::ResolvedPermissionMessages;
use crate::model_messages::permissions::WORKSPACE_WRITE_TEMPLATE;
use approval_instructions::ApprovalInstructions;
use codex_context_fragments::ContextualUserFragment;
use codex_execpolicy_rules::Policy;
use codex_protocol::config_types::ApprovalsReviewer;
use codex_protocol::config_types::SandboxMode;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ContentItemKind;
use codex_protocol::models::PermissionProfile;
use codex_protocol::models::format_allow_prefixes;
use codex_protocol::models::input_text;
use codex_protocol::permissions::FileSystemSandboxPolicyContext;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::GranularApprovalConfig;
use codex_protocol::protocol::NetworkAccess;
use codex_utils_template::Template;
use path_warnings::OMITTED_PERMISSION_PATHS;
use path_warnings::denied_reads_text;
use path_warnings::omitted_paths_text;
use std::collections::HashSet;
use std::path::Path;
use std::sync::LazyLock;
use writable_roots::writable_roots_text;

mod approval_instructions;
mod path_warnings;
mod writable_roots;

const REQUEST_PERMISSION_RULE: &str =
    include_str!("../templates/permissions/approval_policy/on_request_rule_request_permission.md");
const FULL_ACCESS_APPROVAL_POLICY_NEVER: &str =
    include_str!("../templates/permissions/approval_policy/never_full_access.md");
const REQUEST_PERMISSIONS_TOOL: &str = "# request_permissions Tool\n\nThe built-in `request_permissions` tool is available in this session. Invoke it when you need to request additional `network` or `file_system` permissions before later shell-like commands need them. Request only the specific permissions required for the task.";
const AUTO_REVIEW_SUFFIX: &str = "`approvals_reviewer` is `auto_review`: Sandbox escalations with require_escalated will be reviewed for compliance with the policy. If a rejection happens, you should proceed only with a materially safer alternative, or inform the user of the risk and send a final message to ask for approval.";
const GRANULAR_INTRO: &str = "# Approval Requests\n\nApproval policy is `granular`. Categories set to `false` are automatically rejected instead of prompting the user.";
const GRANULAR_PROMPTED_CATEGORIES: &str =
    "These approval categories may still prompt the user when needed:";
const GRANULAR_REJECTED_CATEGORIES: &str =
    "These approval categories are automatically rejected instead of prompting the user:";
const MAX_PERMISSION_PATH_BYTES: usize = 32 * 1024;

static DANGER_FULL_ACCESS: LazyLock<Template> = LazyLock::new(|| {
    Template::parse(DANGER_FULL_ACCESS_TEMPLATE.trim_end())
        .unwrap_or_else(|err| panic!("danger-full-access sandbox template must parse: {err}"))
});
static WORKSPACE_WRITE: LazyLock<Template> = LazyLock::new(|| {
    Template::parse(WORKSPACE_WRITE_TEMPLATE.trim_end())
        .unwrap_or_else(|err| panic!("workspace-write sandbox template must parse: {err}"))
});
static READ_ONLY: LazyLock<Template> = LazyLock::new(|| {
    Template::parse(READ_ONLY_TEMPLATE.trim_end())
        .unwrap_or_else(|err| panic!("read-only sandbox template must parse: {err}"))
});

#[derive(Debug, Clone, Copy)]
pub struct ApprovalPromptContext<'a> {
    reviewer: ApprovalsReviewer,
    messages: ResolvedApprovalMessages<'a>,
    permission_messages: ResolvedPermissionMessages<'a>,
}

impl<'a> ApprovalPromptContext<'a> {
    pub fn new(reviewer: ApprovalsReviewer, model_messages: ResolvedModelMessages<'a>) -> Self {
        Self {
            reviewer,
            messages: model_messages.approvals(),
            permission_messages: model_messages.permissions(),
        }
    }

    /// Resolves a plain heading for the standalone notification about newly saved prefixes.
    pub fn approved_command_prefix_saved_heading(&self) -> Option<&'a str> {
        self.permission_messages
            .approved_command_prefix_saved
            .filter(|text| {
                text.len() <= 500
                    && !text.trim().is_empty()
                    && !text.chars().any(char::is_control)
                    && !text.contains(['<', '>', '{', '}', '\u{2028}', '\u{2029}'])
            })
    }
}

/// Prepared runtime facts borrowed only while composing the fragment.
/// Paths retain their resolved display spellings and order.
#[derive(Debug, Clone, Copy)]
struct PermissionsRenderContext<'a> {
    sandbox_mode: SandboxMode,
    network_access: NetworkAccess,
    approval_policy: AskForApproval,
    approved_command_prefixes: &'a [Vec<String>],
    writable_roots: &'a [String],
    denied_read_paths: &'a [String],
    denied_read_globs: &'a [String],
    exec_permission_approvals_enabled: bool,
    request_permissions_tool_enabled: bool,
}

/// Developer fragment describing the active sandbox and approval policy.
#[derive(Debug, Clone)]
pub struct PermissionsInstructions {
    text: String,
}

impl PermissionsInstructions {
    /// Returns true when the permissions body has no non-whitespace text.
    pub fn is_empty(&self) -> bool {
        self.text.trim().is_empty()
    }

    /// Composes a permission fragment from resolved messages and caller-supplied facts.
    /// Paths are used verbatim; this constructor does not inspect the filesystem or environment.
    fn from_resolved(
        context: PermissionsRenderContext<'_>,
        approval_context: ApprovalPromptContext<'_>,
    ) -> Self {
        let mut remaining_path_bytes =
            MAX_PERMISSION_PATH_BYTES - OMITTED_PERMISSION_PATHS.len() - 1;
        let mut paths_omitted = false;
        let bounded_paths =
            |paths: &[String], remaining_path_bytes: &mut usize, paths_omitted: &mut bool| {
                paths
                    .iter()
                    .filter(|path| {
                        // Reserve up to ten bytes for each entry's label, quoting, and separator.
                        if let Some(remaining) = remaining_path_bytes.checked_sub(path.len() + 10) {
                            *remaining_path_bytes = remaining;
                            true
                        } else {
                            *paths_omitted = true;
                            false
                        }
                    })
                    .cloned()
                    .collect::<Vec<_>>()
            };
        let initial_path_bytes = remaining_path_bytes;
        let writable_roots = bounded_paths(
            context.writable_roots,
            &mut remaining_path_bytes,
            &mut paths_omitted,
        );
        let writable_roots_text =
            writable_roots_text(&writable_roots, approval_context.permission_messages);
        let path_messages = approval_context.permission_messages;
        let roots_suppressed = match writable_roots.len() {
            0 => match context.writable_roots.len() {
                1 => path_messages.writable_root.catalog_override() == Some(""),
                2.. => path_messages.writable_roots.catalog_override() == Some(""),
                _ => false,
            },
            _ => writable_roots_text.is_none(),
        };
        if roots_suppressed {
            // An empty catalog override suppresses the selected sentence, so its paths
            // do not consume the budget shared with the visible denied-read entries.
            remaining_path_bytes = initial_path_bytes;
            paths_omitted = false;
        }
        let denied_read_paths = bounded_paths(
            context.denied_read_paths,
            &mut remaining_path_bytes,
            &mut paths_omitted,
        );
        let denied_read_globs = bounded_paths(
            context.denied_read_globs,
            &mut remaining_path_bytes,
            &mut paths_omitted,
        );
        let mut text = String::new();
        let sandbox = sandbox_text(
            context.sandbox_mode,
            context.network_access,
            approval_context.permission_messages,
        );
        if !sandbox.is_empty() {
            append_section(&mut text, &sandbox);
        }
        let approval = match (
            context.sandbox_mode,
            context.network_access,
            context.approval_policy,
            approval_context.messages.never,
        ) {
            (
                SandboxMode::DangerFullAccess,
                NetworkAccess::Enabled,
                AskForApproval::Never,
                ResolvedMessage::Bundled(_),
            ) => FULL_ACCESS_APPROVAL_POLICY_NEVER.to_string(),
            _ => approval_text(
                context.approval_policy,
                approval_context,
                context.approved_command_prefixes,
                context.exec_permission_approvals_enabled,
                context.request_permissions_tool_enabled,
            ),
        };
        append_section(&mut text, &approval);
        if let Some(writable_roots) = writable_roots_text {
            append_section(&mut text, &writable_roots);
        }
        if let Some(denied_reads) =
            denied_reads_text(&denied_read_paths, &denied_read_globs, path_messages)
        {
            append_section(&mut text, &denied_reads);
        }
        if paths_omitted {
            append_section(&mut text, &omitted_paths_text(path_messages));
        }
        if !text.ends_with('\n') {
            text.push('\n');
        }
        Self { text }
    }

    /// Render the displayed instructions and the version used to detect changes
    /// other than new approved prefixes. Both must describe the same permissions.
    #[allow(clippy::too_many_arguments)]
    pub fn with_and_without_approved_prefixes(
        permission_profile: &PermissionProfile,
        approval_policy: AskForApproval,
        approval_context: ApprovalPromptContext<'_>,
        exec_policy: &Policy,
        cwd: &Path,
        paths: Option<&FileSystemSandboxPolicyContext<'_>>,
        exec_permission_approvals_enabled: bool,
        request_permissions_tool_enabled: bool,
    ) -> (Self, Option<Self>) {
        let file_system_policy = permission_profile.file_system_sandbox_policy();
        let full_disk_write = paths.map_or_else(
            || file_system_policy.has_full_disk_write_access(),
            |paths| file_system_policy.has_full_disk_write_access_with_context(paths),
        );
        let (writable_roots, denied_read_paths, denied_read_globs) = if let Some(paths) = paths {
            let mut writable_roots = file_system_policy
                .resolved_entries(paths)
                .into_iter()
                .filter(|(path, access)| {
                    !full_disk_write
                        && access.can_write()
                        && file_system_policy.can_write_path(path, paths)
                })
                .map(|(path, _)| path)
                .collect::<HashSet<_>>()
                .into_iter()
                .map(|path| path.inferred_native_path_string())
                .collect::<Vec<_>>();
            writable_roots.sort();
            let mut denied_read_paths = Vec::new();
            let mut denied_read_globs = Vec::new();
            let mut seen = HashSet::new();
            let mut entry_policy = file_system_policy.clone();
            // Missing executor facts should omit only the unresolved entry from the text.
            for entry in &file_system_policy.entries {
                entry_policy.entries = vec![entry.clone()];
                denied_read_paths.extend(
                    entry_policy
                        .get_unreadable_roots_with_context(paths)
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|path| seen.insert(path.clone()))
                        .map(|path| path.inferred_native_path_string()),
                );
                denied_read_globs.extend(
                    entry_policy
                        .get_unreadable_globs_with_context(paths)
                        .unwrap_or_default(),
                );
            }
            denied_read_globs.sort();
            denied_read_globs.dedup();
            (writable_roots, denied_read_paths, denied_read_globs)
        } else {
            let mut writable_roots = file_system_policy.configured_writable_roots_with_cwd(cwd);
            writable_roots.sort();
            (
                writable_roots
                    .iter()
                    .map(|root| root.to_string_lossy().into_owned())
                    .collect(),
                file_system_policy
                    .get_unreadable_roots_with_cwd(cwd)
                    .iter()
                    .map(|path| path.to_string_lossy().into_owned())
                    .collect(),
                file_system_policy.get_unreadable_globs_with_cwd(cwd),
            )
        };
        let sandbox_mode = if full_disk_write {
            SandboxMode::DangerFullAccess
        } else if writable_roots.is_empty() {
            SandboxMode::ReadOnly
        } else {
            SandboxMode::WorkspaceWrite
        };
        let context = PermissionsRenderContext {
            sandbox_mode,
            network_access: if permission_profile.network_sandbox_policy().is_enabled() {
                NetworkAccess::Enabled
            } else {
                NetworkAccess::Restricted
            },
            approval_policy,
            approved_command_prefixes: &exec_policy.get_allowed_prefixes(),
            writable_roots: &writable_roots,
            denied_read_paths: &denied_read_paths,
            denied_read_globs: &denied_read_globs,
            exec_permission_approvals_enabled,
            request_permissions_tool_enabled,
        };
        let instructions = Self::from_resolved(context, approval_context);
        let without_prefixes = (!context.approved_command_prefixes.is_empty()).then(|| {
            Self::from_resolved(
                PermissionsRenderContext {
                    approved_command_prefixes: &[],
                    ..context
                },
                approval_context,
            )
        });
        (instructions, without_prefixes)
    }
}

impl ContextualUserFragment for PermissionsInstructions {
    fn role(&self) -> &'static str {
        "developer"
    }

    fn content_kind(&self) -> ContentItemKind {
        ContentItemKind("permissions.instructions".to_string())
    }

    fn markers(&self) -> (&'static str, &'static str) {
        Self::type_markers()
    }

    fn type_markers() -> (&'static str, &'static str) {
        ("<permissions instructions>", "</permissions instructions>")
    }

    fn body(&self) -> ContentItem {
        input_text(self.text.clone())
    }
}

fn append_section(text: &mut String, section: &str) {
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(section);
}

fn approval_text(
    approval_policy: AskForApproval,
    approval_context: ApprovalPromptContext<'_>,
    approved_command_prefixes: &[Vec<String>],
    exec_permission_approvals_enabled: bool,
    request_permissions_tool_enabled: bool,
) -> String {
    let messages = approval_context.messages;
    let selected = match approval_policy {
        AskForApproval::OnRequest => match approval_context.reviewer {
            ApprovalsReviewer::User => messages.on_request,
            ApprovalsReviewer::AutoReview => messages.on_request_auto_review,
        },
        AskForApproval::Never => messages.never,
        AskForApproval::UnlessTrusted => messages.unless_trusted,
        AskForApproval::Granular(_) => ResolvedMessage::Bundled(GRANULAR_INTRO),
    };
    let prefix_template = approval_context.permission_messages.approved_prefixes;
    let render_prefixes =
        || approved_command_prefixes_text(approved_command_prefixes, prefix_template.text());
    let base = match selected {
        ResolvedMessage::Catalog(text) => {
            // Catalog approval prose replaces the bundled section, but not an explicit
            // approved-prefixes template supplied alongside it.
            if approval_policy == AskForApproval::OnRequest
                && matches!(prefix_template, ResolvedMessage::Catalog(_))
                && let Some(prefixes) = render_prefixes()
            {
                return if text.is_empty() {
                    prefixes
                } else {
                    format!("{text}\n\n{prefixes}")
                };
            }
            return text.to_string();
        }
        ResolvedMessage::Bundled(text) => text,
    };
    let instructions = ApprovalInstructions::new(approval_context);
    let text = match approval_policy {
        AskForApproval::Never => return base.to_string(),
        AskForApproval::UnlessTrusted => {
            if request_permissions_tool_enabled {
                format!("{base}\n\n{}", instructions.tool())
            } else {
                base.to_string()
            }
        }
        AskForApproval::OnRequest => {
            let mut sections = vec![if exec_permission_approvals_enabled {
                REQUEST_PERMISSION_RULE.to_string()
            } else {
                base.to_string()
            }];
            if request_permissions_tool_enabled {
                sections.push(instructions.tool());
            }
            sections.extend(render_prefixes());
            sections.join("\n\n")
        }
        AskForApproval::Granular(granular_config) => granular_instructions(
            granular_config,
            approval_context,
            render_prefixes(),
            exec_permission_approvals_enabled,
            request_permissions_tool_enabled,
        ),
    };

    if approval_context.reviewer == ApprovalsReviewer::AutoReview {
        format!("{text}\n\n{}", instructions.auto_review())
    } else {
        text
    }
}

fn sandbox_text(
    mode: SandboxMode,
    network_access: NetworkAccess,
    messages: ResolvedPermissionMessages<'_>,
) -> String {
    let (selected, template) = match mode {
        SandboxMode::DangerFullAccess => (messages.danger_full_access, &DANGER_FULL_ACCESS),
        SandboxMode::WorkspaceWrite => (messages.workspace_write, &WORKSPACE_WRITE),
        SandboxMode::ReadOnly => (messages.read_only, &READ_ONLY),
    };
    let network_access = network_access.to_string();
    match selected {
        ResolvedMessage::Catalog(text) => text.replace("{{ network_access }}", &network_access),
        ResolvedMessage::Bundled(_) => template
            .render([("network_access", network_access.as_str())])
            .unwrap_or_else(|err| panic!("sandbox template must render: {err}")),
    }
}

fn approved_command_prefixes_text(prefixes: &[Vec<String>], template: &str) -> Option<String> {
    if template.is_empty() || prefixes.is_empty() {
        return None;
    }
    let prefixes = format_allow_prefixes(prefixes.to_vec())?;
    Some(template.replace("{{ approved_prefixes }}", &prefixes))
}

fn granular_instructions(
    granular_config: GranularApprovalConfig,
    approval_context: ApprovalPromptContext<'_>,
    approved_command_prefixes: Option<String>,
    exec_permission_approvals_enabled: bool,
    request_permissions_tool_enabled: bool,
) -> String {
    let instructions = ApprovalInstructions::new(approval_context);
    let sandbox_approval_prompts_allowed = granular_config.allows_sandbox_approval();
    let shell_permission_requests_available =
        exec_permission_approvals_enabled && sandbox_approval_prompts_allowed;
    let request_permissions_tool_prompts_allowed =
        request_permissions_tool_enabled && granular_config.allows_request_permissions();
    let categories = [
        Some((
            granular_config.allows_sandbox_approval(),
            "`sandbox_approval`",
        )),
        Some((granular_config.allows_rules_approval(), "`rules`")),
        Some((granular_config.allows_skill_approval(), "`skill_approval`")),
        request_permissions_tool_enabled.then_some((
            granular_config.allows_request_permissions(),
            "`request_permissions`",
        )),
        Some((
            granular_config.allows_mcp_elicitations(),
            "`mcp_elicitations`",
        )),
    ];
    let prompted_categories = categories
        .iter()
        .flatten()
        .filter(|&&(is_allowed, _)| is_allowed)
        .map(|&(_, category)| format!("- {category}"))
        .collect::<Vec<_>>();
    let rejected_categories = categories
        .iter()
        .flatten()
        .filter(|&&(is_allowed, _)| !is_allowed)
        .map(|&(_, category)| format!("- {category}"))
        .collect::<Vec<_>>();

    let mut sections = vec![GRANULAR_INTRO.to_string()];

    if !prompted_categories.is_empty() {
        sections.push(format!(
            "{GRANULAR_PROMPTED_CATEGORIES}\n{}",
            prompted_categories.join("\n")
        ));
    }
    if !rejected_categories.is_empty() {
        sections.push(format!(
            "{GRANULAR_REJECTED_CATEGORIES}\n{}",
            rejected_categories.join("\n")
        ));
    }

    if shell_permission_requests_available {
        sections.push(REQUEST_PERMISSION_RULE.to_string());
    }

    if request_permissions_tool_prompts_allowed {
        sections.push(instructions.tool());
    }

    sections.extend(approved_command_prefixes);

    sections.join("\n\n")
}

#[cfg(test)]
#[path = "permissions_instructions_tests.rs"]
mod tests;
