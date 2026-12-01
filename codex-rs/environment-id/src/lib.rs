//! Pairs each registered executor ID with the alias assigned by its session's store.

use codex_utils_model_facing_id::ModelIdKind;

pub use codex_utils_model_facing_id::ModelEnvironmentId;
pub use codex_utils_model_facing_id::RegisteredEnvironmentId;

/// An executor's routing ID and its model-facing ID within one session.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct EnvironmentIdPair {
    registered: RegisteredEnvironmentId,
    model: ModelEnvironmentId,
}

impl EnvironmentIdPair {
    pub fn registered(&self) -> &RegisteredEnvironmentId {
        &self.registered
    }

    pub fn model(&self) -> ModelEnvironmentId {
        self.model
    }
}

impl ModelIdKind for EnvironmentIdPair {
    const PREFIX: &'static str = ModelEnvironmentId::PREFIX;
    type Key = RegisteredEnvironmentId;
    type Alias = ModelEnvironmentId;

    fn from_parts(registered: Self::Key, model: Self::Alias) -> Self {
        Self { registered, model }
    }
}

#[cfg(test)]
#[path = "environment_id_tests.rs"]
mod tests;
