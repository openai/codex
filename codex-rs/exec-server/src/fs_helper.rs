use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use codex_exec_server_protocol::JSONRPCErrorError;
use codex_utils_path_uri::PathUri;
use serde::Deserialize;
use serde::Serialize;
use tokio::io;

use crate::CapabilityRootsDiscoverParams;
use crate::CapabilityRootsDiscoverResponse;
use crate::CopyOptions;
use crate::CreateDirectoryOptions;
use crate::DiscoverV2CapabilitiesResponse;
use crate::ExecutorFileSystem;
use crate::GetMetadataOptions;
use crate::ReadFileOptions;
use crate::RemoveOptions;
use crate::WriteFileOptions;
use crate::discover_v2::capability_discoveries::DiscoveryError;
use crate::discover_v2::capability_discoveries::load_capability_discovery_batch;
use crate::discover_v2::capability_locations::CapabilityLocation;
use crate::local_file_system::DirectFileSystem;
use crate::protocol::CAPABILITY_ROOTS_DISCOVER_METHOD;
use crate::protocol::FS_CANONICALIZE_METHOD;
use crate::protocol::FS_COPY_METHOD;
use crate::protocol::FS_CREATE_DIRECTORY_METHOD;
use crate::protocol::FS_GET_METADATA_BATCH_METHOD;
use crate::protocol::FS_GET_METADATA_METHOD;
use crate::protocol::FS_OPEN_METHOD;
use crate::protocol::FS_READ_DIRECTORY_METHOD;
use crate::protocol::FS_READ_FILE_METHOD;
use crate::protocol::FS_REMOVE_METHOD;
use crate::protocol::FS_WALK_METHOD;
use crate::protocol::FS_WRITE_FILE_METHOD;
use crate::protocol::FsCanonicalizeParams;
use crate::protocol::FsCanonicalizeResponse;
use crate::protocol::FsCopyParams;
use crate::protocol::FsCopyResponse;
use crate::protocol::FsCreateDirectoryParams;
use crate::protocol::FsCreateDirectoryResponse;
use crate::protocol::FsGetMetadataBatchParams;
use crate::protocol::FsGetMetadataBatchResponse;
use crate::protocol::FsGetMetadataParams;
use crate::protocol::FsGetMetadataResponse;
use crate::protocol::FsOpenMode;
use crate::protocol::FsReadDirectoryEntry;
use crate::protocol::FsReadDirectoryParams;
use crate::protocol::FsReadDirectoryResponse;
use crate::protocol::FsReadFileParams;
use crate::protocol::FsReadFileResponse;
use crate::protocol::FsRemoveParams;
use crate::protocol::FsRemoveResponse;
use crate::protocol::FsWalkParams;
use crate::protocol::FsWalkResponse;
use crate::protocol::FsWriteFileParams;
use crate::protocol::FsWriteFileResponse;
use crate::rpc::internal_error;
use crate::rpc::invalid_request;
use crate::rpc::not_found;

pub const CODEX_FS_HELPER_ARG1: &str = "--codex-run-as-fs-helper";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "operation", content = "params")]
pub(crate) enum FsHelperRequest {
    #[serde(rename = "capabilities/loadDiscoveries")]
    LoadCapabilityDiscoveries {
        locations: Vec<CapabilityLocation>,
        warnings: Vec<String>,
    },
    #[serde(rename = "capabilityRoots/discoverV1")]
    DiscoverCapabilityRoots(CapabilityRootsDiscoverParams),
    #[serde(rename = "fs/open")]
    Open(FsHelperOpenParams),
    #[serde(rename = "fs/readFile")]
    ReadFile(FsReadFileParams),
    #[serde(rename = "fs/writeFile")]
    WriteFile(FsWriteFileParams),
    #[serde(rename = "fs/createDirectory")]
    CreateDirectory(FsCreateDirectoryParams),
    #[serde(rename = "fs/getMetadata")]
    GetMetadata(FsGetMetadataParams),
    #[serde(rename = "fs/getMetadataBatch")]
    GetMetadataBatch(FsGetMetadataBatchParams),
    #[serde(rename = "fs/canonicalize")]
    Canonicalize(FsCanonicalizeParams),
    #[serde(rename = "fs/readDirectory")]
    ReadDirectory(FsReadDirectoryParams),
    #[serde(rename = "fs/walk")]
    Walk(FsWalkParams),
    #[serde(rename = "fs/remove")]
    Remove(FsRemoveParams),
    #[serde(rename = "fs/copy")]
    Copy(FsCopyParams),
}

impl FsHelperRequest {
    /// Only replayable reads can share a helper. Handle transfers stay one-shot.
    pub(crate) fn is_read_only(&self) -> bool {
        matches!(
            self,
            Self::ReadFile(_)
                | Self::ReadDirectory(_)
                | Self::GetMetadata(_)
                | Self::GetMetadataBatch(_)
                | Self::Canonicalize(_)
                | Self::Walk(_)
                | Self::LoadCapabilityDiscoveries { .. }
                | Self::DiscoverCapabilityRoots(_)
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FsHelperOpenParams {
    pub(crate) path: PathUri,
    #[serde(default)]
    pub(crate) mode: FsHelperOpenMode,
}

// This is private to the sandbox helper. Never extend the remote fs/open
// request with a restriction that an older executor could silently ignore.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum FsHelperOpenMode {
    #[default]
    Read,
    ReadNoFollow,
    Replace,
}

impl From<FsOpenMode> for FsHelperOpenMode {
    fn from(mode: FsOpenMode) -> Self {
        match mode {
            FsOpenMode::Read => Self::Read,
            FsOpenMode::Replace => Self::Replace,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", content = "payload", rename_all = "camelCase")]
pub(crate) enum FsHelperResponse {
    Ok(FsHelperPayload),
    Error(JSONRPCErrorError),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FsHelperOpenResponse {
    // Windows duplicates the handle from the helper process.
    #[cfg(windows)]
    pub(crate) process_id: u32,
    // Unix passes the fd directly instead.
    #[cfg(windows)]
    pub(crate) file_handle: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "operation", content = "response")]
pub(crate) enum FsHelperPayload {
    #[serde(rename = "capabilities/loadDiscoveries")]
    LoadCapabilityDiscoveries(DiscoverV2CapabilitiesResponse),
    #[serde(rename = "capabilities/pluginChanged")]
    PluginChangedDuringDiscovery,
    #[serde(rename = "capabilityRoots/discoverV1")]
    DiscoverCapabilityRoots(CapabilityRootsDiscoverResponse),
    #[serde(rename = "fs/open")]
    Open(FsHelperOpenResponse),
    #[serde(rename = "fs/readFile")]
    ReadFile(FsReadFileResponse),
    #[serde(rename = "fs/writeFile")]
    WriteFile(FsWriteFileResponse),
    #[serde(rename = "fs/createDirectory")]
    CreateDirectory(FsCreateDirectoryResponse),
    #[serde(rename = "fs/getMetadata")]
    GetMetadata(FsGetMetadataResponse),
    #[serde(rename = "fs/getMetadataBatch")]
    GetMetadataBatch(FsGetMetadataBatchResponse),
    #[serde(rename = "fs/canonicalize")]
    Canonicalize(FsCanonicalizeResponse),
    #[serde(rename = "fs/readDirectory")]
    ReadDirectory(FsReadDirectoryResponse),
    #[serde(rename = "fs/walk")]
    Walk(FsWalkResponse),
    #[serde(rename = "fs/remove")]
    Remove(FsRemoveResponse),
    #[serde(rename = "fs/copy")]
    Copy(FsCopyResponse),
}

impl FsHelperPayload {
    fn operation(&self) -> &'static str {
        match self {
            Self::LoadCapabilityDiscoveries(_) => "capabilities/loadDiscoveries",
            Self::PluginChangedDuringDiscovery => "capabilities/pluginChanged",
            Self::DiscoverCapabilityRoots(_) => CAPABILITY_ROOTS_DISCOVER_METHOD,
            Self::Open(_) => FS_OPEN_METHOD,
            Self::ReadFile(_) => FS_READ_FILE_METHOD,
            Self::WriteFile(_) => FS_WRITE_FILE_METHOD,
            Self::CreateDirectory(_) => FS_CREATE_DIRECTORY_METHOD,
            Self::GetMetadata(_) => FS_GET_METADATA_METHOD,
            Self::GetMetadataBatch(_) => FS_GET_METADATA_BATCH_METHOD,
            Self::Canonicalize(_) => FS_CANONICALIZE_METHOD,
            Self::ReadDirectory(_) => FS_READ_DIRECTORY_METHOD,
            Self::Walk(_) => FS_WALK_METHOD,
            Self::Remove(_) => FS_REMOVE_METHOD,
            Self::Copy(_) => FS_COPY_METHOD,
        }
    }

    pub(crate) fn expect_capability_discoveries(
        self,
    ) -> Result<DiscoverV2CapabilitiesResponse, DiscoveryError> {
        match self {
            Self::LoadCapabilityDiscoveries(discovery) => Ok(discovery),
            Self::PluginChangedDuringDiscovery => Err(DiscoveryError::PluginChanged),
            other => Err(
                crate::sandboxed_file_system::map_sandbox_error(unexpected_response(
                    "capabilities/loadDiscoveries",
                    other.operation(),
                ))
                .into(),
            ),
        }
    }

    pub(crate) fn expect_capability_roots_discover(
        self,
    ) -> Result<CapabilityRootsDiscoverResponse, JSONRPCErrorError> {
        match self {
            Self::DiscoverCapabilityRoots(response) => Ok(response),
            other => Err(unexpected_response(
                CAPABILITY_ROOTS_DISCOVER_METHOD,
                other.operation(),
            )),
        }
    }

    pub(crate) fn expect_read_file(self) -> Result<FsReadFileResponse, JSONRPCErrorError> {
        match self {
            Self::ReadFile(response) => Ok(response),
            other => Err(unexpected_response(FS_READ_FILE_METHOD, other.operation())),
        }
    }

    pub(crate) fn expect_write_file(self) -> Result<FsWriteFileResponse, JSONRPCErrorError> {
        match self {
            Self::WriteFile(response) => Ok(response),
            other => Err(unexpected_response(FS_WRITE_FILE_METHOD, other.operation())),
        }
    }

    pub(crate) fn expect_create_directory(
        self,
    ) -> Result<FsCreateDirectoryResponse, JSONRPCErrorError> {
        match self {
            Self::CreateDirectory(response) => Ok(response),
            other => Err(unexpected_response(
                FS_CREATE_DIRECTORY_METHOD,
                other.operation(),
            )),
        }
    }

    pub(crate) fn expect_get_metadata(self) -> Result<FsGetMetadataResponse, JSONRPCErrorError> {
        match self {
            Self::GetMetadata(response) => Ok(response),
            other => Err(unexpected_response(
                FS_GET_METADATA_METHOD,
                other.operation(),
            )),
        }
    }

    pub(crate) fn expect_get_metadata_batch(
        self,
    ) -> Result<FsGetMetadataBatchResponse, JSONRPCErrorError> {
        match self {
            Self::GetMetadataBatch(response) => Ok(response),
            other => Err(unexpected_response(
                FS_GET_METADATA_BATCH_METHOD,
                other.operation(),
            )),
        }
    }

    pub(crate) fn expect_canonicalize(self) -> Result<FsCanonicalizeResponse, JSONRPCErrorError> {
        match self {
            Self::Canonicalize(response) => Ok(response),
            other => Err(unexpected_response(
                FS_CANONICALIZE_METHOD,
                other.operation(),
            )),
        }
    }

    pub(crate) fn expect_read_directory(
        self,
    ) -> Result<FsReadDirectoryResponse, JSONRPCErrorError> {
        match self {
            Self::ReadDirectory(response) => Ok(response),
            other => Err(unexpected_response(
                FS_READ_DIRECTORY_METHOD,
                other.operation(),
            )),
        }
    }

    pub(crate) fn expect_walk(self) -> Result<FsWalkResponse, JSONRPCErrorError> {
        match self {
            Self::Walk(response) => Ok(response),
            other => Err(unexpected_response(FS_WALK_METHOD, other.operation())),
        }
    }

    pub(crate) fn expect_remove(self) -> Result<FsRemoveResponse, JSONRPCErrorError> {
        match self {
            Self::Remove(response) => Ok(response),
            other => Err(unexpected_response(FS_REMOVE_METHOD, other.operation())),
        }
    }

    pub(crate) fn expect_copy(self) -> Result<FsCopyResponse, JSONRPCErrorError> {
        match self {
            Self::Copy(response) => Ok(response),
            other => Err(unexpected_response(FS_COPY_METHOD, other.operation())),
        }
    }
}

fn unexpected_response(expected: &str, actual: &str) -> JSONRPCErrorError {
    internal_error(format!(
        "unexpected fs sandbox helper response: expected {expected}, got {actual}"
    ))
}

pub(crate) async fn run_direct_request(
    request: FsHelperRequest,
) -> Result<FsHelperPayload, JSONRPCErrorError> {
    let file_system = DirectFileSystem::SANDBOX_HELPER;
    match request {
        FsHelperRequest::LoadCapabilityDiscoveries {
            locations,
            warnings,
        } => match load_capability_discovery_batch(&file_system, &locations, warnings).await {
            Ok(response) => Ok(FsHelperPayload::LoadCapabilityDiscoveries(response)),
            Err(DiscoveryError::PluginChanged) => Ok(FsHelperPayload::PluginChangedDuringDiscovery),
            Err(DiscoveryError::Io(error)) => Err(map_fs_error(error)),
        },
        FsHelperRequest::DiscoverCapabilityRoots(params) => {
            let response = crate::discover_capability_roots(&file_system, params)
                .await
                .map_err(|error| invalid_request(error.to_string()))?;
            Ok(FsHelperPayload::DiscoverCapabilityRoots(response))
        }
        FsHelperRequest::Open(_) => Err(invalid_request(
            "opening a file requires descriptor handoff".to_string(),
        )),
        FsHelperRequest::ReadFile(params) => {
            let data = file_system
                .read_file(
                    &params.path,
                    ReadFileOptions {
                        follow_symlinks: params.follow_symlinks.unwrap_or(true),
                    },
                    /*sandbox*/ None,
                )
                .await
                .map_err(map_fs_error)?;
            Ok(FsHelperPayload::ReadFile(FsReadFileResponse {
                data_base64: STANDARD.encode(data),
            }))
        }
        FsHelperRequest::WriteFile(params) => {
            let bytes = STANDARD.decode(params.data_base64).map_err(|err| {
                invalid_request(format!(
                    "{FS_WRITE_FILE_METHOD} requires valid base64 dataBase64: {err}"
                ))
            })?;
            file_system
                .write_file(
                    &params.path,
                    bytes,
                    WriteFileOptions {
                        follow_symlinks: params.follow_symlinks.unwrap_or(true),
                    },
                    /*sandbox*/ None,
                )
                .await
                .map_err(map_fs_error)?;
            Ok(FsHelperPayload::WriteFile(FsWriteFileResponse {}))
        }
        FsHelperRequest::CreateDirectory(params) => {
            file_system
                .create_directory(
                    &params.path,
                    CreateDirectoryOptions {
                        recursive: params.recursive.unwrap_or(true),
                        follow_symlinks: params.follow_symlinks.unwrap_or(true),
                    },
                    /*sandbox*/ None,
                )
                .await
                .map_err(map_fs_error)?;
            Ok(FsHelperPayload::CreateDirectory(
                FsCreateDirectoryResponse {},
            ))
        }
        FsHelperRequest::GetMetadata(params) => {
            let metadata = file_system
                .get_metadata(
                    &params.path,
                    GetMetadataOptions {
                        follow_symlinks: params.follow_symlinks.unwrap_or(true),
                    },
                    /*sandbox*/ None,
                )
                .await
                .map_err(map_fs_error)?;
            Ok(FsHelperPayload::GetMetadata(FsGetMetadataResponse {
                is_directory: metadata.is_directory,
                is_file: metadata.is_file,
                is_symlink: metadata.is_symlink,
                size: metadata.size,
                created_at_ms: metadata.created_at_ms,
                modified_at_ms: metadata.modified_at_ms,
            }))
        }
        FsHelperRequest::GetMetadataBatch(params) => {
            let results = codex_file_system::resolve_metadata_batch(
                &file_system,
                &params.paths,
                GetMetadataOptions {
                    follow_symlinks: params.follow_symlinks.unwrap_or(true),
                },
                /*sandbox*/ None,
            )
            .await
            .map_err(map_fs_error)?;
            Ok(FsHelperPayload::GetMetadataBatch(encode_metadata_batch(
                results,
            )))
        }
        FsHelperRequest::Canonicalize(params) => {
            let path = file_system
                .canonicalize(&params.path, /*sandbox*/ None)
                .await
                .map_err(map_fs_error)?;
            Ok(FsHelperPayload::Canonicalize(FsCanonicalizeResponse {
                path,
            }))
        }
        FsHelperRequest::ReadDirectory(params) => {
            let entries = file_system
                .read_directory(&params.path, /*sandbox*/ None)
                .await
                .map_err(map_fs_error)?
                .into_iter()
                .map(|entry| FsReadDirectoryEntry {
                    file_name: entry.file_name,
                    is_directory: entry.is_directory,
                    is_file: entry.is_file,
                })
                .collect();
            Ok(FsHelperPayload::ReadDirectory(FsReadDirectoryResponse {
                entries,
            }))
        }
        FsHelperRequest::Walk(params) => {
            let outcome = file_system
                .walk(&params.path, params.options, /*sandbox*/ None)
                .await
                .map_err(map_fs_error)?;
            Ok(FsHelperPayload::Walk(outcome))
        }
        FsHelperRequest::Remove(params) => {
            file_system
                .remove(
                    &params.path,
                    RemoveOptions {
                        recursive: params.recursive.unwrap_or(true),
                        force: params.force.unwrap_or(true),
                        follow_symlinks: params.follow_symlinks.unwrap_or(true),
                    },
                    /*sandbox*/ None,
                )
                .await
                .map_err(map_fs_error)?;
            Ok(FsHelperPayload::Remove(FsRemoveResponse {}))
        }
        FsHelperRequest::Copy(params) => {
            file_system
                .copy(
                    &params.source_path,
                    &params.destination_path,
                    CopyOptions {
                        recursive: params.recursive,
                    },
                    /*sandbox*/ None,
                )
                .await
                .map_err(map_fs_error)?;
            Ok(FsHelperPayload::Copy(FsCopyResponse {}))
        }
    }
}

pub(crate) fn encode_metadata_batch(
    results: Vec<io::Result<crate::FileMetadata>>,
) -> FsGetMetadataBatchResponse {
    FsGetMetadataBatchResponse {
        results: results
            .into_iter()
            .map(|result| result.map_err(map_fs_error))
            .collect(),
    }
}

pub(crate) fn decode_metadata_batch(
    response: FsGetMetadataBatchResponse,
    expected: usize,
) -> io::Result<Vec<io::Result<crate::FileMetadata>>> {
    if response.results.len() != expected {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid metadata batch response",
        ));
    }
    Ok(response
        .results
        .into_iter()
        .map(|result| result.map_err(crate::sandboxed_file_system::map_sandbox_error))
        .collect())
}

pub(crate) fn map_fs_error(err: io::Error) -> JSONRPCErrorError {
    match err.kind() {
        io::ErrorKind::NotFound => not_found(err.to_string()),
        io::ErrorKind::InvalidInput | io::ErrorKind::PermissionDenied => {
            invalid_request(err.to_string())
        }
        _ => internal_error(err.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use codex_utils_path_uri::PathUri;
    use pretty_assertions::assert_eq;
    use serde_json::json;

    use super::*;

    #[test]
    fn helper_protocol_uses_path_uris() -> serde_json::Result<()> {
        let local_path =
            PathUri::from_host_native_path(std::env::current_dir().expect("cwd").join("file"))
                .expect("path URI");
        let paths = [
            local_path,
            PathUri::parse("file://server/share/file").expect("path URI"),
        ];

        for path in paths {
            let expected_path = path.to_string();

            let request = serde_json::to_value(FsHelperRequest::WriteFile(FsWriteFileParams {
                path: path.clone(),
                data_base64: String::new(),
                follow_symlinks: None,
                sandbox: None,
            }))?;
            assert_eq!(
                request,
                json!({
                    "operation": FS_WRITE_FILE_METHOD,
                    "params": {
                        "path": expected_path.as_str(),
                        "dataBase64": "",
                        "sandbox": null,
                    },
                }),
            );
            let request_path = request["params"]["path"]
                .as_str()
                .expect("request path should be a string");
            assert_eq!(request_path, expected_path);
            assert!(request_path.starts_with("file:"));

            let response = serde_json::to_value(FsHelperResponse::Ok(
                FsHelperPayload::Canonicalize(FsCanonicalizeResponse { path }),
            ))?;
            assert_eq!(
                response,
                json!({
                    "status": "ok",
                    "payload": {
                        "operation": FS_CANONICALIZE_METHOD,
                        "response": {
                            "path": expected_path.as_str(),
                        },
                    },
                }),
            );
            let response_path = response["payload"]["response"]["path"]
                .as_str()
                .expect("canonicalize response path should be a string");
            assert_eq!(response_path, expected_path);
            assert!(response_path.starts_with("file:"));
        }

        Ok(())
    }
}
