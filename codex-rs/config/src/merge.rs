use crate::key_aliases::normalize_base_key_aliases;
use crate::key_aliases::normalize_key_aliases;
use codex_network_proxy::normalize_host;
use toml::Value as TomlValue;

/// The mutually exclusive shell-environment filter representations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellEnvironmentPolicyFilterRepresentation {
    Filters,
    Legacy,
}

impl ShellEnvironmentPolicyFilterRepresentation {
    /// Returns the representation selected by a policy table, including empty fields.
    pub fn from_policy(policy: &TomlValue) -> Option<Self> {
        let policy = policy.as_table()?;
        if policy.contains_key("filters") {
            Some(Self::Filters)
        } else if policy.contains_key("exclude") || policy.contains_key("include_only") {
            Some(Self::Legacy)
        } else {
            None
        }
    }

    /// Returns the representation addressed by a dotted config path.
    pub fn from_path(path: &[String]) -> Option<Self> {
        match path {
            [policy, field, ..] if policy == "shell_environment_policy" => match field.as_str() {
                "filters" => Some(Self::Filters),
                "exclude" | "include_only" => Some(Self::Legacy),
                _ => None,
            },
            _ => None,
        }
    }

    /// Returns the representation selected by an edit at `path`.
    pub fn from_edit(path: &[String], value: &TomlValue) -> Option<Self> {
        if matches!(path, [policy] if policy == "shell_environment_policy") {
            Self::from_policy(value)
        } else {
            Self::from_path(path)
        }
    }

    /// Returns the policy fields that must be removed when this representation is selected.
    pub fn displaced_fields(self) -> &'static [&'static str] {
        match self {
            Self::Filters => &["exclude", "include_only"],
            Self::Legacy => &["filters"],
        }
    }
}

/// Merge config `overlay` into `base`, giving `overlay` precedence.
pub fn merge_toml_values(base: &mut TomlValue, overlay: &TomlValue) {
    merge_normalized_toml_values(base, normalize_key_aliases(overlay));
}

pub(crate) fn merge_normalized_toml_values(base: &mut TomlValue, overlay: TomlValue) {
    normalize_base_key_aliases(base, &overlay, &mut Vec::new());
    merge_toml_values_at_path(base, overlay, &mut Vec::new());
}

pub fn is_structured_feature_path<S: AsRef<str>>(path: &[S]) -> bool {
    let (features, feature) = match path {
        [profiles, _, features, feature] if profiles.as_ref() == "profiles" => (features, feature),
        [features, feature] => (features, feature),
        _ => return false,
    };

    features.as_ref() == "features"
        && matches!(
            feature.as_ref(),
            "code_mode"
                | "guardianv2"
                | "guardianv3"
                | "multi_agent_v2"
                | "network_proxy"
                | "send_message_to_user_async"
                | "sleep_tool"
                | "runtime_agent_instances"
        )
}

/// Resolve the toggle field only at feature paths that support merging a boolean and a table.
pub fn structured_feature_toggle_field<S: AsRef<str>>(path: &[S]) -> Option<&'static str> {
    let feature = path.last()?;
    is_structured_feature_path(path).then(|| codex_features::feature_toggle_field(feature.as_ref()))
}

fn merge_toml_values_at_path(base: &mut TomlValue, overlay: TomlValue, path: &mut Vec<String>) {
    // A server and tool identify one provider. A partial override cannot inherit half an identity.
    if matches!(path.as_slice(), [tui, key] if tui == "tui" && key == "status_line_provider") {
        *base = overlay;
        return;
    }
    replace_shell_environment_policy_filter_representation(base, &overlay, path);

    if let Some(toggle_field) = structured_feature_toggle_field(path) {
        if let TomlValue::Boolean(enabled) = base
            && overlay.is_table()
        {
            *base = TomlValue::Table(toml::map::Map::from_iter([(
                toggle_field.to_string(),
                TomlValue::Boolean(*enabled),
            )]));
        } else if let TomlValue::Table(table) = base
            && let TomlValue::Boolean(enabled) = overlay
        {
            table.insert(toggle_field.to_string(), TomlValue::Boolean(enabled));
            return;
        }
    }

    if let TomlValue::Table(base_table) = &mut *base
        && let TomlValue::Table(mut overlay_table) = overlay
    {
        if is_network_domains_path(path) {
            normalize_network_domain_keys(base_table);
            normalize_network_domain_keys(&mut overlay_table);
        }
        if is_shell_environment_filters_path(path) {
            normalize_case_insensitive_keys(base_table);
            normalize_case_insensitive_keys(&mut overlay_table);
        }
        if path.split_last().is_some_and(|(field, feature_path)| {
            field == "credentials" && is_structured_feature_path(feature_path)
        }) {
            for (provider_id, provider) in &overlay_table {
                let Some(overlay_sources) = provider.get("env").and_then(TomlValue::as_array)
                else {
                    continue;
                };
                base_table.retain(|existing_id, existing| {
                    existing_id == provider_id
                        || !overlay_table
                            .get(existing_id)
                            .and_then(|provider| provider.get("env"))
                            .or_else(|| existing.get("env"))
                            .and_then(TomlValue::as_array)
                            .is_some_and(|existing_sources| {
                                existing_sources.iter().filter_map(TomlValue::as_str).any(
                                    |existing_source| {
                                        overlay_sources.iter().filter_map(TomlValue::as_str).any(
                                            |overlay_source| {
                                                existing_source == overlay_source
                                                    || cfg!(windows)
                                                        && existing_source
                                                            .eq_ignore_ascii_case(overlay_source)
                                            },
                                        )
                                    },
                                )
                            })
                });
            }
        }
        for (key, value) in overlay_table {
            path.push(key.clone());
            if let Some(existing) = base_table.get_mut(&key) {
                merge_toml_values_at_path(existing, value, path);
            } else {
                base_table.insert(key, value);
            }
            path.pop();
        }
    } else {
        *base = overlay;
    }
}

fn is_shell_environment_filters_path(path: &[String]) -> bool {
    matches!(
        path,
        [policy, filters]
            if policy == "shell_environment_policy" && filters == "filters"
    )
}

/// Switching between legacy arrays and keyed filters replaces lower filter
/// fields instead of attempting to reconcile the two representations. Legacy
/// arrays already replace wholesale, so reconciling them would add merge
/// semantics that the legacy representation never supported.
fn replace_shell_environment_policy_filter_representation(
    base: &mut TomlValue,
    overlay: &TomlValue,
    path: &[String],
) {
    if !matches!(path, [policy] if policy == "shell_environment_policy") {
        return;
    }
    let Some(overlay_representation) =
        ShellEnvironmentPolicyFilterRepresentation::from_policy(overlay)
    else {
        return;
    };
    let TomlValue::Table(base) = base else {
        return;
    };

    for field in overlay_representation.displaced_fields() {
        base.remove(*field);
    }
}

/// Looks up a shell-environment filter pattern while ignoring case.
pub fn shell_environment_filter_entry<'a>(
    root: &'a TomlValue,
    path: &[String],
) -> Option<(&'a String, &'a TomlValue)> {
    let [policy, filters, pattern] = path else {
        return None;
    };
    if policy != "shell_environment_policy" || filters != "filters" {
        return None;
    }

    let pattern = pattern.to_lowercase();
    root.get(policy)?
        .get(filters)?
        .as_table()?
        .iter()
        .find(|(candidate, _)| candidate.to_lowercase() == pattern)
}

fn is_network_domains_path(path: &[String]) -> bool {
    matches!(
        path,
        [permissions, _, network, domains]
            if permissions == "permissions" && network == "network" && domains == "domains"
    ) || matches!(
        path,
        [application, network, domains]
            if application == "application" && network == "network" && domains == "domains"
    )
}

fn normalize_network_domain_keys(table: &mut toml::map::Map<String, TomlValue>) {
    let entries = std::mem::take(table);
    for (pattern, value) in entries {
        table.insert(normalize_host(&pattern), value);
    }
}

fn normalize_case_insensitive_keys(table: &mut toml::map::Map<String, TomlValue>) {
    let entries = std::mem::take(table);
    for (key, value) in entries {
        table.insert(key.to_lowercase(), value);
    }
}

#[cfg(test)]
#[path = "merge_tests.rs"]
mod tests;
