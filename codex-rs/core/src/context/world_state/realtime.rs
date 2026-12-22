use super::PreviousSectionState;
use super::SectionTransition;
use super::WorldStateHash;
use super::WorldStateSection;
use super::WorldStateUpdate;
use crate::context::ContextualUserFragment;
use crate::context::RealtimeEndInstructions;
use crate::context::RealtimeStartInstructions;
use crate::context::RealtimeStartWithInstructions;
use serde::Deserialize;
use serde::Serialize;

/// The realtime conversation state currently visible to the model.
#[derive(Clone, Debug)]
pub(crate) struct RealtimeState {
    snapshot: RealtimeSnapshot,
    start_instructions: Option<String>,
    end_instructions: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(crate) struct RealtimeSnapshot {
    active: bool,
    // Consecutive calls can have no model turn that observes the inactive state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    call_start_hash: Option<WorldStateHash>,
}

impl RealtimeState {
    pub(crate) fn new(
        active: bool,
        call_start: Option<&str>,
        configured_start: Option<&str>,
        end_instructions: Option<&str>,
    ) -> Self {
        // An explicit copy of the default renders exactly like an omitted override.
        let default_start = configured_start.unwrap_or(codex_prompts::START_INSTRUCTIONS.trim());
        let call_start = call_start.filter(|text| *text != default_start);
        Self {
            snapshot: RealtimeSnapshot {
                active,
                call_start_hash: call_start.filter(|_| active).map(WorldStateHash::from_text),
            },
            start_instructions: call_start.or(configured_start).map(str::to_string),
            end_instructions: end_instructions.map(str::to_string),
        }
    }

    fn render_start(&self) -> super::WorldStateFragment {
        match self.start_instructions.as_deref() {
            Some(instructions) => Box::new(RealtimeStartWithInstructions::new(instructions)),
            None => Box::new(RealtimeStartInstructions),
        }
    }

    fn render_transition(&self, previous_active: bool) -> Option<super::WorldStateFragment> {
        match (previous_active, self.snapshot.active) {
            (_, true) => Some(self.render_start()),
            (true, false) => Some(match self.end_instructions.as_deref() {
                Some(instructions) => {
                    Box::new(RealtimeEndInstructions::with_instructions(instructions))
                }
                None => Box::new(RealtimeEndInstructions::new()),
            }),
            (false, false) => None,
        }
    }
}

impl WorldStateSection for RealtimeState {
    const ID: &'static str = "realtime";
    type Snapshot = RealtimeSnapshot;

    fn can_defer(&self) -> bool {
        false
    }

    fn matches_legacy_fragment(role: &str, text: &str) -> bool {
        role == "developer" && RealtimeStartInstructions::matches_text(text)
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
        let fragment = match previous {
            PreviousSectionState::Known(previous) if previous == &self.snapshot => {
                return (None, Vec::new());
            }
            PreviousSectionState::Known(previous) => self.render_transition(previous.active),
            PreviousSectionState::Absent | PreviousSectionState::Unknown
                if self.snapshot.active =>
            {
                Some(self.render_start())
            }
            PreviousSectionState::Absent | PreviousSectionState::Unknown => None,
        };
        (
            Some(self.snapshot.clone()),
            WorldStateUpdate::optional_boxed_fragment(fragment),
        )
    }
}

#[cfg(test)]
#[path = "realtime_tests.rs"]
mod tests;
