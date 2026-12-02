//! During the model-facing ID migration, resumed windows keep using the registered names
//! already in their history. We can introduce aliases when we replace the full environment
//! context. Keep the naming mode even if every executor detaches. Selection already
//! guarantees unique IDs, and the renderer orders updates by their displayed names.

use super::EnvironmentState;
use codex_environment_id::EnvironmentIdPair;
use codex_environment_id::ModelEnvironmentId;
use codex_environment_id::RegisteredEnvironmentId;

// TODO(anp): Once all supported windows (including resumed ones) use model-facing IDs,
// replace this enum with Vec<(EnvironmentIdPair, EnvironmentState)>.
#[derive(Clone, Debug)]
pub(super) enum Environments {
    Registered(Vec<(RegisteredEnvironmentId, EnvironmentState)>),
    Assigned(Vec<(EnvironmentIdPair, EnvironmentState)>),
}

impl Default for Environments {
    fn default() -> Self {
        Self::Registered(Vec::new())
    }
}

impl FromIterator<(RegisteredEnvironmentId, EnvironmentState)> for Environments {
    fn from_iter<I: IntoIterator<Item = (RegisteredEnvironmentId, EnvironmentState)>>(
        iter: I,
    ) -> Self {
        Self::Registered(iter.into_iter().collect())
    }
}

impl FromIterator<(EnvironmentIdPair, EnvironmentState)> for Environments {
    fn from_iter<I: IntoIterator<Item = (EnvironmentIdPair, EnvironmentState)>>(iter: I) -> Self {
        Self::Assigned(iter.into_iter().collect())
    }
}

impl Environments {
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Registered(entries) => entries.len(),
            Self::Assigned(entries) => entries.len(),
        }
    }

    pub(super) fn iter(
        &self,
    ) -> impl Iterator<
        Item = (
            &RegisteredEnvironmentId,
            Option<ModelEnvironmentId>,
            &EnvironmentState,
        ),
    > {
        let (registered, assigned) = match self {
            Self::Registered(entries) => (entries.iter(), Default::default()),
            Self::Assigned(entries) => (Default::default(), entries.iter()),
        };
        registered
            .map(|(id, state)| (id, None, state))
            .chain(assigned.map(|(id, state)| (id.registered(), Some(id.model()), state)))
    }
}
