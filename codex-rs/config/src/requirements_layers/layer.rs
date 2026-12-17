use crate::ConfigPathContext;
use crate::ConfigRequirementsToml;
use crate::ManagedHooksRequirementsToml;
use crate::OtelRequirementsToml;
use crate::RequirementSource;
use crate::RequirementsExecPolicyToml;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_absolute_path::AbsolutePathBufGuard;
use toml::Value as TomlValue;

use super::stack::RequirementsCompositionError;

// Authentication requirements that cloud-managed layers cannot set.
const LOCAL_ONLY_AUTH_REQUIREMENTS: &[&str] = &[
    "allowed_login_methods",
    "allowed_chatgpt_workspaces",
    "cli_auth_credentials_store",
    "chatgpt_base_url",
];

#[derive(Clone, Debug)]
pub struct RequirementsLayerEntry {
    pub(super) source: RequirementSource,
    toml: RequirementsLayerToml,
    base_dir: Option<AbsolutePathBuf>,
    path_context: Option<ConfigPathContext>,
}

impl RequirementsLayerEntry {
    pub fn is_enterprise_managed(&self) -> bool {
        matches!(self.source, RequirementSource::EnterpriseManaged { .. })
    }

    pub fn from_toml(source: RequirementSource, contents: impl Into<String>) -> Self {
        Self {
            source,
            toml: RequirementsLayerToml::String(contents.into()),
            base_dir: None,
            path_context: None,
        }
    }

    pub fn from_toml_value(source: RequirementSource, value: TomlValue) -> Self {
        Self {
            source,
            toml: RequirementsLayerToml::Value(value),
            base_dir: None,
            path_context: None,
        }
    }

    pub fn with_base_dir(mut self, base_dir: AbsolutePathBuf) -> Self {
        self.base_dir = Some(base_dir);
        self
    }

    /// Supplies the owning environment's facts for filesystem denial paths.
    /// Other path fields keep their existing native deserialization behavior.
    pub fn with_path_context(mut self, context: ConfigPathContext) -> Self {
        self.path_context = Some(context);
        self
    }

    pub(crate) fn into_raw_parts(
        self,
    ) -> Result<(RequirementSource, TomlValue, Option<AbsolutePathBuf>), RequirementsCompositionError>
    {
        let Self {
            source,
            toml,
            base_dir,
            path_context: _,
        } = self;
        let toml = parse_layer_toml(toml, &source)?;
        Ok((source, toml, base_dir))
    }
}

#[derive(Clone, Debug)]
enum RequirementsLayerToml {
    String(String),
    Value(TomlValue),
}

#[derive(Clone, Debug)]
pub(super) struct ComposableRequirementsLayer {
    pub(super) source: RequirementSource,
    pub(super) regular_toml: TomlValue,
    pub(super) domain_fields: DomainMergedRequirementsFields,
}

impl ComposableRequirementsLayer {
    pub(super) fn from_entry(
        layer: RequirementsLayerEntry,
        hostname_resolver: &dyn Fn() -> Option<String>,
    ) -> Result<Self, RequirementsCompositionError> {
        let RequirementsLayerEntry {
            source,
            toml,
            base_dir,
            path_context,
        } = layer;
        let (mut regular_toml, mut requirements) = {
            let _guard = base_dir
                .as_ref()
                .map(|base_dir| AbsolutePathBufGuard::new(base_dir.as_path()));
            let mut regular_toml = parse_layer_toml(toml, &source)?;

            if regular_toml.get("gateway").is_some()
                && !matches!(
                    source,
                    RequirementSource::SystemRequirementsToml { .. }
                        | RequirementSource::MdmManagedPreferences { .. }
                )
            {
                return Err(RequirementsCompositionError::Parse {
                    layer_source: source,
                    message: "gateway may only be configured in local managed requirements".into(),
                });
            }

            if matches!(source, RequirementSource::EnterpriseManaged { .. })
                && regular_toml.get("config_server").is_some()
            {
                return Err(RequirementsCompositionError::Parse {
                    layer_source: source.clone(),
                    message: "config_server may only be configured in local managed requirements"
                        .into(),
                });
            }

            if matches!(source, RequirementSource::EnterpriseManaged { .. })
                && ["features", "feature_requirements"].into_iter().any(|key| {
                    regular_toml
                        .get(key)
                        .and_then(|features| features.get("daemon_updates"))
                        .is_some()
                })
            {
                return Err(RequirementsCompositionError::Parse {
                    layer_source: source.clone(),
                    message: "features.daemon_updates may only be configured in local managed requirements".into(),
                });
            }

            if let Some(otel) = regular_toml.get("otel")
                && (otel.get("headers_helper").is_some()
                    || otel.get("headers_helper_refresh_interval_ms").is_some())
                && !matches!(
                    source,
                    RequirementSource::SystemRequirementsToml { .. }
                        | RequirementSource::MdmManagedPreferences { .. }
                )
            {
                return Err(RequirementsCompositionError::Parse {
                    layer_source: source,
                    message:
                        "OTel headers helpers may only be configured in local managed requirements"
                            .into(),
                });
            }

            if let Some(command) = regular_toml
                .get("otel")
                .and_then(|otel| otel.get("headers_helper"))
                .and_then(TomlValue::as_str)
            {
                let convention = path_context.as_ref().map_or_else(
                    crate::path_context::convention,
                    ConfigPathContext::convention,
                );
                if codex_utils_path_uri::PathUri::resolve_config_path_uri(
                    command, convention, /*base*/ None, /*user_home_dir*/ None,
                )
                .is_err()
                {
                    return Err(RequirementsCompositionError::Parse {
                        layer_source: source,
                        message: "otel.headers_helper must be an absolute executable path in managed requirements".into(),
                    });
                }
            }

            // These fields can only be set locally; ignore them before validating cloud policy.
            strip_cloud_auth_requirements(&source, &mut regular_toml);

            // Provider fragments can be incomplete until all requirements layers
            // are merged. Resolve explicit paths while their source base is still
            // available, without deserializing complete auth command objects.
            if let Some(providers) = regular_toml
                .get_mut("model_providers")
                .and_then(TomlValue::as_table_mut)
            {
                for (id, provider) in providers.iter_mut() {
                    if let Some(cwd) = provider
                        .get_mut("auth")
                        .and_then(|auth| auth.get_mut("cwd"))
                    {
                        let resolved: AbsolutePathBuf =
                            cwd.clone().try_into().map_err(|err: toml::de::Error| {
                                RequirementsCompositionError::Parse {
                                    layer_source: source.clone(),
                                    message: format!("model_providers.{id}.auth.cwd: {err}"),
                                }
                            })?;
                        *cwd = toml_value_from_serializable(resolved)?;
                    }
                }
            }
            let mut layer_requirements_toml = regular_toml.clone();
            remove_top_level_field(&mut layer_requirements_toml, "model_providers");
            let _path_context = path_context.as_ref().map(ConfigPathContext::enter);
            let requirements = parse_layer_requirements(
                &RequirementsLayerToml::Value(layer_requirements_toml),
                &source,
            )?;
            (regular_toml, requirements)
        };

        // Merge aliases under one key after validating each individual layer.
        if let Some(table) = regular_toml.as_table_mut()
            && let Some(features) = table.remove("feature_requirements")
        {
            table.insert("features".to_string(), features);
        }
        if let Some(legacy) = &requirements.network
            && let Some(nested) = requirements
                .permissions
                .as_ref()
                .and_then(|p| p.network.as_deref())
            && !legacy.describes_same_policy(nested)
        {
            return Err(RequirementsCompositionError::Parse {
                layer_source: source,
                message: "legacy and permissions.network requirements must describe the same network policy".into(),
            });
        }

        // Hostname lookup is configuration-driven and may block on DNS, so only
        // resolve it when this layer contains hostname-based sandbox selectors.
        let hostname = requirements
            .remote_sandbox_config
            .as_ref()
            .and_then(|_| hostname_resolver());
        requirements.apply_remote_sandbox_config(hostname.as_deref());
        materialize_resolved_path_requirements(&mut regular_toml, &requirements)?;
        materialize_remote_sandbox_config(&mut regular_toml, &requirements)?;
        strip_special_fields(&mut regular_toml);

        Ok(Self {
            source,
            regular_toml,
            domain_fields: DomainMergedRequirementsFields {
                gateway: requirements.gateway,
                allowed_model_providers: requirements.allowed_model_providers,
                rules: requirements.rules,
                hooks: requirements.hooks,
                permissions: requirements.permissions,
                auto_review: requirements.auto_review,
                otel: requirements.otel,
            },
        })
    }
}

#[derive(Clone, Debug)]
pub(super) struct DomainMergedRequirementsFields {
    pub(super) gateway: Option<Box<crate::GatewayRequirementsToml>>,
    pub(super) allowed_model_providers: Option<Vec<String>>,
    pub(super) rules: Option<RequirementsExecPolicyToml>,
    pub(super) hooks: Option<ManagedHooksRequirementsToml>,
    pub(super) permissions: Option<crate::config_requirements::PermissionsRequirementsToml>,
    pub(super) auto_review: Option<crate::config_requirements::AutoReviewRequirementsToml>,
    pub(super) otel: Option<Box<OtelRequirementsToml>>,
}

fn parse_layer_toml(
    toml: RequirementsLayerToml,
    source: &RequirementSource,
) -> Result<TomlValue, RequirementsCompositionError> {
    match toml {
        RequirementsLayerToml::String(contents) => {
            toml::from_str(&contents).map_err(|err: toml::de::Error| {
                RequirementsCompositionError::Parse {
                    layer_source: source.clone(),
                    message: err.to_string(),
                }
            })
        }
        RequirementsLayerToml::Value(value) => Ok(value),
    }
}

fn parse_layer_requirements(
    toml: &RequirementsLayerToml,
    source: &RequirementSource,
) -> Result<ConfigRequirementsToml, RequirementsCompositionError> {
    match toml {
        RequirementsLayerToml::String(contents) => {
            toml::from_str(contents).map_err(|err: toml::de::Error| {
                RequirementsCompositionError::Parse {
                    layer_source: source.clone(),
                    message: err.to_string(),
                }
            })
        }
        RequirementsLayerToml::Value(value) => {
            value.clone().try_into().map_err(|err: toml::de::Error| {
                RequirementsCompositionError::Parse {
                    layer_source: source.clone(),
                    message: err.to_string(),
                }
            })
        }
    }
}

fn materialize_resolved_path_requirements(
    layer_toml: &mut TomlValue,
    requirements: &ConfigRequirementsToml,
) -> Result<(), RequirementsCompositionError> {
    let Some(table) = layer_toml.as_table_mut() else {
        return Ok(());
    };

    for (key, value) in [
        ("sqlite_home", requirements.sqlite_home.as_ref()),
        ("log_dir", requirements.log_dir.as_ref()),
        (
            "model_catalog_json",
            requirements.model_catalog_json.as_ref(),
        ),
    ] {
        if let Some(value) = value {
            table.insert(key.to_string(), toml_value_from_serializable(value)?);
        }
    }

    Ok(())
}

fn materialize_remote_sandbox_config(
    layer_toml: &mut TomlValue,
    requirements: &ConfigRequirementsToml,
) -> Result<(), RequirementsCompositionError> {
    remove_top_level_field(layer_toml, "remote_sandbox_config");
    let Some(allowed_sandbox_modes) = requirements.allowed_sandbox_modes.as_ref() else {
        return Ok(());
    };
    let Some(table) = layer_toml.as_table_mut() else {
        return Ok(());
    };
    table.insert(
        "allowed_sandbox_modes".to_string(),
        toml_value_from_serializable(allowed_sandbox_modes)?,
    );
    Ok(())
}

fn toml_value_from_serializable<T: serde::Serialize>(
    value: T,
) -> Result<TomlValue, RequirementsCompositionError> {
    TomlValue::try_from(value).map_err(|err| RequirementsCompositionError::ComposedParse {
        message: err.to_string(),
    })
}

fn strip_special_fields(layer_toml: &mut TomlValue) {
    remove_top_level_field(layer_toml, "gateway");
    remove_top_level_field(layer_toml, "rules");
    remove_top_level_field(layer_toml, "hooks");
    remove_top_level_field(layer_toml, "otel");
    remove_nested_field_and_prune_empty(layer_toml, &["permissions", "filesystem", "deny_read"]);
    remove_nested_field_and_prune_empty(layer_toml, &["auto_review", "required_on_models"]);
}

pub(crate) fn strip_cloud_auth_requirements(source: &RequirementSource, value: &mut TomlValue) {
    if matches!(source, RequirementSource::EnterpriseManaged { .. }) {
        for field in LOCAL_ONLY_AUTH_REQUIREMENTS {
            remove_top_level_field(value, field);
        }
    }
}

pub(super) fn remove_top_level_field(value: &mut TomlValue, key: &str) -> Option<TomlValue> {
    value.as_table_mut()?.remove(key)
}

pub(super) fn remove_nested_field_and_prune_empty(
    value: &mut TomlValue,
    path: &[&str],
) -> Option<TomlValue> {
    let (key, remaining) = path.split_first()?;
    let table = value.as_table_mut()?;
    if remaining.is_empty() {
        return table.remove(*key);
    }

    let removed = table
        .get_mut(*key)
        .and_then(|child| remove_nested_field_and_prune_empty(child, remaining));
    if table
        .get(*key)
        .and_then(TomlValue::as_table)
        .is_some_and(toml::map::Map::is_empty)
    {
        table.remove(*key);
    }
    removed
}
