//! Stable names for external objects in low-cardinality ID spaces.

use std::hash::Hash;

use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::ModelFacingId;
use crate::ModelFacingIdGenerator;
use crate::ModelFacingIdGeneratorState;
use crate::RestoreError;

/// Associates a mapped ID with its external key and model-facing alias.
/// The prefix must uniquely identify the kind. Key encodings must remain stable across
/// releases and distinguish unequal keys.
pub trait ModelIdKind: Sized {
    const PREFIX: &'static str;
    type Key: Eq + Hash + Serialize + DeserializeOwned;
    type Alias: From<ModelFacingId>;

    /// Pair the key with the alias assigned by the session store.
    fn from_parts(key: Self::Key, alias: Self::Alias) -> Self;
}

#[derive(Clone)]
pub struct ModelIdKey {
    pub kind: &'static str,
    pub key: String,
}

impl ModelIdKey {
    pub fn new<I: ModelIdKind>(key: &I::Key) -> serde_json::Result<Self> {
        let mut key = serde_json::to_value(key)?;
        key.sort_all_objects();
        Ok(Self {
            kind: I::PREFIX,
            key: key.to_string(),
        })
    }

    /// Look up a saved name without creating a namespace or changing its order.
    pub fn lookup(&self, maps: &[ModelIdMap]) -> Result<Option<ModelFacingId>, RestoreError> {
        match maps.iter().find(|map| map.initial.salt() == self.kind) {
            Some(map) => map.lookup(&self.key),
            None => Ok(None),
        }
    }

    /// Assign inside the caller's storage transaction. The seed is needed
    /// only on the first write to a namespace. Later IDs follow insertion order.
    pub fn get_or_assign(
        self,
        maps: &mut Vec<ModelIdMap>,
        seed: impl FnOnce() -> u64,
    ) -> Result<ModelFacingId, RestoreError> {
        let map = match maps.iter().position(|map| map.initial.salt() == self.kind) {
            Some(index) => &mut maps[index],
            None => maps.push_mut(ModelIdMap::new(seed(), self.kind)),
        };
        if let Some(id) = map.lookup(&self.key)? {
            return Ok(id);
        }
        let id = map.initial.id_at(map.keys.len() as u64)?;
        map.keys.push(self.key);
        Ok(id)
    }
}

/// A namespace needs only its initial generator state and the external keys in allocation order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelIdMap {
    pub initial: ModelFacingIdGeneratorState,
    pub keys: Vec<String>,
}

impl ModelIdMap {
    pub fn new(seed: u64, kind: &'static str) -> Self {
        Self {
            initial: ModelFacingIdGenerator::new(seed, kind).snapshot(),
            keys: Vec::new(),
        }
    }

    pub fn lookup(&self, key: &str) -> Result<Option<ModelFacingId>, RestoreError> {
        self.keys
            .iter()
            .position(|bound| bound == key)
            .map(|ordinal| self.initial.id_at(ordinal as u64))
            .transpose()
    }
}
