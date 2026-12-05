//! Model-visible details for one environment selected in the calling step.

use super::EnvironmentState;
use crate::context::environment_context::FileSystemInfo;
use crate::context::environment_context::NetworkContext;
use crate::context::environment_context::serialize_native_path;
use crate::environment_selection::EnvironmentStatus;
use codex_environment_id::RegisteredEnvironmentId;
use codex_protocol::protocol::NetworkAccess;
use codex_utils_path_uri::PathUri;
use schemars::JsonSchema;
use serde::Serialize;
use serde::Serializer;
use serde_json::Map;
use serde_json::Value;
use std::sync::Arc;

#[derive(Serialize, JsonSchema)]
pub(crate) struct EnvironmentInfo<'a> {
    #[schemars(with = "String")]
    id: &'a RegisteredEnvironmentId,
    #[serde(serialize_with = "EnvironmentStatus::serialize_for_model")]
    #[schemars(with = "String")]
    status: EnvironmentStatus,
    #[serde(serialize_with = "serialize_native_path")]
    cwd: PathUri,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<Map<String, Value>>")]
    network: Option<NetworkInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    shell: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<Map<String, Value>>")]
    filesystem: Option<FileSystemInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Serialize)]
struct NetworkInfo {
    access: NetworkAccess,
    #[serde(flatten)]
    domains: NetworkContext,
}

impl EnvironmentState {
    pub(crate) fn into_info(
        self,
        id: &RegisteredEnvironmentId,
        domains: Option<NetworkContext>,
    ) -> EnvironmentInfo<'_> {
        EnvironmentInfo {
            id,
            status: self.status,
            cwd: self.cwd,
            network: self.network_access.map(|access| NetworkInfo {
                access,
                domains: domains.unwrap_or_default(),
            }),
            shell: self.shell,
            filesystem: self
                .filesystem
                .map(Arc::unwrap_or_clone)
                .map(FileSystemInfo::from),
            error: self.error,
        }
    }
}

impl EnvironmentStatus {
    // Session snapshots serialize Available as "available". The model sees "ready".
    #[expect(
        clippy::trivially_copy_pass_by_ref,
        reason = "Serde passes a reference to serialize_with functions"
    )]
    fn serialize_for_model<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}
