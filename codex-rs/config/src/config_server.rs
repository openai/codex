//! Trusted enrollment settings for a customer-hosted configuration server.
//!

use codex_model_provider_info::OAuthSessionConfig;
use serde::Deserialize;
use serde::Serialize;
use std::fmt;

/// Either supply both endpoints or let the config server publish them.
#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(
    untagged,
    expecting = "OAuth settings with both authorization_url and token_url (and client_id), or neither endpoint for discovery"
)]
pub enum ConfigServerOAuth {
    Explicit(OAuthSessionConfig),
    Discover(OAuthDiscoveryOverrides),
}

#[derive(Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OAuthDiscoveryOverrides {
    pub client_id: Option<String>,
    /// Omit to discover protected-resource scopes. An empty list opts out.
    pub scopes: Option<Vec<String>>,
    pub resource: Option<String>,
    pub redirect_port: Option<u16>,
    pub device_authorization_url: Option<String>,
}

impl fmt::Debug for ConfigServerOAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConfigServerOAuth").finish_non_exhaustive()
    }
}

#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "ConfigServerInput")]
pub struct ConfigServer {
    pub base_url: String,
    // Boxing keeps config-loader futures small.
    pub oauth: Option<Box<ConfigServerOAuth>>,
}

/// Successful runtime resolution, kept separate from administrator requirements.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigServerResolution {
    pub outbound_proxy_policy: codex_http_client::OutboundProxyPolicy,
    pub system_proxy_fallback: bool,
    pub configured: ConfigServer,
    pub resolved: ConfigServer,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigServerInput {
    base_url: String,
    oauth: Option<Box<ConfigServerOAuth>>,
}

impl TryFrom<ConfigServerInput> for ConfigServer {
    type Error = String;

    fn try_from(input: ConfigServerInput) -> Result<Self, Self::Error> {
        let service = Self {
            base_url: input.base_url,
            oauth: input.oauth,
        };
        service.validated_base_url()?;
        Ok(service)
    }
}

impl ConfigServer {
    pub fn explicit_oauth(&self) -> Option<&OAuthSessionConfig> {
        match self.oauth.as_deref()? {
            ConfigServerOAuth::Explicit(oauth) => Some(oauth),
            ConfigServerOAuth::Discover(_) => None,
        }
    }

    /// Validates the trusted settings and returns the normalized base URL.
    pub fn validated_base_url(&self) -> Result<String, String> {
        let validate_https_url = |value: &str| {
            codex_http_client::validate_endpoint_url(value, "config_server")
                .ok()
                .filter(|url| url.scheme() == "https")
                .ok_or("config_server URLs must use HTTPS without userinfo or fragments")
        };
        let endpoint = codex_http_client::validate_endpoint_url(&self.base_url, "config_server")?;
        if endpoint.query().is_some() {
            return Err("config_server.base_url must not contain a query".into());
        }
        if let Some(oauth) = self.oauth.as_deref() {
            let (client_id, port, device_url) = match oauth {
                ConfigServerOAuth::Explicit(oauth) => {
                    validate_https_url(&oauth.authorization_url)?;
                    validate_https_url(&oauth.token_url)?;
                    (
                        Some(oauth.client_id.as_str()),
                        oauth.redirect_port,
                        &oauth.device_authorization_url,
                    )
                }
                ConfigServerOAuth::Discover(oauth) => (
                    oauth.client_id.as_deref(),
                    oauth.redirect_port,
                    &oauth.device_authorization_url,
                ),
            };
            if let Some(url) = device_url {
                validate_https_url(url)?;
            }
            if client_id.is_some_and(|id| id.trim().is_empty()) || port == Some(0) {
                return Err("config_server OAuth requires a client ID and a nonzero redirect port when specified".into());
            }
        }
        Ok(endpoint.into())
    }
}

impl fmt::Debug for ConfigServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConfigServer").finish_non_exhaustive()
    }
}
