//! Informational gateway announcements. The TUI presents these in its shared
//! dismissible banner; only explicit dismissal is saved through app-server.
use codex_app_server_client::AppServerRequestHandle;
use codex_app_server_client::TypedRequestError;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::DismissOrganizationMessageParams;
use codex_app_server_protocol::DismissOrganizationMessageResponse;
use codex_app_server_protocol::GetWorkspaceMessagesResponse;
use codex_app_server_protocol::RequestId;
use color_eyre::Result;
use uuid::Uuid;

pub(crate) async fn read(handle: AppServerRequestHandle) -> Result<GetWorkspaceMessagesResponse> {
    Ok(tokio::time::timeout(
        std::time::Duration::from_secs(/* secs */ 15),
        handle.request_typed(ClientRequest::GetWorkspaceMessages {
            request_id: RequestId::String(Uuid::new_v4().to_string()),
            params: None,
        }),
    )
    .await??)
}

pub(crate) fn is_gateway_response(response: &Result<GetWorkspaceMessagesResponse>) -> bool {
    match response {
        Ok(response) => response.gateway.is_some(),
        Err(error) => matches!(error.downcast_ref::<TypedRequestError>(),
            Some(TypedRequestError::Server { source, .. })
                if source.data.as_ref().and_then(|data| data.get("reason")).and_then(serde_json::Value::as_str)
                    == Some("organizationMessageLoadFailed")),
    }
}

pub(crate) fn pending(response: GetWorkspaceMessagesResponse) -> Option<Notice> {
    let gateway = response.gateway?;
    let message = response.messages.into_iter().find(|message| {
        message.archived_at.is_none()
            && gateway.dismissed_message_id.as_deref() != Some(message.message_id.as_str())
    })?;
    Some(Notice {
        params: DismissOrganizationMessageParams {
            scope_id: gateway.scope_id,
            message_id: message.message_id,
        },
        body: message
            .message_body
            .chars()
            .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
            .collect(),
        presented: false,
        dismissed: false,
    })
}

pub(crate) struct Notice {
    pub(crate) params: DismissOrganizationMessageParams,
    pub(crate) body: String,
    pub(crate) presented: bool,
    pub(crate) dismissed: bool,
}

pub(crate) async fn dismiss(
    handle: AppServerRequestHandle,
    params: DismissOrganizationMessageParams,
) -> Result<()> {
    let _: DismissOrganizationMessageResponse = handle
        .request_typed(ClientRequest::DismissOrganizationMessage {
            request_id: RequestId::String(Uuid::new_v4().to_string()),
            params,
        })
        .await?;
    Ok(())
}
