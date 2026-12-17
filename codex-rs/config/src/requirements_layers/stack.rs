//! Requirements layers are composed in the same order as config layers: lowest
//! precedence first, highest precedence last. Most fields use the same
//! TOML-level merge policy as config: lower-priority layers provide defaults,
//! and higher-priority layers override scalar/list values while recursively
//! extending tables.
//!
//! A few fields carry domain-specific meaning that raw TOML replacement would
//! break:
//! - `remote_sandbox_config` is evaluated within each layer before merging.
//! - An MDM-enrolled gateway combines the MDM and effective server provider lists.
//! - `rules.prefix_rules` append high-priority rules first.
//! - `hooks` append high-priority event groups first while failing closed on
//!   active managed-dir conflicts.
//! - `otel` replaces exact managed values, treats exporters atomically, and
//!   merges span/resource attributes and fields within each tracestate member by key.
//! - `permissions.filesystem.deny_read` is a high-priority-first union across
//!   layers.
//! - Credential policy retains explicit denials and all file rules at shared and named scopes.
//! - `auto_review.required_on_models` is a high-priority-first union across layers.

use crate::ConfigRequirementsToml;
use crate::ConfigRequirementsWithSources;
use crate::RequirementSource;
use crate::Sourced;
use crate::config_requirements::merge_otel_requirements;
use crate::merge::merge_toml_values;
use std::cell::OnceCell;
use std::io;
use thiserror::Error;
use toml::Value as TomlValue;

use super::hooks::HookDirectoryField;
use super::hooks::HookMergeState;
use super::layer::ComposableRequirementsLayer;
use super::layer::RequirementsLayerEntry;
use super::models::AutoReviewModelsMergeState;
use super::permissions::DenyReadMergeState;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum RequirementsCompositionError {
    #[error("failed to parse requirements layer {layer_source}: {message}")]
    Parse {
        layer_source: RequirementSource,
        message: String,
    },
    #[error("failed to parse merged requirements: {message}")]
    ComposedParse { message: String },
    #[error(
        "failed to compose requirements field `{field}` between {existing_source} and {incoming_source}: {message}"
    )]
    Conflict {
        field: String,
        existing_source: RequirementSource,
        incoming_source: RequirementSource,
        message: String,
    },
}

impl From<RequirementsCompositionError> for crate::CloudConfigBundleLoadError {
    fn from(error: RequirementsCompositionError) -> Self {
        // Parser messages can contain the submitted TOML, including credentials.
        let reason = match error {
            RequirementsCompositionError::Parse { layer_source, .. } => {
                format!("invalid requirements in {layer_source}")
            }
            RequirementsCompositionError::Conflict {
                existing_source,
                incoming_source,
                ..
            } => {
                format!("conflicting requirements from {existing_source} and {incoming_source}")
            }
            RequirementsCompositionError::ComposedParse { .. } => "invalid requirements".to_owned(),
        };
        Self::new(
            crate::CloudConfigBundleLoadErrorCode::InvalidBundle,
            /*status_code*/ None,
            format!("invalid cloud config bundle: {reason}"),
        )
    }
}

impl From<RequirementsCompositionError> for io::Error {
    fn from(error: RequirementsCompositionError) -> Self {
        io::Error::new(io::ErrorKind::InvalidData, error)
    }
}

pub fn compose_requirements(
    layers: impl IntoIterator<Item = RequirementsLayerEntry>,
) -> Result<Option<ConfigRequirementsWithSources>, RequirementsCompositionError> {
    compose_requirements_with_hostname_resolver(
        layers,
        /*resolution*/ None,
        /*bootstrap*/ false,
        crate::host_name,
        HookDirectoryField::current_platform(),
    )
}

/// Composes requirements using an explicitly supplied execution-host hostname.
pub fn compose_requirements_for_hostname(
    layers: impl IntoIterator<Item = RequirementsLayerEntry>,
    hostname: Option<&str>,
) -> Result<Option<ConfigRequirementsWithSources>, RequirementsCompositionError> {
    let hostname = hostname.map(str::to_string);
    compose_requirements_with_hostname_resolver(
        layers,
        /*resolution*/ None,
        /*bootstrap*/ false,
        move || hostname.clone(),
        HookDirectoryField::current_platform(),
    )
}

#[cfg(test)]
pub(super) fn compose_requirements_for_hostname_and_hook_directory(
    layers: impl IntoIterator<Item = RequirementsLayerEntry>,
    hostname: Option<&str>,
    hook_directory_field: HookDirectoryField,
) -> Result<Option<ConfigRequirementsWithSources>, RequirementsCompositionError> {
    let hostname = hostname.map(str::to_string);
    compose_requirements_with_hostname_resolver(
        layers,
        /*resolution*/ None,
        /*bootstrap*/ false,
        move || hostname.clone(),
        hook_directory_field,
    )
}

pub(crate) fn compose_requirements_with_config_server(
    layers: impl IntoIterator<Item = RequirementsLayerEntry>,
    applied: Option<&crate::BundleConfigServer>,
) -> Result<Option<ConfigRequirementsWithSources>, RequirementsCompositionError> {
    compose_requirements_with_hostname_resolver(
        layers,
        applied.and_then(crate::BundleConfigServer::resolution),
        applied.is_none(),
        crate::host_name,
        HookDirectoryField::current_platform(),
    )
}

fn compose_requirements_with_hostname_resolver(
    layers: impl IntoIterator<Item = RequirementsLayerEntry>,
    resolution: Option<&crate::ConfigServerResolution>,
    bootstrap: bool,
    hostname_resolver: impl Fn() -> Option<String>,
    hook_directory_field: HookDirectoryField,
) -> Result<Option<ConfigRequirementsWithSources>, RequirementsCompositionError> {
    // Evaluate every layer in this composition against the same hostname while
    // keeping resolution lazy when no layer needs remote sandbox matching.
    let hostname = OnceCell::new();
    let cached_hostname_resolver = || hostname.get_or_init(&hostname_resolver).clone();
    let mut stack = RequirementsLayerStack::new(hook_directory_field);
    for layer in layers {
        stack.add_layer(layer, &cached_hostname_resolver)?;
    }
    stack.compose(resolution, bootstrap)
}

struct RequirementsLayerStack {
    layers: Vec<ComposableRequirementsLayer>,
    hook_directory_field: HookDirectoryField,
}

impl RequirementsLayerStack {
    fn new(hook_directory_field: HookDirectoryField) -> Self {
        Self {
            layers: Vec::new(),
            hook_directory_field,
        }
    }

    fn add_layer(
        &mut self,
        layer: RequirementsLayerEntry,
        hostname_resolver: &dyn Fn() -> Option<String>,
    ) -> Result<(), RequirementsCompositionError> {
        self.layers.push(ComposableRequirementsLayer::from_entry(
            layer,
            hostname_resolver,
        )?);
        Ok(())
    }

    fn compose(
        self,
        resolution: Option<&crate::ConfigServerResolution>,
        bootstrap: bool,
    ) -> Result<Option<ConfigRequirementsWithSources>, RequirementsCompositionError> {
        let Self {
            mut layers,
            hook_directory_field,
        } = self;

        let gateway = super::gateway::expand(&mut layers, resolution)?;
        let network = super::network::compose(&mut layers)?;
        let mut merged_toml = TomlValue::Table(toml::map::Map::new());
        for layer in &layers {
            // An endpoint and its credentials must come from the same requirements layer.
            if layer.regular_toml.get("config_server").is_some()
                && let Some(table) = merged_toml.as_table_mut()
            {
                table.remove("config_server");
            }
            merge_toml_values(&mut merged_toml, &layer.regular_toml);
        }

        let mut requirements: ConfigRequirementsToml =
            merged_toml.try_into().map_err(|err: toml::de::Error| {
                RequirementsCompositionError::ComposedParse {
                    message: err.to_string(),
                }
            })?;
        let mdm_gateway = matches!(
            gateway,
            Some(RequirementSource::MdmManagedPreferences { .. })
        );
        let mut server_source = None;
        if mdm_gateway && let Some(allowed) = &mut requirements.allowed_model_providers {
            server_source = super::gateway::extend_mdm_allowlist(allowed, &layers);
        }
        let mdm_routes_chatgpt = mdm_gateway && requirements.manages_chatgpt_route();
        let mut output = ConfigRequirementsWithSources::default();
        populate_merged_regular_fields_with_sources(&mut output, requirements, &layers);
        if let (Some(allowed), Some(server)) = (&mut output.allowed_model_providers, server_source)
        {
            merge_output_source(&mut allowed.source, server);
        }
        if let Some(source) = gateway {
            // A lower local requirement cannot supply the endpoint for an approved ChatGPT route.
            if mdm_routes_chatgpt
                && output
                    .chatgpt_base_url
                    .as_ref()
                    .is_some_and(|url| url.source != source)
            {
                output.chatgpt_base_url = None;
            }
            super::gateway::include_gateway(&mut output, source, bootstrap)?;
            output.gateway_enrolled = true;
        }
        output.permissions_network = network;

        // Merge OTEL requirements so higher-priority exact values replace
        // lower-priority values while exporters stay atomic.
        let mut otel = None;
        let mut otel_sources = Vec::new();
        for layer in &layers {
            if let Some(incoming) = layer.domain_fields.otel.as_deref()
                && merge_otel_requirements(&mut otel, incoming)
            {
                otel_sources.push(layer.source.clone());
            }
        }
        output.otel = otel.map(|value| {
            Box::new(Sourced::new(
                value,
                RequirementSource::composite(otel_sources.into_iter().rev()),
            ))
        });
        let mut rules = None;
        let mut hooks = HookMergeState::new(hook_directory_field);
        let mut hooks_output = None;
        let mut deny_read = DenyReadMergeState::default();
        let mut auto_review_models = AutoReviewModelsMergeState::default();
        // Regular TOML fields are folded low-to-high like config. These custom
        // fields append or union values, so process them high-to-low to keep
        // priority order visible in the output.
        for layer in layers.iter().rev() {
            let domain_fields = &layer.domain_fields;
            super::rules::merge(&mut rules, domain_fields.rules.clone(), &layer.source);
            hooks.merge(
                &mut hooks_output,
                domain_fields.hooks.clone(),
                &layer.source,
            )?;
            if let (Some(existing), Some(incoming)) =
                (&mut output.permissions, &domain_fields.permissions)
            {
                existing.value.constrain_credentials(incoming);
            }
            deny_read.merge(domain_fields.permissions.clone(), &layer.source);
            auto_review_models.merge(domain_fields.auto_review.clone(), &layer.source);
        }
        output.rules = rules;
        output.hooks = hooks_output;
        deny_read.apply_to(&mut output.permissions);
        auto_review_models.apply_to(&mut output.auto_review);

        let output_is_empty = output.clone().into_toml().is_empty();
        Ok((!output_is_empty).then_some(output))
    }
}

fn populate_merged_regular_fields_with_sources(
    output: &mut ConfigRequirementsWithSources,
    requirements: ConfigRequirementsToml,
    layers: &[ComposableRequirementsLayer],
) {
    macro_rules! set_sourced {
        ($field:ident, $keys:expr) => {
            if let Some(value) = $field {
                output.$field = Some(Sourced::new(
                    value,
                    source_for_top_level_keys(layers, $keys),
                ));
            }
        };
    }

    // Destructure without `..` so every new requirements field must choose
    // whether it belongs in the regular TOML merge path or in a special merger.
    let ConfigRequirementsToml {
        gateway: _,
        config_server,
        allowed_login_methods,
        allowed_chatgpt_workspaces,
        cli_auth_credentials_store,
        chatgpt_base_url,
        sqlite_home,
        unsafe_enforce_sqlite_journal_mode,
        log_dir,
        model_catalog_json,
        model_provider,
        allowed_model_providers,
        model_providers,
        check_for_update_on_startup,
        allow_login_shell,
        feedback,
        allowed_approval_policies,
        allowed_approvals_reviewers,
        allowed_sandbox_modes,
        allowed_permission_profiles,
        default_permissions,
        remote_sandbox_config: _,
        allowed_web_search_modes,
        allow_managed_hooks_only,
        allow_browser_and_computer_use,
        allow_appshots,
        allow_local,
        allow_remote_control,
        computer_use,
        browser_use,
        in_app_browser,
        windows,
        feature_requirements,
        hooks: _,
        mcp_servers,
        plugins,
        workspace_announcements,
        marketplaces,
        otel: _,
        apps,
        rules: _,
        enforce_residency,
        network: _,
        application,
        workload_grants,
        permissions,
        auto_review,
        models,
        additional_developer_instructions,
        guardian_policy_config,
        guardian_extra_policy,
    } = requirements;

    set_sourced!(config_server, &["config_server"]);
    set_sourced!(allowed_login_methods, &["allowed_login_methods"]);
    set_sourced!(allowed_chatgpt_workspaces, &["allowed_chatgpt_workspaces"]);
    set_sourced!(cli_auth_credentials_store, &["cli_auth_credentials_store"]);
    set_sourced!(chatgpt_base_url, &["chatgpt_base_url"]);
    set_sourced!(sqlite_home, &["sqlite_home"]);
    set_sourced!(
        unsafe_enforce_sqlite_journal_mode,
        &["unsafe_enforce_sqlite_journal_mode"]
    );
    set_sourced!(log_dir, &["log_dir"]);
    set_sourced!(model_catalog_json, &["model_catalog_json"]);
    set_sourced!(model_provider, &["model_provider"]);
    set_sourced!(allowed_model_providers, &["allowed_model_providers"]);
    set_sourced!(model_providers, &["model_providers"]);
    set_sourced!(
        check_for_update_on_startup,
        &["check_for_update_on_startup"]
    );
    set_sourced!(allow_login_shell, &["allow_login_shell"]);
    set_sourced!(feedback, &["feedback"]);
    set_sourced!(allowed_approval_policies, &["allowed_approval_policies"]);
    set_sourced!(
        allowed_approvals_reviewers,
        &["allowed_approvals_reviewers"]
    );
    set_sourced!(allowed_sandbox_modes, &["allowed_sandbox_modes"]);
    set_sourced!(
        allowed_permission_profiles,
        &["allowed_permission_profiles"]
    );
    set_sourced!(default_permissions, &["default_permissions"]);
    set_sourced!(allowed_web_search_modes, &["allowed_web_search_modes"]);
    set_sourced!(allow_managed_hooks_only, &["allow_managed_hooks_only"]);
    set_sourced!(
        allow_browser_and_computer_use,
        &["allow_browser_and_computer_use"]
    );
    set_sourced!(allow_appshots, &["allow_appshots"]);
    set_sourced!(allow_local, &["allow_local"]);
    set_sourced!(allow_remote_control, &["allow_remote_control"]);
    set_sourced!(auto_review, &["auto_review"]);
    set_sourced!(computer_use, &["computer_use"]);
    set_sourced!(browser_use, &["browser_use"]);
    set_sourced!(in_app_browser, &["in_app_browser"]);
    set_sourced!(windows, &["windows"]);
    set_sourced!(feature_requirements, &["features", "feature_requirements"]);
    set_sourced!(mcp_servers, &["mcp_servers"]);
    set_sourced!(plugins, &["plugins"]);
    set_sourced!(workspace_announcements, &["workspace_announcements"]);
    set_sourced!(marketplaces, &["marketplaces"]);
    set_sourced!(apps, &["apps"]);
    set_sourced!(enforce_residency, &["enforce_residency"]);
    set_sourced!(application, &["application"]);
    set_sourced!(workload_grants, &["workload_grants"]);
    let permission_sources = |contributes: fn(&toml::Table) -> bool| {
        RequirementSource::composite(
            layers
                .iter()
                .rev()
                .filter(|layer| {
                    layer
                        .regular_toml
                        .get("permissions")
                        .and_then(TomlValue::as_table)
                        .is_some_and(contributes)
                })
                .map(|layer| layer.source.clone()),
        )
    };
    output.permissions = permissions.map(|value| {
        let source = if value.filesystem.is_some() {
            permission_sources(|table| table.contains_key("filesystem"))
        } else {
            permission_sources(|table| table.keys().any(|key| key != "network"))
        };
        Sourced::new(value, source)
    });
    set_sourced!(models, &["models"]);
    set_sourced!(
        additional_developer_instructions,
        &["additional_developer_instructions"]
    );

    if let Some(guardian_policy_config) =
        guardian_policy_config.filter(|value| !value.trim().is_empty())
    {
        output.guardian_policy_config = Some(Sourced::new(
            guardian_policy_config,
            source_for_top_level_keys(layers, &["guardian_policy_config"]),
        ));
    }
    if let Some(guardian_extra_policy) =
        guardian_extra_policy.filter(|value| !value.trim().is_empty())
    {
        output.guardian_extra_policy = Some(Sourced::new(
            guardian_extra_policy,
            source_for_top_level_keys(layers, &["guardian_extra_policy"]),
        ));
    }
}

fn source_for_top_level_keys(
    layers: &[ComposableRequirementsLayer],
    keys: &[&str],
) -> RequirementSource {
    let matching_layers = layers
        .iter()
        .filter_map(|layer| {
            top_level_value_for_keys(&layer.regular_toml, keys).map(|value| (&layer.source, value))
        })
        .collect::<Vec<_>>();
    let Some((winning_source, winning_value)) = matching_layers.last() else {
        return RequirementSource::Unknown;
    };
    let winning_source = (*winning_source).clone();

    // The config_server block is replaced as a whole, including its source attribution.
    if keys == ["config_server"] || !winning_value.is_table() {
        return winning_source;
    }

    let table_sources = matching_layers
        .into_iter()
        .rev()
        .filter_map(|(source, value)| value.is_table().then_some(source.clone()))
        .collect::<Vec<_>>();
    if table_sources.len() > 1 {
        RequirementSource::composite(table_sources)
    } else {
        winning_source
    }
}

fn top_level_value_for_keys<'a>(value: &'a TomlValue, keys: &[&str]) -> Option<&'a TomlValue> {
    let table = value.as_table()?;
    keys.iter().find_map(|key| table.get(*key))
}

pub(super) fn merge_output_source(existing: &mut RequirementSource, incoming: &RequirementSource) {
    if existing != incoming {
        *existing = RequirementSource::composite([existing.clone(), incoming.clone()]);
    }
}

pub(super) fn composition_conflict(
    field: String,
    existing_source: RequirementSource,
    incoming_source: RequirementSource,
    message: impl Into<String>,
) -> RequirementsCompositionError {
    RequirementsCompositionError::Conflict {
        field,
        existing_source,
        incoming_source,
        message: message.into(),
    }
}

#[cfg(test)]
#[path = "stack_tests.rs"]
mod tests;
