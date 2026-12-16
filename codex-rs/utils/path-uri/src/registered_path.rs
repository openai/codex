use crate::PathUri;
use codex_utils_model_facing_id::RegisteredEnvironmentId;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

/// A saved patch records its executor even if its ID cannot be a URI host.
/// Use the same native file comparisons as `PathUri`.
#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
pub struct RegisteredPath {
    #[schemars(with = "String")]
    #[ts(type = "string")]
    pub environment_id: RegisteredEnvironmentId,
    pub path: PathUri,
}

impl RegisteredPath {
    pub fn new(environment_id: String, path: PathUri) -> Self {
        Self {
            environment_id: RegisteredEnvironmentId::new(environment_id),
            path,
        }
    }
}
