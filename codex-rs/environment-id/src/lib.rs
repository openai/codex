//! Pairs each registered executor ID with the alias assigned by its session's store.

use std::sync::Arc;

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

/// The names visible to one sampling step, including executors still starting.
/// An empty assigned selection still rejects registered IDs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum EnvironmentNames {
    #[default]
    Registered,
    Assigned(Arc<[EnvironmentIdPair]>),
}

impl EnvironmentNames {
    pub fn is_assigned(&self) -> bool {
        matches!(self, Self::Assigned(_))
    }

    /// Look up a typed alias without falling back to the registered ID.
    pub fn model_id(&self, registered: &str) -> Option<ModelEnvironmentId> {
        let Self::Assigned(pairs) = self else {
            return None;
        };
        pairs
            .iter()
            .find(|pair| pair.registered().as_str() == registered)
            .map(EnvironmentIdPair::model)
    }

    /// Whether this name can be shown. The caller still checks access separately.
    pub fn can_name(&self, registered: &str) -> bool {
        match self {
            Self::Registered => true,
            Self::Assigned(_) => self.model_id(registered).is_some(),
        }
    }

    /// Format a registered executor for a prompt, tool declaration or result.
    pub fn display(&self, registered: &str) -> Option<String> {
        match self {
            Self::Registered => Some(registered.to_owned()),
            Self::Assigned(_) => self.model_id(registered).map(|id| id.to_string()),
        }
    }

    /// A registration can itself look like an alias. Never try both namespaces.
    pub fn resolve<'a>(&'a self, name: &'a str) -> Option<&'a str> {
        match self {
            Self::Registered => Some(name),
            Self::Assigned(pairs) => pairs
                .iter()
                .find(|pair| pair.model().to_string() == name)
                .map(|pair| pair.registered().as_str()),
        }
    }
}

#[cfg(test)]
#[path = "environment_id_tests.rs"]
mod tests;
