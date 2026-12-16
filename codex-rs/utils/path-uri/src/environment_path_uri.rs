//! Bind a file to its owner without interpreting the path on the routing host.

use crate::PathUri;
use crate::PathUriParseError;
use crate::PathUriParseError::InvalidReference;
use crate::RegisteredPath;
use codex_utils_model_facing_id::ModelEnvironmentId;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use std::fmt;
use ts_rs::TS;

/// A registered environment and absolute file path, serialized as
/// `env://<registered-id>/<path>`. The host is the full, lowercase ID.
/// A second leading slash in the path introduces a UNC server and share.
/// Chat aliases are not stable enough to store here.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Deserialize, JsonSchema, TS)]
#[ts(type = "string")]
#[serde(try_from = "String")]
pub struct EnvironmentPathUri(#[schemars(with = "String")] RegisteredPath);

impl EnvironmentPathUri {
    /// Registrations are case-sensitive. Never lowercase a registration to
    /// make it fit a URI, since its lowercase spelling can name another machine.
    pub fn new(environment_id: String, path: PathUri) -> Result<Self, PathUriParseError> {
        if !Self::supports_owner(&environment_id) {
            return Err(InvalidReference("expected a lowercase environment ID"));
        }
        let path = path.into_file_link()?;
        Ok(Self(RegisteredPath::new(environment_id, path)))
    }

    pub fn environment_id(&self) -> &str {
        self.0.environment_id.as_str()
    }

    pub fn path(&self) -> &PathUri {
        &self.0.path
    }

    pub fn supports_owner(id: &str) -> bool {
        // Reserve the entire alias namespace, even noncanonical or overflowing
        // numbers, and `r` so discarded prototype links can never be retargeted.
        // This host is never resolved via DNS. Keep existing per-transport length limits.
        let alias = id
            .strip_prefix(ModelEnvironmentId::PREFIX)
            .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()));
        !matches!(id, "" | "r")
            && !alias
            && id.trim_matches('-') == id
            && id
                .bytes()
                .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
    }

    /// The fixed local executor is not a remote registration.
    pub fn supports_remote_owner(id: &str) -> bool {
        id != "local" && Self::supports_owner(id)
    }
}

impl TryFrom<String> for EnvironmentPathUri {
    type Error = PathUriParseError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        let (_, rest) = value
            .split_once("://")
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("env"))
            .ok_or(InvalidReference("expected env://"))?;
        let (owner, path) = rest
            .split_once('/')
            .ok_or(InvalidReference("missing absolute path"))?;
        // Fold URI host case only. Registration keys themselves are case sensitive.
        Self::new(owner.to_ascii_lowercase(), PathUri::parse_link_path(path)?)
    }
}

impl fmt::Display for EnvironmentPathUri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "env://{}", self.environment_id())?;
        if let Some(server) = self.path().0.host_str() {
            write!(f, "//{server}")?;
        }
        f.write_str(self.path().encoded_path())
    }
}

impl Serialize for EnvironmentPathUri {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

#[cfg(test)]
#[path = "environment_path_uri_tests.rs"]
mod tests;
