use codex_protocol::protocol::ENVIRONMENTS_INSTRUCTIONS_CLOSE_TAG;
use codex_protocol::protocol::ENVIRONMENTS_INSTRUCTIONS_OPEN_TAG;

use super::ContextualUserFragment;
use crate::environment_selection::EnvironmentStatusMode;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ContentItemKind;
use codex_protocol::models::input_text;

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct EnvironmentsInstructions {
    pub(crate) status_mode: EnvironmentStatusMode,
    pub(crate) wait_available: bool,
}

impl ContextualUserFragment for EnvironmentsInstructions {
    fn content_kind(&self) -> ContentItemKind {
        ContentItemKind("environments.instructions".to_string())
    }

    fn role(&self) -> &'static str {
        "developer"
    }

    fn markers(&self) -> (&'static str, &'static str) {
        Self::type_markers()
    }

    fn type_markers() -> (&'static str, &'static str) {
        (
            ENVIRONMENTS_INSTRUCTIONS_OPEN_TAG,
            ENVIRONMENTS_INSTRUCTIONS_CLOSE_TAG,
        )
    }

    fn body(&self) -> ContentItem {
        let wait_guidance = "Wait only when the current task needs that environment. Continue using tools that are already available for unrelated work.";
        let (status, recovery, next_action) = match self.status_mode {
            EnvironmentStatusMode::Inline => (
                "An environment marked `starting` is not yet usable.",
                "",
                wait_guidance,
            ),
            EnvironmentStatusMode::OnUse if self.wait_available => (
                "A listed environment may still be starting or become unavailable between turns.",
                " If a tool reports that an environment is starting and you need it, use `wait_for_environment`. A startup failure affects the whole environment. Report the cause if it blocks the task. Neither retrying commands nor waiting again restarts a failed environment.",
                wait_guidance,
            ),
            EnvironmentStatusMode::OnUse => (
                "A listed environment may be offline.",
                "",
                "Continue using tools that are already available for unrelated work.",
            ),
        };
        input_text(format!(
            "\n## Execution environments\n\
Execution environments are separate machines or workspaces with their own files, shell, and installed capabilities. `<environment_context>` lists the environments selected for this task.\n\
\n\
{status} Its files, commands, AGENTS.md instructions, skills, plugins, and MCP tools may become available when startup completes.{recovery}\n\
\n\
{next_action}\n"
        ))
    }
}
