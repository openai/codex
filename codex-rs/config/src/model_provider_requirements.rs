//! Applies managed provider definitions and selection rules to merged TOML.

use crate::ConfigRequirementsToml;
use crate::config_toml::validate_model_providers;
use codex_model_provider_info::ModelProviderInfo;
use codex_model_provider_info::OPENAI_PROVIDER_ID;
use std::io;
use toml::Value;

impl ConfigRequirementsToml {
    pub fn default_allowed_model_provider(&self) -> Option<&str> {
        let ids = self.allowed_model_providers.as_ref()?;
        self.model_provider
            .as_deref()
            .or_else(|| ids.first().map(String::as_str))
    }

    pub fn manages_chatgpt_route(&self) -> bool {
        self.allowed_model_providers.as_ref().is_some_and(|ids| {
            ids.iter().any(|id| {
                id == OPENAI_PROVIDER_ID
                    || self
                        .model_providers
                        .as_ref()
                        .and_then(|providers| providers.get(id))
                        .is_some_and(ModelProviderInfo::supports_codex_backend_routes)
            })
        })
    }

    pub fn allows_model_provider(&self, id: &str) -> bool {
        self.check_model_provider(id).is_ok()
    }

    pub fn check_model_provider(&self, id: &str) -> io::Result<()> {
        let Some(ids) = &self.allowed_model_providers else {
            return Ok(());
        };
        let message = if ids.is_empty() {
            "No inference provider is permitted because allowed_model_providers is empty in requirements.toml.".to_owned()
        } else if self.model_provider.as_deref().is_some_and(|pin| pin != id)
            || !ids.iter().any(|allowed| allowed == id)
        {
            format!("Model provider '{id}' is not permitted by requirements.toml.")
        } else if id != OPENAI_PROVIDER_ID
            && !self
                .model_providers
                .as_ref()
                .is_some_and(|providers| providers.contains_key(id))
        {
            let key = toml_edit::Key::new(id);
            format!(
                "Model provider '{id}' is allowed but missing a managed definition. Add [model_providers.{key}] to requirements.toml."
            )
        } else {
            return Ok(());
        };
        Err(io::Error::new(io::ErrorKind::PermissionDenied, message))
    }
}

pub(crate) fn to_config(requirements: &ConfigRequirementsToml) -> io::Result<Value> {
    let mut config = toml::Table::new();
    if let Some(providers) = &requirements.model_providers {
        validate_model_providers(providers)
            .map_err(|message| io::Error::new(io::ErrorKind::InvalidData, message))?;
        config.insert(
            "model_providers".to_string(),
            Value::try_from(providers)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?,
        );
    }
    Ok(Value::Table(config))
}

pub(crate) fn apply(
    config: &mut Value,
    requirements: &ConfigRequirementsToml,
    definitions: &Value,
) {
    let Some(config) = config.as_table_mut() else {
        return;
    };
    if requirements.allowed_model_providers.is_some() {
        if let Some(id) = requirements.default_allowed_model_provider() {
            config
                .entry("model_provider")
                .or_insert_with(|| Value::String(id.to_owned()));
        }
        // Local settings must not redirect a managed provider.
        config.remove("model_providers");
        config.remove("openai_base_url");
        if requirements.manages_chatgpt_route() {
            config.remove("chatgpt_base_url");
        }
    }
    if let Some(required) = definitions.get("model_providers").and_then(Value::as_table) {
        let providers = config
            .entry("model_providers")
            .or_insert_with(|| Value::Table(Default::default()));
        if !providers.is_table() {
            *providers = Value::Table(Default::default());
        }
        if let Some(providers) = providers.as_table_mut() {
            providers.extend(required.clone());
        }
    }
}

#[cfg(test)]
#[path = "model_provider_requirements_tests.rs"]
mod tests;
