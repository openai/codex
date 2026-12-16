//! Validate feature requests before deserialization and keep denied settings out of
//! effective configuration. Raw layers remain intact for diagnostics and editing.

use crate::ConfigLayerStack;
use crate::ConstraintError;
use codex_features::Feature;
use codex_features::FeaturePolicy;
use codex_features::feature_for_key;
use std::collections::BTreeSet;
use std::io;
use toml::Value;

fn blocked_request(policy: FeaturePolicy, key: &str, value: &Value) -> Option<Feature> {
    // A table supplies settings even if one of its fields is an opt-out.
    if value.as_bool() == Some(false) {
        return None;
    }
    feature_for_key(key).filter(|feature| !policy.allows(*feature))
}

fn blocked_requests(
    stack: &ConfigLayerStack,
    editing_user_layer: Option<&crate::ConfigLayerEntry>,
) -> BTreeSet<&'static str> {
    let policy = stack.feature_policy();
    let mut blocked = BTreeSet::new();
    for layer in stack.layers_low_to_high() {
        if editing_user_layer.is_some_and(|user| user.name == layer.name) {
            continue;
        }
        if let Some(features) = layer.config.get("features").and_then(Value::as_table) {
            for (key, value) in features {
                if let Some(feature) = blocked_request(policy, key, value) {
                    blocked.insert(feature.key());
                }
            }
        }
    }
    blocked
}

pub(crate) fn validate_requests(
    stack: &ConfigLayerStack,
    editing_user_layer: Option<&crate::ConfigLayerEntry>,
) -> io::Result<()> {
    let policy = stack.feature_policy();
    let mut blocked = blocked_requests(stack, editing_user_layer);
    if let Some(requirements) = &stack.requirements().feature_requirements {
        // Non-strict loads already report unsupported pins when constructing ManagedFeatures.
        for (key, enabled) in &requirements.value.entries {
            if *enabled
                && let Some(feature) = feature_for_key(key)
                && !policy.allows(feature)
            {
                blocked.insert(feature.key());
            }
        }
    }
    if let Some(key) = blocked.into_iter().next() {
        let error = ConstraintError::FeatureNotAllowed { key };
        return Err(io::Error::new(io::ErrorKind::InvalidData, error));
    }
    Ok(())
}

impl ConfigLayerStack {
    /// Derive warnings from the current layers and policy. Session rebuilds can
    /// replace the refreshed flags and permissions with those of the session.
    pub fn feature_warnings(&self) -> impl Iterator<Item = String> {
        blocked_requests(self, /*editing_user_layer*/ None)
            .into_iter()
            .map(ignored_feature_warning)
    }
}

/// Report a denied feature consistently for normal loads and CLI fallback loads.
pub fn ignored_feature_warning(key: &str) -> String {
    format!("Ignoring `features.{key}` because the host does not allow it.")
}

/// Remove forbidden requests from a config document before deserialization. Returns
/// the discarded keys so callers can distinguish new writes from retained settings.
pub fn filter_feature_settings(config: &mut Value, policy: FeaturePolicy) -> Vec<String> {
    let mut removed = Vec::new();
    if let Some(features) = config.get_mut("features").and_then(Value::as_table_mut) {
        features.retain(|key, value| {
            if blocked_request(policy, key, value).is_some() {
                removed.push(key.to_owned());
                return false;
            }
            true
        });
    }
    removed
}
