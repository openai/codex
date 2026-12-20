//! Announces deferred input and step keys without deferring the announcement itself.

use super::AdditionalContextState;
use super::PreviousSectionState;
use super::SectionTransition;
use super::WorldStateSection;

/// Step builds register the index before selection. Delivery supplies the combined
/// input and step keys once the accepted submission is known.
pub(crate) enum DeferredWorldStateKeys {
    Unchanged,
    Update(AdditionalContextState),
}

impl WorldStateSection for DeferredWorldStateKeys {
    const ID: &'static str = "deferred_world_state_keys";
    type Snapshot = <AdditionalContextState as WorldStateSection>::Snapshot;

    fn can_defer(&self) -> bool {
        false
    }

    fn should_persist(&self) -> bool {
        matches!(self, Self::Update(index) if index.should_persist())
    }

    fn render_diff(
        &self,
        previous: PreviousSectionState<'_, Self::Snapshot>,
    ) -> SectionTransition<Self::Snapshot> {
        match self {
            Self::Unchanged => (None, Vec::new()),
            Self::Update(index) => index.render_diff(previous),
        }
    }
}
