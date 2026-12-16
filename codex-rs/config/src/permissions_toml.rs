use std::collections::BTreeMap;

use crate::merge::merge_toml_values;
use codex_network_proxy::InjectedHeaderConfig;
use codex_network_proxy::MitmHookActionsConfig;
use codex_network_proxy::MitmHookBodyConfig;
use codex_network_proxy::MitmHookConfig;
use codex_network_proxy::MitmHookMatchConfig;
use codex_network_proxy::NetworkDomainPermission as ProxyNetworkDomainPermission;
use codex_network_proxy::NetworkMode;
use codex_network_proxy::NetworkProxyConfig;
use codex_network_proxy::NetworkUnixSocketPermission as ProxyNetworkUnixSocketPermission;
use codex_network_proxy::normalize_host;
use codex_protocol::permissions::FileSystemAccessMode;
use indexmap::IndexMap;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use thiserror::Error;
use toml::Value as TomlValue;

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, JsonSchema)]
pub struct PermissionsToml {
    #[serde(flatten)]
    pub entries: BTreeMap<String, PermissionProfileToml>,
}

impl PermissionsToml {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Resolve `profile_name` and all of its `extends` ancestors into one TOML
    /// profile.
    ///
    /// Parent profiles are merged before their children, so child keys override
    /// matching parent keys before callers compile the profile into runtime
    /// permissions. The returned profile keeps the selected profile's
    /// declaration metadata, such as `description` and `extends`.
    pub fn resolve_profile<F>(
        &self,
        profile_name: &str,
        mut parent_profile: F,
    ) -> Result<PermissionProfileToml, PermissionProfileResolutionError>
    where
        F: FnMut(&str) -> Option<PermissionProfileToml>,
    {
        let mut profiles = Vec::new();
        profile_ancestry(Some(profile_name), |name, child| {
            let profile = self
                .entries
                .get(name)
                .cloned()
                .or_else(|| parent_profile(name))
                .ok_or_else(|| match child {
                    None => PermissionProfileResolutionError::UndefinedProfile {
                        profile_name: name.to_string(),
                    },
                    Some(child) if name.starts_with(':') => {
                        PermissionProfileResolutionError::UnsupportedBuiltInParent {
                            profile_name: child.to_string(),
                            parent_profile_name: name.to_string(),
                        }
                    }
                    Some(child) => PermissionProfileResolutionError::UndefinedParent {
                        profile_name: child.to_string(),
                        parent_profile_name: name.to_string(),
                    },
                })?;
            let parent = profile.extends.clone();
            profiles.push(profile);
            Ok(parent)
        })?;
        let root =
            profiles
                .pop()
                .ok_or_else(|| PermissionProfileResolutionError::UndefinedProfile {
                    profile_name: profile_name.to_string(),
                })?;
        profiles
            .into_iter()
            .rev()
            .try_fold(root, merge_permission_profiles)
    }
}

/// Walk from the selected profile to its root. The caller chooses which layers
/// can supply each parent and whether a missing declaration is an error.
pub(crate) fn profile_ancestry(
    profile_name: Option<&str>,
    mut parent: impl FnMut(
        &str,
        Option<&str>,
    ) -> Result<Option<String>, PermissionProfileResolutionError>,
) -> Result<Vec<String>, PermissionProfileResolutionError> {
    let mut names: Vec<String> = Vec::new();
    let mut next = profile_name.map(str::to_owned);
    while let Some(name) = next {
        if let Some(start) = names.iter().position(|seen| seen == &name) {
            let mut cycle = names.split_off(start);
            cycle.push(name);
            return Err(PermissionProfileResolutionError::Cycle { cycle });
        }
        next = parent(&name, names.last().map(String::as_str))?;
        names.push(name);
    }
    Ok(names)
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct PermissionProfileToml {
    pub description: Option<String>,
    pub extends: Option<String>,
    pub workspace_roots: Option<WorkspaceRootsToml>,
    pub filesystem: Option<FilesystemPermissionsToml>,
    pub network: Option<NetworkToml>,
    pub credentials: Option<CredentialPermissionsToml>,
}

impl PermissionProfileToml {
    /// A credential-only table can constrain a sandbox profile defined by another source.
    pub fn is_credentials_only(&self) -> bool {
        matches!(
            self,
            Self {
                credentials: Some(settings),
                description: None,
                extends: None,
                workspace_roots: None,
                filesystem: None,
                network: None,
            } if *settings != CredentialPermissionsToml::default()
        )
    }
}

/// In `requirements.toml`, `[permissions.credentials]` sets shared credential policy and
/// `[permissions.<profile>.credentials]` sets policy for a named profile.
/// Omit the shared table until it contains a supported policy setting.
/// In `config.toml`, credentials use the named-profile form alongside filesystem and network.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, JsonSchema)]
pub struct CredentialPermissionsToml {
    /// Mask credential files for standalone Linux sandbox commands. Managed settings take precedence. Defaults to false.
    pub mask_files: Option<bool>,
    /// File rules applied when file masking is enabled.
    // Config path resolution updates arrays by position. Deduplicate only after loading.
    pub files: Option<Vec<CredentialFileRule>>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, PartialOrd, Ord, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CredentialFileRule {
    /// Absolute literal path to the credential file.
    pub path: String,
    /// Mask capture group 1 of this regular expression, or the whole file if omitted.
    pub extract: Option<String>,
    /// HTTPS destinations where the broker can restore the credential.
    pub url_prefixes: Vec<String>,
}

impl CredentialPermissionsToml {
    pub(crate) fn constrain_with(&mut self, other: &Self) {
        if self.mask_files != Some(false) {
            self.mask_files = other.mask_files.or(self.mask_files);
        }
        if let Some(files) = &other.files {
            self.files
                .get_or_insert_default()
                .extend(files.iter().cloned());
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PermissionProfileResolutionError {
    #[error("default_permissions refers to undefined profile `{profile_name}`")]
    UndefinedProfile { profile_name: String },
    #[error(
        "permissions profile `{profile_name}` extends undefined profile `{parent_profile_name}`"
    )]
    UndefinedParent {
        profile_name: String,
        parent_profile_name: String,
    },
    #[error(
        "permissions profile `{profile_name}` cannot extend unsupported built-in profile `{parent_profile_name}`"
    )]
    UnsupportedBuiltInParent {
        profile_name: String,
        parent_profile_name: String,
    },
    #[error(
        "permissions profile inheritance cycle detected: {}",
        cycle.join(" -> ")
    )]
    Cycle { cycle: Vec<String> },
    #[error("failed to serialize permissions profile while resolving inheritance: {source}")]
    SerializeProfileToml {
        #[source]
        source: toml::ser::Error,
    },
    #[error(
        "failed to deserialize merged permissions profile while resolving inheritance: {source}"
    )]
    DeserializeProfileToml {
        #[source]
        source: toml::de::Error,
    },
}

fn merge_permission_profiles(
    mut parent: PermissionProfileToml,
    mut child: PermissionProfileToml,
) -> Result<PermissionProfileToml, PermissionProfileResolutionError> {
    let merges_network_domains = parent
        .network
        .as_ref()
        .and_then(|network| network.domains.as_ref())
        .is_some()
        && child
            .network
            .as_ref()
            .and_then(|network| network.domains.as_ref())
            .is_some();

    // Description and inheritance metadata belong to the selected profile
    // declaration, so an inherited profile must not fill those gaps.
    parent.description = None;
    parent.extends = None;

    if merges_network_domains {
        normalize_profile_network_domains(&mut parent);
        normalize_profile_network_domains(&mut child);
    }

    let mut merged = TomlValue::try_from(parent)
        .map_err(|source| PermissionProfileResolutionError::SerializeProfileToml { source })?;
    let child = TomlValue::try_from(child)
        .map_err(|source| PermissionProfileResolutionError::SerializeProfileToml { source })?;
    merge_toml_values(&mut merged, &child);
    merged
        .try_into()
        .map_err(|source| PermissionProfileResolutionError::DeserializeProfileToml { source })
}

fn normalize_profile_network_domains(profile: &mut PermissionProfileToml) {
    let Some(domains) = profile
        .network
        .as_mut()
        .and_then(|network| network.domains.as_mut())
    else {
        return;
    };

    let entries = std::mem::take(&mut domains.entries);
    domains.entries = entries
        .into_iter()
        .map(|(pattern, permission)| (normalize_host(&pattern), permission))
        .collect();
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, JsonSchema)]
pub struct WorkspaceRootsToml {
    #[serde(flatten)]
    pub entries: BTreeMap<String, bool>,
}

impl WorkspaceRootsToml {
    pub fn enabled_roots(&self) -> impl Iterator<Item = &String> {
        self.entries
            .iter()
            .filter_map(|(path, enabled)| (*enabled).then_some(path))
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, JsonSchema)]
pub struct FilesystemPermissionsToml {
    /// Optional maximum depth for expanding unreadable glob patterns on
    /// platforms that snapshot glob matches before sandbox startup.
    #[schemars(range(min = 1))]
    pub glob_scan_max_depth: Option<usize>,
    #[serde(flatten)]
    pub entries: BTreeMap<String, FilesystemPermissionToml>,
}

impl FilesystemPermissionsToml {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema)]
#[serde(untagged)]
pub enum FilesystemPermissionToml {
    Access(FileSystemAccessMode),
    Scoped(BTreeMap<String, FileSystemAccessMode>),
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, JsonSchema)]
pub struct NetworkDomainPermissionsToml {
    #[serde(flatten)]
    pub entries: BTreeMap<String, NetworkDomainPermissionToml>,
}

impl NetworkDomainPermissionsToml {
    pub fn allowed_domains(&self) -> Option<Vec<String>> {
        let allowed_domains: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, permission)| matches!(permission, NetworkDomainPermissionToml::Allow))
            .map(|(pattern, _)| pattern.clone())
            .collect();
        (!allowed_domains.is_empty()).then_some(allowed_domains)
    }

    pub fn denied_domains(&self) -> Option<Vec<String>> {
        let denied_domains: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, permission)| matches!(permission, NetworkDomainPermissionToml::Deny))
            .map(|(pattern, _)| pattern.clone())
            .collect();
        (!denied_domains.is_empty()).then_some(denied_domains)
    }
}

#[derive(
    Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum NetworkDomainPermissionToml {
    Allow,
    Deny,
}

impl std::fmt::Display for NetworkDomainPermissionToml {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let permission = match self {
            Self::Allow => "allow",
            Self::Deny => "deny",
        };
        f.write_str(permission)
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, JsonSchema)]
pub struct NetworkUnixSocketPermissionsToml {
    #[serde(flatten)]
    pub entries: BTreeMap<String, NetworkUnixSocketPermissionToml>,
}

impl NetworkUnixSocketPermissionsToml {
    pub fn allow_unix_sockets(&self) -> Vec<String> {
        self.entries
            .iter()
            .filter(|(_, permission)| matches!(permission, NetworkUnixSocketPermissionToml::Allow))
            .map(|(path, _)| path.clone())
            .collect()
    }
}

#[derive(
    Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum NetworkUnixSocketPermissionToml {
    Allow,
    Deny,
}

impl std::fmt::Display for NetworkUnixSocketPermissionToml {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let permission = match self {
            Self::Allow => "allow",
            Self::Deny => "deny",
        };
        f.write_str(permission)
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct NetworkToml {
    pub enabled: Option<bool>,
    pub proxy_url: Option<String>,
    pub enable_socks5: Option<bool>,
    /// Route outbound TCP from managed Linux sandbox commands through the managed SOCKS5 proxy.
    pub transparent_tcp: Option<bool>,
    pub socks_url: Option<String>,
    pub enable_socks5_udp: Option<bool>,
    pub allow_upstream_proxy: Option<bool>,
    pub dangerously_allow_non_loopback_proxy: Option<bool>,
    pub dangerously_allow_all_unix_sockets: Option<bool>,
    #[schemars(with = "Option<NetworkModeSchema>")]
    pub mode: Option<NetworkMode>,
    pub domains: Option<NetworkDomainPermissionsToml>,
    pub unix_sockets: Option<NetworkUnixSocketPermissionsToml>,
    /// Permits local servers and direct host-loopback connections and skips the proxy's
    /// additional private-network destination checks. Proxy domain rules still apply.
    /// Defaults to true for MXC, which cannot enforce false; otherwise defaults to false.
    pub allow_local_binding: Option<bool>,
    pub mitm: Option<NetworkMitmToml>,
}

#[derive(Serialize, Debug, Clone, Default, PartialEq, Eq, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct NetworkMitmToml {
    /// Set to 2 when using origin-scoped hooks or credential substitution.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 2, max = 2))]
    pub version: Option<u8>,
    #[schemars(with = "Option<BTreeMap<String, NetworkMitmHookToml>>")]
    pub hooks: Option<IndexMap<String, NetworkMitmHookToml>>,
    #[schemars(with = "Option<BTreeMap<String, NetworkMitmActionToml>>")]
    pub actions: Option<IndexMap<String, NetworkMitmActionToml>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NetworkMitmTomlUnchecked {
    version: Option<u8>,
    pub hooks: Option<IndexMap<String, NetworkMitmHookToml>>,
    pub actions: Option<IndexMap<String, NetworkMitmActionToml>>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NetworkMitmHookToml {
    #[serde(default)]
    pub schemes: Vec<String>,
    #[serde(default)]
    pub ports: Vec<u16>,
    pub host: String,
    pub methods: Vec<String>,
    pub path_prefixes: Vec<String>,
    #[serde(default)]
    pub query: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub headers: BTreeMap<String, Vec<String>>,
    #[schemars(with = "Option<MitmHookBodyConfigSchema>")]
    pub body: Option<MitmHookBodyConfig>,
    pub action: Vec<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum NetworkModeSchema {
    Limited,
    Full,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct NetworkMitmActionToml {
    pub body_secret_substitution: Option<codex_network_proxy::BodySecretSubstitutionConfig>,
    pub aws_sigv4: Option<codex_network_proxy::AwsSigV4Config>,
    pub strip_request_headers: Vec<String>,
    pub inject_request_headers: Vec<NetworkMitmInjectedHeaderToml>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct NetworkMitmInjectedHeaderToml {
    pub placeholder: Option<String>,
    pub name: String,
    pub secret_env_var: Option<String>,
    pub secret_file: Option<String>,
    pub prefix: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema)]
#[serde(transparent)]
struct MitmHookBodyConfigSchema(pub serde_json::Value);

impl<'de> Deserialize<'de> for NetworkMitmToml {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let unchecked = NetworkMitmTomlUnchecked::deserialize(deserializer)?;
        let mitm = Self {
            version: unchecked.version,
            hooks: unchecked.hooks,
            actions: unchecked.actions,
        };
        mitm.validate_action_definitions()
            .map_err(serde::de::Error::custom)?;
        Ok(mitm)
    }
}

impl NetworkMitmToml {
    pub fn validate_action_definitions(&self) -> Result<(), String> {
        if let Some(version) = self.version
            && version != 2
        {
            return Err(format!("unsupported network.mitm.version {version}"));
        }
        if let Some(actions) = self.actions.as_ref() {
            for (action_name, action) in actions {
                let uses_placeholder = action
                    .inject_request_headers
                    .iter()
                    .any(|header| header.placeholder.is_some());
                if self.version.is_none()
                    && (uses_placeholder
                        || action.aws_sigv4.is_some()
                        || action.body_secret_substitution.is_some())
                {
                    return Err("scoped MITM actions require network.mitm.version = 2".to_string());
                }
                if action.is_empty() {
                    return Err(format!(
                        "network.mitm.actions.{action_name} must define at least one operation"
                    ));
                }
            }
        }

        let Some(hooks) = self.hooks.as_ref() else {
            return Ok(());
        };

        for (hook_name, hook) in hooks {
            let signing_count = hook
                .action
                .iter()
                .filter(|name| {
                    self.actions
                        .as_ref()
                        .and_then(|actions| actions.get(*name))
                        .is_some_and(|action| action.aws_sigv4.is_some())
                })
                .count();
            if signing_count > 1 {
                return Err(format!(
                    "network.mitm.hooks.{hook_name} must select at most one AWS signing action"
                ));
            }
            let substitution_count = hook
                .action
                .iter()
                .filter(|name| {
                    self.actions
                        .as_ref()
                        .and_then(|actions| actions.get(*name))
                        .is_some_and(|action| action.body_secret_substitution.is_some())
                })
                .count();
            if substitution_count > 1 {
                return Err(format!(
                    "network.mitm.hooks.{hook_name} must select at most one body substitution action"
                ));
            }
            if self.version.is_none() && (!hook.schemes.is_empty() || !hook.ports.is_empty()) {
                return Err("scoped MITM hooks require network.mitm.version = 2".to_string());
            }
            if hook.action.is_empty() {
                return Err(format!(
                    "network.mitm.hooks.{hook_name}.action must not be empty"
                ));
            }
        }

        Ok(())
    }

    pub fn to_runtime_hooks(
        &self,
        actions_by_name: Option<&IndexMap<String, NetworkMitmActionToml>>,
    ) -> Vec<MitmHookConfig> {
        self.hooks
            .as_ref()
            .map(|hooks| {
                hooks
                    .values()
                    .map(|hook| hook.to_runtime(actions_by_name))
                    .collect()
            })
            .unwrap_or_default()
    }
}

impl NetworkMitmActionToml {
    pub fn is_empty(&self) -> bool {
        self.body_secret_substitution.is_none()
            && self.aws_sigv4.is_none()
            && self.strip_request_headers.is_empty()
            && self.inject_request_headers.is_empty()
    }
}

impl NetworkToml {
    pub fn apply_to_network_proxy_config(&self, config: &mut NetworkProxyConfig) {
        if let Some(enabled) = self.enabled {
            config.enabled = enabled;
        }
        if let Some(proxy_url) = self.proxy_url.as_ref() {
            config.proxy_url = proxy_url.clone();
        }
        if let Some(transparent_tcp) = self.transparent_tcp {
            config.transparent_tcp = transparent_tcp;
        }
        if let Some(enable_socks5) = self.enable_socks5 {
            config.enable_socks5 = enable_socks5;
        }
        if let Some(socks_url) = self.socks_url.as_ref() {
            config.socks_url = socks_url.clone();
        }
        if let Some(enable_socks5_udp) = self.enable_socks5_udp {
            config.enable_socks5_udp = enable_socks5_udp;
        }
        if let Some(allow_upstream_proxy) = self.allow_upstream_proxy {
            config.allow_upstream_proxy = allow_upstream_proxy;
        }
        if let Some(dangerously_allow_non_loopback_proxy) =
            self.dangerously_allow_non_loopback_proxy
        {
            config.dangerously_allow_non_loopback_proxy = dangerously_allow_non_loopback_proxy;
        }
        if let Some(dangerously_allow_all_unix_sockets) = self.dangerously_allow_all_unix_sockets {
            config.dangerously_allow_all_unix_sockets = Some(dangerously_allow_all_unix_sockets);
        }
        if let Some(mode) = self.mode {
            config.mode = mode;
        }
        if let Some(domains) = self.domains.as_ref() {
            overlay_network_domain_permissions(config, domains);
        }
        if let Some(unix_sockets) = self.unix_sockets.as_ref() {
            let mut proxy_unix_sockets = config.unix_sockets.take().unwrap_or_default();
            for (path, permission) in &unix_sockets.entries {
                let permission = match permission {
                    NetworkUnixSocketPermissionToml::Allow => {
                        ProxyNetworkUnixSocketPermission::Allow
                    }
                    NetworkUnixSocketPermissionToml::Deny => ProxyNetworkUnixSocketPermission::Deny,
                };
                proxy_unix_sockets.entries.insert(path.clone(), permission);
            }
            config.unix_sockets = Some(proxy_unix_sockets);
        }
        if let Some(allow_local_binding) = self.allow_local_binding {
            config.allow_local_binding = Some(allow_local_binding);
        }
        if let Some(mitm) = self.mitm.as_ref() {
            config.mitm_hooks = mitm.to_runtime_hooks(mitm.actions.as_ref());
        }
        config.mitm = config.mode == NetworkMode::Limited || !config.mitm_hooks.is_empty();
    }

    pub fn to_network_proxy_config(&self) -> NetworkProxyConfig {
        let mut config = NetworkProxyConfig::default();
        self.apply_to_network_proxy_config(&mut config);
        config
    }
}

impl NetworkMitmHookToml {
    fn to_runtime(
        &self,
        actions_by_name: Option<&IndexMap<String, NetworkMitmActionToml>>,
    ) -> MitmHookConfig {
        MitmHookConfig {
            host: self.host.clone(),
            matcher: MitmHookMatchConfig {
                schemes: self.schemes.clone(),
                ports: self.ports.clone(),
                methods: self.methods.clone(),
                path_prefixes: self.path_prefixes.clone(),
                query: self.query.clone(),
                headers: self.headers.clone(),
                body: self.body.clone(),
            },
            actions: self.selected_actions(actions_by_name),
        }
    }

    fn selected_actions(
        &self,
        actions_by_name: Option<&IndexMap<String, NetworkMitmActionToml>>,
    ) -> MitmHookActionsConfig {
        let Some(actions_by_name) = actions_by_name else {
            return MitmHookActionsConfig::default();
        };

        let mut selected = MitmHookActionsConfig::default();
        for action_name in &self.action {
            if let Some(action) = actions_by_name.get(action_name) {
                if action.body_secret_substitution.is_some() {
                    selected.body_secret_substitution = action.body_secret_substitution.clone();
                }
                if action.aws_sigv4.is_some() {
                    selected.aws_sigv4 = action.aws_sigv4.clone();
                }
                selected
                    .strip_request_headers
                    .extend(action.strip_request_headers.clone());
                selected.inject_request_headers.extend(
                    action
                        .inject_request_headers
                        .iter()
                        .map(NetworkMitmInjectedHeaderToml::to_runtime),
                );
            }
        }
        selected
    }
}

impl NetworkMitmInjectedHeaderToml {
    fn to_runtime(&self) -> InjectedHeaderConfig {
        InjectedHeaderConfig {
            placeholder: self.placeholder.clone(),
            name: self.name.clone(),
            secret_env_var: self.secret_env_var.clone(),
            secret_file: self.secret_file.clone(),
            prefix: self.prefix.clone(),
        }
    }
}

pub fn overlay_network_domain_permissions(
    config: &mut NetworkProxyConfig,
    domains: &NetworkDomainPermissionsToml,
) {
    for (pattern, permission) in &domains.entries {
        let permission = match permission {
            NetworkDomainPermissionToml::Allow => ProxyNetworkDomainPermission::Allow,
            NetworkDomainPermissionToml::Deny => ProxyNetworkDomainPermission::Deny,
        };
        config.upsert_domain_permission(pattern.clone(), permission, normalize_host);
    }
}

#[cfg(test)]
#[path = "permissions_toml_tests.rs"]
mod tests;
