//! Expand local gateway enrollment into the existing policy and inference requirements.
//! The highest-priority enrollment supplies both destinations and their shared OAuth settings.

use super::layer::ComposableRequirementsLayer;
use super::stack::RequirementsCompositionError;
use crate::ConfigRequirementsWithSources;
use crate::ConfigServer;
use crate::ConfigServerOAuth;
use crate::ConfigServerResolution;
use crate::RequirementSource;
use crate::Sourced;
use codex_model_provider_info::GatewayOAuthConfig;
use codex_model_provider_info::GatewayOAuthDelivery;
use codex_model_provider_info::GatewayOAuthSettings;
use codex_model_provider_info::ModelProviderInfo;
use codex_model_provider_info::WireApi;
use codex_model_provider_info::is_azure_provider_name;
use codex_model_provider_info::uses_builtin_auth;
use codex_utils_redacted_string::RedactedString;
use indexmap::IndexSet;
use serde::Deserialize;
use toml::Value;

/// Local enrollment for managed configuration and model requests.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct GatewayRequirementsToml {
    name: Option<String>,
    base_url: RedactedString,
    #[serde(default)]
    requires_openai_auth: bool,
    auth: Option<Box<GatewayAuth>>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
struct GatewayAuth {
    #[serde(default)]
    delivery: GatewayOAuthDelivery,
    #[serde(flatten)]
    oauth: ConfigServerOAuth,
}

impl GatewayRequirementsToml {
    fn into_requirements(
        self,
        resolution: Option<&ConfigServerResolution>,
    ) -> Result<toml::Table, String> {
        let (oauth, delivery) = match self.auth {
            Some(auth) => (Some(Box::new(auth.oauth)), auth.delivery),
            None => (None, GatewayOAuthDelivery::default()),
        };
        let mut server = ConfigServer {
            base_url: self.base_url.into_inner(),
            oauth,
        };
        let root = server
            .validated_base_url()
            .map_err(|message| message.replace("config_server", "gateway"))?;
        let root = root.trim_end_matches('/');
        server.base_url = root.to_owned();

        let name = self.name.as_deref().unwrap_or("Gateway").trim();
        // These names select built-in authentication or enable Azure remote compaction.
        if name.is_empty() || uses_builtin_auth(name) || is_azure_provider_name(name) {
            return Err("gateway.name must be a non-empty, non-reserved provider name".into());
        }

        // Keep the enrolled server unchanged for policy matching. Inference uses the same
        // OAuth settings that fetched the policy, once discovery has run for this enrollment.
        let auth = server.explicit_oauth().or_else(|| {
            resolution
                .filter(|resolution| resolution.configured == server)
                .and_then(|resolution| resolution.resolved.explicit_oauth())
        });
        let provider = ModelProviderInfo {
            name: name.to_owned(),
            base_url: Some(format!("{root}/v1")),
            model_catalog_url: Some(format!("{root}/v1/models").into()),
            usage_url: Some(format!("{root}/v1/usage/me").into()),
            wire_api: WireApi::Responses,
            requires_openai_auth: self.requires_openai_auth,
            gateway_oauth: auth.cloned().map(|auth| {
                GatewayOAuthConfig::OAuth(GatewayOAuthSettings {
                    authorization_url: auth.authorization_url,
                    token_url: auth.token_url,
                    device_authorization_url: auth.device_authorization_url,
                    client_id: auth.client_id,
                    resource: auth.resource,
                    scopes: auth.scopes,
                    redirect_port: auth.redirect_port,
                    credentials_store: auth.credentials_store,
                    openai_delivery: None,
                    delivery,
                })
            }),
            ..Default::default()
        };

        provider.validate()?;

        let server = Value::try_from(server).map_err(|err| err.to_string())?;
        let provider = Value::try_from(provider).map_err(|err| err.to_string())?;
        Ok(toml::toml! {
            config_server = (server)
            [model_providers]
            gateway = (provider)
        })
    }
}

pub(super) fn expand(
    layers: &mut [ComposableRequirementsLayer],
    resolution: Option<&ConfigServerResolution>,
) -> Result<Option<RequirementSource>, RequirementsCompositionError> {
    let mut enrollment = None;
    for (index, layer) in layers.iter_mut().enumerate() {
        let Some(gateway) = layer.domain_fields.gateway.take() else {
            continue;
        };
        let requirements = gateway.into_requirements(resolution).map_err(|message| {
            RequirementsCompositionError::Parse {
                layer_source: layer.source.clone(),
                message,
            }
        })?;
        enrollment = Some((index, requirements));
    }

    let Some((index, requirements)) = enrollment else {
        return Ok(None);
    };
    let source = layers[index].source.clone();
    for (position, layer) in layers.iter_mut().enumerate() {
        // When MDM enrolls a gateway, only that enrollment and its server may
        // supply extra routes. A lower local file must not extend the list or
        // fill in the endpoint or credentials of an approved provider.
        if position < index
            && !matches!(layer.source, RequirementSource::EnterpriseManaged { .. })
            && let Some(table) = layer.regular_toml.as_table_mut()
        {
            table.remove("allowed_model_providers");
            table.remove("model_provider");
            table.remove("model_providers");
        }
        let config = &layer.regular_toml;
        let conflict = if config.get("config_server").is_some() {
            "config_server"
        } else if config
            .get("model_providers")
            .and_then(|providers| providers.get("gateway"))
            .is_some()
        {
            "model_providers.gateway"
        } else {
            continue;
        };
        return Err(RequirementsCompositionError::Conflict {
            field: conflict.to_string(),
            existing_source: source,
            incoming_source: layer.source.clone(),
            message: format!("[gateway] supplies {conflict}; remove the separate requirement"),
        });
    }
    crate::merge::merge_toml_values(&mut layers[index].regular_toml, &Value::Table(requirements));
    Ok(Some(source))
}

/// Only the effective server list can extend MDM. Unioning all server layers
/// would restore providers that a higher-priority server policy removed.
pub(super) fn extend_mdm_allowlist<'a>(
    allowed: &mut Vec<String>,
    layers: &'a [ComposableRequirementsLayer],
) -> Option<&'a RequirementSource> {
    let mut ids: IndexSet<_> = allowed.drain(..).collect();
    let mut added_by = None;
    for layer in layers.iter().rev() {
        if matches!(layer.source, RequirementSource::EnterpriseManaged { .. })
            && let Some(server) = &layer.domain_fields.allowed_model_providers
        {
            let previous_len = ids.len();
            ids.extend(server.iter().cloned());
            added_by = (ids.len() > previous_len).then_some(&layer.source);
            break;
        }
    }
    allowed.extend(ids);
    added_by
}

/// The gateway is always allowed and comes first for an unset selection.
pub(super) fn include_gateway(
    requirements: &mut ConfigRequirementsWithSources,
    source: RequirementSource,
    bootstrap: bool,
) -> Result<(), RequirementsCompositionError> {
    let allowed = requirements
        .allowed_model_providers
        .get_or_insert_with(|| Sourced::new(Vec::new(), source.clone()));
    allowed.value.retain(|id| id != "gateway");
    allowed.value.insert(0, "gateway".to_owned());
    // A saved choice or even an MDM pin can refer to a definition on the server.
    // Use the enrollment until we have fetched its policy. Sessions require that policy.
    if bootstrap {
        allowed.value.truncate(1);
        requirements.model_provider = Some(Sourced::new("gateway".to_owned(), source));
    } else if let Some(pin) = &requirements.model_provider {
        if !allowed.value.contains(&pin.value) {
            return Err(RequirementsCompositionError::Conflict {
                field: "model_provider".into(),
                existing_source: source,
                incoming_source: pin.source.clone(),
                message: "model_provider must be gateway or listed in allowed_model_providers"
                    .into(),
            });
        }
    } else if allowed.value.len() == 1 {
        // Preserve gateway-only enrollment even with an old local provider selection.
        requirements.model_provider = Some(Sourced::new("gateway".to_owned(), source));
    }
    Ok(())
}
