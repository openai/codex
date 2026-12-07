use codex_config::NetworkConstraints;
use codex_execpolicy::Policy;
use codex_mcp::NetworkPolicyMetadata;
use codex_network_proxy::BlockedRequestObserver;
use codex_network_proxy::ConfigState;
use codex_network_proxy::EnvironmentNetworkPolicy;
use codex_network_proxy::LocalBindingPolicy;
use codex_network_proxy::ManagedProxyLaunch;
use codex_network_proxy::ManagedProxyRouting;
use codex_network_proxy::NetworkDecision;
use codex_network_proxy::NetworkDomainPermission;
use codex_network_proxy::NetworkPolicyDecider;
use codex_network_proxy::NetworkProxy;
use codex_network_proxy::NetworkProxyAuditMetadata;
use codex_network_proxy::NetworkProxyConfig;
use codex_network_proxy::NetworkProxyConstraints;
use codex_network_proxy::NetworkProxyHandle;
use codex_network_proxy::NetworkProxyState;
use codex_network_proxy::apply_environment_policy;
use codex_network_proxy::environment_policy_from_config;
use codex_network_proxy::host_and_port_from_network_addr;
#[cfg(any(target_os = "windows", test))]
use codex_network_proxy::managed_proxy_ports;
use codex_network_proxy::normalize_host;
use codex_network_proxy::validate_policy_against_constraints;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::AskForApproval;
use codex_utils_path_uri::Platform;
use std::collections::HashSet;
use std::net::IpAddr;
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkProxySpec {
    base_config: NetworkProxyConfig,
    requirements: Option<NetworkConstraints>,
    config: NetworkProxyConfig,
    constraints: NetworkProxyConstraints,
    hard_deny_allowlist_misses: bool,
}

/// The executor handling the call determines whether it can use the shared proxy
/// and supplies local-binding semantics when it inherits the controller policy.
pub(crate) struct McpNetworkRoute<'a> {
    pub(crate) target_allows_proxy: bool,
    pub(crate) local_binding: LocalBindingPolicy,
    pub(crate) owner: Option<&'a EnvironmentNetworkPolicy>,
}

pub struct StartedNetworkProxy {
    proxy: NetworkProxy,
    network_policy_decider: Option<Arc<dyn NetworkPolicyDecider>>,
    _handle: Option<NetworkProxyHandle>,
}

impl StartedNetworkProxy {
    pub fn proxy(&self) -> NetworkProxy {
        self.proxy.clone()
    }

    pub(crate) fn network_policy_decider(&self) -> Option<Arc<dyn NetworkPolicyDecider>> {
        self.network_policy_decider.as_ref().map(Arc::clone)
    }
}

impl NetworkProxySpec {
    pub(crate) fn enabled(&self) -> bool {
        self.config.enabled
    }

    pub(crate) fn credential_broker_enabled(&self) -> bool {
        self.enabled() && self.config.credential_broker && self.constraints.enabled != Some(false)
    }

    pub fn proxy_host_and_port(&self) -> String {
        host_and_port_from_network_addr(&self.config.proxy_url, /*default_port*/ 3128)
    }

    pub fn transparent_tcp(&self) -> bool {
        self.config.transparent_tcp
    }

    pub fn socks_enabled(&self) -> bool {
        self.config.enable_socks5
    }

    #[cfg(any(target_os = "windows", test))]
    pub(crate) fn configured_proxy_ports(&self) -> std::io::Result<Vec<u16>> {
        managed_proxy_ports(&self.config).map_err(std::io::Error::other)
    }

    #[cfg(any(target_os = "windows", test))]
    pub(crate) fn allow_local_binding(&self) -> bool {
        self.config.allow_local_binding()
    }

    /// Returns the firewall settings and listener identities used by the Windows provisioning service.
    #[cfg(target_os = "windows")]
    pub fn windows_sandbox_proxy_listeners(
        &self,
    ) -> std::io::Result<(
        codex_windows_sandbox::WindowsSandboxProvisioningSettings,
        codex_windows_sandbox::WindowsSandboxProxyListeners,
    )> {
        if !self.config.enabled {
            return Ok((
                codex_windows_sandbox::WindowsSandboxProvisioningSettings::default(),
                codex_windows_sandbox::WindowsSandboxProxyListeners::default(),
            ));
        }

        let proxy_ports = self.configured_proxy_ports()?;
        let http_port = self
            .proxy_host_and_port()
            .rsplit_once(':')
            .and_then(|(_, port)| port.parse::<u16>().ok())
            .ok_or_else(|| std::io::Error::other("invalid HTTP proxy listener port"))?;
        let socks_port = self.config.enable_socks5.then(|| {
            proxy_ports
                .iter()
                .copied()
                .find(|port| *port != http_port)
                .unwrap_or(http_port)
        });
        Ok((
            codex_windows_sandbox::WindowsSandboxProvisioningSettings {
                proxy_ports,
                allow_local_binding: self.config.allow_local_binding(),
            },
            codex_windows_sandbox::WindowsSandboxProxyListeners {
                http_ports: vec![http_port],
                socks_ports: socks_port.into_iter().collect(),
            },
        ))
    }

    pub fn from_config_and_constraints(
        config: NetworkProxyConfig,
        requirements: Option<NetworkConstraints>,
        permission_profile: &PermissionProfile,
    ) -> std::io::Result<Self> {
        let base_config = config.clone();
        let hard_deny_allowlist_misses = requirements
            .as_ref()
            .is_some_and(Self::managed_allowed_domains_only);
        let (config, constraints) = if let Some(requirements) = requirements.as_ref() {
            Self::apply_requirements(
                config,
                requirements,
                permission_profile,
                hard_deny_allowlist_misses,
            )
        } else {
            (config, NetworkProxyConstraints::default())
        };
        if config.enabled
            && config.mitm
            && !config.credential_broker
            && config
                .mitm_hooks
                .iter()
                .any(|hook| hook.actions.aws_sigv4.is_some())
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "local AWS SigV4 hooks require features.credential_masking for protected shell snapshots",
            ));
        }
        validate_policy_against_constraints(&config, &constraints).map_err(|err| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("network proxy constraints are invalid: {err}"),
            )
        })?;
        Ok(Self {
            base_config,
            requirements,
            config,
            constraints,
            hard_deny_allowlist_misses,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn start_proxy(
        &self,
        hosting: crate::NetworkProxyHosting,
        permission_profile: &PermissionProfile,
        managed_proxy_routing: ManagedProxyRouting,
        local_binding_policy: LocalBindingPolicy,
        policy_decider: Option<Arc<dyn NetworkPolicyDecider>>,
        blocked_request_observer: Option<Arc<dyn BlockedRequestObserver>>,
        enable_network_approval_flow: bool,
        audit_metadata: NetworkProxyAuditMetadata,
    ) -> std::io::Result<StartedNetworkProxy> {
        let active_decider: Option<Arc<dyn NetworkPolicyDecider>> =
            if !enable_network_approval_flow || self.hard_deny_allowlist_misses {
                None
            } else if policy_decider.is_none() && Self::managed_sandbox_active(permission_profile) {
                Some(Arc::new(|_request| async {
                    NetworkDecision::ask("not_allowed")
                }))
            } else {
                policy_decider.clone()
            };
        let (proxy, handle) = match hosting {
            crate::NetworkProxyHosting::Local => {
                let launch = ManagedProxyLaunch::local(
                    self.runtime_config(),
                    self.constraints.clone(),
                    audit_metadata,
                    local_binding_policy,
                )
                .map_err(std::io::Error::other)?;
                let (proxy, handle) = NetworkProxy::start_managed(
                    launch,
                    managed_proxy_routing,
                    active_decider,
                    blocked_request_observer,
                )
                .await
                .map_err(std::io::Error::other)?;
                (proxy, Some(handle))
            }
            crate::NetworkProxyHosting::ExecutorOnly => (
                self.executor_proxy(Platform::native(), audit_metadata, active_decider)?,
                None,
            ),
        };
        Ok(StartedNetworkProxy {
            proxy,
            network_policy_decider: policy_decider,
            _handle: handle,
        })
    }

    pub(crate) fn executor_proxy(
        &self,
        executor_os: Platform,
        audit_metadata: NetworkProxyAuditMetadata,
        policy_decider: Option<Arc<dyn NetworkPolicyDecider>>,
    ) -> std::io::Result<NetworkProxy> {
        let state = NetworkProxyState::from_executor_policy(
            self.runtime_config(),
            self.constraints.clone(),
            executor_os,
            audit_metadata,
        )
        .map_err(std::io::Error::other)?;
        let mut builder = NetworkProxy::builder().state(Arc::new(state));
        if let Some(decider) = policy_decider {
            builder = builder.policy_decider_arc(decider);
        }
        builder.build_for_executor().map_err(std::io::Error::other)
    }

    pub(crate) fn recompute_for_permission_profile(
        &self,
        permission_profile: &PermissionProfile,
    ) -> std::io::Result<Self> {
        Self::from_config_and_constraints(
            self.base_config.clone(),
            self.requirements.clone(),
            permission_profile,
        )
    }

    /// Returns proxy activation and traffic policy without controller-owned runtime settings.
    pub fn environment_policy(&self) -> EnvironmentNetworkPolicy {
        environment_policy_from_config(&self.config, self.hard_deny_allowlist_misses)
    }

    pub(crate) fn for_environment(
        controller: Option<&Self>,
        policy: &EnvironmentNetworkPolicy,
        permission_profile: &PermissionProfile,
        exec_policy: &Policy,
        local_binding_policy: LocalBindingPolicy,
    ) -> std::io::Result<Self> {
        Self::compose_environment_policy(
            controller,
            policy,
            permission_profile,
            exec_policy,
            Some(local_binding_policy),
        )
    }

    fn compose_environment_policy(
        controller: Option<&Self>,
        policy: &EnvironmentNetworkPolicy,
        permission_profile: &PermissionProfile,
        exec_policy: &Policy,
        routed_binding: Option<LocalBindingPolicy>,
    ) -> std::io::Result<Self> {
        if routed_binding.is_some() && matches!(permission_profile, PermissionProfile::Disabled) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "environment network policy requires managed network enforcement",
            ));
        }
        if routed_binding.is_some() && controller.is_some_and(|controller| !controller.enabled()) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "environment network policy cannot override a disabled controller proxy",
            ));
        }
        let mut spec = match controller {
            Some(controller) => controller.recompute_for_permission_profile(permission_profile)?,
            None => Self::from_config_and_constraints(
                NetworkProxyConfig {
                    enabled: true,
                    // Without a controller, the owner supplies the entire permission ceiling.
                    dangerously_allow_all_unix_sockets: Some(true),
                    allow_local_binding: Some(policy.allow_local_binding.unwrap_or(false)),
                    ..NetworkProxyConfig::default()
                },
                /*requirements*/ None,
                permission_profile,
            )?,
        };
        apply_environment_policy(policy, &mut spec.config);
        spec.config.allow_local_binding =
            Some(routed_binding.unwrap_or_default().resolve(&spec.config));
        let protected_denials = spec.config.denied_domains().unwrap_or_default();

        // A fixed controller allowlist remains a ceiling; an expandable one is only a baseline.
        // Profiles without managed approvals must not reuse approvals cached by another profile.
        let fixed_allowlist = spec.hard_deny_allowlist_misses
            || spec.constraints.allowlist_expansion_enabled == Some(false);
        spec.hard_deny_allowlist_misses |= policy.managed_allowed_domains_only
            || !Self::managed_sandbox_active(permission_profile);
        let allow_owner_grants = !spec.hard_deny_allowlist_misses && !fixed_allowlist;
        if fixed_allowlist {
            spec.constraints.allowlist_expansion_enabled = None;
        } else {
            spec.constraints.allowed_domains =
                Some(spec.config.allowed_domains().unwrap_or_default());
            spec.constraints.allowlist_expansion_enabled = Some(allow_owner_grants);
        }
        spec.constraints.denylist_expansion_enabled = Some(true);

        // Saved grants can extend a reviewable owner policy; owner denials are restored last.
        let (allowed_domains, denied_domains) = exec_policy.compiled_network_domains();
        spec.config.apply_saved_domain_rules(
            if allow_owner_grants {
                allowed_domains
            } else {
                Vec::new()
            },
            &denied_domains,
        );
        for host in protected_denials {
            spec.config.upsert_domain_permission(
                host,
                NetworkDomainPermission::Deny,
                normalize_host,
            );
        }
        spec.constraints.denied_domains = spec.config.denied_domains();
        if routed_binding.is_some() {
            validate_policy_against_constraints(&spec.config, &spec.constraints).map_err(
                |error| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!(
                            "environment network policy violates managed requirements: {error}"
                        ),
                    )
                },
            )?;
        }
        tracing::debug!(
            controller_policy = ?controller.map(Self::environment_policy),
            controller_allow_all_unix_sockets = ?controller.and_then(|spec| spec.config.dangerously_allow_all_unix_sockets),
            attachment_policy = ?policy,
            effective_policy = ?spec.environment_policy(),
            "resolved environment network policy"
        );
        Ok(spec)
    }

    /// Derives the network restrictions a trusted MCP server may apply to a call.
    #[cfg_attr(not(test), expect(dead_code, reason = "used by the next PR"))]
    pub(crate) fn mcp_network_policy(
        controller: Option<&Self>,
        controller_profile: &PermissionProfile,
        route: McpNetworkRoute<'_>,
        permission_profile: &PermissionProfile,
        approval_policy: AskForApproval,
        exec_policy: &Policy,
    ) -> std::io::Result<NetworkPolicyMetadata> {
        let direct_network = permission_profile.network_sandbox_policy().is_enabled();
        // An owner can supply its own proxy when the controller is absent. A disabled
        // controller vetoes that route, so file tools receive an offline policy.
        let proxy_active = match route.owner {
            Some(owner) => controller.map_or(owner.requires_proxy || direct_network, Self::enabled),
            None => route.target_allows_proxy && controller.is_some_and(Self::enabled),
        };
        let network_enabled = proxy_active || (route.owner.is_none() && direct_network);
        let spec = if let Some(owner) = route.owner {
            // Offline file tools retain the owner's traffic rules without needing a startable proxy.
            Self::compose_environment_policy(
                controller,
                owner,
                permission_profile,
                exec_policy,
                proxy_active.then_some(route.local_binding),
            )?
        } else if let Some(controller) = controller
            && proxy_active
        {
            // The routed controller uses the thread's profile even for calls from another executor.
            let spec = controller.recompute_for_permission_profile(controller_profile)?;
            spec.with_exec_policy_network_rules(exec_policy)
                .unwrap_or(spec)
        } else {
            // Direct calls retain administrative policy, without importing unused proxy settings.
            Self::from_config_and_constraints(
                Default::default(),
                controller.and_then(|controller| controller.requirements.clone()),
                controller_profile,
            )?
        };

        let config = spec.config;
        // The native decider reviews fresh misses only for managed calls with approvals enabled.
        let can_review = (route.owner.is_some() || spec.requirements.is_some())
            && Self::managed_sandbox_active(permission_profile)
            && approval_policy != AskForApproval::Never;
        // The domain-only MCP contract cannot check DNS answers at connect time.
        // With local access restricted, only explicit IP grants are safe to forward.
        let require_ip_literal = proxy_active && !route.local_binding.resolve(&config);
        // An MXC executor cannot launch an active proxy with an explicit local-binding denial.
        let can_route =
            !(require_ip_literal && route.local_binding == LocalBindingPolicy::RequireTrue);
        let mut allowed_domains = config.allowed_domains().unwrap_or_default();
        if require_ip_literal {
            allowed_domains.retain(|rule| {
                !rule.contains(['*', '?']) && normalize_host(rule).parse::<IpAddr>().is_ok()
            });
        }
        let denied_domains = config.denied_domains().unwrap_or_default();
        // The receiver cannot prompt for review or enforce a proxy hook's per-request restrictions.
        let mut additional_denials = config.review_domains;
        if proxy_active {
            additional_denials.extend(
                config
                    .mitm_hooks
                    .iter()
                    .map(|hook| normalize_host(&hook.host)),
            );
        }
        Ok(NetworkPolicyMetadata {
            enabled: network_enabled && can_route && spec.constraints.enabled != Some(false),
            mode: config.mode,
            allowed_domains,
            denied_domains: Self::merge_domain_lists(denied_domains, &additional_denials),
            hard_deny_allowlist_misses: require_ip_literal
                || spec.hard_deny_allowlist_misses
                || (proxy_active && !can_review),
        })
    }

    pub(crate) fn with_exec_policy_network_rules(
        &self,
        exec_policy: &Policy,
    ) -> std::io::Result<Self> {
        let mut spec = self.clone();
        let (allowed, denied) = exec_policy.compiled_network_domains();
        spec.config.apply_saved_domain_rules(allowed, &denied);
        if validate_policy_against_constraints(&spec.config, &spec.constraints).is_ok() {
            return Ok(spec);
        }
        // A stale grant cannot invalidate saved denials. Fixed deny lists retain their configured set.
        spec.config.domains.clone_from(&self.config.domains);
        spec.config.apply_saved_domain_rules(Vec::new(), &denied);
        validate_policy_against_constraints(&spec.config, &spec.constraints).map_err(|err| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("network proxy constraints are invalid: {err}"),
            )
        })?;
        Ok(spec)
    }

    pub(crate) async fn apply_to_started_proxy(
        &self,
        started_proxy: &StartedNetworkProxy,
    ) -> std::io::Result<()> {
        started_proxy
            .proxy()
            .replace_policy(
                self.runtime_config(),
                self.constraints.clone(),
                Platform::native(),
            )
            .await
            .map_err(|err| {
                std::io::Error::other(format!("failed to update network proxy state: {err}"))
            })
    }

    #[cfg(test)]
    pub(crate) fn build_state_with_audit_metadata(
        &self,
        audit_metadata: NetworkProxyAuditMetadata,
        executor_os: Platform,
        local_binding_policy: LocalBindingPolicy,
    ) -> std::io::Result<NetworkProxyState> {
        let state = self.build_config_state_for_spec(executor_os)?;
        Ok(NetworkProxyState::from_static_config(
            state,
            audit_metadata,
            local_binding_policy,
        ))
    }

    fn runtime_config(&self) -> NetworkProxyConfig {
        let mut config = self.config.clone();
        if !self.enabled() {
            // Retained managed constraints must not let brokerage activate a disabled proxy.
            config.set_credential_broker_enabled(/*enabled*/ false);
        }
        config
    }

    pub(super) fn build_config_state_for_spec(
        &self,
        executor_os: Platform,
    ) -> std::io::Result<ConfigState> {
        ConfigState::new(self.runtime_config(), self.constraints.clone(), executor_os).map_err(
            |err| std::io::Error::other(format!("failed to build network proxy state: {err}")),
        )
    }

    fn apply_requirements(
        mut config: NetworkProxyConfig,
        requirements: &NetworkConstraints,
        permission_profile: &PermissionProfile,
        hard_deny_allowlist_misses: bool,
    ) -> (NetworkProxyConfig, NetworkProxyConstraints) {
        let mut constraints = NetworkProxyConstraints::default();
        let allowlist_expansion_enabled =
            Self::allowlist_expansion_enabled(permission_profile, hard_deny_allowlist_misses);
        let denylist_expansion_enabled = Self::denylist_expansion_enabled(permission_profile);

        if let Some(enabled) = requirements.enabled {
            config.enabled = enabled;
            constraints.enabled = Some(enabled);
        }
        if let Some(http_port) = requirements.http_port {
            config.proxy_url = format!("http://127.0.0.1:{http_port}");
        }
        if let Some(socks_port) = requirements.socks_port {
            config.socks_url = format!("http://127.0.0.1:{socks_port}");
        }
        if let Some(transparent_tcp) = requirements.transparent_tcp {
            config.transparent_tcp = transparent_tcp;
        }
        if let Some(allow_upstream_proxy) = requirements.allow_upstream_proxy {
            config.allow_upstream_proxy = allow_upstream_proxy;
            constraints.allow_upstream_proxy = Some(allow_upstream_proxy);
        }
        if let Some(dangerously_allow_non_loopback_proxy) =
            requirements.dangerously_allow_non_loopback_proxy
        {
            config.dangerously_allow_non_loopback_proxy = dangerously_allow_non_loopback_proxy;
            constraints.dangerously_allow_non_loopback_proxy =
                Some(dangerously_allow_non_loopback_proxy);
        }
        if let Some(dangerously_allow_all_unix_sockets) =
            requirements.dangerously_allow_all_unix_sockets
        {
            config.dangerously_allow_all_unix_sockets = Some(dangerously_allow_all_unix_sockets);
            constraints.dangerously_allow_all_unix_sockets =
                Some(dangerously_allow_all_unix_sockets);
        }
        let managed_allowed_domains = if hard_deny_allowlist_misses {
            Some(
                requirements
                    .domains
                    .as_ref()
                    .and_then(codex_config::NetworkDomainPermissionsToml::allowed_domains)
                    .unwrap_or_default(),
            )
        } else {
            requirements
                .domains
                .as_ref()
                .and_then(codex_config::NetworkDomainPermissionsToml::allowed_domains)
        };
        if let Some(managed_allowed_domains) = managed_allowed_domains {
            // Managed requirements seed the baseline allowlist. User additions
            // can extend that baseline unless managed-only mode pins the
            // effective allowlist to the managed set.
            let effective_allowed_domains = if allowlist_expansion_enabled {
                Self::merge_domain_lists(
                    managed_allowed_domains.clone(),
                    config.allowed_domains().as_deref().unwrap_or(&[]),
                )
            } else {
                managed_allowed_domains.clone()
            };
            config.set_allowed_domains(effective_allowed_domains);
            constraints.allowed_domains = Some(managed_allowed_domains);
            constraints.allowlist_expansion_enabled = Some(allowlist_expansion_enabled);
        }
        let managed_denied_domains = requirements
            .domains
            .as_ref()
            .and_then(codex_config::NetworkDomainPermissionsToml::denied_domains);
        if let Some(mut managed_denied_domains) = managed_denied_domains {
            // The managed allowlist can contain a shadowed spelling of a denied
            // selector. Explicitly deny that spelling for text-based executors.
            let denied: HashSet<_> = managed_denied_domains
                .iter()
                .filter_map(|pattern| codex_network_proxy::canonical_deny_pattern(pattern).ok())
                .collect();
            for pattern in constraints.allowed_domains.iter().flatten() {
                if codex_network_proxy::canonical_review_pattern(pattern)
                    .is_ok_and(|selector| denied.contains(&selector))
                {
                    managed_denied_domains.push(pattern.clone());
                }
            }
            let effective_denied_domains = if denylist_expansion_enabled {
                Self::merge_domain_lists(
                    managed_denied_domains.clone(),
                    config.denied_domains().as_deref().unwrap_or(&[]),
                )
            } else {
                managed_denied_domains.clone()
            };
            config.set_denied_domains(effective_denied_domains);
            constraints.denied_domains = Some(managed_denied_domains);
            constraints.denylist_expansion_enabled = Some(denylist_expansion_enabled);
        }
        if let Some(review_domains) = &requirements.review_domains {
            config.review_domains =
                Self::merge_domain_lists(review_domains.clone(), &config.review_domains);
        }
        if requirements.unix_sockets.is_some() {
            let allow_unix_sockets = requirements
                .unix_sockets
                .as_ref()
                .map(codex_config::NetworkUnixSocketPermissionsToml::allow_unix_sockets)
                .unwrap_or_default();
            config.set_allow_unix_sockets(allow_unix_sockets.clone());
            constraints.allow_unix_sockets = Some(allow_unix_sockets);
        }
        if let Some(allow_local_binding) = requirements.allow_local_binding {
            config.allow_local_binding = Some(allow_local_binding);
            constraints.allow_local_binding = Some(allow_local_binding);
        }

        (config, constraints)
    }

    fn allowlist_expansion_enabled(
        permission_profile: &PermissionProfile,
        hard_deny_allowlist_misses: bool,
    ) -> bool {
        Self::managed_sandbox_active(permission_profile) && !hard_deny_allowlist_misses
    }

    fn managed_allowed_domains_only(requirements: &NetworkConstraints) -> bool {
        requirements.managed_allowed_domains_only.unwrap_or(false)
    }

    fn denylist_expansion_enabled(permission_profile: &PermissionProfile) -> bool {
        Self::managed_sandbox_active(permission_profile)
    }

    fn managed_sandbox_active(permission_profile: &PermissionProfile) -> bool {
        matches!(permission_profile, PermissionProfile::Managed { .. })
    }

    fn merge_domain_lists(mut managed: Vec<String>, user_entries: &[String]) -> Vec<String> {
        for entry in user_entries {
            if !managed
                .iter()
                .any(|managed_entry| managed_entry.eq_ignore_ascii_case(entry))
            {
                managed.push(entry.clone());
            }
        }
        managed
    }
}

#[cfg(test)]
#[path = "mcp_network_policy_tests.rs"]
mod mcp_network_policy_tests;

#[cfg(test)]
#[path = "network_proxy_spec_tests.rs"]
mod tests;
