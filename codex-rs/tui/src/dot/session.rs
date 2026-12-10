//! Resolve task titles and statuses for structured attachments on the connected backend.
use codex_app_server_client::AppServerRequestHandle;
use codex_app_server_client::TypedRequestError;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::ThreadReadParams;
use codex_app_server_protocol::ThreadReadResponse;
use codex_app_server_protocol::ThreadStatus;
use codex_app_server_protocol::ThreadTurnsListParams;
use codex_app_server_protocol::TurnStatus;
use codex_app_server_protocol::TurnsPage;
use codex_protocol::ThreadId;
use uuid::Uuid;

const JSONRPC_INVALID_REQUEST: i64 = -32600;

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Link {
    pub id: ThreadId,
    pub title: String,
    pub state: &'static str,
}

pub(crate) async fn resolve(server: &AppServerRequestHandle, id: ThreadId) -> Link {
    let request = || RequestId::String(Uuid::new_v4().to_string());
    let result: Result<ThreadReadResponse, _> = server
        .request_typed(ClientRequest::ThreadRead {
            request_id: request(),
            params: ThreadReadParams {
                thread_id: id.to_string(),
                include_turns: false,
            },
        })
        .await;
    let mut link = Link {
        id,
        title: "Managed session".into(),
        state: "Status unavailable",
    };
    let thread = match result {
        Ok(response) if response.thread.id == id.to_string() => response.thread,
        Err(TypedRequestError::Server { source, .. }) if source.code == JSONRPC_INVALID_REQUEST => {
            link.state = "Unavailable in TUI";
            return link;
        }
        _ => return link,
    };
    if let Some(title) = thread
        .name
        .as_deref()
        .or_else(|| thread.preview.lines().next())
        .filter(|s| !s.is_empty())
    {
        link.title = crate::history_cell::sanitize_user_text(title.into()).into_owned();
    }
    link.state = match thread.status {
        ThreadStatus::Active { active_flags } if !active_flags.is_empty() => "Waiting on you",
        ThreadStatus::Active { .. } => "Running",
        ThreadStatus::SystemError => "Failed",
        ThreadStatus::Idle | ThreadStatus::NotLoaded => {
            let last: Result<TurnsPage, _> = server
                .request_typed(ClientRequest::ThreadTurnsList {
                    request_id: request(),
                    params: ThreadTurnsListParams {
                        thread_id: id.to_string(),
                        defer_images: false,
                        limit: Some(1),
                        cursor: None,
                        sort_direction: None,
                        items_view: None,
                    },
                })
                .await;
            match last
                .ok()
                .and_then(|r| r.data.into_iter().next())
                .map(|turn| turn.status)
            {
                Some(TurnStatus::Completed) => "Done",
                Some(TurnStatus::Failed) => "Failed",
                Some(TurnStatus::InProgress) => "Running",
                Some(TurnStatus::Interrupted) => "Interrupted",
                None => "Idle",
            }
        }
    };
    link
}
