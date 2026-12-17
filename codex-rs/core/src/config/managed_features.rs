use std::collections::BTreeMap;

use codex_config::ConfigLayerSource;
use codex_config::ConfigLayerStack;
use codex_config::Constrained;
use codex_config::ConstrainedWithSource;
use codex_config::ConstraintError;
use codex_config::ConstraintResult;
use codex_config::FeatureRequirementsToml;
use codex_config::RequirementSource;
use codex_config::Sourced;

use codex_config::config_toml::ConfigToml;
use codex_features::Feature;
use codex_features::FeatureConfigSource;
use codex_features::FeatureOverrides;
use codex_features::FeaturePolicy;
use codex_features::FeatureToml;
use codex_features::Features;
use codex_features::RuntimeAuthMode;
use codex_features::canonical_feature_for_key;
use codex_features::feature_for_key;

/// A project's explicit opt-in replaces only a strictly lower-priority V1 opt-out.
pub(super) fn project_overrides_legacy_subagent_opt_out(layers: &ConfigLayerStack) -> bool {
    let mut project_enabled = false;
    for layer in layers.layers_high_to_low() {
        if let Some(features) = layer.config.get("features").and_then(toml::Value::as_table)
            && features.iter().any(|(key, enabled)| {
                enabled.as_bool() == Some(false) && feature_for_key(key) == Some(Feature::Collab)
            })
        {
            return project_enabled;
        }
        if matches!(layer.name, ConfigLayerSource::Project { .. })
            && layer
                .config
                .get("agents")
                .and_then(|agents| agents.get("enabled"))
                .and_then(toml::Value::as_bool)
                == Some(true)
        {
            project_enabled = true;
        }
    }
    false
}

/// Applies managed requirements and dependency normalization within the host's
/// immutable feature policy, both at construction and on every mutation.
#[derive(Debug, Clone, PartialEq)]
pub struct ManagedFeatures {
    value: ConstrainedWithSource<Features>,
    pinned_features: BTreeMap<Feature, bool>,
    policy: FeaturePolicy,
}

impl Default for ManagedFeatures {
    fn default() -> Self {
        Self {
            value: ConstrainedWithSource::new(
                Constrained::allow_any(Features::default()),
                /*source*/ None,
            ),
            pinned_features: BTreeMap::new(),
            policy: FeaturePolicy::default(),
        }
    }
}

impl ManagedFeatures {
    pub(crate) fn from_configured(
        configured_features: Features,
        feature_requirements: Option<Sourced<FeatureRequirementsToml>>,
    ) -> std::io::Result<Self> {
        Self::from_configured_with_warnings(
            configured_features,
            feature_requirements,
            &mut Vec::new(),
        )
    }

    /// Applies managed feature requirements and dependency normalization to
    /// configured features, collecting warnings for unsupported requirements.
    pub fn from_configured_with_warnings(
        configured_features: Features,
        feature_requirements: Option<Sourced<FeatureRequirementsToml>>,
        startup_warnings: &mut Vec<String>,
    ) -> std::io::Result<Self> {
        Self::from_configured_with_policy(
            configured_features,
            feature_requirements,
            startup_warnings,
            FeaturePolicy::default(),
        )
    }

    pub(crate) fn from_configured_with_policy(
        configured_features: Features,
        feature_requirements: Option<Sourced<FeatureRequirementsToml>>,
        startup_warnings: &mut Vec<String>,
        policy: FeaturePolicy,
    ) -> std::io::Result<Self> {
        let (pinned_features, source) = match feature_requirements {
            Some(Sourced {
                value: feature_requirements,
                source,
            }) => (
                parse_feature_requirements(
                    feature_requirements,
                    &source,
                    policy,
                    Some(startup_warnings),
                ),
                Some(source),
            ),
            None => (BTreeMap::new(), None),
        };

        let normalized_features =
            normalize_candidate(configured_features, &pinned_features, policy)?;
        validate_pinned_features(&normalized_features, &pinned_features, source.as_ref())?;
        Ok(Self {
            value: ConstrainedWithSource::new(Constrained::allow_any(normalized_features), source),
            pinned_features,
            policy,
        })
    }

    pub fn feature_policy(&self) -> FeaturePolicy {
        self.policy
    }

    pub fn get(&self) -> &Features {
        self.value.get()
    }

    pub(crate) fn required_value(&self, feature: Feature) -> Option<bool> {
        self.pinned_features.get(&feature).copied()
    }

    fn normalize_and_validate(&self, candidate: Features) -> ConstraintResult<Features> {
        let normalized = normalize_candidate(candidate, &self.pinned_features, self.policy)?;
        self.value.can_set(&normalized)?;
        validate_pinned_features_constraint(
            &normalized,
            &self.pinned_features,
            self.value.source.as_ref(),
        )?;
        Ok(normalized)
    }

    pub fn can_set(&self, candidate: &Features) -> ConstraintResult<()> {
        self.normalize_and_validate(candidate.clone()).map(|_| ())
    }

    pub fn set(&mut self, candidate: Features) -> ConstraintResult<()> {
        let normalized = self.normalize_and_validate(candidate)?;
        self.value.value.set(normalized)
    }

    pub fn set_enabled(&mut self, feature: Feature, enabled: bool) -> ConstraintResult<()> {
        let mut next = self.get().clone();
        next.set_enabled(feature, enabled);
        self.set(next)
    }

    /// Refresh ordinary MCP feature values and pins without changing session-static features.
    pub(crate) fn refresh_mcp_features(&mut self, next: &Self) -> ConstraintResult<()> {
        let mut refreshed = self.clone();
        let mut values = self.get().clone();
        for feature in [
            Feature::EnableMcpApps,
            Feature::McpConnectionSharing,
            Feature::McpSharedReplCwd,
            Feature::McpLazyStdioStartup,
            Feature::SecretAuthStorage,
            Feature::McpOAuthRefreshCoordination,
        ] {
            values.set_enabled(feature, next.enabled(feature));
            if let Some(enabled) = next.required_value(feature) {
                refreshed.pinned_features.insert(feature, enabled);
            } else {
                refreshed.pinned_features.remove(&feature);
            }
        }
        refreshed.value.source = next.value.source.clone().or(refreshed.value.source);
        refreshed.set(values)?;
        *self = refreshed;
        Ok(())
    }

    pub fn enable(&mut self, feature: Feature) -> ConstraintResult<()> {
        self.set_enabled(feature, /*enabled*/ true)
    }

    pub fn disable(&mut self, feature: Feature) -> ConstraintResult<()> {
        self.set_enabled(feature, /*enabled*/ false)
    }
}

/// Only available for tests to ensure `ManagedFeatures` is constructed with
/// any required constraints taken into account.
#[cfg(test)]
impl From<Features> for ManagedFeatures {
    fn from(features: Features) -> Self {
        let policy = FeaturePolicy::default();
        validate_feature_policy(&features, policy)
            .expect("test features must satisfy the default policy");
        Self {
            value: ConstrainedWithSource::new(
                Constrained::allow_any(features),
                /*source*/ None,
            ),
            pinned_features: BTreeMap::new(),
            policy,
        }
    }
}

impl std::ops::Deref for ManagedFeatures {
    type Target = Features;

    fn deref(&self) -> &Self::Target {
        self.get()
    }
}

fn normalize_candidate(
    mut candidate: Features,
    pinned_features: &BTreeMap<Feature, bool>,
    policy: FeaturePolicy,
) -> ConstraintResult<Features> {
    // A disabled pin must not silently hide an explicitly forbidden request.
    validate_feature_policy(&candidate, policy)?;

    // Legacy user opt-outs selected the removed shell backend. Only managed
    // requirements may disable the remaining unified-exec implementation.
    if !pinned_features.contains_key(&Feature::UnifiedExec) {
        candidate.enable(Feature::UnifiedExec);
    }

    for (feature, enabled) in pinned_features {
        candidate.set_enabled(*feature, *enabled);
    }
    candidate.normalize_dependencies();
    // Neither a managed requirement nor a dependency may grant host access.
    validate_feature_policy(&candidate, policy)?;
    Ok(candidate)
}

fn validate_feature_policy(features: &Features, policy: FeaturePolicy) -> ConstraintResult<()> {
    if let Some(feature) = policy.first_disallowed(features) {
        return Err(ConstraintError::FeatureNotAllowed { key: feature.key() });
    }
    Ok(())
}

fn validate_pinned_features_constraint(
    normalized_features: &Features,
    pinned_features: &BTreeMap<Feature, bool>,
    source: Option<&RequirementSource>,
) -> ConstraintResult<()> {
    let Some(source) = source else {
        return Ok(());
    };
    let allowed = feature_requirements_display(pinned_features);
    for (feature, enabled) in pinned_features {
        if normalized_features.enabled(*feature) != *enabled {
            return Err(ConstraintError::InvalidValue {
                field_name: "features",
                candidate: format!(
                    "{}={}",
                    feature.key(),
                    normalized_features.enabled(*feature)
                ),
                allowed,
                requirement_source: source.clone(),
            });
        }
    }

    Ok(())
}

fn validate_pinned_features(
    normalized_features: &Features,
    pinned_features: &BTreeMap<Feature, bool>,
    source: Option<&RequirementSource>,
) -> std::io::Result<()> {
    validate_pinned_features_constraint(normalized_features, pinned_features, source)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
}

fn feature_requirements_display(feature_requirements: &BTreeMap<Feature, bool>) -> String {
    let values = feature_requirements
        .iter()
        .map(|(feature, enabled)| format!("{}={enabled}", feature.key()))
        .collect::<Vec<_>>();
    format!("[{}]", values.join(", "))
}

fn parse_feature_requirements(
    feature_requirements: FeatureRequirementsToml,
    source: &RequirementSource,
    policy: FeaturePolicy,
    mut startup_warnings: Option<&mut Vec<String>>,
) -> BTreeMap<Feature, bool> {
    let mut pinned_features = BTreeMap::new();
    for (key, enabled) in feature_requirements.entries {
        if key == Feature::Personality.key() || key == Feature::PluginDiscoveryPrefetch.key() {
            continue;
        }
        if [
            Feature::AnalyticsPlanHistory.key(),
            Feature::Worktrees.key(),
            Feature::DeferEnvironmentContext.key(),
            Feature::RealtimeConversation.key(),
        ]
        .contains(&key.as_str())
        {
            push_feature_requirement_warning(
                &mut startup_warnings,
                format!(
                    "Ignoring removed `features` requirement `{key}` from {source}; availability no longer depends on this feature flag."
                ),
            );
            continue;
        }
        if matches!(key.as_str(), "shell_zsh_fork" | "unified_exec_zsh_fork") {
            push_feature_requirement_warning(
                &mut startup_warnings,
                format!(
                    "Ignoring removed `features` requirement `{key}` from {source}; the patched zsh backend has been removed."
                ),
            );
            continue;
        }
        if key == Feature::GuardianThreadContext.key() {
            push_feature_requirement_warning(
                &mut startup_warnings,
                format!(
                    "Ignoring removed `features` requirement `{key}` from {source}; thread-owned Guardian context is always enabled."
                ),
            );
            continue;
        }
        if key == "auto_review" {
            pinned_features.insert(Feature::GuardianApproval, enabled);
            continue;
        }

        if let Some(feature) = canonical_feature_for_key(&key) {
            pinned_features.insert(feature, enabled);
            continue;
        }

        if let Some(feature) = feature_for_key(&key) {
            push_feature_requirement_warning(
                &mut startup_warnings,
                format!(
                    "Using legacy `features` requirement `{key}` from {source}; prefer canonical feature key `{}`",
                    feature.key()
                ),
            );
            pinned_features.insert(feature, enabled);
            continue;
        }

        push_feature_requirement_warning(
            &mut startup_warnings,
            format!("Ignoring unknown `features` requirement `{key}` from {source}"),
        );
    }

    pinned_features.retain(|&feature, enabled| {
        if !*enabled || policy.allows(feature) {
            return true;
        }
        push_feature_requirement_warning(
            &mut startup_warnings,
            format!("Ignoring `features.{}` requirement from {source} because the host does not allow it.", feature.key()),
        );
        false
    });
    pinned_features
}

fn push_feature_requirement_warning(
    startup_warnings: &mut Option<&mut Vec<String>>,
    message: String,
) {
    tracing::warn!("{message}");
    if let Some(startup_warnings) = startup_warnings.as_deref_mut() {
        startup_warnings.push(message);
    }
}

fn explicit_feature_settings_in_config(cfg: &ConfigToml) -> Vec<(String, Feature, bool)> {
    let mut explicit_settings = Vec::new();

    if let Some(features) = cfg.features.as_ref() {
        for (key, enabled) in features.entries() {
            if let Some(feature) = feature_for_key(&key) {
                explicit_settings.push((format!("features.{key}"), feature, enabled));
            }
        }
    }
    if let Some(enabled) = cfg.experimental_use_unified_exec_tool {
        explicit_settings.push((
            "experimental_use_unified_exec_tool".to_string(),
            Feature::UnifiedExec,
            enabled,
        ));
    }
    explicit_settings
}

pub(crate) fn resolve_runtime_auth_mode(
    cfg: &ConfigToml,
    requirements: Option<&Sourced<FeatureRequirementsToml>>,
) -> std::io::Result<RuntimeAuthMode> {
    let configured = cfg
        .features
        .as_ref()
        .and_then(|features| features.runtime_agent_instances.as_ref())
        .and_then(|feature| match feature {
            FeatureToml::Enabled(_) => None,
            FeatureToml::Config(config) => config.mode,
        });
    if let Some(requirements) = requirements
        && let Some(required) = requirements.value.runtime_auth_mode
    {
        if configured.is_some_and(|mode| mode != required) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                ConstraintError::InvalidValue {
                    field_name: "features.runtime_agent_instances.mode",
                    candidate: format!("{:?}", configured.unwrap_or_default()),
                    allowed: format!("{required:?}"),
                    requirement_source: requirements.source.clone(),
                },
            ));
        }
        return Ok(required);
    }
    Ok(configured.unwrap_or_default())
}

pub(crate) fn validate_explicit_feature_settings_in_config_toml(
    cfg: &ConfigToml,
    feature_requirements: Option<&Sourced<FeatureRequirementsToml>>,
    policy: FeaturePolicy,
) -> std::io::Result<()> {
    let Some(Sourced {
        value: feature_requirements,
        source,
    }) = feature_requirements
    else {
        return Ok(());
    };

    let pinned_features = parse_feature_requirements(
        feature_requirements.clone(),
        source,
        policy,
        /*startup_warnings*/ None,
    );
    if pinned_features.is_empty() {
        return Ok(());
    }

    let allowed = feature_requirements_display(&pinned_features);
    for (path, feature, enabled) in explicit_feature_settings_in_config(cfg) {
        if pinned_features
            .get(&feature)
            .is_some_and(|required| *required != enabled)
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                ConstraintError::InvalidValue {
                    field_name: "features",
                    candidate: format!("{path}={enabled}"),
                    allowed,
                    requirement_source: source.clone(),
                },
            ));
        }
    }

    Ok(())
}

pub(crate) fn validate_feature_requirements_in_config_toml(
    cfg: &ConfigToml,
    feature_requirements: Option<&Sourced<FeatureRequirementsToml>>,
    policy: FeaturePolicy,
) -> std::io::Result<()> {
    let configured_features = Features::from_sources(
        FeatureConfigSource {
            features: cfg.features.as_ref(),
            experimental_use_unified_exec_tool: cfg.experimental_use_unified_exec_tool,
        },
        FeatureConfigSource::default(),
        FeatureOverrides::default(),
    );
    ManagedFeatures::from_configured_with_policy(
        configured_features,
        feature_requirements.cloned(),
        &mut Vec::new(),
        policy,
    )
    .map(|_| ())
}
