//! Gateway announcement delivery and local dismissal shared by Desktop and CLI.
use super::*;
use codex_app_server_protocol::DismissOrganizationMessageParams;
use codex_app_server_protocol::DismissOrganizationMessageResponse;
use codex_app_server_protocol::GatewayOrganizationMessageState;
use codex_backend_client::Client;
use codex_backend_client::GatewayOrganizationMessage;
use codex_config::ConfigServer;
use codex_config::ConfigServerResolution;
use codex_core::path_utils::write_atomically;
use codex_login::AuthRouteConfig;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;
use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io;
use std::path::Path;
use std::time::Duration;

impl AccountRequestProcessor {
    pub(super) async fn get_gateway_organization_messages(
        &self,
    ) -> Result<Option<GetWorkspaceMessagesResponse>, JSONRPCErrorError> {
        let config = self
            .config_manager
            .load_latest_config(/*fallback_cwd*/ None)
            .await
            .map_err(|error| config_load_error(&error))?;
        let layers = &config.config_layer_stack;
        let Some(server) = layers
            .requirements_toml()
            .config_server
            .as_ref()
            .filter(|_| layers.requirements().gateway_enrolled)
        else {
            return Ok(None);
        };
        let loader = self.config_manager.current_managed_config_loader();
        let messages = read(
            server,
            &config.codex_home,
            &config.auth_route_config(),
            loader.config_server_resolution(),
        )
        .await
        .map_err(|error| JSONRPCErrorError {
            data: Some(serde_json::json!({ "reason": "organizationMessageLoadFailed" })),
            ..internal_error(error.to_string())
        })?;
        Ok(Some(GetWorkspaceMessagesResponse {
            feature_enabled: true,
            gateway: Some(GatewayOrganizationMessageState {
                scope_id: messages.scope_id,
                dismissed_message_id: messages.dismissed_message_id,
            }),
            messages: messages
                .messages
                .into_iter()
                .map(|message| WorkspaceMessage {
                    message_id: message.message_id,
                    message_type: WorkspaceMessageType::Announcement,
                    message_body: message.message_body,
                    created_at: Some(message.created_at),
                    archived_at: message.archived_at,
                })
                .collect(),
        }))
    }

    pub(crate) async fn dismiss_organization_message(
        &self,
        params: DismissOrganizationMessageParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        dismiss(
            self.config_manager.codex_home(),
            &params.scope_id,
            &params.message_id,
        )
        .map_err(|error| internal_error(error.to_string()))?;
        Ok(Some(DismissOrganizationMessageResponse {}.into()))
    }
}

const LOAD_TIMEOUT: Duration = Duration::from_secs(10);
const STATE_FILE: &str = "organization-message-dismissals.json";

struct OrganizationMessages {
    scope_id: String,
    messages: Vec<GatewayOrganizationMessage>,
    dismissed_message_id: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Dismissal {
    message_id: String,
}

async fn read(
    config: &ConfigServer,
    codex_home: &Path,
    routes: &AuthRouteConfig,
    previous: Option<&ConfigServerResolution>,
) -> io::Result<OrganizationMessages> {
    tokio::time::timeout(LOAD_TIMEOUT, async {
        let (resolution, auth) = codex_cloud_config::config_server_auth_manager(
            config,
            codex_home.to_path_buf(),
            routes,
            previous,
        )
        .await?;
        let auth = auth.ok_or_else(|| {
            io::Error::other("Sign in to the management gateway to read announcements")
        })?;
        let mut request = auth.begin_request();
        let client = Client::for_config_endpoint(
            &resolution.resolved.base_url,
            routes.http_client_factory().clone(),
        );
        let mut attempt = 0;
        let response = loop {
            let credentials = request.credentials().await?;
            if credentials.authorization_id.is_none() {
                return Err(io::Error::other("Management gateway sign-in is required"));
            }
            let client = client
                .clone()
                .with_bearer_token(credentials.access_token)
                .map_err(|_| io::Error::other("Management gateway credentials are invalid"))?;
            match client.get_gateway_organization_messages().await {
                Ok(response) => break response,
                Err(error)
                    if attempt == 0 && error.is_unauthorized() && request.reject_credentials() =>
                {
                    attempt += 1;
                }
                Err(_) => return Err(io::Error::other("Could not load gateway announcements.")),
            }
        };
        let messages: Vec<_> = response
            .messages
            .into_iter()
            .filter(|message| message.archived_at.is_none())
            .collect();
        let invalid = response.scope_id.is_empty()
            || messages.len() > 1
            || messages.iter().any(|message| {
                message.message_id.is_empty() || message.message_body.trim().is_empty()
            });
        if invalid {
            return Err(io::Error::other(
                "The gateway returned invalid announcements",
            ));
        }
        let identity = serde_json::to_vec(&(
            resolution.resolved.base_url.trim_end_matches('/'),
            response.scope_id,
        ))?;
        let scope_id = format!("{:x}", Sha256::digest(identity));
        let dismissal = read_dismissals(codex_home)?.remove(&scope_id);
        let dismissed_message_id = dismissal
            .filter(|ack| {
                messages
                    .iter()
                    .any(|message| message.message_id == ack.message_id)
            })
            .map(|ack| ack.message_id);
        Ok(OrganizationMessages {
            scope_id,
            messages,
            dismissed_message_id,
        })
    })
    .await
    .map_err(|_| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            "Loading gateway announcements timed out.",
        )
    })?
}

/// Remember dismissal locally; no request to the gateway is needed to close a notice.
fn dismiss(codex_home: &Path, scope_id: &str, message_id: &str) -> io::Result<()> {
    std::fs::create_dir_all(codex_home)?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(codex_home.join("organization-message-dismissals.lock"))?;
    lock.try_lock()
        .map_err(|_| io::Error::other("Another Codex window is saving dismissal. Try again."))?;
    let mut saved = read_dismissals(codex_home)?;
    saved.insert(
        scope_id.to_owned(),
        Dismissal {
            message_id: message_id.to_owned(),
        },
    );
    write_atomically(
        &codex_home.join(STATE_FILE),
        &serde_json::to_string(&saved)?,
    )
}

fn read_dismissals(codex_home: &Path) -> io::Result<BTreeMap<String, Dismissal>> {
    match std::fs::read(codex_home.join(STATE_FILE)) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes).unwrap_or_default()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => Err(error),
    }
}
