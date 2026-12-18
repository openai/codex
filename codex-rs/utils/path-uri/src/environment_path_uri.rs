//! Bind a file to its owner without interpreting the path on the routing host.

use crate::PathUri;
use crate::PathUriParseError;
use crate::PathUriParseError::InvalidReference;
use crate::RegisteredPath;
use codex_utils_model_facing_id::ModelEnvironmentId;
use codex_utils_model_facing_id::RegisteredEnvironmentId;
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

/// A file reader can receive a registered URI or a link copied from a model
/// reply. Only the originating chat can resolve an alias.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EnvironmentFileOwner {
    Registered(RegisteredEnvironmentId),
    Alias(ModelEnvironmentId),
}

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
        let (EnvironmentFileOwner::Registered(environment_id), path) = parse_reference(&value)?
        else {
            return Err(InvalidReference("expected a registered file owner"));
        };
        Ok(Self(RegisteredPath {
            environment_id,
            path,
        }))
    }
}

// A registered file can retain arbitrary Unix bytes. Tool arguments are text.
fn require_model_path(path: &PathUri) -> Result<(), PathUriParseError> {
    std::str::from_utf8(&path.decoded_path_bytes())
        .map(|_| ())
        .map_err(|_| InvalidReference("Model file references require a UTF-8 path"))
}

/// Check a registered or chat link before handing it to a file reader.
/// The caller still has to resolve the owner and authorize access.
pub fn parse_environment_path(
    value: &str,
) -> Result<(EnvironmentFileOwner, PathUri), PathUriParseError> {
    let (owner, path) = parse_reference(value)?;
    path.check_file_link_target()?;
    Ok((owner, path))
}

fn parse_reference(value: &str) -> Result<(EnvironmentFileOwner, PathUri), PathUriParseError> {
    let (_, rest) = value
        .split_once("://")
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("env"))
        .ok_or(InvalidReference("expected env://"))?;
    let (owner, path) = rest
        .split_once('/')
        .ok_or(InvalidReference("missing absolute path"))?;
    let uri = PathUri::parse_link_path(path)?.into_file_link()?;
    // Fold URI host case only. Registration keys themselves are case sensitive.
    let owner = owner.to_ascii_lowercase();
    let id = if EnvironmentPathUri::supports_owner(&owner) {
        EnvironmentFileOwner::Registered(RegisteredEnvironmentId::new(owner))
    } else {
        let alias = owner.parse().map_err(InvalidReference)?;
        require_model_path(&uri)?;
        EnvironmentFileOwner::Alias(alias)
    };
    Ok((id, uri))
}

fn write_reference(
    f: &mut fmt::Formatter<'_>,
    owner: impl fmt::Display,
    path: &PathUri,
) -> fmt::Result {
    write!(f, "env://{owner}")?;
    if let Some(server) = path.0.host_str() {
        write!(f, "//{server}")?;
    }
    f.write_str(path.encoded_path())
}

impl fmt::Display for EnvironmentPathUri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_reference(f, self.environment_id(), self.path())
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
