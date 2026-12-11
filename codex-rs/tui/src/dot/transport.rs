//! Read and write the signed-in user's primary Dot messaging room.
//! Room messages have independent identities from app-server turns. Retrying one send
//! must reuse its request ID, even if the previous response was lost.
//! HTTP room receipts include unread members; only receipts with a cursor enter live state.

#[path = "upload.rs"]
mod upload;
pub(crate) use upload::MAX_IMAGE_BYTES;
pub(crate) use upload::MAX_IMAGES;
pub(crate) use upload::Preview;
pub(crate) use upload::PreviewDecoder;
pub(crate) use upload::ReceivedFile;
pub(crate) use upload::RetryDeadline;
pub(crate) use upload::UploadedImage;
pub(crate) use upload::is_image_type;
pub(crate) mod automation;
pub(crate) mod catalog;
use crate::legacy_core::config::Config;
use anyhow::Context as _;
use anyhow::Result;
use anyhow::bail;
use anyhow::ensure;
use axum::http::HeaderMap;
use chrono::DateTime;
use chrono::Utc;
use codex_app_server_client::AppServerRequestHandle;
use codex_app_server_protocol::AuthMode;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::GetAuthStatusParams;
use codex_app_server_protocol::GetAuthStatusResponse;
use codex_app_server_protocol::RequestId;
use codex_backend_client::AccountsCheckResponse;
use codex_http_client::ClientRouteClass;
use codex_http_client::RequestBuilder;
use codex_http_client::RouteAwareClientPool;
use codex_login::CodexAuth;
use codex_login::TokenData;
use codex_login::token_data::parse_chatgpt_account_user_id;
use codex_login::token_data::parse_chatgpt_jwt_claims;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::json;
use std::sync::Arc;
use tokio::sync::OnceCell;
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
#[error("The signed-in account changed. Reopen /dot")]
pub(crate) struct LoginChanged;

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct RoomUnavailable(&'static str);

#[derive(Debug, thiserror::Error)]
#[error("Dot messaging returned HTTP {0}")]
pub(crate) struct ResponseError(pub axum::http::StatusCode);

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ReactionDelivery {
    Confirmed,
    Unconfirmed,
}

#[derive(Clone, Deserialize)]
pub(crate) struct Profile {
    pub id: String,
    pub display_name: String,
    pub messaging_room_id: String,
}

#[derive(Deserialize)]
struct Member {
    account_user_id: String,
    aeon_id: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct Receipt {
    pub account_user_id: String,
    pub last_read_at: DateTime<Utc>,
    pub read_cursor_updated_at: Option<DateTime<Utc>>,
}

#[derive(Deserialize)]
struct RoomReceipt {
    account_user_id: String,
    last_read_at: Option<DateTime<Utc>>,
    read_cursor_updated_at: Option<DateTime<Utc>>,
}

#[derive(Deserialize)]
struct Room {
    id: String,
    aeon_id: String,
    membership_status: Option<String>,
    members: Vec<Member>,
    #[serde(default)]
    read_receipts: Vec<RoomReceipt>,
    last_read_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Default, Deserialize, PartialEq, Eq)]
pub(crate) struct Content {
    pub text: Option<String>,
    #[serde(default, deserialize_with = "deserialize_attachments")]
    pub attachments: Vec<Attachment>,
}

#[derive(Clone, Default, Deserialize, PartialEq, Eq)]
pub(crate) struct FileInfo {
    #[serde(default, deserialize_with = "optional_file_field")]
    pub mime_type: Option<String>,
    #[serde(default, deserialize_with = "optional_file_field")]
    pub name: Option<String>,
}

// A malformed hint must not discard the attachment or its working file ID.
fn optional_file_field<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<String>, D::Error> {
    Ok(match serde_json::Value::deserialize(d)? {
        serde_json::Value::String(value) => Some(value),
        _ => None,
    })
}

#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum Attachment {
    File {
        file_id: Option<String>,
        file: Option<FileInfo>,
        #[serde(skip)]
        preview: Option<Preview>,
    },
    Thread {
        thread_id: String,
    },
    #[serde(skip)]
    Automation {
        id: automation::Id,
        label: Option<automation::Label>,
    },
    #[serde(other)]
    Other,
}

fn deserialize_attachments<'de, D>(
    deserializer: D,
) -> std::result::Result<Vec<Attachment>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let attachments = serde_json::Value::deserialize(deserializer)?;
    Ok(attachments
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            if entry["type"] == "widget" {
                automation::review(entry).map(|id| Attachment::Automation { id, label: None })
            } else {
                Attachment::deserialize(entry).ok()
            }
        })
        .collect())
}

impl Content {
    pub(crate) fn sanitized_text(&self) -> std::borrow::Cow<'_, str> {
        crate::history_cell::sanitize_user_text(self.text.as_deref().unwrap_or_default().into())
    }

    pub(crate) fn has_files(&self) -> bool {
        self.attachments
            .iter()
            .any(|a| matches!(a, Attachment::File { .. }))
    }

    pub(crate) fn has_body(&self) -> bool {
        !self.sanitized_text().trim().is_empty()
            || self.has_files()
            || self.thread_ids().next().is_some()
    }

    pub(crate) fn automation_ids(&self) -> impl Iterator<Item = &automation::Id> {
        self.attachments
            .iter()
            .filter_map(|attachment| match attachment {
                Attachment::Automation { id, .. } => Some(id),
                Attachment::File { .. } | Attachment::Thread { .. } | Attachment::Other => None,
            })
    }

    pub(crate) fn thread_ids(&self) -> impl Iterator<Item = codex_protocol::ThreadId> + '_ {
        self.attachments
            .iter()
            .filter_map(|attachment| match attachment {
                Attachment::Thread { thread_id } => {
                    codex_protocol::ThreadId::from_string(thread_id).ok()
                }
                Attachment::File { .. } | Attachment::Automation { .. } | Attachment::Other => None,
            })
    }
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
pub(crate) struct ReplyTo {
    #[serde(skip)]
    pub composer_author: Option<String>,
    #[serde(skip)]
    pub composer_root: Option<String>,
    pub message_id: String,
    #[serde(default)]
    pub message: Option<ReplyPreview>,
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
pub(crate) struct ReplyPreview {
    pub account_user_id: Option<String>,
    pub content: Option<Content>,
    pub updated_at: Option<DateTime<Utc>>,
    pub deleted_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
pub(crate) struct Message {
    pub reply_to: Option<ReplyTo>,
    pub reply_root_message_id: Option<String>,
    pub id: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: Option<DateTime<Utc>>,
    pub role: String,
    pub account_user_id: Option<String>,
    pub request_id: Option<String>,
    #[serde(default)]
    pub content: Content,
    pub deleted_at: Option<DateTime<Utc>>,
    pub reactions: Option<std::collections::BTreeMap<String, String>>,
}

impl Message {
    pub(crate) fn is_participant_message(&self, viewer: &str, member: &str) -> bool {
        self.role == "user"
            && self.deleted_at.is_none()
            && self
                .account_user_id
                .as_deref()
                .is_some_and(|sender| sender == viewer || sender == member)
    }
}

pub(crate) const MESSAGE_PAGE_SIZE: usize = 20;

#[derive(Deserialize)]
pub(crate) struct Page {
    pub items: Vec<Message>,
    pub(crate) prev_cursor: Option<String>,
    pub(crate) next_cursor: Option<String>,
}
impl Page {
    pub(crate) fn older(&self) -> Option<String> {
        self.prev_cursor.clone().or_else(|| {
            (self.items.len() == MESSAGE_PAGE_SIZE)
                .then(|| self.items.first().map(|message| message.id.clone()))
                .flatten()
        })
    }
}

pub(crate) struct Snapshot {
    pub viewer: String,
    pub dot_member: String,
    pub receipt: Option<Receipt>,
    pub viewer_read: Option<DateTime<Utc>>,
    pub page: Page,
}

#[derive(PartialEq, Eq)]
enum Viewer {
    Personal(String),
    Workspace(String),
}

#[derive(Clone)]
pub(crate) struct Client {
    pub(super) connector: codex_websocket_client::WebSocketConnector,
    http: RouteAwareClientPool,
    downloads: RouteAwareClientPool,
    base: String,
    auth_config: codex_login::AuthConfig,
    auth: CodexAuth,
    viewer: Arc<OnceCell<Viewer>>,
}

/// Both parts are needed to identify a user across independently refreshed tokens.
fn identity(login: &TokenData) -> Option<(&str, &str)> {
    let account = login.account_id.as_deref()?;
    let user = login.id_token.chatgpt_user_id.as_deref()?;
    (!account.is_empty() && account.trim() == account && !user.is_empty() && user.trim() == user)
        .then_some((account, user))
}

/// A local app-server can retain an earlier access token after the CLI refreshes.
fn matches_local_login(local: &TokenData, status: &GetAuthStatusResponse) -> bool {
    let Some(token) = status
        .auth_token
        .as_deref()
        .filter(|token| !token.is_empty())
    else {
        return false;
    };
    if status.auth_method != Some(AuthMode::Chatgpt) {
        return false;
    }
    if token == local.access_token {
        return true;
    }
    token_matches_identity(local, token)
}

fn token_matches_identity(local: &TokenData, token: &str) -> bool {
    let Some((account, user)) = identity(local) else {
        return false;
    };
    parse_chatgpt_jwt_claims(token).is_ok_and(|claims| {
        !claims.is_fedramp_account()
            && claims.chatgpt_account_id.as_deref() == Some(account)
            && claims.chatgpt_user_id.as_deref() == Some(user)
    })
}

impl Client {
    pub async fn connect(config: &Config, server: &AppServerRequestHandle) -> Result<Self> {
        let auth = config
            .auth_config()
            .load_auth(/*enable_codex_api_key_env*/ false)
            .await?
            .context("Sign in with ChatGPT to open your Dot")?;
        if !matches!(auth, CodexAuth::Chatgpt(_)) || auth.is_fedramp_account() {
            bail!("Dot conversation requires a local ChatGPT login");
        }
        let client = Self {
            connector:codex_websocket_client::WebSocketConnector::new(&config.http_client_factory())?,
            http: RouteAwareClientPool::with_chatgpt_cloudflare_cookies_without_redirects_or_request_logging(
                config.http_client_factory(), ClientRouteClass::Api),
            downloads: RouteAwareClientPool::new_without_redirects_or_request_logging(
                config.http_client_factory(), ClientRouteClass::Other),
            base: config.chatgpt_base_url.trim_end_matches('/').to_string(),
            auth_config: config.auth_config(),
            auth,
            viewer: Arc::default(),
        };
        client.check_server_login(server).await?;
        Ok(client)
    }

    /// Reuse the room's verified viewer so a token refresh does not require
    /// another account lookup. Both the server and current local login must
    /// still match the account that opened the room.
    pub(crate) async fn recheck_login(
        &self,
        config: &Config,
        server: &AppServerRequestHandle,
    ) -> Result<()> {
        self.check_server_login(server).await?;
        let mut client = self.clone();
        client.auth_config = config.auth_config();
        client.current_auth().await.map(drop)
    }

    async fn check_server_login(&self, server: &AppServerRequestHandle) -> Result<()> {
        let status: GetAuthStatusResponse = server
            .request_typed(ClientRequest::GetAuthStatus {
                request_id: RequestId::String(Uuid::new_v4().to_string()),
                params: GetAuthStatusParams {
                    include_token: Some(true),
                    refresh_token: Some(false),
                },
            })
            .await
            .context("Could not check the active account")?;
        if status.requires_openai_auth == Some(false) {
            bail!("The active model provider does not expose the app-server's ChatGPT login");
        }
        self.verify_server_membership(&status).await
    }

    async fn verify_server_membership(&self, status: &GetAuthStatusResponse) -> Result<()> {
        let local = self.auth.get_token_data()?;
        if !matches_local_login(&local, status) {
            bail!("Dot conversation requires a matching local ChatGPT login");
        }
        let token = status.auth_token.as_deref().ok_or(LoginChanged)?;
        if token != local.access_token {
            let account = local.account_id.as_deref().ok_or(LoginChanged)?;
            let membership = parse_chatgpt_account_user_id(token, account).ok().flatten();
            if membership != self.auth.get_chatgpt_account_user_id()
                && !matches!(self.viewer().await?, Viewer::Personal(_))
            {
                return Err(LoginChanged.into());
            }
        }
        Ok(())
    }

    /// A queued worker can finish without taking a snapshot. Only a verified
    /// room for this login can tell it whether a rotated membership matters.
    pub(crate) fn reuse_viewer(&mut self, room: &Self) {
        if self.viewer.get().is_none()
            && room.viewer.get().is_some()
            && self.base == room.base
            && self.same_login(room)
        {
            self.viewer = Arc::clone(&room.viewer);
        }
    }

    pub fn same_login(&self, other: &Self) -> bool {
        match (self.viewer.get(), other.viewer.get()) {
            (Some(left), Some(right)) if left != right => false,
            (None, Some(_)) => other.matches_identity(&self.auth),
            _ => self.matches_identity(&other.auth),
        }
    }

    fn matches_identity(&self, auth: &CodexAuth) -> bool {
        let (Ok(opened), Ok(current)) = (self.auth.get_token_data(), auth.get_token_data()) else {
            return false;
        };
        if opened.account_id != current.account_id {
            return false;
        }
        let previous = identity(&opened);
        let next = identity(&current);
        if previous.is_some() || next.is_some() {
            return previous == next
                && (opened.access_token == current.access_token
                    || (token_matches_identity(&opened, &opened.access_token)
                        && token_matches_identity(&current, &current.access_token)
                        && (matches!(self.viewer.get(), Some(Viewer::Personal(_)))
                            || self.auth.get_chatgpt_account_user_id()
                                == auth.get_chatgpt_account_user_id())));
        }
        // Owner IDs and legacy tokens must never override a conflicting user claim.
        if opened
            .id_token
            .chatgpt_user_id
            .as_ref()
            .zip(current.id_token.chatgpt_user_id.as_ref())
            .is_some_and(|(old, new)| old != new)
        {
            return false;
        }
        if let Some(owner) = opened
            .login_owner_id
            .as_deref()
            .filter(|id| !id.trim().is_empty())
        {
            return current.login_owner_id.as_deref() == Some(owner);
        }
        (!opened.access_token.trim().is_empty() && opened.access_token == current.access_token)
            || (opened.login_owner_id.is_none()
                && current.login_owner_id.is_none()
                && !opened.refresh_token.trim().is_empty()
                && opened.refresh_token == current.refresh_token)
    }

    async fn current_auth(&self) -> Result<CodexAuth> {
        let current = self
            .auth_config
            .load_auth(/*enable_codex_api_key_env*/ false)
            .await?
            .ok_or(LoginChanged)?;
        if !matches!(current, CodexAuth::Chatgpt(_))
            || current.is_fedramp_account()
            || !self.matches_identity(&current)
        {
            return Err(LoginChanged.into());
        }
        Ok(current)
    }

    pub(crate) async fn check_login(&self) -> Result<()> {
        // The last check runs during event dispatch. A locked keyring should
        // withhold history without stalling input or discarding parked drafts.
        tokio::time::timeout(std::time::Duration::from_secs(1), self.current_auth())
            .await
            .context("Timed out verifying your Dot login")?
            .map(drop)
    }

    async fn auth_headers(&self) -> Result<HeaderMap> {
        let current = self.current_auth().await?;
        Ok(codex_model_provider::auth_provider_from_auth(&current).to_auth_headers()?)
    }

    async fn authenticated(
        &self,
        request: RequestBuilder,
    ) -> Result<codex_http_client::HttpResponse> {
        let response = self.send_authenticated(request).await?;
        let status = response.status();
        ensure!(status.is_success(), ResponseError(status));
        Ok(response)
    }

    async fn send_authenticated(
        &self,
        request: RequestBuilder,
    ) -> Result<codex_http_client::HttpResponse> {
        let response = request
            .headers(self.auth_headers().await?)
            .header(
                "User-Agent",
                codex_login::default_client::get_codex_user_agent(),
            )
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("Could not reach Dot messaging"))?;
        let status = response.status();
        if matches!(status.as_u16(), 403 | 404 | 410) {
            return Err(RoomUnavailable("This Dot is unavailable.").into());
        }
        Ok(response)
    }

    pub(super) async fn presence(
        &self,
        room: &str,
    ) -> Result<(String, codex_http_client::HttpResponse)> {
        let mut response = self
            .authenticated(
                self.http
                    .post(format!("{}/messaging/rooms/{room}/live", self.base))
                    .header("Accept", "text/event-stream"),
            )
            .await?;
        let mut buffer = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            buffer.extend_from_slice(&chunk);
            if buffer.len() > 16384 {
                break;
            }
            for line in buffer
                .split_inclusive(|byte| *byte == b'\n')
                .filter(|line| line.ends_with(b"\n"))
            {
                let Some(data) = line.strip_prefix(b"data:") else {
                    continue;
                };
                let Ok(value) = serde_json::from_slice::<serde_json::Value>(data) else {
                    continue;
                };
                if value["type"] == "calpico-room-live-ready"
                    && value["version"] == 1
                    && value["room_id"] == room
                    && let Some(id) = value["subscription_id"].as_str()
                {
                    return Ok((id.to_owned(), response));
                }
            }
        }
        bail!("Room activity unavailable")
    }

    async fn json<T: DeserializeOwned>(&self, request: RequestBuilder) -> Result<T> {
        self.json_with_timeout(request, std::time::Duration::from_secs(15))
            .await
    }
    async fn json_with_timeout<T: DeserializeOwned>(
        &self,
        request: RequestBuilder,
        timeout: std::time::Duration,
    ) -> Result<T> {
        let response = self.authenticated(request.timeout(timeout)).await?;
        response
            .json()
            .await
            .map_err(|_| anyhow::anyhow!("Unexpected Dot messaging response"))
    }

    pub(super) fn accepts_socket(&self, url: &url::Url) -> bool {
        url.scheme() == "wss"
            || url.scheme() == "ws"
                && url.host_str().is_some_and(|host| {
                    host.parse::<std::net::IpAddr>()
                        .is_ok_and(|ip| ip.is_loopback())
                })
                && url::Url::parse(&self.base).is_ok_and(|base| {
                    base.host() == url.host()
                        && base.port_or_known_default() == url.port_or_known_default()
                })
    }

    pub(super) async fn socket_url(&self) -> Result<String> {
        #[derive(Deserialize)]
        struct Socket {
            websocket_url: String,
        }
        let socket: Socket = self
            .json(self.http.get(format!("{}/celsius/ws/user", self.base)))
            .await?;
        Ok(socket.websocket_url)
    }

    async fn named_entry(&self, id: &str) -> Result<catalog::Entry> {
        let mut url = url::Url::parse(&self.base)?;
        url.path_segments_mut()
            .map_err(|_| anyhow::anyhow!("Invalid Dot service URL"))?
            .extend(["tbo", id]);
        let entry: catalog::Entry = self.json(self.http.get(url)).await?;
        ensure!(id == entry.id, "The selected Dot changed");
        Ok(entry)
    }

    pub(crate) async fn resolve_named_dot(&self, id: &str) -> Result<Profile> {
        self.resolve_room(self.named_entry(id).await?).await
    }

    pub(crate) async fn primary(&self) -> Result<Option<Profile>> {
        let Some(entry) = self.primary_entry().await? else {
            return Ok(None);
        };
        Ok(Some(self.resolve_room(entry).await?))
    }

    async fn resolve_room(&self, entry: catalog::Entry) -> Result<Profile> {
        let room = if entry.shared() {
            #[derive(Deserialize)]
            struct ViewerRoom {
                id: String,
            }
            let mut url = url::Url::parse(&self.base)?;
            url.path_segments_mut()
                .map_err(|_| anyhow::anyhow!("Invalid Dot service URL"))?
                .extend(["messaging", "dots", &entry.id, "dm"]);
            let response: ViewerRoom = self.json(self.http.post(url)).await?;
            response.id
        } else {
            entry
                .messaging_room_id
                .context("This Dot has no messaging room")?
        };
        Uuid::parse_str(&room).context("Invalid Dot room identifier")?;
        Ok(Profile {
            id: entry.id,
            display_name: entry.display_name,
            messaging_room_id: room,
        })
    }

    fn message_page(&self, room: &str, limit: usize) -> RequestBuilder {
        self.http
            .get(format!("{}/messaging/rooms/{room}/messages", self.base))
            .query(&[("limit", limit)])
    }

    pub(crate) async fn page(&self, room: &str, before: Option<&str>) -> Result<Page> {
        self.json(
            self.message_page(room, MESSAGE_PAGE_SIZE)
                .query(&[("before", before)]),
        )
        .await
    }

    pub(crate) async fn reply_page(
        &self,
        room: &str,
        root: &str,
        before: Option<&str>,
    ) -> Result<Page> {
        self.json(
            self.message_page(room, MESSAGE_PAGE_SIZE)
                .query(&[("reply_root_message_id", root)])
                .query(&[("before", before)]),
        )
        .await
    }

    pub async fn after(&self, room: &str, after: &str) -> Result<Page> {
        self.json(
            self.message_page(room, MESSAGE_PAGE_SIZE)
                .query(&[("after", after)]),
        )
        .await
    }

    pub async fn react(
        &self,
        room: &str,
        message: &str,
        emoji: Option<&str>,
    ) -> Result<ReactionDelivery> {
        let mut url = url::Url::parse(&self.base)?;
        url.path_segments_mut()
            .map_err(|_| anyhow::anyhow!("Invalid messaging endpoint"))?
            .pop_if_empty()
            .extend(["messaging", "rooms", room, "messages", message, "reactions"]);
        let request = match emoji {
            Some(emoji) => self.http.post(url).json(&json!({"reaction": emoji})),
            None => self.http.delete(url),
        };
        let response = self
            .send_authenticated(request.timeout(std::time::Duration::from_secs(15)))
            .await?;
        let status = response.status();
        if status.is_success() {
            return Ok(ReactionDelivery::Confirmed);
        }
        // This POST committed the reaction but the Dot hasn't confirmed receiving it.
        if status == axum::http::StatusCode::SERVICE_UNAVAILABLE
            && emoji.is_some()
            && let Ok(body) = response.json::<serde_json::Value>().await
            && body["detail"]["code"] == "aeon_reaction_delivery_unconfirmed"
            && body["detail"]["message_id"] == message
        {
            return Ok(ReactionDelivery::Unconfirmed);
        }
        Err(ResponseError(status).into())
    }

    pub async fn mark_read(&self, room: &str, at: DateTime<Utc>) -> Result<()> {
        self.authenticated(
            self.http
                .post(format!("{}/messaging/rooms/{room}/read", self.base))
                .json(&json!({"last_read_at":at})),
        )
        .await?;
        Ok(())
    }

    pub async fn typing(&self, room: &str) -> Result<()> {
        self.authenticated(self.http.post(format!(
            "{}/messaging/rooms/{room}/responding_heartbeat",
            self.base
        )))
        .await?;
        Ok(())
    }

    /// Messaging uses the global user in personal accounts and the membership in
    /// workspaces, even when the selected Dot itself is personal.
    async fn viewer(&self) -> Result<&Viewer> {
        self.viewer
            .get_or_try_init(|| async {
                let unknown = || RoomUnavailable("Could not verify the signed-in Dot viewer");
                let login = self.auth.get_token_data()?;
                let (account, user) = identity(&login).ok_or_else(unknown)?;
                if !token_matches_identity(&login, &login.access_token) {
                    return Err(unknown().into());
                }
                let inventory: AccountsCheckResponse = self
                    .json(self.http.get(format!("{}/wham/accounts/check", self.base)))
                    .await
                    .map_err(|error| {
                        if error.is::<RoomUnavailable>() {
                            // An unavailable account inventory does not revoke a room.
                            anyhow::anyhow!("Could not verify the selected Dot account")
                        } else {
                            error
                        }
                    })?;
                let mut matches = inventory
                    .accounts
                    .iter()
                    .filter(|entry| entry.id == account);
                let selected = matches.next().ok_or_else(unknown)?;
                if !inventory.inventory_complete
                    || matches.next().is_some()
                    || selected.is_deactivated
                    || selected.is_government_workspace()
                    || selected.can_access_with_session == Some(false)
                {
                    return Err(unknown().into());
                }
                match selected.structure.as_str() {
                    "personal" => Ok(Viewer::Personal(user.to_owned())),
                    "workspace" => self
                        .auth
                        .get_chatgpt_account_user_id()
                        .map(Viewer::Workspace)
                        .ok_or_else(|| unknown().into()),
                    _ => Err(unknown().into()),
                }
            })
            .await
    }

    pub async fn snapshot(
        &self,
        profile: &Profile,
        since: Option<DateTime<Utc>>,
    ) -> Result<Snapshot> {
        let id = &profile.messaging_room_id;
        Uuid::parse_str(id).context("Invalid Dot room identifier")?;
        let (room, mut page, expected): (Room, Page, _) = tokio::try_join!(
            self.json(self.http.get(format!("{}/messaging/rooms/{id}", self.base))),
            self.page(id, /*before*/ None),
            self.viewer()
        )?;
        if &room.id != id || room.aeon_id != profile.id {
            return Err(RoomUnavailable("The selected Dot room changed").into());
        }
        if room.membership_status.as_deref() != Some("active") {
            return Err(RoomUnavailable("This Dot is unavailable.").into());
        }
        let mut humans = room.members.iter().filter(|m| m.aeon_id.is_none());
        let viewer = humans
            .next()
            .ok_or(RoomUnavailable("The viewer is missing from the room"))?
            .account_user_id
            .clone();
        let (Viewer::Personal(expected) | Viewer::Workspace(expected)) = expected;
        if &viewer != expected || humans.next().is_some() {
            return Err(RoomUnavailable("The room belongs to another viewer").into());
        }
        let dot_member = room
            .members
            .into_iter()
            .find(|m| m.aeon_id.as_ref() == Some(&profile.id))
            .ok_or(RoomUnavailable("The Dot is missing from the selected room"))?
            .account_user_id;
        let receipt = room
            .read_receipts
            .into_iter()
            .filter_map(|receipt| {
                Some(Receipt {
                    account_user_id: receipt.account_user_id,
                    last_read_at: receipt.last_read_at?,
                    read_cursor_updated_at: receipt.read_cursor_updated_at,
                })
            })
            .find(|r| r.account_user_id == dot_member);
        if let Some(since) = since {
            let mut oldest = page.items.iter().map(|message| message.created_at).min();
            let mut before = page.older();
            let mut visited = std::collections::HashSet::new();
            // Include the entire boundary timestamp, even if the cached message was deleted.
            while oldest.is_none_or(|at| at >= since)
                && let Some(cursor) = before.take()
            {
                if !visited.insert(cursor.clone()) {
                    bail!("Dot history repeated an older page cursor");
                }
                let earlier = self.page(id, Some(&cursor)).await?;
                oldest = oldest
                    .into_iter()
                    .chain(earlier.items.iter().map(|message| message.created_at))
                    .min();
                before = earlier.older();
                page.items.extend(earlier.items);
            }
            page.prev_cursor = before;
        }
        self.check_login().await?;
        Ok(Snapshot {
            viewer,
            dot_member,
            receipt,
            viewer_read: room.last_read_at,
            page,
        })
    }

    pub async fn send(
        &self,
        room: &str,
        request_id: Uuid,
        text: &str,
        images: &[UploadedImage],
        reply_to: Option<&str>,
    ) -> Result<Message> {
        let attachments = images
            .iter()
            .map(|image| json!({"type":"file","file_id":image.id}))
            .collect::<Vec<_>>();
        let mut body = json!({"content": {"text":text,"attachments":attachments}, "request_id":request_id,"idempotency_token": request_id});
        if let Some(parent) = reply_to {
            body["reply_to"] = json!({"message_id":parent});
        }
        let request = request_id.to_string();
        let matches_request = |message: &Message| message.request_id.as_deref() == Some(&request);
        let error = match self
            .json::<Message>(
                self.http
                    .post(format!("{}/messaging/rooms/{room}/messages", self.base))
                    .json(&body),
            )
            .await
        {
            Ok(message) if matches_request(&message) => return Ok(message),
            Ok(_) => anyhow::anyhow!("Could not verify the send acknowledgement"),
            Err(error) => error,
        };
        self.page(room, /*before*/ None)
            .await
            .ok()
            .and_then(|page| page.items.into_iter().find(matches_request))
            .ok_or(error)
    }
}
#[cfg(test)]
#[path = "transport_tests.rs"]
mod tests;
