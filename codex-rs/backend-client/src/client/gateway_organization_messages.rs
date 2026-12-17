//! Announcements from a trusted management gateway, independent of inference auth.
use super::*;
use serde::Deserialize;

#[derive(Clone, Debug, Deserialize)]
pub struct GatewayOrganizationMessages {
    pub scope_id: String,
    pub messages: Vec<GatewayOrganizationMessage>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct GatewayOrganizationMessage {
    pub message_id: String,
    pub message_body: String,
    pub created_at: i64,
    pub archived_at: Option<i64>,
}

impl Client {
    pub async fn get_gateway_organization_messages(
        &self,
    ) -> Result<GatewayOrganizationMessages, RequestError> {
        let base = self.config_server_base_url.as_ref().ok_or_else(|| {
            RequestError::Other(anyhow::anyhow!("A management gateway must be configured"))
        })?;
        let url = format!("{}/v1/organization-messages", base.trim_end_matches('/'));
        let request = self
            .request(Method::GET, &url)
            .headers(self.headers().await?)
            .header(CACHE_CONTROL, HeaderValue::from_static("no-store"));
        let (body, content_type) = self.exec_request_detailed(request, "GET", &url).await?;
        self.decode_json(&url, &content_type, &body)
            .map_err(RequestError::from)
    }
}
