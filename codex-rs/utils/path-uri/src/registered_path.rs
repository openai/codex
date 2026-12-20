use crate::EnvironmentPathUri;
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

    /// Do not turn a directory spelling in a patch into a link to a file.
    pub fn resolve_uri(&self, path: &str) -> Option<EnvironmentPathUri> {
        let convention = self.path.infer_path_convention()?;
        if matches!(convention.path_segments(path).next_back()?, "" | "." | "..") {
            return None;
        }
        let path = self.path.join(path).ok()?;
        // Keep the filename and diff even when the target isn't safe to open.
        path.check_file_link_target().ok()?;
        EnvironmentPathUri::new(self.environment_id.to_string(), path).ok()
    }
}

impl PathUri {
    /// Unlike `relative_path_from`, this can reach a sibling through `..`.
    /// Only return text that resolves to the exact file, even under a byte-valued cwd.
    pub fn relative_path_to(&self, path: &PathUri) -> Option<String> {
        let mut dir = self.to_url();
        dir.path_segments_mut().ok()?.pop_if_empty().push("");
        let relative = dir.make_relative(&path.0)?;
        let name = urlencoding::decode(&relative).ok()?;
        (!name.is_empty() && self.join(&name).ok()?.0 == path.0).then(|| name.into_owned())
    }
}
