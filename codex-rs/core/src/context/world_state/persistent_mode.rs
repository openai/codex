//! Keeps persistent-mode developer instructions current without repeating unchanged context.
//! Mode changes retire prior instructions; callers provide the resolved instruction template.

use super::PreviousSectionState;
use super::SectionTransition;
use super::WorldStateHash;
use super::WorldStateSection;
use super::WorldStateUpdate;
use crate::context::ContextualUserFragment;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ContentItemKind;
use codex_protocol::models::input_text;
use serde::Deserialize;
use serde::Serialize;

const REPLACEMENT_NOTICE: &str = "These persistent-mode instructions replace all previously provided persistent-mode instructions.";
const REMOVAL_NOTICE: &str =
    "The previously provided persistent-mode instructions no longer apply.";

#[derive(Clone, Debug)]
pub(crate) struct PersistentModeState {
    instructions: String,
}

impl ContextualUserFragment for PersistentModeState {
    fn content_kind(&self) -> ContentItemKind {
        ContentItemKind("persistent_mode.instructions".to_string())
    }

    fn role(&self) -> &'static str {
        "developer"
    }

    fn markers(&self) -> (&'static str, &'static str) {
        Self::type_markers()
    }

    fn type_markers() -> (&'static str, &'static str) {
        ("<persistent_mode>", "</persistent_mode>")
    }

    fn body(&self) -> ContentItem {
        input_text(format!("\n{}\n", self.instructions))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PersistentModeSnapshot {
    // Keep an object: JSON null would delete the section and lose its disabled state.
    instructions: Option<WorldStateHash>,
}

impl PersistentModeState {
    pub(crate) fn new(
        enabled: bool,
        instructions_template: &str,
        approval_request_tool: Option<&str>,
        async_message_tool: &str,
    ) -> Self {
        let instructions = if enabled {
            let channel = approval_request_tool
                .map(|tool| format!(" via {tool}"))
                .unwrap_or_default();
            instructions_template
                .trim()
                .replace("{{ approval_request_channel }}", &channel)
                .replace("{{ async_message_tool }}", async_message_tool)
        } else {
            String::new()
        };
        Self { instructions }
    }
}

impl WorldStateSection for PersistentModeState {
    const ID: &'static str = "persistent_mode";
    type Snapshot = PersistentModeSnapshot;

    fn matches_legacy_fragment(role: &str, text: &str) -> bool {
        role == "developer" && Self::matches_text(text)
    }

    fn has_retained_fragment_matcher() -> bool {
        true
    }

    fn matches_retained_fragment(role: &str, text: &str) -> bool {
        Self::matches_legacy_fragment(role, text)
    }

    fn render_diff(
        &self,
        previous: PreviousSectionState<'_, Self::Snapshot>,
    ) -> SectionTransition<Self::Snapshot> {
        let current = PersistentModeSnapshot {
            instructions: (!self.instructions.is_empty())
                .then(|| WorldStateHash::from_fragment(self)),
        };
        if matches!(previous, PreviousSectionState::Known(previous) if previous == &current) {
            return (None, Vec::new());
        }
        let previous_had_instructions = match previous {
            PreviousSectionState::Absent => false,
            PreviousSectionState::Unknown => true,
            PreviousSectionState::Known(previous) => previous.instructions.is_some(),
        };
        let instructions = match (self.instructions.as_str(), previous_had_instructions) {
            ("", false) => return (Some(current), Vec::new()),
            ("", true) => REMOVAL_NOTICE.to_string(),
            (instructions, true) => format!("{REPLACEMENT_NOTICE}\n\n{instructions}"),
            (instructions, false) => instructions.to_string(),
        };
        (
            Some(current),
            vec![WorldStateUpdate::fragment(Self { instructions })],
        )
    }
}

#[cfg(test)]
#[path = "persistent_mode_tests.rs"]
mod tests;
