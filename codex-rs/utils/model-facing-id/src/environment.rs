//! Distinguishes client executor IDs from aliases accepted in model-facing environment arguments.

use std::fmt;

use serde::Deserialize;
use serde::Serialize;

use crate::ModelFacingId;

/// An ID assigned to an executor by the client.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RegisteredEnvironmentId(String);

impl RegisteredEnvironmentId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RegisteredEnvironmentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The environment namespace supplies the prefix when this value is displayed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ModelEnvironmentId(u64);

impl ModelEnvironmentId {
    pub const PREFIX: &'static str = "env";
}

impl fmt::Display for ModelEnvironmentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}", Self::PREFIX, crate::padded_digits(self.0))
    }
}

impl std::str::FromStr for ModelEnvironmentId {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let invalid = "expected a model environment name such as env731";
        let digits = value.get(Self::PREFIX.len()..).ok_or(invalid)?;
        let id = Self(digits.parse().map_err(|_| invalid)?);
        if !value.eq_ignore_ascii_case(&id.to_string()) {
            return Err(invalid);
        }
        Ok(id)
    }
}

impl From<ModelFacingId> for ModelEnvironmentId {
    fn from(id: ModelFacingId) -> Self {
        Self(id.value)
    }
}
