//! Gateway credentials and their delivery alongside the provider's primary authentication.

use codex_client::CHATGPT_ACCOUNT_ID_HEADER;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fmt;

use codex_http_client::validate_endpoint_url;
use http::header::HeaderName;
use http::header::HeaderValue;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;

use crate::CredentialExportConfig;
use crate::ModelProviderInfo;
use crate::OAuthCredentialsStore;

// Reserve authentication, routing/framing, and internal protocol headers.
const RESERVED_GATEWAY_OAUTH_HEADERS: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "cookie",
    "host",
    "content-length",
    "transfer-encoding",
    "connection",
    "upgrade",
    CHATGPT_ACCOUNT_ID_HEADER,
];
const RESERVED_GATEWAY_OAUTH_HEADER_PREFIXES: &[&str] =
    &["x-codex-", "x-openai-", "sec-websocket-"];

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq, JsonSchema)]
#[serde(
    untagged,
    deny_unknown_fields,
    expecting = "choose one gateway credential source: credential_export, OAuth settings (authorization_url, token_url, and client_id), or a table of named OAuth settings"
)]
pub enum GatewayOAuthConfig {
    OAuth(GatewayOAuthSettings),
    /// All named sign-ins are required. Each supplies a different request header.
    Named(BTreeMap<String, GatewayOAuthSettings>),
    Export {
        /// Command that prints a gateway access token.
        credential_export: CredentialExportConfig,
        #[serde(default)]
        delivery: GatewayOAuthDelivery,
        /// Custom header for the model provider's selected credential when the gateway uses Authorization.
        #[serde(skip_serializing_if = "Option::is_none")]
        openai_delivery: Option<Box<OpenAiDelivery>>,
    },
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GatewayOAuthSettings {
    pub authorization_url: String,
    /// Optional device endpoint used when the terminal cannot open a browser for gateway sign-in.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_authorization_url: Option<String>,
    pub token_url: String,
    pub client_id: String,
    pub resource: Option<String>,
    #[serde(default)]
    pub scopes: Vec<String>,
    pub redirect_port: Option<u16>,
    /// Where Codex stores this gateway's OAuth credentials. Defaults to the keyring-backed store.
    #[serde(default, skip_serializing_if = "is_keyring")]
    pub credentials_store: OAuthCredentialsStore,
    /// Omit to send the gateway token via the Authorization header
    #[serde(default)]
    pub delivery: GatewayOAuthDelivery,
    /// Custom header for the model provider's selected credential when the gateway uses Authorization.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub openai_delivery: Option<Box<OpenAiDelivery>>,
}

// Preserve the serialized provider and model cache identity for the default store.
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "Serde passes a reference to skip_serializing_if predicates"
)]
fn is_keyring(store: &OAuthCredentialsStore) -> bool {
    *store == OAuthCredentialsStore::Keyring
}

impl fmt::Debug for GatewayOAuthConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GatewayOAuthConfig").finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum GatewayOAuthDelivery {
    Header {
        name: String,
        #[serde(default = "bearer_scheme")]
        scheme: String,
    },
    Cookie {
        name: String,
    },
}

/// How to forward the model provider's selected credential to the gateway.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum OpenAiDelivery {
    Header { name: String },
}

impl OpenAiDelivery {
    pub fn header_name(&self) -> Result<HeaderName, &'static str> {
        match self {
            Self::Header { name } => custom_header(name),
        }
    }
}

impl Default for GatewayOAuthDelivery {
    fn default() -> Self {
        Self::Header {
            name: "Authorization".into(),
            scheme: bearer_scheme(),
        }
    }
}

impl GatewayOAuthDelivery {
    /// Encode only the Gateway credential. The caller owns the destination and other headers.
    pub fn header(&self, token: &str) -> Result<(HeaderName, HeaderValue), String> {
        if token.is_empty() {
            return Err("gateway access token is empty".into());
        }
        let (name, value) = match self {
            Self::Header { name, scheme } => (
                HeaderName::from_bytes(name.as_bytes())
                    .map_err(|_| "invalid gateway header".to_string())?,
                format!("{scheme} {token}"),
            ),
            Self::Cookie { name } => (http::header::COOKIE, format!("{name}={token}")),
        };
        let mut value = HeaderValue::from_str(&value)
            .map_err(|_| "invalid gateway OAuth token header".to_string())?;
        value.set_sensitive(true);
        Ok((name, value))
    }

    fn is_authorization_bearer(&self) -> bool {
        matches!(self, Self::Header { name, scheme } if name.eq_ignore_ascii_case("authorization") && scheme.eq_ignore_ascii_case("bearer"))
    }

    fn secondary_header(&self) -> Result<HeaderName, &'static str> {
        match self {
            Self::Header { name, scheme } => {
                let header = custom_header(name)?;
                if !is_token(scheme) {
                    return Err("needs an HTTP authentication scheme such as Bearer");
                }
                Ok(header)
            }
            Self::Cookie { name } if is_token(name) => Ok(http::header::COOKIE),
            Self::Cookie { .. } => Err("needs a valid cookie name, such as gateway_session"),
        }
    }
}

fn custom_header(name: &str) -> Result<HeaderName, &'static str> {
    let header = HeaderName::from_bytes(name.as_bytes())
        .map_err(|_| "needs a valid HTTP header name, such as X-Gateway-Auth")?;
    if RESERVED_GATEWAY_OAUTH_HEADERS.contains(&header.as_str())
        || RESERVED_GATEWAY_OAUTH_HEADER_PREFIXES
            .iter()
            .any(|prefix| header.as_str().starts_with(prefix))
    {
        return Err("uses a reserved header. Choose a custom header accepted by your gateway");
    }
    Ok(header)
}

fn bearer_scheme() -> String {
    "Bearer".to_owned()
}

impl GatewayOAuthConfig {
    /// With `[gateway]`, this name is reserved for the device's Gateway sign-in.
    pub const GATEWAY_SSO: &str = "gateway_sso";

    /// For named sign-ins, usage and telemetry need only the gateway's own credential.
    pub fn gateway_sso(&self) -> Option<&GatewayOAuthSettings> {
        match self {
            Self::OAuth(settings) => Some(settings),
            Self::Named(settings) => settings.get(Self::GATEWAY_SSO),
            Self::Export { .. } => None,
        }
    }

    pub fn openai_delivery(&self) -> Option<&OpenAiDelivery> {
        match self {
            Self::OAuth(settings) => settings.openai_delivery.as_deref(),
            Self::Named(settings) => settings
                .values()
                .find_map(|oauth| oauth.openai_delivery.as_deref()),
            Self::Export {
                openai_delivery, ..
            } => openai_delivery.as_deref(),
        }
    }

    /// Named sign-ins and `openai_delivery` can put credentials in custom headers.
    /// Keep those requests on the configured gateway, even with one named sign-in.
    pub fn forwards_credentials(&self) -> bool {
        matches!(self, Self::Named(_)) || self.openai_delivery().is_some()
    }

    pub fn rejects_redirects(&self) -> bool {
        self.uses_credential_export() || self.forwards_credentials()
    }

    pub fn uses_credential_export(&self) -> bool {
        matches!(self, Self::Export { .. })
    }

    /// Send the gateway bearer only to the configured endpoint.
    pub fn requires_gateway_origin(&self) -> bool {
        match self {
            Self::OAuth(settings) => settings.delivery.is_authorization_bearer(),
            Self::Export { .. } | Self::Named(_) => true,
        }
    }

    pub(crate) fn validate(&self, provider: &ModelProviderInfo) -> Result<(), String> {
        if provider.aws.is_some() || provider.is_amazon_bedrock() {
            return Err("provider gateway_oauth cannot be combined with AWS authentication".into());
        }
        let base_url = provider
            .base_url
            .as_deref()
            .ok_or("gateway_oauth requires base_url")?;
        let gateway = validate_endpoint_url(base_url, "base_url")?;
        if self.requires_gateway_origin() {
            for (field, target) in [
                ("model_catalog_url", provider.model_catalog_url.as_deref()),
                ("usage_url", provider.usage_url.as_deref()),
            ] {
                if let Some(target) = target
                    && validate_endpoint_url(target, field)?.origin() != gateway.origin()
                {
                    return Err(format!(
                        "Codex would send gateway credentials to another origin. Set {field} to a URL with the same scheme, host, and port as base_url, or remove {field}."
                    ));
                }
            }
        }
        let mut claimed_headers = HashSet::new();
        match self {
            Self::Export {
                credential_export,
                delivery,
                openai_delivery,
            } => {
                credential_export.validate("gateway_oauth.credential_export")?;
                delivery.validate(provider, openai_delivery.as_deref(), &mut claimed_headers)?;
            }
            Self::OAuth(settings) => settings.validate(provider, &mut claimed_headers)?,
            Self::Named(sign_ins) => {
                if provider.is_gcp() {
                    return Err("Named gateway sign-ins require a custom provider name. Google Cloud Vertex AI uses built-in authentication.".into());
                }
                if sign_ins.is_empty() || sign_ins.keys().any(|name| name.trim().is_empty()) {
                    return Err(
                        "gateway_oauth requires at least one sign-in with a nonempty name".into(),
                    );
                }
                if provider.usage_url.is_some() && self.gateway_sso().is_none() {
                    return Err("usage_url requires a gateway_oauth.gateway_sso sign-in".into());
                }
                let mut login_flows = HashMap::new();
                // Run the single sign-in checks for each entry. Share `claimed_headers`
                // so one sign-in can't overwrite another's credential.
                for (name, settings) in sign_ins {
                    settings
                        .validate(provider, &mut claimed_headers)
                        .map_err(|err| format!("gateway_oauth.{name}: {err}"))?;

                    // The credential store doesn't distinguish callback ports or device
                    // endpoints. Reject conflicting login flows before caching the policy.
                    let grant = (
                        &settings.authorization_url,
                        &settings.token_url,
                        &settings.client_id,
                        settings.resource.as_deref().unwrap_or_default(),
                        &settings.scopes,
                        settings.credentials_store,
                    );
                    let flow = (settings.redirect_port, &settings.device_authorization_url);
                    if login_flows
                        .insert(grant, flow)
                        .is_some_and(|other| other != flow)
                    {
                        return Err(format!(
                            "gateway_oauth.{name}: sign-ins sharing a credential must use the same redirect_port and device_authorization_url"
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

impl GatewayOAuthSettings {
    fn validate(
        &self,
        provider: &ModelProviderInfo,
        claimed_headers: &mut HashSet<HeaderName>,
    ) -> Result<(), String> {
        validate_endpoint_url(&self.authorization_url, "gateway_oauth.authorization_url")?;
        if let Some(url) = &self.device_authorization_url {
            validate_endpoint_url(url, "gateway_oauth.device_authorization_url")?;
        }
        validate_endpoint_url(&self.token_url, "gateway_oauth.token_url")?;
        if self.client_id.trim().is_empty() || self.redirect_port == Some(0) {
            return Err(
                "gateway_oauth requires a nonempty client_id and a nonzero redirect_port".into(),
            );
        }
        self.delivery
            .validate(provider, self.openai_delivery.as_deref(), claimed_headers)
    }
}

impl GatewayOAuthDelivery {
    fn validate(
        &self,
        provider: &ModelProviderInfo,
        openai_delivery: Option<&OpenAiDelivery>,
        claimed_headers: &mut HashSet<HeaderName>,
    ) -> Result<(), String> {
        let openai_header = openai_delivery
            .map(OpenAiDelivery::header_name)
            .transpose()
            .map_err(|reason| format!("gateway_oauth.openai_delivery {reason}"))?;
        if openai_header.is_some()
            && !(provider.requires_openai_auth && self.is_authorization_bearer())
        {
            return Err("gateway_oauth.openai_delivery requires requires_openai_auth = true and gateway delivery in Authorization.".into());
        }
        let gateway_header = if self.is_authorization_bearer() {
            if provider.is_gcp() {
                return Err("Google Cloud uses the Authorization header for its own token. Remove gateway_oauth to use the built-in Google Cloud provider".into());
            }
            if openai_header.is_none()
                && (provider.requires_openai_auth
                    || provider.env_key.is_some()
                    || provider.experimental_bearer_token.is_some()
                    || provider.has_command_auth())
            {
                return Err(
                    "Header conflict. Codex is configured to send both the model provider credential \
                     and the gateway token in the Authorization header. Set gateway_oauth.delivery \
                     to a different header or cookie that your gateway accepts for its token."
                        .into(),
                );
            }
            http::header::AUTHORIZATION
        } else {
            self.secondary_header()
                .map_err(|reason| format!("gateway_oauth.delivery {reason}"))?
        };
        if let Some(name) = provider
            .http_headers
            .iter()
            .flat_map(|headers| headers.keys())
            .chain(
                provider
                    .env_http_headers
                    .iter()
                    .flat_map(|headers| headers.keys()),
            )
            .find(|name| {
                gateway_header == name.as_str()
                    || openai_header
                        .as_ref()
                        .is_some_and(|header| header == name.as_str())
            })
        {
            return Err(format!(
                "The {name} header is also set in http_headers or env_http_headers. Remove the duplicate header or choose a different gateway delivery."
            ));
        }
        for header in std::iter::once(gateway_header).chain(openai_header) {
            if !claimed_headers.insert(header.clone()) {
                return Err(format!(
                    "Multiple credentials use the {header} header. Choose a different gateway_oauth delivery for each sign-in."
                ));
            }
        }
        Ok(())
    }
}

fn is_token(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
}

#[cfg(test)]
#[path = "gateway_oauth_tests.rs"]
mod tests;
