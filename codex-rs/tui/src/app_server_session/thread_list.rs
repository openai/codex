//! Session listing and the TUI's hosted discovery scope.

use super::*;
use codex_app_server_protocol::ThreadListCwdFilter;

// Match desktop's hosted app-server discovery allowlist.
pub(crate) const CLOUD_ORIGINATORS: [&str; 2] = ["codex_cloud", "codex_work_cca"];

pub(crate) fn discovery_originators(handle: &AppServerRequestHandle) -> Option<Vec<String>> {
    matches!(handle, AppServerRequestHandle::Cloud(_))
        .then(|| CLOUD_ORIGINATORS.map(str::to_owned).into())
}

impl AppServerSession {
    pub(crate) async fn discover_threads(
        &mut self,
        mut params: ThreadListParams,
    ) -> Result<ThreadListResponse> {
        params.originators = discovery_originators(&self.request_handle);
        self.thread_list(params).await
    }

    pub(crate) async fn thread_list(
        &mut self,
        mut params: ThreadListParams,
    ) -> Result<ThreadListResponse> {
        loop {
            let request_id = self.next_request_id();
            let response = self
                .request_handle
                .request_typed(ClientRequest::ThreadList {
                    request_id,
                    params: params.clone(),
                })
                .await;
            if let Err(TypedRequestError::Server { source, .. }) = &response
                && matches!(
                    source.code,
                    JSONRPC_INVALID_REQUEST | JSONRPC_INVALID_PARAMS
                )
                && source.message.contains("invalid type: sequence")
                && source.message.contains("expected a string")
                && let Some(ThreadListCwdFilter::Many(cwds)) = &params.cwd
                && let Some(cwd) = cwds.first()
            {
                // Repository discovery puts the originally requested CWD first.
                params.cwd = Some(ThreadListCwdFilter::One(cwd.clone()));
                continue;
            }
            return response.wrap_err("thread/list failed during TUI session lookup");
        }
    }
}

#[cfg(test)]
#[path = "thread_list_tests.rs"]
mod tests;
