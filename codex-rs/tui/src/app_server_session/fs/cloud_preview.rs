//! Bind each clicked file to the computer and workspace that produced it.
//! Paths in Markdown never select a computer or grant access to a new root.

use super::AppServerFileSystem;
use super::MAX_SNAPSHOT_BYTES;
use super::resolve_preview_path;
use codex_app_server_client::AppServerPath;
use codex_app_server_client::AppServerRequestHandle;
use codex_protocol::ThreadId;
use codex_protocol::items::MessageFileEnvironment;
use codex_utils_path_uri::LegacyAppPathString;
use codex_utils_path_uri::PathUri;
use codex_utils_path_uri::RegisteredPath;
use color_eyre::Result;
use color_eyre::eyre::eyre;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ResolvedDocument {
    pub(crate) path: PathUri,
    pub(crate) cloud_root: Option<RegisteredPath>,
}

impl From<PathUri> for ResolvedDocument {
    fn from(path: PathUri) -> Self {
        Self {
            path,
            cloud_root: None,
        }
    }
}

impl AppServerFileSystem {
    pub(crate) async fn read_cloud_preview(
        &self,
        root: &RegisteredPath,
        path: &PathUri,
    ) -> Result<Vec<u8>> {
        let AppServerRequestHandle::Cloud(handle) = &self.request_handle else {
            return Err(eyre!("Cloud computer is no longer available."));
        };
        handle
            .read_file_preview(root, path, MAX_SNAPSHOT_BYTES as usize)
            .await
    }

    pub(crate) async fn resolve_document(
        &self,
        source: ThreadId,
        path: &AppServerPath,
        environment: Option<&MessageFileEnvironment>,
    ) -> Result<ResolvedDocument> {
        if matches!(self.request_handle, AppServerRequestHandle::Cloud(_)) {
            // Even a single current computer may differ from the one that wrote the reply.
            let environment = environment
                .ok_or_else(|| eyre!("This link does not identify a Cloud computer."))?;
            resolve_cloud_path(path, environment)
        } else {
            self.resolve_thread_file(source, path).await.map(Into::into)
        }
    }
}

fn resolve_cloud_path(
    path: &AppServerPath,
    environment: &MessageFileEnvironment,
) -> Result<ResolvedDocument> {
    // Early fileEnvironment records have roots but no cwd. Absolute links still
    // name their root unambiguously. Relative links need one base directory.
    let base = match (&environment.cwd, environment.workspace_roots.as_slice()) {
        (Some(cwd), _) | (None, [cwd]) => cwd.to_inferred_path_uri(),
        (None, _) => LegacyAppPathString::from_string(path.as_str()).to_inferred_path_uri(),
    }
    .ok_or_else(|| eyre!("Missing Cloud working directory."))?;
    let path = resolve_preview_path(path, &base)?;
    let root = environment
        .workspace_roots
        .iter()
        .filter_map(LegacyAppPathString::to_inferred_path_uri)
        .filter(|root| root.parent().is_some() && path != *root && path.starts_with(root))
        .max_by_key(|root| root.encoded_path().len())
        .ok_or_else(|| eyre!("File is outside this Cloud workspace."))?;
    let environment_id = environment.environment_id.clone();
    let cloud_root = Some(RegisteredPath::new(environment_id, root));
    Ok(ResolvedDocument { path, cloud_root })
}

#[cfg(test)]
#[path = "cloud_preview_tests.rs"]
mod tests;
