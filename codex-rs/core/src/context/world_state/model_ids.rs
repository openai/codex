//! Environment names captured by this thread for restore validation, including
//! worker-only names. The current step's selection still controls access.

use std::collections::BTreeMap;

use super::WorldStateSnapshot;
use codex_environment_id::EnvironmentIdPair;
use codex_environment_id::ModelEnvironmentId;
use codex_environment_id::RegisteredEnvironmentId;
use codex_protocol::protocol::WorldStateItem;
use codex_state::SessionModelIdMapping;
use serde::Deserialize;
use serde::Serialize;

#[derive(Default, Deserialize, Serialize)]
pub(crate) struct ModelIds {
    environments: BTreeMap<RegisteredEnvironmentId, ModelEnvironmentId>,
}

impl ModelIds {
    pub(super) const ID: &'static str = "model_ids";

    pub(crate) fn for_step(
        pairs: &[EnvironmentIdPair],
        baseline: Option<&WorldStateSnapshot>,
    ) -> serde_json::Result<Self> {
        // Full renders during compaction have no previous section at render time.
        let mut ids = baseline
            .and_then(|state| state.section(Self::ID))
            .map(Self::deserialize)
            .transpose()?
            .unwrap_or_default();
        for pair in pairs {
            ids.environments
                .insert(pair.registered().clone(), pair.model());
        }
        Ok(ids)
    }

    // This checkpoint only adds names, so each merge patch can be checked
    // directly against the session snapshot even across compaction and rollback.
    pub(crate) fn validate(
        state: &WorldStateItem,
        mapping: &SessionModelIdMapping,
    ) -> anyhow::Result<()> {
        // Older clients can delete this unknown section with a null merge patch.
        if let Some(saved) = state.state.get(Self::ID)
            && (state.full || !saved.is_null())
        {
            for (key, id) in Self::deserialize(saved)?.environments {
                mapping.validate_environment_id(&key, id)?;
            }
        }
        Ok(())
    }
}
