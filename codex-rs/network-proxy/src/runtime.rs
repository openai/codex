use crate::aws_sigv4::AwsSigV4Signer;
use crate::aws_sigv4::mask_local_aws_env;
use crate::aws_sigv4::mask_local_aws_text;
use crate::config::NetworkDomainPermission;
use crate::config::NetworkMode;
use crate::config::NetworkProxyConfig;
use crate::config::ValidatedUnixSocketPath;
use crate::credential_broker::CredentialBroker;
use crate::credential_broker::ExecutionFileCredentials;
use crate::credential_broker::env_value;
use crate::domain_matcher::DomainPatternSet;
use crate::mitm::MitmState;
use crate::mitm::MitmUpstreamConfig;
use crate::mitm_hook::HookEvaluation;
use crate::mitm_hook::MitmHooksByHost;
use crate::mitm_hook::evaluate_mitm_hooks;
use crate::network_policy::NetworkPolicyAuditObserver;
use crate::policy::Host;
use crate::policy::is_non_public_ip;
use crate::policy::normalize_host;
use crate::policy::unscoped_ip_literal;
use crate::reasons::REASON_DENIED;
use crate::reasons::REASON_NOT_ALLOWED;
use crate::reasons::REASON_NOT_ALLOWED_LOCAL;
use crate::state::NetworkProxyConstraintError;
use crate::state::NetworkProxyConstraints;
use crate::state::validate_policy_against_constraints;
use anyhow::Context;
use anyhow::Result;
use codex_utils_absolute_path::AbsolutePathBuf;
use opentelemetry::trace::SpanContext;
use serde::Deserialize;
use serde::Serialize;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::future::Future;
use std::net::IpAddr;
use std::net::SocketAddr;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use time::OffsetDateTime;
use tokio::net::lookup_host;
use tokio::sync::RwLock;
use tokio::time::timeout;
use tracing::debug;
use tracing::info;
use tracing::warn;

const MAX_BLOCKED_EVENTS: usize = 200;
const DNS_LOOKUP_TIMEOUT: Duration = Duration::from_secs(2);
const NETWORK_POLICY_VIOLATION_PREFIX: &str = "CODEX_NETWORK_POLICY_VIOLATION";

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NetworkProxyAuditMetadata {
    pub conversation_id: Option<String>,
    pub app_version: Option<String>,
    pub user_account_id: Option<String>,
    pub auth_mode: Option<String>,
    pub originator: Option<String>,
    pub user_email: Option<String>,
    pub terminal_type: Option<String>,
    pub model: Option<String>,
    pub slug: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostBlockReason {
    Denied,
    NotAllowed,
    NotAllowedLocal,
}

impl HostBlockReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Denied => REASON_DENIED,
            Self::NotAllowed => REASON_NOT_ALLOWED,
            Self::NotAllowedLocal => REASON_NOT_ALLOWED_LOCAL,
        }
    }
}

impl std::fmt::Display for HostBlockReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HostAuthorization {
    RequireAllowlist,
    Approved,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostBlockDecision {
    Allowed,
    Blocked(HostBlockReason),
}

#[derive(Clone, Debug, Serialize)]
pub struct BlockedRequest {
    pub host: String,
    pub reason: String,
    pub client: Option<String>,
    pub method: Option<String>,
    pub mode: Option<NetworkMode>,
    pub protocol: String,
    #[serde(skip)]
    pub execution_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decision: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    pub timestamp: i64,
}

pub struct BlockedRequestArgs {
    pub host: String,
    pub reason: String,
    pub client: Option<String>,
    pub method: Option<String>,
    pub mode: Option<NetworkMode>,
    pub protocol: String,
    pub decision: Option<String>,
    pub source: Option<String>,
    pub port: Option<u16>,
}

impl BlockedRequest {
    pub fn new(args: BlockedRequestArgs) -> Self {
        let BlockedRequestArgs {
            host,
            reason,
            client,
            method,
            mode,
            protocol,
            decision,
            source,
            port,
        } = args;
        Self {
            host,
            reason,
            client,
            method,
            mode,
            protocol,
            execution_id: None,
            decision,
            source,
            port,
            timestamp: unix_timestamp(),
        }
    }
}

fn blocked_request_violation_log_line(entry: &BlockedRequest) -> String {
    match serde_json::to_string(entry) {
        Ok(json) => format!("{NETWORK_POLICY_VIOLATION_PREFIX} {json}"),
        Err(err) => {
            debug!("failed to serialize blocked request for violation log: {err}");
            format!(
                "{NETWORK_POLICY_VIOLATION_PREFIX} host={} reason={}",
                entry.host, entry.reason
            )
        }
    }
}

#[derive(Clone)]
pub struct ConfigState {
    /// Preserve the target when policy edits rebuild state on a controller.
    pub(crate) executor_os: crate::Platform,
    pub config: NetworkProxyConfig,
    pub(crate) brokerage_created_default_allowlist: bool,
    pub allow_set: DomainPatternSet,
    pub deny_set: DomainPatternSet,
    pub review_set: DomainPatternSet,
    pub mitm: Option<Arc<MitmState>>,
    pub mitm_hooks: MitmHooksByHost,
    pub constraints: NetworkProxyConstraints,
    pub blocked: VecDeque<BlockedRequest>,
    pub blocked_total: u64,
}

impl ConfigState {
    /// Compiles policy for the executor OS and initializes local MITM state when enabled.
    /// Socket paths are validated without native normalization or filesystem access.
    pub fn new(
        config: NetworkProxyConfig,
        constraints: NetworkProxyConstraints,
        executor_os: crate::Platform,
    ) -> Result<Self> {
        Self::with_platform_roots(
            config,
            constraints,
            executor_os,
            &crate::certs::PlatformRoots::new(),
        )
    }

    pub(crate) fn with_platform_roots(
        config: NetworkProxyConfig,
        constraints: NetworkProxyConstraints,
        executor_os: crate::Platform,
        platform_roots: &crate::certs::PlatformRoots,
    ) -> Result<Self> {
        let mut state = crate::state::build_policy_state(config, constraints, executor_os)?;
        if state.config.mitm {
            state.mitm = Some(Arc::new(MitmState::new(
                MitmUpstreamConfig {
                    allow_upstream_proxy: state.config.allow_upstream_proxy,
                    external_ca: state.config.mitm_ca.clone(),
                },
                platform_roots,
            )?));
        }
        Ok(state)
    }

    /// Explicit deny wins over review and allow, including equivalent numeric hosts.
    fn configured_host_decision(&self, host: &str) -> HostBlockDecision {
        let numeric = crate::policy::numeric_host_address(host);
        if domains_match_host_or_unscoped(&self.deny_set, host)
            || numeric.is_some_and(|ip| self.deny_set.restricts_ip(ip))
        {
            HostBlockDecision::Blocked(HostBlockReason::Denied)
        } else if !domains_match_host_or_unscoped(&self.review_set, host)
            && !numeric.is_some_and(|ip| self.review_set.restricts_ip(ip))
            && domains_match_host_or_unscoped(&self.allow_set, host)
        {
            HostBlockDecision::Allowed
        } else {
            HostBlockDecision::Blocked(HostBlockReason::NotAllowed)
        }
    }

    fn local_aws_signers(&self) -> Vec<Arc<AwsSigV4Signer>> {
        if !self.config.enabled || !self.config.credential_broker || !self.config.mitm {
            return Vec::new();
        }
        self.mitm_hooks
            .values()
            .flatten()
            .filter_map(|hook| hook.actions.aws_sigv4.clone())
            .collect()
    }
}

pub trait ConfigReloader: Send + Sync {
    /// Human-readable description of where config is loaded from, for logs.
    fn source_label(&self) -> String;

    /// Return a freshly loaded state if a reload is needed; otherwise, return `None`.
    fn maybe_reload(&self) -> ConfigReloaderFuture<'_, Option<ConfigState>>;

    /// Force a reload, regardless of whether a change was detected.
    fn reload_now(&self) -> ConfigReloaderFuture<'_, ConfigState>;
}

pub type ConfigReloaderFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;

struct StaticConfigReloader;

impl ConfigReloader for StaticConfigReloader {
    fn source_label(&self) -> String {
        "static config state".to_string()
    }

    fn maybe_reload(&self) -> ConfigReloaderFuture<'_, Option<ConfigState>> {
        Box::pin(async { Ok(None) })
    }

    fn reload_now(&self) -> ConfigReloaderFuture<'_, ConfigState> {
        Box::pin(async { anyhow::bail!("static config state cannot be reloaded") })
    }
}

struct StaticNetworkProxyReloader(ConfigState);

impl ConfigReloader for StaticNetworkProxyReloader {
    fn source_label(&self) -> String {
        "StaticNetworkProxyReloader".to_string()
    }

    fn maybe_reload(&self) -> ConfigReloaderFuture<'_, Option<ConfigState>> {
        Box::pin(async { Ok(None) })
    }

    fn reload_now(&self) -> ConfigReloaderFuture<'_, ConfigState> {
        Box::pin(async { Ok(self.0.clone()) })
    }
}

pub trait BlockedRequestObserver: Send + Sync + 'static {
    fn on_blocked_request(&self, request: BlockedRequest) -> BlockedRequestObserverFuture<'_>;
}

pub type BlockedRequestObserverFuture<'a> = Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

impl<O: BlockedRequestObserver + ?Sized> BlockedRequestObserver for Arc<O> {
    fn on_blocked_request(&self, request: BlockedRequest) -> BlockedRequestObserverFuture<'_> {
        Box::pin(async move { (**self).on_blocked_request(request).await })
    }
}

impl<F, Fut> BlockedRequestObserver for F
where
    F: Fn(BlockedRequest) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    fn on_blocked_request(&self, request: BlockedRequest) -> BlockedRequestObserverFuture<'_> {
        Box::pin((self)(request))
    }
}

/// How the executor resolves and validates local binding when managed networking is enabled.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LocalBindingPolicy {
    /// Omission defaults to false; either explicit value is accepted.
    #[default]
    DefaultFalse,
    /// Omission defaults to true; explicit false is rejected.
    RequireTrue,
}

impl LocalBindingPolicy {
    /// Resolves omission without changing the configured value.
    pub fn resolve(self, config: &NetworkProxyConfig) -> bool {
        config
            .allow_local_binding
            .unwrap_or(config.enabled && self == Self::RequireTrue)
    }

    pub(crate) fn resolved_config(self, config: &NetworkProxyConfig) -> NetworkProxyConfig {
        NetworkProxyConfig {
            allow_local_binding: Some(self.resolve(config)),
            ..config.clone()
        }
    }
}

pub struct NetworkProxyState {
    state: Arc<RwLock<ConfigState>>,
    /// Belongs to this proxy; config retains omission for launches on other executors.
    pub(crate) local_binding_policy: LocalBindingPolicy,
    standalone: bool,
    pub(crate) proxy_private_ips_via_upstream: bool,
    pub(crate) tcp_upstream_proxy: Option<crate::TcpUpstreamProxy>,
    reloader: Arc<dyn ConfigReloader>,
    blocked_request_observer: Arc<RwLock<Option<Arc<dyn BlockedRequestObserver>>>>,
    pub(crate) policy_audit_observer: Option<NetworkPolicyAuditObserver>,
    pub(crate) launch_span_context: Option<SpanContext>,
    pub(crate) process_log_metadata: crate::NetworkProxyProcessLogMetadata,
    /// Shared by this proxy's listeners; rebinding leaves other proxies' cached brokers intact.
    credential_broker: Arc<std::sync::RwLock<CredentialBroker>>,
    local_aws_signers: Arc<std::sync::RwLock<Vec<Arc<AwsSigV4Signer>>>>,
    audit_metadata: NetworkProxyAuditMetadata,
    execution_attributions: Arc<Mutex<HashMap<String, ExecutionAttribution>>>,
    // Only a connection authenticated by its execution's bridge token gets this table.
    file_credentials: Option<Arc<ExecutionFileCredentials>>,
    environment_id: Option<Arc<str>>,
    execution_id: Option<Arc<str>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HostMitmRequirement {
    None,
    Credential(crate::brokered_tunnel::BrokeredProtocols),
    Always,
}

#[derive(Clone)]
struct ExecutionAttribution {
    environment_id: String,
    execution_id: String,
    file_credentials: Arc<ExecutionFileCredentials>,
}

impl std::fmt::Debug for NetworkProxyState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Avoid logging internal state (config contents, compiled domain patterns, etc.) which can be noisy
        // and may contain sensitive paths.
        f.debug_struct("NetworkProxyState").finish_non_exhaustive()
    }
}

impl Clone for NetworkProxyState {
    fn clone(&self) -> Self {
        Self {
            state: self.state.clone(),
            local_binding_policy: self.local_binding_policy,
            standalone: self.standalone,
            proxy_private_ips_via_upstream: self.proxy_private_ips_via_upstream,
            tcp_upstream_proxy: self.tcp_upstream_proxy.clone(),
            reloader: self.reloader.clone(),
            blocked_request_observer: self.blocked_request_observer.clone(),
            policy_audit_observer: self.policy_audit_observer.clone(),
            launch_span_context: self.launch_span_context.clone(),
            process_log_metadata: self.process_log_metadata.clone(),
            credential_broker: self.credential_broker.clone(),
            local_aws_signers: self.local_aws_signers.clone(),
            audit_metadata: self.audit_metadata.clone(),
            execution_attributions: self.execution_attributions.clone(),
            file_credentials: self.file_credentials.clone(),
            environment_id: self.environment_id.clone(),
            execution_id: self.execution_id.clone(),
        }
    }
}

impl NetworkProxyState {
    /// Selects routing for permitted private IPs without changing destination policy.
    /// Set by the execution host, independently of reloadable or remote policy.
    pub fn set_proxy_private_ips_via_upstream(&mut self, enabled: bool) {
        self.proxy_private_ips_via_upstream = enabled;
    }

    /// Require the trusted HTTP CONNECT endpoint for opaque SOCKS TCP connections.
    pub fn set_tcp_upstream_proxy(&mut self, proxy: crate::TcpUpstreamProxy) {
        self.tcp_upstream_proxy = Some(proxy);
    }

    /// A remote DNS answer cannot be checked at our direct socket boundary.
    pub(crate) async fn permits_remote_tcp_dns(&self) -> Result<bool> {
        self.reload_if_needed().await?;
        let guard = self.state.read().await;
        Ok(self.local_binding_policy.resolve(&guard.config)
            && !guard.deny_set.may_restrict_ip()
            && !guard.review_set.may_restrict_ip())
    }

    /// Compile controller policy without loading the executor's CA or trust bundle.
    pub fn from_executor_policy(
        config: NetworkProxyConfig,
        constraints: NetworkProxyConstraints,
        executor_os: crate::Platform,
        audit_metadata: NetworkProxyAuditMetadata,
    ) -> Result<Self> {
        let policy = crate::state::build_policy_state(config, constraints, executor_os)?;
        Ok(Self::with_reloader_and_audit_metadata(
            policy,
            Arc::new(StaticConfigReloader),
            audit_metadata,
            LocalBindingPolicy::DefaultFalse,
        ))
    }

    /// Builds runtime state for one executor-local proxy launch.
    /// The launching executor supplies its own OS; the wire policy cannot override it.
    pub fn from_remote_launch_config(
        launch: crate::RemoteNetworkProxyLaunchConfig,
        executor_os: crate::Platform,
        credential_brokers: &crate::RemoteCredentialBrokerCache,
        environment: &HashMap<String, String>,
    ) -> Result<Self> {
        let crate::RemoteNetworkProxyLaunchConfig {
            proxy,
            audit_metadata,
            environment_id,
            execution_id,
            policy_decision_timeout_ms: _,
        } = launch;
        anyhow::ensure!(
            proxy.enabled,
            "executor-local network proxy launch requires an enabled proxy"
        );
        let mut config = proxy.into_network_proxy_config();
        config.configure_credential_broker_environment(environment);
        let state = ConfigState::new(config, NetworkProxyConstraints::default(), executor_os)?;
        let cached_broker = credential_brokers.broker_if_enabled(
            environment_id.as_deref(),
            audit_metadata.conversation_id.as_deref(),
            &state.config,
        );
        let mut proxy_state = Self {
            environment_id: environment_id.map(Into::into),
            execution_id: execution_id.map(Into::into),
            ..Self::with_reloader_and_audit_metadata(
                state,
                Arc::new(StaticConfigReloader),
                audit_metadata,
                LocalBindingPolicy::DefaultFalse,
            )
        };
        if let Some(broker) = cached_broker {
            proxy_state.credential_broker = Arc::new(std::sync::RwLock::new(broker));
        }
        Ok(proxy_state)
    }

    /// Builds a proxy state whose explicit reloads restore the initial configuration.
    pub fn from_static_config(
        state: ConfigState,
        audit_metadata: NetworkProxyAuditMetadata,
        local_binding_policy: LocalBindingPolicy,
    ) -> Self {
        let reloader = Arc::new(StaticNetworkProxyReloader(state.clone()));
        Self::with_reloader_and_audit_metadata(
            state,
            reloader,
            audit_metadata,
            local_binding_policy,
        )
    }

    /// A standalone policy may narrow a wildcard ceiling to an explicit local grant.
    pub fn from_standalone_config(state: ConfigState, reloader: Arc<dyn ConfigReloader>) -> Self {
        Self {
            standalone: true,
            ..Self::with_reloader(state, reloader)
        }
    }

    pub fn with_reloader(state: ConfigState, reloader: Arc<dyn ConfigReloader>) -> Self {
        Self::with_reloader_and_audit_metadata(
            state,
            reloader,
            NetworkProxyAuditMetadata::default(),
            LocalBindingPolicy::DefaultFalse,
        )
    }

    pub fn with_reloader_and_blocked_observer(
        state: ConfigState,
        reloader: Arc<dyn ConfigReloader>,
        blocked_request_observer: Option<Arc<dyn BlockedRequestObserver>>,
    ) -> Self {
        Self::with_reloader_and_audit_metadata_and_blocked_observer(
            state,
            reloader,
            NetworkProxyAuditMetadata::default(),
            LocalBindingPolicy::DefaultFalse,
            blocked_request_observer,
        )
    }

    pub fn with_reloader_and_audit_metadata(
        state: ConfigState,
        reloader: Arc<dyn ConfigReloader>,
        audit_metadata: NetworkProxyAuditMetadata,
        local_binding_policy: LocalBindingPolicy,
    ) -> Self {
        Self::with_reloader_and_audit_metadata_and_blocked_observer(
            state,
            reloader,
            audit_metadata,
            local_binding_policy,
            /*blocked_request_observer*/ None,
        )
    }

    pub fn with_reloader_and_audit_metadata_and_blocked_observer(
        state: ConfigState,
        reloader: Arc<dyn ConfigReloader>,
        audit_metadata: NetworkProxyAuditMetadata,
        local_binding_policy: LocalBindingPolicy,
        blocked_request_observer: Option<Arc<dyn BlockedRequestObserver>>,
    ) -> Self {
        let credential_broker = CredentialBroker::new(state.config.credential_broker);
        credential_broker.configure(&local_binding_policy.resolved_config(&state.config));
        Self {
            credential_broker: Arc::new(std::sync::RwLock::new(credential_broker)),
            local_aws_signers: Arc::new(std::sync::RwLock::new(state.local_aws_signers())),
            state: Arc::new(RwLock::new(state)),
            local_binding_policy,
            standalone: false,
            proxy_private_ips_via_upstream: false,
            tcp_upstream_proxy: None,
            reloader,
            blocked_request_observer: Arc::new(RwLock::new(blocked_request_observer)),
            policy_audit_observer: None,
            launch_span_context: None,
            process_log_metadata: crate::NetworkProxyProcessLogMetadata::default(),
            audit_metadata,
            execution_attributions: Arc::new(Mutex::new(HashMap::new())),
            file_credentials: None,
            environment_id: None,
            execution_id: None,
        }
    }

    pub(crate) fn register_execution(
        &self,
        attribution_token: &str,
        environment_id: &str,
        execution_id: &str,
    ) -> Result<()> {
        let mut attributions = self
            .execution_attributions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let std::collections::hash_map::Entry::Vacant(slot) =
            attributions.entry(attribution_token.to_owned())
        else {
            anyhow::bail!("network proxy attribution token is already in use");
        };
        slot.insert(ExecutionAttribution {
            environment_id: environment_id.to_owned(),
            execution_id: execution_id.to_owned(),
            file_credentials: Arc::default(),
        });
        Ok(())
    }

    pub(crate) fn unregister_execution(&self, attribution_token: &str) {
        if let Some(execution) = self
            .execution_attributions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(attribution_token)
        {
            // Existing TLS connections retain the table after their token is unregistered.
            execution.file_credentials.revoke();
        }
    }

    pub(crate) fn revoke_execution_file_credentials(&self, token: &str) {
        if let Some(registration) = self
            .execution_attributions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(token)
        {
            registration.file_credentials.revoke();
        }
    }

    pub(crate) fn for_execution_token(&self, token: &str) -> Option<Self> {
        let attribution = self
            .execution_attributions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(token)?
            .clone();
        Some(Self {
            environment_id: Some(attribution.environment_id.into()),
            execution_id: Some(attribution.execution_id.into()),
            file_credentials: Some(attribution.file_credentials),
            ..self.clone()
        })
    }

    pub(crate) fn for_environment_id(&self, environment_id: Option<&str>) -> Self {
        Self {
            file_credentials: None,
            environment_id: environment_id
                .map(Arc::from)
                .or_else(|| self.environment_id.clone()),
            ..self.clone()
        }
    }

    pub(crate) fn environment_id(&self) -> Option<&str> {
        self.environment_id.as_deref()
    }

    pub(crate) fn execution_id(&self) -> Option<String> {
        self.execution_id.as_deref().map(str::to_string)
    }

    pub async fn set_blocked_request_observer(
        &self,
        blocked_request_observer: Option<Arc<dyn BlockedRequestObserver>>,
    ) {
        let mut observer = self.blocked_request_observer.write().await;
        *observer = blocked_request_observer;
    }

    /// Installs a best-effort observer for every final domain and non-domain policy decision.
    pub fn set_policy_audit_observer(&mut self, observer: NetworkPolicyAuditObserver) {
        self.policy_audit_observer = Some(observer);
    }

    /// Retains the initiating process request's trace reference for network decision logs.
    pub fn set_launch_span_context(&mut self, span_context: SpanContext) {
        self.launch_span_context = span_context.is_valid().then_some(span_context);
    }

    /// Adds launch-local log fields. Registration IDs must come from the executor, not the peer.
    pub fn set_process_log_metadata(&mut self, metadata: crate::NetworkProxyProcessLogMetadata) {
        self.process_log_metadata = metadata;
    }

    pub fn audit_metadata(&self) -> &NetworkProxyAuditMetadata {
        &self.audit_metadata
    }

    pub(crate) fn credential_broker(&self) -> CredentialBroker {
        self.credential_broker
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) async fn bind_credential_broker_environment(
        &self,
        credential_brokers: &crate::RemoteCredentialBrokerCache,
        environment: &HashMap<String, String>,
    ) -> Result<()> {
        self.reload_if_needed().await?;
        let mut state = self.state.write().await;
        let mut config = self.local_binding_policy.resolved_config(&state.config);
        config.configure_credential_broker_environment(environment);
        // Captures are complete environments: absent hints are removals, not launch fallbacks.
        config.credential_broker_context = self
            .credential_broker_environment(environment)
            .provider_context_keys
            .into_iter()
            .filter_map(|key| env_value(environment, &key).map(|value| (key, value.to_string())))
            .collect::<HashMap<_, _>>()
            .into();
        let broker = credential_brokers
            .broker_if_enabled(
                self.environment_id(),
                self.audit_metadata.conversation_id.as_deref(),
                &config,
            )
            .context("credential brokerage is disabled for the startup environment")?;
        state.config.credential_broker_context = config.credential_broker_context;
        *self
            .credential_broker
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = broker;
        Ok(())
    }

    fn install_config(&self, current: &mut ConfigState, next: ConfigState) {
        // Recompiling identical config can still replace the upstream CA roots.
        self.revoke_file_credentials();
        let mut signers = self
            .local_aws_signers
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *signers = next.local_aws_signers();
        *current = next;
    }

    fn revoke_file_credentials(&self) {
        for execution in self
            .execution_attributions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
        {
            execution.file_credentials.revoke();
        }
    }

    pub(crate) fn mask_local_aws_credentials(
        &self,
        env: &mut HashMap<String, String>,
        ca_path: Option<&Path>,
    ) {
        let signers = self
            .local_aws_signers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        mask_local_aws_env(&signers, env, ca_path);
    }

    pub fn virtualize_child_credentials(&self, env: &mut HashMap<String, String>) {
        self.virtualize_child_credentials_for_environment(env, self.environment_id());
    }

    pub(crate) fn virtualize_child_credentials_for_environment(
        &self,
        env: &mut HashMap<String, String>,
        environment_id: Option<&str>,
    ) {
        let parent_env = std::env::vars_os()
            .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
            .collect();
        let credential_broker = self.credential_broker();
        credential_broker.discover_parent_credentials_for_environment(
            &parent_env,
            env,
            environment_id,
        );
        credential_broker.virtualize_child_env_for_environment(env, environment_id);
    }

    pub(crate) fn restore_child_credentials(
        &self,
        env: &mut HashMap<String, String>,
        command: &mut [String],
    ) {
        self.credential_broker().restore_child_env(env, command);
    }

    pub(crate) fn virtualize_snapshot_credentials(
        &self,
        env: &mut HashMap<String, String>,
        environment_id: Option<&str>,
    ) {
        self.credential_broker()
            .virtualize_snapshot_env(env, environment_id);
    }

    pub(crate) fn child_credential_alias_matches(
        &self,
        key: &str,
        value: &str,
        snapshot_value: &str,
        environment_id: Option<&str>,
    ) -> bool {
        self.credential_broker()
            .child_alias_matches(key, value, snapshot_value, environment_id)
    }

    pub(crate) fn restore_and_disable_child_credentials(
        &self,
        env: &mut HashMap<String, String>,
        command: &mut [String],
    ) {
        self.credential_broker()
            .restore_and_disable_child_env(env, command);
    }

    pub(crate) fn virtualize_brokered_text(
        &self,
        text: &mut String,
        env: &HashMap<String, String>,
    ) -> bool {
        let signers = self
            .local_aws_signers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        mask_local_aws_text(&signers, text);
        self.credential_broker().virtualize_text(text, env)
    }

    pub(crate) fn mask_context_text<'a>(
        &self,
        text: &'a str,
        environment_id: Option<&str>,
    ) -> Option<std::borrow::Cow<'a, str>> {
        self.credential_broker()
            .mask_context_text(text, environment_id)
    }

    pub(crate) fn redact_context_blocks(
        &self,
        blocks: &[&str],
        environment_id: Option<&str>,
    ) -> Option<Vec<String>> {
        self.credential_broker()
            .redact_context_blocks(blocks, environment_id)
    }

    pub(crate) fn context_text_replacement(
        &self,
        text: Option<&str>,
        environment_id: Option<&str>,
    ) -> Option<String> {
        self.credential_broker()
            .context_text_replacement(text, environment_id)
    }

    pub(crate) fn handle_unmasked_credentials(
        &self,
        env: &mut HashMap<String, String>,
        mode: crate::CredentialMaskingFailureMode,
    ) -> anyhow::Result<()> {
        self.credential_broker()
            .handle_unmasked_credentials(env, mode)
    }

    pub(crate) fn credential_broker_environment(
        &self,
        env: &HashMap<String, String>,
    ) -> crate::CredentialBrokerEnvironment {
        self.credential_broker().environment(env)
    }

    pub(crate) fn credential_broker_environment_for_text(
        &self,
        text: &str,
        env: &HashMap<String, String>,
    ) -> crate::CredentialBrokerEnvironment {
        self.credential_broker().environment_for_text(text, env)
    }

    pub(crate) fn credential_broker_source_matches_text(
        &self,
        source: &str,
        source_value: &str,
        text: &str,
    ) -> bool {
        self.credential_broker()
            .source_matches_text(source, source_value, text)
    }

    pub(crate) fn credential_broker_sources_allowed(
        &self,
        value: &str,
        virtualized: &str,
        source_env: &HashMap<String, String>,
        is_allowed: impl Fn(&str) -> bool,
    ) -> bool {
        self.credential_broker().provider_sources_allowed(
            value,
            virtualized,
            source_env,
            is_allowed,
        )
    }

    pub(crate) fn restore_brokered_text(&self, text: &mut String) -> bool {
        self.credential_broker().restore_text(text)
    }

    pub fn inject_request_credentials(&self, host: &str, headers: &mut rama_http::HeaderMap) {
        self.credential_broker()
            .inject_request_headers_for_environment(host, headers, self.environment_id());
    }

    pub(crate) async fn prepare_credential_file(
        &self,
        contents: &[u8],
        extraction: crate::CredentialFileExtraction<'_>,
        https_routes: &[String],
    ) -> Result<Option<Vec<u8>>> {
        let files = self
            .file_credentials
            .as_ref()
            .context("credential files require an attributed execution")?;
        self.reload_if_needed().await?;
        let policy = self.state.read().await;
        anyhow::ensure!(
            policy.config.enabled && policy.config.credential_broker && policy.mitm.is_some(),
            "credential file routing requires credential masking and HTTPS interception"
        );
        anyhow::ensure!(
            policy.mitm_hooks.is_empty(),
            "credential file routing is incompatible with MITM hooks"
        );
        files.prepare(
            contents,
            extraction,
            https_routes,
            self.local_binding_policy.resolve(&policy.config),
        )
    }

    pub(crate) fn inject_mitm_request_credentials(
        &self,
        destination: &str,
        headers: &mut rama_http::HeaderMap,
    ) {
        use rama_http::header::AUTHORIZATION;

        let file_header = self
            .file_credentials
            .as_ref()
            .and_then(|files| files.selected_authorization(destination, headers));
        let Some(file_header) = file_header else {
            self.inject_request_credentials(destination, headers);
            return;
        };
        // Select both sources against the original headers. Never redeem an alias
        // introduced by another translation, or overwrite a conflicting grant.
        let original = headers[AUTHORIZATION].clone();
        self.inject_request_credentials(destination, headers);
        if headers[AUTHORIZATION] == original {
            headers.insert(AUTHORIZATION, file_header);
        } else if headers[AUTHORIZATION] != file_header {
            headers.insert(AUTHORIZATION, original);
        }
    }

    pub async fn plaintext_credential_injection_enabled(&self) -> Result<bool> {
        self.reload_if_needed().await?;
        let guard = self.state.read().await;
        Ok(guard
            .config
            .dangerously_allow_plaintext_credential_injection)
    }

    pub async fn current_cfg(&self) -> Result<NetworkProxyConfig> {
        self.current_cfg_with_brokerage_provenance()
            .await
            .map(|(config, _, _)| config)
    }

    pub(crate) fn credential_broker_config_revision(&self) -> u64 {
        self.credential_broker().config_revision()
    }

    pub(crate) async fn current_cfg_with_brokerage_provenance(
        &self,
    ) -> Result<(NetworkProxyConfig, bool, crate::Platform)> {
        // Callers treat `NetworkProxyState` as a live view of policy. We reload-on-demand so edits to
        // `config.toml` (including Codex-managed writes) take effect without a restart.
        self.reload_if_needed().await?;
        let guard = self.state.read().await;
        Ok((
            guard.config.clone(),
            guard.brokerage_created_default_allowlist,
            guard.executor_os,
        ))
    }

    pub async fn current_patterns(&self) -> Result<(Vec<String>, Vec<String>)> {
        self.reload_if_needed().await?;
        let guard = self.state.read().await;
        Ok((
            guard.config.allowed_domains().unwrap_or_default(),
            guard.config.denied_domains().unwrap_or_default(),
        ))
    }

    pub async fn enabled(&self) -> Result<bool> {
        self.reload_if_needed().await?;
        let guard = self.state.read().await;
        Ok(guard.config.enabled)
    }

    pub async fn force_reload(&self) -> Result<()> {
        match self.reloader.reload_now().await {
            Ok(mut new_state) => {
                {
                    let mut guard = self.state.write().await;
                    self.credential_broker()
                        .configure(&self.local_binding_policy.resolved_config(&new_state.config));
                    // Log policy diffs without dumping potentially sensitive config values.
                    log_policy_changes(&guard.config, &new_state.config);
                    new_state.blocked = guard.blocked.clone();
                    self.install_config(&mut guard, new_state);
                }
                let source = self.reloader.source_label();
                info!("reloaded config from {source}");
                Ok(())
            }
            Err(err) => {
                let source = self.reloader.source_label();
                warn!("failed to reload config from {source}: {err}; keeping previous config");
                Err(err)
            }
        }
    }

    pub async fn replace_config_state(&self, mut new_state: ConfigState) -> Result<()> {
        self.reload_if_needed().await?;
        let mut guard = self.state.write().await;
        self.credential_broker()
            .configure(&self.local_binding_policy.resolved_config(&new_state.config));
        log_policy_changes(&guard.config, &new_state.config);
        new_state.blocked = guard.blocked.clone();
        new_state.blocked_total = guard.blocked_total;
        self.install_config(&mut guard, new_state);
        info!("updated network proxy config state");
        Ok(())
    }

    /// Select requests to capture without resolving a statically allowed hostname.
    /// The full policy check still runs before calling the reviewer or dialing.
    pub(crate) async fn host_requires_review(&self, host: &str, port: u16) -> Result<bool> {
        let host = Host::parse(host)?;
        let decision = if crate::policy::is_local_literal(host.as_str()) {
            // Apply local restrictions before buffering. Literals need no DNS lookup.
            self.host_blocked(host.as_str(), port).await?
        } else {
            self.reload_if_needed().await?;
            self.state
                .read()
                .await
                .configured_host_decision(host.as_str())
        };
        Ok(decision == HostBlockDecision::Blocked(HostBlockReason::NotAllowed))
    }

    pub async fn host_blocked(&self, host: &str, port: u16) -> Result<HostBlockDecision> {
        self.host_blocked_with_local_binding(
            host,
            port,
            /*allow_local_binding*/ None,
            HostAuthorization::RequireAllowlist,
        )
        .await
    }

    pub(crate) async fn host_blocked_with_local_binding(
        &self,
        host: &str,
        port: u16,
        allow_local_binding: Option<bool>,
        authorization: HostAuthorization,
    ) -> Result<HostBlockDecision> {
        self.host_blocked_with_lookup(
            host,
            port,
            allow_local_binding,
            authorization,
            |host, port| async move {
                lookup_host((host.as_str(), port))
                    .await
                    .map(Iterator::collect)
            },
        )
        .await
    }

    async fn host_blocked_with_lookup<F, Fut>(
        &self,
        host: &str,
        port: u16,
        allow_local_binding: Option<bool>,
        authorization: HostAuthorization,
        lookup: F,
    ) -> Result<HostBlockDecision>
    where
        F: FnOnce(String, u16) -> Fut,
        Fut: Future<Output = std::io::Result<Vec<SocketAddr>>>,
    {
        self.reload_if_needed().await?;
        let host = match Host::parse(host) {
            Ok(host) => host,
            Err(_) => return Ok(HostBlockDecision::Blocked(HostBlockReason::NotAllowed)),
        };
        let host_str = host.as_str();
        let local_literal = crate::policy::is_local_literal(host_str);
        let (configured, allow_local_binding, explicit_local_allow) = {
            let guard = self.state.read().await;
            let explicitly_allows_host =
                |rules: &[String]| is_explicit_local_allowlisted(rules, &host);
            // An attached executor can tighten local binding. An explicit local grant
            // must still be permitted by the controller's fixed allowlist.
            let standalone_subset = self.standalone
                && allow_local_binding.is_none()
                && guard.constraints.allowlist_expansion_enabled.is_none();
            let explicit_local_allow = local_literal
                && guard
                    .config
                    .allowed_domains()
                    .as_deref()
                    .is_some_and(explicitly_allows_host)
                && (standalone_subset
                    || guard.constraints.allowlist_expansion_enabled == Some(true)
                    || guard
                        .constraints
                        .allowed_domains
                        .as_deref()
                        .is_none_or(explicitly_allows_host));
            (
                guard.configured_host_decision(host_str),
                // Keep explicit controller restrictions even if the executor launched with true.
                allow_local_binding
                    .unwrap_or_else(|| self.local_binding_policy.resolve(&guard.config))
                    && guard.config.allow_local_binding != Some(false),
                explicit_local_allow,
            )
        };

        // Decision order matters:
        //  1) explicit deny always wins
        //  2) local/private networking is opt-in (defense-in-depth)
        //  3) managed review selectors precede every ordinary allow rule
        //  4) DNS requires an allowlist match or an approval
        if configured == HostBlockDecision::Blocked(HostBlockReason::Denied) {
            return Ok(configured);
        }

        let is_authorized = authorization == HostAuthorization::Approved
            || configured == HostBlockDecision::Allowed;
        if !allow_local_binding {
            // If the intent is "prevent access to local/internal networks", we must not rely solely
            // on string checks like `localhost` / `127.0.0.1`. Attackers can use DNS rebinding or
            // public suffix services that map hostnames onto private IPs.
            //
            // We therefore do a best-effort DNS + IP classification check before allowing the
            // request. Explicit local/loopback literals are allowed only when explicitly
            // allowlisted; hostnames that resolve to local/private IPs are blocked even if
            // allowlisted.
            if local_literal {
                if !explicit_local_allow {
                    return Ok(HostBlockDecision::Blocked(HostBlockReason::NotAllowedLocal));
                }
            } else if is_authorized
                && host_resolves_to_non_public_ip(host_str, port, DNS_LOOKUP_TIMEOUT, lookup).await
            {
                return Ok(HostBlockDecision::Blocked(HostBlockReason::NotAllowedLocal));
            }
        }

        if !is_authorized {
            Ok(HostBlockDecision::Blocked(HostBlockReason::NotAllowed))
        } else {
            Ok(HostBlockDecision::Allowed)
        }
    }

    pub async fn record_blocked(&self, mut entry: BlockedRequest) -> Result<()> {
        self.reload_if_needed().await?;
        entry.execution_id = self.execution_id();
        let blocked_for_observer = entry.clone();
        let blocked_request_observer = self.blocked_request_observer.read().await.clone();
        let violation_line = blocked_request_violation_log_line(&entry);
        let host = entry.host.clone();
        let reason = entry.reason.clone();
        let decision = entry.decision.clone();
        let source = entry.source.clone();
        let protocol = entry.protocol.clone();
        let port = entry.port;
        let (total, buffered) = {
            let mut guard = self.state.write().await;
            guard.blocked.push_back(entry);
            guard.blocked_total = guard.blocked_total.saturating_add(1);
            let total = guard.blocked_total;
            while guard.blocked.len() > MAX_BLOCKED_EVENTS {
                guard.blocked.pop_front();
            }
            (total, guard.blocked.len())
        };
        debug!(
            "recorded blocked request telemetry (\
             total={total}, host={host}, reason={reason}, \
             decision={decision:?}, source={source:?}, \
             protocol={protocol}, port={port:?}, buffered={buffered})"
        );
        debug!("{violation_line}");

        if let Some(observer) = blocked_request_observer {
            observer.on_blocked_request(blocked_for_observer).await;
        }
        Ok(())
    }

    /// Returns a snapshot of buffered blocked-request entries without consuming
    /// them.
    pub async fn blocked_snapshot(&self) -> Result<Vec<BlockedRequest>> {
        self.reload_if_needed().await?;
        let guard = self.state.read().await;
        Ok(guard.blocked.iter().cloned().collect())
    }

    /// Drain and return the buffered blocked-request entries in FIFO order.
    pub async fn drain_blocked(&self) -> Result<Vec<BlockedRequest>> {
        self.reload_if_needed().await?;
        let blocked = {
            let mut guard = self.state.write().await;
            std::mem::take(&mut guard.blocked)
        };
        Ok(blocked.into_iter().collect())
    }

    pub async fn is_unix_socket_allowed(&self, path: &str) -> Result<bool> {
        self.reload_if_needed().await?;
        if !unix_socket_permissions_supported() {
            return Ok(false);
        }

        // We only support absolute unix socket paths (a relative path would be ambiguous with
        // respect to the proxy process's CWD and can lead to confusing allowlist behavior).
        let requested_path = Path::new(path);
        if !requested_path.is_absolute() {
            return Ok(false);
        }

        let guard = self.state.read().await;
        if guard
            .config
            .dangerously_allow_all_unix_sockets
            .unwrap_or(false)
        {
            return Ok(true);
        }

        // Normalize the path while keeping the absolute-path requirement explicit.
        let requested_abs = match AbsolutePathBuf::from_absolute_path(requested_path) {
            Ok(path) => path,
            Err(_) => return Ok(false),
        };
        let requested_canonical = std::fs::canonicalize(requested_abs.as_path()).ok();
        for allowed in &guard.config.allow_unix_sockets() {
            let allowed_path = match ValidatedUnixSocketPath::parse(allowed) {
                Ok(ValidatedUnixSocketPath::Native(path)) => path,
                Ok(ValidatedUnixSocketPath::UnixStyleAbsolute(_)) => continue,
                Err(err) => {
                    warn!("ignoring invalid network.allow_unix_sockets entry at runtime: {err:#}");
                    continue;
                }
            };

            if allowed_path.as_path() == requested_abs.as_path() {
                return Ok(true);
            }

            // Best-effort canonicalization to reduce surprises with symlinks.
            // If canonicalization fails (e.g., socket not created yet), fall back to raw comparison.
            let Some(requested_canonical) = &requested_canonical else {
                continue;
            };
            if let Ok(allowed_canonical) = std::fs::canonicalize(allowed_path.as_path())
                && &allowed_canonical == requested_canonical
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub async fn method_allowed(&self, method: &str) -> Result<bool> {
        self.reload_if_needed().await?;
        let guard = self.state.read().await;
        Ok(guard.config.mode.allows_method(method))
    }

    pub async fn allow_upstream_proxy(&self) -> Result<bool> {
        self.reload_if_needed().await?;
        let guard = self.state.read().await;
        Ok(guard.config.allow_upstream_proxy)
    }

    /// The logical host has already passed policy. Fail closed if the actual
    /// socket needs an IP-specific denial or review the hostname did not receive.
    pub(crate) async fn resolved_target_blocked(
        &self,
        host: &str,
        ip: IpAddr,
        authorization: HostAuthorization,
    ) -> Result<bool> {
        self.reload_if_needed().await?;
        let guard = self.state.read().await;
        if guard.deny_set.restricts_ip(ip) {
            return Ok(true);
        }
        if !guard.review_set.restricts_ip(ip) {
            return Ok(false);
        }
        if authorization != HostAuthorization::Approved {
            return Ok(true);
        }
        let host = Host::parse(host)?;
        let host = host.as_str();
        Ok(!domains_match_host_or_unscoped(&guard.review_set, host)
            && crate::policy::numeric_host_address(host)
                .is_none_or(|target| target.to_canonical() != ip.to_canonical()))
    }

    pub async fn allow_local_binding(&self) -> Result<bool> {
        self.reload_if_needed().await?;
        let guard = self.state.read().await;
        Ok(self.local_binding_policy.resolve(&guard.config))
    }

    pub async fn network_mode(&self) -> Result<NetworkMode> {
        self.reload_if_needed().await?;
        let guard = self.state.read().await;
        Ok(guard.config.mode)
    }

    pub async fn set_network_mode(&self, mode: NetworkMode) -> Result<()> {
        loop {
            self.reload_if_needed().await?;
            let (candidate, constraints) = {
                let guard = self.state.read().await;
                let mut candidate = guard.config.clone();
                candidate.mode = mode;
                (candidate, guard.constraints.clone())
            };

            let resolved = self.local_binding_policy.resolved_config(&candidate);
            validate_policy_against_constraints(&resolved, &constraints)
                .map_err(NetworkProxyConstraintError::into_anyhow)
                .context("network.mode constrained by managed config")?;

            let mut guard = self.state.write().await;
            if guard.constraints != constraints {
                drop(guard);
                continue;
            }
            if guard.config.mode != mode {
                self.revoke_file_credentials();
                guard.config.mode = mode;
            }
            info!("updated network mode to {mode:?}");
            return Ok(());
        }
    }

    pub async fn mitm_state(&self) -> Result<Option<Arc<MitmState>>> {
        self.reload_if_needed().await?;
        let guard = self.state.read().await;
        Ok(guard.mitm.clone())
    }

    pub(crate) async fn evaluate_mitm_hook_request(
        &self,
        host: &str,
        req: &rama_http::Request,
        origin: &crate::mitm_hook::MitmHookOrigin,
        credential_destinations: &[String],
    ) -> Result<HookEvaluation> {
        self.reload_if_needed().await?;
        let hooked_hosts = {
            let guard = self.state.read().await;
            match evaluate_mitm_hooks(&guard.mitm_hooks, host, req, origin, self.environment_id()) {
                HookEvaluation::Matched { actions }
                    if actions.jwt.is_some()
                        && (!guard.config.enabled
                            || !guard.config.credential_broker
                            || !guard.config.mitm
                            || guard.configured_host_decision(host)
                                != HostBlockDecision::Allowed
                            || !guard.config.mode.allows_method(req.method().as_str())) =>
                {
                    return Ok(HookEvaluation::HookedHostNoMatch);
                }
                HookEvaluation::NoHooksForHost if !guard.mitm_hooks.is_empty() => {
                    guard.mitm_hooks.keys().cloned().collect::<Vec<_>>()
                }
                evaluation => return Ok(evaluation),
            }
        };

        let credential_broker = self.credential_broker();
        if credential_destinations.iter().any(|destination| {
            credential_broker.request_matches_hooked_host_alias(
                destination,
                req.headers(),
                &hooked_hosts,
                self.environment_id(),
            )
        }) {
            Ok(HookEvaluation::HookedHostNoMatch)
        } else {
            Ok(HookEvaluation::NoHooksForHost)
        }
    }

    /// Binds a trusted provider grant to the current compiled rule on this proxy.
    /// Retain the grant handle while attached and revoke it on unlink. A policy
    /// replacement requires a fresh binding. Only the attributed environment can
    /// present the alias through an intercepted request.
    pub async fn bind_jwt_bearer_grant(
        &self,
        environment_id: &str,
        host: &str,
        exact_path: &str,
        grant: &Arc<crate::jwt_grant::JwtBearerGrant>,
    ) -> Result<()> {
        self.reload_if_needed().await?;
        let mut guard = self.state.write().await;
        if !guard.config.enabled
            || !guard.config.credential_broker
            || !guard.config.mitm
            || self.environment_id().is_some_and(|id| id != environment_id)
        {
            anyhow::bail!("JWT binding requires an active managed proxy for the environment");
        }
        crate::mitm_hook::bind_jwt(
            &mut guard.mitm_hooks,
            environment_id,
            host,
            exact_path,
            grant,
        )
    }

    pub(crate) async fn host_mitm_requirement(
        &self,
        host: &str,
        port: u16,
    ) -> Result<HostMitmRequirement> {
        self.reload_if_needed().await?;
        let normalized_host = normalize_host(host);
        let host_has_mitm_hooks = {
            let guard = self.state.read().await;
            guard.mitm_hooks.contains_key(&normalized_host)
        };
        let mut protocols = self.credential_broker().host_protocols_for_environment(
            &normalized_host,
            port,
            self.environment_id(),
        );
        protocols.tls |= self
            .file_credentials
            .as_ref()
            .is_some_and(|files| files.requires_tls(&normalized_host, port));
        Ok(if host_has_mitm_hooks {
            HostMitmRequirement::Always
        } else if protocols.tls || protocols.http {
            HostMitmRequirement::Credential(protocols)
        } else {
            HostMitmRequirement::None
        })
    }

    pub async fn add_allowed_domain(&self, host: &str) -> Result<()> {
        self.update_domain_list(host, DomainListKind::Allow).await
    }

    pub async fn add_denied_domain(&self, host: &str) -> Result<()> {
        self.update_domain_list(host, DomainListKind::Deny).await
    }

    async fn update_domain_list(&self, host: &str, target: DomainListKind) -> Result<()> {
        let host = Host::parse(host).context("invalid network host")?;
        let normalized_host = host.as_str().to_string();
        let list_name = target.list_name();
        let constraint_field = target.constraint_field();

        loop {
            self.reload_if_needed().await?;
            let (previous_cfg, constraints, blocked, blocked_total, executor_os) = {
                let guard = self.state.read().await;
                (
                    guard.config.clone(),
                    guard.constraints.clone(),
                    guard.blocked.clone(),
                    guard.blocked_total,
                    guard.executor_os,
                )
            };

            let mut candidate = previous_cfg.clone();
            let target_entries = target.entries(&candidate);
            let opposite_entries = target.opposite_entries(&candidate);
            let target_contains = target_entries
                .iter()
                .any(|entry| normalize_host(entry) == normalized_host);
            let opposite_contains = opposite_entries
                .iter()
                .any(|entry| normalize_host(entry) == normalized_host);
            if target_contains && !opposite_contains {
                return Ok(());
            }

            candidate.upsert_domain_permission(
                normalized_host.clone(),
                target.permission(),
                normalize_host,
            );

            let resolved = self.local_binding_policy.resolved_config(&candidate);
            validate_policy_against_constraints(&resolved, &constraints)
                .map_err(NetworkProxyConstraintError::into_anyhow)
                .with_context(|| format!("{constraint_field} constrained by managed config"))?;

            let mut new_state = crate::state::build_policy_state(
                candidate.clone(),
                constraints.clone(),
                executor_os,
            )
            .with_context(|| format!("failed to compile updated network {list_name}"))?;
            new_state.blocked = blocked;
            new_state.blocked_total = blocked_total;

            let mut guard = self.state.write().await;
            if guard.constraints != constraints
                || guard.config != previous_cfg
                || guard.executor_os != executor_os
            {
                drop(guard);
                continue;
            }

            // Editing a domain changes neither the local CA nor where the proxy is hosted.
            new_state.mitm = guard.mitm.clone();
            log_policy_changes(&guard.config, &candidate);
            self.install_config(&mut guard, new_state);
            info!("updated network {list_name} with {normalized_host}");
            return Ok(());
        }
    }

    async fn reload_if_needed(&self) -> Result<()> {
        match self.reloader.maybe_reload().await? {
            None => Ok(()),
            Some(mut new_state) => {
                {
                    let mut guard = self.state.write().await;
                    self.credential_broker()
                        .configure(&self.local_binding_policy.resolved_config(&new_state.config));
                    log_policy_changes(&guard.config, &new_state.config);
                    new_state.blocked = guard.blocked.clone();
                    new_state.blocked_total = guard.blocked_total;
                    self.install_config(&mut guard, new_state);
                }
                let source = self.reloader.source_label();
                info!("reloaded config from {source}");
                Ok(())
            }
        }
    }
}

#[derive(Clone, Copy)]
enum DomainListKind {
    Allow,
    Deny,
}

impl DomainListKind {
    fn list_name(self) -> &'static str {
        match self {
            Self::Allow => "allowlist",
            Self::Deny => "denylist",
        }
    }

    fn constraint_field(self) -> &'static str {
        match self {
            Self::Allow => "network.allowed_domains",
            Self::Deny => "network.denied_domains",
        }
    }

    fn permission(self) -> NetworkDomainPermission {
        match self {
            Self::Allow => NetworkDomainPermission::Allow,
            Self::Deny => NetworkDomainPermission::Deny,
        }
    }

    fn entries(self, network: &crate::config::NetworkProxyConfig) -> Vec<String> {
        match self {
            Self::Allow => network.allowed_domains().unwrap_or_default(),
            Self::Deny => network.denied_domains().unwrap_or_default(),
        }
    }

    fn opposite_entries(self, network: &crate::config::NetworkProxyConfig) -> Vec<String> {
        match self {
            Self::Allow => network.denied_domains().unwrap_or_default(),
            Self::Deny => network.allowed_domains().unwrap_or_default(),
        }
    }
}

pub(crate) fn unix_socket_permissions_supported() -> bool {
    cfg!(target_os = "macos")
}

async fn host_resolves_to_non_public_ip<F, Fut>(
    host: &str,
    port: u16,
    lookup_timeout: Duration,
    lookup: F,
) -> bool
where
    F: FnOnce(String, u16) -> Fut,
    Fut: Future<Output = std::io::Result<Vec<SocketAddr>>>,
{
    if let Ok(ip) = host.parse::<IpAddr>() {
        return is_non_public_ip(ip);
    }

    // Block the request if this DNS lookup fails. We resolve the hostname again when we connect,
    // so a failed check here does not prove the destination is public.
    let addrs = match timeout(lookup_timeout, lookup(host.to_string(), port)).await {
        Ok(Ok(addrs)) => addrs,
        Ok(Err(err)) => {
            debug!(
                "blocking host because DNS lookup failed during local/private IP check (host={host}, port={port}): {err}"
            );
            return true;
        }
        Err(_) => {
            debug!(
                "blocking host because DNS lookup timed out during local/private IP check (host={host}, port={port})"
            );
            return true;
        }
    };

    for addr in addrs {
        if is_non_public_ip(addr.ip()) {
            return true;
        }
    }

    false
}

fn log_policy_changes(previous: &NetworkProxyConfig, next: &NetworkProxyConfig) {
    let previous_allowed_domains = previous.allowed_domains().unwrap_or_default();
    let next_allowed_domains = next.allowed_domains().unwrap_or_default();
    log_domain_list_changes(
        "allowlist",
        &previous_allowed_domains,
        &next_allowed_domains,
    );
    let previous_denied_domains = previous.denied_domains().unwrap_or_default();
    let next_denied_domains = next.denied_domains().unwrap_or_default();
    log_domain_list_changes("denylist", &previous_denied_domains, &next_denied_domains);
}

fn log_domain_list_changes(list_name: &str, previous: &[String], next: &[String]) {
    let previous_set: HashSet<String> = previous
        .iter()
        .map(|entry| entry.to_ascii_lowercase())
        .collect();
    let next_set: HashSet<String> = next
        .iter()
        .map(|entry| entry.to_ascii_lowercase())
        .collect();

    let added = next_set
        .difference(&previous_set)
        .cloned()
        .collect::<HashSet<_>>();
    let removed = previous_set
        .difference(&next_set)
        .cloned()
        .collect::<HashSet<_>>();

    let mut seen_next = HashSet::new();
    for entry in next {
        let key = entry.to_ascii_lowercase();
        if seen_next.insert(key.clone()) && added.contains(&key) {
            info!("config entry added to {list_name}: {entry}");
        }
    }

    let mut seen_previous = HashSet::new();
    for entry in previous {
        let key = entry.to_ascii_lowercase();
        if seen_previous.insert(key.clone()) && removed.contains(&key) {
            info!("config entry removed from {list_name}: {entry}");
        }
    }
}

fn domains_match_host_or_unscoped(set: &DomainPatternSet, host: &str) -> bool {
    set.is_match(host) || unscoped_ip_literal(host).is_some_and(|ip| set.is_match(ip))
}

fn is_explicit_local_allowlisted(allowed_domains: &[String], host: &Host) -> bool {
    let normalized_host = host.as_str();
    let unscoped_host = unscoped_ip_literal(normalized_host);
    allowed_domains.iter().any(|pattern| {
        let pattern = pattern.trim();
        if pattern == "*" || pattern.starts_with("*.") || pattern.starts_with("**.") {
            return false;
        }
        if pattern.contains('*') || pattern.contains('?') {
            return false;
        }
        let normalized_pattern = normalize_host(pattern);
        normalized_pattern == normalized_host
            || unscoped_host.is_some_and(|ip| normalized_pattern == ip)
    })
}

fn unix_timestamp() -> i64 {
    OffsetDateTime::now_utc().unix_timestamp()
}

#[cfg(test)]
pub(crate) fn network_proxy_state_for_policy(
    mut config: crate::config::NetworkProxyConfig,
) -> NetworkProxyState {
    let brokerage_created_default_allowlist =
        config.credential_broker && !config.enabled && config.allowed_domains().is_none();
    config.enabled = true;
    if brokerage_created_default_allowlist {
        config.set_allowed_domains(vec!["*".to_string()]);
    }
    let state = ConfigState {
        executor_os: crate::Platform::native(),
        allow_set: crate::policy::compile_allowlist(&config.allowed_domains().unwrap_or_default())
            .unwrap(),
        blocked: VecDeque::new(),
        blocked_total: 0,
        brokerage_created_default_allowlist,
        constraints: NetworkProxyConstraints::default(),
        deny_set: crate::policy::compile_denylist(&config.denied_domains().unwrap_or_default())
            .unwrap(),
        review_set: crate::policy::compile_allowlist(&config.review_domains).unwrap(),
        mitm: None,
        mitm_hooks: crate::mitm_hook::compile_mitm_hooks(&config).unwrap(),
        config,
    };

    NetworkProxyState::with_reloader(state, Arc::new(NoopReloader))
}

#[cfg(test)]
struct NoopReloader;

#[cfg(test)]
impl ConfigReloader for NoopReloader {
    fn source_label(&self) -> String {
        "test config state".to_string()
    }

    fn maybe_reload(&self) -> ConfigReloaderFuture<'_, Option<ConfigState>> {
        Box::pin(async { Ok(None) })
    }

    fn reload_now(&self) -> ConfigReloaderFuture<'_, ConfigState> {
        Box::pin(async { Err(anyhow::anyhow!("force reload is not supported in tests")) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::config::NetworkProxyConfig;
    use crate::policy::compile_allowlist;
    use crate::policy::compile_denylist;
    use crate::state::NetworkProxyConstraints;
    use crate::state::validate_policy_against_constraints;
    use pretty_assertions::assert_eq;

    #[derive(Clone)]
    struct StaticReloader {
        state: ConfigState,
    }

    impl ConfigReloader for StaticReloader {
        fn source_label(&self) -> String {
            "static test reloader".to_string()
        }

        fn maybe_reload(&self) -> ConfigReloaderFuture<'_, Option<ConfigState>> {
            let state = self.state.clone();
            Box::pin(async move { Ok(Some(state)) })
        }

        fn reload_now(&self) -> ConfigReloaderFuture<'_, ConfigState> {
            let state = self.state.clone();
            Box::pin(async move { Ok(state) })
        }
    }

    fn strings(entries: &[&str]) -> Vec<String> {
        entries.iter().map(|entry| (*entry).to_string()).collect()
    }

    fn network_settings(allowed_domains: &[&str], denied_domains: &[&str]) -> NetworkProxyConfig {
        let mut network = NetworkProxyConfig::default();
        if !allowed_domains.is_empty() {
            network.set_allowed_domains(strings(allowed_domains));
        }
        if !denied_domains.is_empty() {
            network.set_denied_domains(strings(denied_domains));
        }
        network
    }

    fn network_settings_with_unix_sockets(
        allowed_domains: &[&str],
        denied_domains: &[&str],
        unix_sockets: &[String],
    ) -> NetworkProxyConfig {
        let mut network = network_settings(allowed_domains, denied_domains);
        if !unix_sockets.is_empty() {
            network.set_allow_unix_sockets(unix_sockets.to_vec());
        }
        network
    }

    #[tokio::test]
    async fn managed_proxy_reads_platform_roots_once_per_mitm_launch() -> Result<()> {
        use crate::certs::PLATFORM_ROOT_READS;
        use crate::certs::TEST_MITM_CA;

        let dir = tempfile::tempdir()?;
        let ca = crate::certs::ManagedMitmCa::for_test(dir.path())?;
        let launches = async {
            for (mitm, expected_reads) in [(false, 0), (true, 1), (true, 2)] {
                let config = NetworkProxyConfig {
                    enabled: true,
                    mitm,
                    ..Default::default()
                };
                let launch = crate::ManagedProxyLaunch::local(
                    config,
                    Default::default(),
                    Default::default(),
                    LocalBindingPolicy::DefaultFalse,
                )?;
                let (_, handle) = crate::NetworkProxy::start_managed(
                    launch,
                    crate::ManagedProxyRouting::DedicatedListeners,
                    /*policy_decider*/ None,
                    /*blocked_request_observer*/ None,
                )
                .await?;
                assert_eq!(
                    PLATFORM_ROOT_READS.with(std::cell::Cell::get),
                    expected_reads
                );
                handle.shutdown().await?;
            }
            Ok(())
        };
        TEST_MITM_CA
            .scope(ca, PLATFORM_ROOT_READS.scope(Default::default(), launches))
            .await
    }

    #[tokio::test]
    async fn reload_applies_credential_broker_enablement_changes() {
        let config = NetworkProxyConfig {
            enabled: true,
            ..NetworkProxyConfig::default()
        };
        let initial_state = ConfigState::new(
            config.clone(),
            NetworkProxyConstraints::default(),
            crate::Platform::native(),
        )
        .unwrap();
        let mut reloaded_config = config;
        reloaded_config.set_credential_broker_enabled(/*enabled*/ true);
        let reloaded_state = ConfigState::new(
            reloaded_config,
            NetworkProxyConstraints::default(),
            crate::Platform::native(),
        )
        .unwrap();
        let state = NetworkProxyState::with_reloader(
            initial_state,
            Arc::new(StaticReloader {
                state: reloaded_state,
            }),
        );

        state
            .force_reload()
            .await
            .expect("enable credential broker");
        let mut env = HashMap::from([("OPENAI_API_KEY".to_string(), "sk-real".to_string())]);
        state.virtualize_child_credentials(&mut env);
        assert_ne!(env["OPENAI_API_KEY"], "sk-real");
    }

    #[test]
    fn managed_disabled_proxy_does_not_virtualize_credentials() {
        let mut config = NetworkProxyConfig::default();
        config.set_credential_broker_enabled(/*enabled*/ true);
        let config_state = ConfigState::new(
            config,
            NetworkProxyConstraints {
                enabled: Some(false),
                ..NetworkProxyConstraints::default()
            },
            crate::Platform::native(),
        )
        .expect("managed-disabled credential broker should fail open");
        let state = NetworkProxyState::with_reloader(config_state, Arc::new(NoopReloader));
        let mut env = HashMap::from([("OPENAI_API_KEY".to_string(), "sk-real".to_string())]);

        state.virtualize_child_credentials(&mut env);

        assert_eq!(env["OPENAI_API_KEY"], "sk-real");
    }

    #[tokio::test]
    async fn host_blocked_denied_wins_over_allowed() {
        let state =
            network_proxy_state_for_policy(network_settings(&["example.com"], &["example.com"]));

        assert_eq!(
            state
                .host_blocked("example.com", /*port*/ 80)
                .await
                .unwrap(),
            HostBlockDecision::Blocked(HostBlockReason::Denied)
        );
    }

    #[tokio::test]
    async fn host_blocked_requires_allowlist_match() {
        let state = network_proxy_state_for_policy(network_settings(&["example.com"], &[]));

        assert_eq!(
            state
                .host_blocked("example.com", /*port*/ 80)
                .await
                .unwrap(),
            HostBlockDecision::Allowed
        );
        assert_eq!(
            // Use a public IP literal to avoid relying on ambient DNS behavior (some networks
            // resolve unknown hostnames to private IPs, which would trigger `not_allowed_local`).
            state.host_blocked("8.8.8.8", /*port*/ 80).await.unwrap(),
            HostBlockDecision::Blocked(HostBlockReason::NotAllowed)
        );
        for enabled in [false, true] {
            let mut config = NetworkProxyConfig {
                enabled,
                ..NetworkProxyConfig::default()
            };
            config.set_credential_broker_enabled(/*enabled*/ true);
            let config_state = ConfigState::new(
                config,
                NetworkProxyConstraints::default(),
                crate::Platform::native(),
            )
            .expect("valid credential-broker configuration");
            assert_eq!(config_state.brokerage_created_default_allowlist, !enabled);
            let state = NetworkProxyState::with_reloader(config_state, Arc::new(NoopReloader));

            assert_eq!(
                state.host_blocked("8.8.8.8", /*port*/ 80).await.unwrap(),
                if enabled {
                    HostBlockDecision::Blocked(HostBlockReason::NotAllowed)
                } else {
                    HostBlockDecision::Allowed
                }
            );
            assert_eq!(
                state.host_blocked("127.0.0.1", /*port*/ 80).await.unwrap(),
                HostBlockDecision::Blocked(HostBlockReason::NotAllowedLocal)
            );
        }
    }

    #[tokio::test]
    async fn add_allowed_domain_removes_matching_deny_entry() {
        let state = network_proxy_state_for_policy(network_settings(&[], &["example.com"]));

        state.add_allowed_domain("ExAmPlE.CoM").await.unwrap();

        let (allowed, denied) = state.current_patterns().await.unwrap();
        assert_eq!(allowed, vec!["example.com".to_string()]);
        assert!(denied.is_empty());
        assert_eq!(
            state
                .host_blocked("example.com", /*port*/ 80)
                .await
                .unwrap(),
            HostBlockDecision::Allowed
        );
    }

    #[tokio::test]
    async fn add_denied_domain_removes_matching_allow_entry() {
        let state = network_proxy_state_for_policy(network_settings(&["example.com"], &[]));

        state.add_denied_domain("EXAMPLE.COM").await.unwrap();

        let (allowed, denied) = state.current_patterns().await.unwrap();
        assert!(allowed.is_empty());
        assert_eq!(denied, vec!["example.com".to_string()]);
        assert_eq!(
            state
                .host_blocked("example.com", /*port*/ 80)
                .await
                .unwrap(),
            HostBlockDecision::Blocked(HostBlockReason::Denied)
        );
    }

    #[tokio::test]
    async fn add_denied_domain_forces_block_with_global_wildcard_allowlist() {
        let state = network_proxy_state_for_policy(network_settings(&["*"], &[]));

        assert_eq!(
            // Use a public IP literal to avoid relying on ambient DNS behavior.
            state.host_blocked("8.8.8.8", /*port*/ 80).await.unwrap(),
            HostBlockDecision::Allowed
        );

        state.add_denied_domain("8.8.8.8").await.unwrap();

        let (allowed, denied) = state.current_patterns().await.unwrap();
        assert_eq!(allowed, vec!["*".to_string()]);
        assert_eq!(denied, vec!["8.8.8.8".to_string()]);
        assert_eq!(
            state.host_blocked("8.8.8.8", /*port*/ 80).await.unwrap(),
            HostBlockDecision::Blocked(HostBlockReason::Denied)
        );
    }

    #[tokio::test]
    async fn add_allowed_domain_succeeds_when_managed_baseline_allows_expansion() {
        let mut config = network_settings(&["managed.example.com"], &[]);
        config.enabled = true;
        let constraints = NetworkProxyConstraints {
            allowed_domains: Some(vec!["managed.example.com".to_string()]),
            allowlist_expansion_enabled: Some(true),
            ..NetworkProxyConstraints::default()
        };
        let state = NetworkProxyState::with_reloader(
            ConfigState::new(config, constraints, crate::Platform::native()).unwrap(),
            Arc::new(NoopReloader),
        );

        state.add_allowed_domain("user.example.com").await.unwrap();

        let (allowed, denied) = state.current_patterns().await.unwrap();
        assert_eq!(
            allowed,
            vec![
                "managed.example.com".to_string(),
                "user.example.com".to_string()
            ]
        );
        assert!(denied.is_empty());
    }

    #[tokio::test]
    async fn add_allowed_domain_rejects_expansion_when_managed_baseline_is_fixed() {
        let mut config = network_settings(&["managed.example.com"], &[]);
        config.enabled = true;
        let constraints = NetworkProxyConstraints {
            allowed_domains: Some(vec!["managed.example.com".to_string()]),
            allowlist_expansion_enabled: Some(false),
            ..NetworkProxyConstraints::default()
        };
        let state = NetworkProxyState::with_reloader(
            ConfigState::new(config, constraints, crate::Platform::native()).unwrap(),
            Arc::new(NoopReloader),
        );

        let err = state
            .add_allowed_domain("user.example.com")
            .await
            .expect_err("managed baseline should reject allowlist expansion");

        assert!(
            format!("{err:#}").contains("network.allowed_domains constrained by managed config"),
            "unexpected error: {err:#}"
        );
    }

    #[tokio::test]
    async fn add_denied_domain_rejects_expansion_when_managed_baseline_is_fixed() {
        let mut config = network_settings(&[], &["managed.example.com"]);
        config.enabled = true;
        let constraints = NetworkProxyConstraints {
            denied_domains: Some(vec!["managed.example.com".to_string()]),
            denylist_expansion_enabled: Some(false),
            ..NetworkProxyConstraints::default()
        };
        let state = NetworkProxyState::with_reloader(
            ConfigState::new(config, constraints, crate::Platform::native()).unwrap(),
            Arc::new(NoopReloader),
        );

        let err = state
            .add_denied_domain("user.example.com")
            .await
            .expect_err("managed baseline should reject denylist expansion");

        assert!(
            format!("{err:#}").contains("network.denied_domains constrained by managed config"),
            "unexpected error: {err:#}"
        );
    }

    #[tokio::test]
    async fn blocked_snapshot_does_not_consume_entries() {
        let state = network_proxy_state_for_policy(NetworkProxyConfig::default());

        state
            .record_blocked(BlockedRequest::new(BlockedRequestArgs {
                host: "google.com".to_string(),
                reason: "not_allowed".to_string(),
                client: None,
                method: Some("GET".to_string()),
                mode: None,
                protocol: "http".to_string(),
                decision: Some("ask".to_string()),
                source: Some("decider".to_string()),
                port: Some(80),
            }))
            .await
            .expect("entry should be recorded");

        let snapshot = state
            .blocked_snapshot()
            .await
            .expect("snapshot should succeed");
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[0].host, "google.com");
        assert_eq!(snapshot[0].decision.as_deref(), Some("ask"));

        let drained = state
            .drain_blocked()
            .await
            .expect("drain should include snapshot entry");
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].host, snapshot[0].host);
        assert_eq!(drained[0].reason, snapshot[0].reason);
        assert_eq!(drained[0].decision, snapshot[0].decision);
        assert_eq!(drained[0].source, snapshot[0].source);
        assert_eq!(drained[0].port, snapshot[0].port);
    }

    #[tokio::test]
    async fn drain_blocked_returns_buffered_window() {
        let state = network_proxy_state_for_policy(NetworkProxyConfig::default());

        for idx in 0..(MAX_BLOCKED_EVENTS + 5) {
            state
                .record_blocked(BlockedRequest::new(BlockedRequestArgs {
                    host: format!("example{idx}.com"),
                    reason: "not_allowed".to_string(),
                    client: None,
                    method: Some("GET".to_string()),
                    mode: None,
                    protocol: "http".to_string(),
                    decision: Some("ask".to_string()),
                    source: Some("decider".to_string()),
                    port: Some(80),
                }))
                .await
                .expect("entry should be recorded");
        }

        let blocked = state.drain_blocked().await.expect("drain should succeed");
        assert_eq!(blocked.len(), MAX_BLOCKED_EVENTS);
        assert_eq!(blocked[0].host, "example5.com");
    }

    #[test]
    fn blocked_request_violation_log_line_serializes_payload() {
        let entry = BlockedRequest {
            host: "google.com".to_string(),
            reason: "not_allowed".to_string(),
            client: Some("127.0.0.1".to_string()),
            method: Some("GET".to_string()),
            mode: Some(NetworkMode::Full),
            protocol: "http".to_string(),
            execution_id: None,
            decision: Some("ask".to_string()),
            source: Some("decider".to_string()),
            port: Some(80),
            timestamp: 1_735_689_600,
        };

        assert_eq!(
            blocked_request_violation_log_line(&entry),
            r#"CODEX_NETWORK_POLICY_VIOLATION {"host":"google.com","reason":"not_allowed","client":"127.0.0.1","method":"GET","mode":"full","protocol":"http","decision":"ask","source":"decider","port":80,"timestamp":1735689600}"#
        );
    }

    #[tokio::test]
    async fn host_blocked_subdomain_wildcards_exclude_apex() {
        let state = network_proxy_state_for_policy(network_settings(&["*.openai.com"], &[]));

        assert_eq!(
            state
                .host_blocked_with_lookup(
                    "api.openai.com",
                    /*port*/ 80,
                    /*allow_local_binding*/ None,
                    HostAuthorization::RequireAllowlist,
                    |_host, port| async move { Ok(vec![SocketAddr::from(([8, 8, 8, 8], port))]) },
                )
                .await
                .unwrap(),
            HostBlockDecision::Allowed
        );
        assert_eq!(
            state.host_blocked("openai.com", /*port*/ 80).await.unwrap(),
            HostBlockDecision::Blocked(HostBlockReason::NotAllowed)
        );
    }

    #[tokio::test]
    async fn host_blocked_global_wildcard_allowlist_allows_public_hosts_except_denylist() {
        let state = network_proxy_state_for_policy(network_settings(&["*"], &["evil.example"]));

        assert_eq!(
            state
                .host_blocked_with_lookup(
                    "example.com",
                    /*port*/ 80,
                    /*allow_local_binding*/ None,
                    HostAuthorization::RequireAllowlist,
                    |_host, port| async move { Ok(vec![SocketAddr::from(([8, 8, 8, 8], port))]) },
                )
                .await
                .unwrap(),
            HostBlockDecision::Allowed
        );
        assert_eq!(
            state
                .host_blocked_with_lookup(
                    "api.openai.com",
                    /*port*/ 443,
                    /*allow_local_binding*/ None,
                    HostAuthorization::RequireAllowlist,
                    |_host, port| async move { Ok(vec![SocketAddr::from(([8, 8, 8, 8], port))]) },
                )
                .await
                .unwrap(),
            HostBlockDecision::Allowed
        );
        assert_eq!(
            state
                .host_blocked("evil.example", /*port*/ 80)
                .await
                .unwrap(),
            HostBlockDecision::Blocked(HostBlockReason::Denied)
        );
    }

    #[tokio::test]
    async fn host_blocked_rejects_loopback_when_local_binding_disabled() {
        let state = network_proxy_state_for_policy(network_settings(&["example.com"], &[]));

        assert_eq!(
            state.host_blocked("127.0.0.1", /*port*/ 80).await.unwrap(),
            HostBlockDecision::Blocked(HostBlockReason::NotAllowedLocal)
        );
        assert_eq!(
            state.host_blocked("localhost", /*port*/ 80).await.unwrap(),
            HostBlockDecision::Blocked(HostBlockReason::NotAllowedLocal)
        );
    }

    #[tokio::test]
    async fn host_blocked_allows_loopback_when_explicitly_allowlisted_and_local_binding_disabled() {
        let state = network_proxy_state_for_policy(network_settings(&["localhost"], &[]));

        assert_eq!(
            state.host_blocked("localhost", /*port*/ 80).await.unwrap(),
            HostBlockDecision::Allowed
        );

        // An attached executor can disable local binding after narrowing a managed wildcard.
        let config = NetworkProxyConfig {
            enabled: true,
            allow_local_binding: Some(true),
            ..network_settings(&["localhost"], &[])
        };
        let constraints = NetworkProxyConstraints {
            allowed_domains: Some(strings(&["**.localhost"])),
            ..Default::default()
        };
        let standalone = crate::StaticNetworkProxyConfig {
            network: NetworkProxyConfig {
                allow_local_binding: Some(false),
                ..config.clone()
            },
            constraints: constraints.clone(),
        };
        let standalone = NetworkProxyState::from_standalone_config(
            standalone.build_state(crate::Platform::native()).unwrap(),
            Arc::new(NoopReloader),
        );
        assert_eq!(
            standalone
                .host_blocked("localhost", /*port*/ 80)
                .await
                .unwrap(),
            HostBlockDecision::Allowed
        );
        let state = NetworkProxyState::with_reloader(
            ConfigState::new(config, constraints, crate::Platform::native()).unwrap(),
            Arc::new(NoopReloader),
        );
        assert_eq!(
            state
                .host_blocked_with_local_binding(
                    "localhost",
                    /*port*/ 80,
                    /*allow_local_binding*/ Some(false),
                    HostAuthorization::RequireAllowlist,
                )
                .await
                .unwrap(),
            HostBlockDecision::Blocked(HostBlockReason::NotAllowedLocal),
        );
    }

    #[tokio::test]
    async fn host_blocked_allows_private_ip_literal_when_explicitly_allowlisted() {
        let state = network_proxy_state_for_policy(network_settings(&["10.0.0.1"], &[]));

        assert_eq!(
            state.host_blocked("10.0.0.1", /*port*/ 80).await.unwrap(),
            HostBlockDecision::Allowed
        );
    }

    #[tokio::test]
    async fn host_blocked_rejects_scoped_ipv6_literal_when_not_allowlisted() {
        let state = network_proxy_state_for_policy(network_settings(&["example.com"], &[]));

        assert_eq!(
            state
                .host_blocked("fe80::1%lo0", /*port*/ 80)
                .await
                .unwrap(),
            HostBlockDecision::Blocked(HostBlockReason::NotAllowedLocal)
        );
    }

    #[tokio::test]
    async fn host_blocked_allows_scoped_ipv6_literal_when_explicitly_allowlisted() {
        let state = network_proxy_state_for_policy(network_settings(&["fe80::1"], &[]));

        assert_eq!(
            state
                .host_blocked("fe80::1%lo0", /*port*/ 80)
                .await
                .unwrap(),
            HostBlockDecision::Allowed
        );
    }

    #[tokio::test]
    async fn host_blocked_requires_exact_scoped_ipv6_allowlist_match() {
        let state = network_proxy_state_for_policy(NetworkProxyConfig {
            allow_local_binding: Some(true),
            ..network_settings(&["fe80::1%eth0"], &[])
        });

        assert_eq!(
            state
                .host_blocked("fe80::1%eth0", /*port*/ 80)
                .await
                .unwrap(),
            HostBlockDecision::Allowed
        );
        assert_eq!(
            state
                .host_blocked("fe80::1%eth1", /*port*/ 80)
                .await
                .unwrap(),
            HostBlockDecision::Blocked(HostBlockReason::NotAllowed)
        );
    }

    #[tokio::test]
    async fn host_blocked_denies_equivalent_ip_literals_before_local_binding() {
        let state = network_proxy_state_for_policy(NetworkProxyConfig {
            allow_local_binding: Some(true),
            ..network_settings(&["*"], &["fd00::1", "127.0.0.1"])
        });

        for host in [
            "fd00::1%eth0",
            "[fd00::1%eth0]",
            "[fd00::1%25eth0]",
            "::ffff:127.0.0.1",
            "127.1",
            "2130706433",
            "0177.0.0.1",
            "0x7f000001",
        ] {
            assert_eq!(
                state.host_blocked(host, /*port*/ 80).await.unwrap(),
                HostBlockDecision::Blocked(HostBlockReason::Denied),
                "host should be denied after normalization: {host}"
            );
        }
    }

    #[tokio::test]
    async fn host_blocked_requires_exact_scoped_ipv6_denylist_match() {
        let state = network_proxy_state_for_policy(NetworkProxyConfig {
            allow_local_binding: Some(true),
            ..network_settings(&["*"], &["fd00::1%eth0"])
        });

        assert_eq!(
            state
                .host_blocked("fd00::1%eth0", /*port*/ 80)
                .await
                .unwrap(),
            HostBlockDecision::Blocked(HostBlockReason::Denied)
        );
        assert_eq!(
            state
                .host_blocked("fd00::1%eth1", /*port*/ 80)
                .await
                .unwrap(),
            HostBlockDecision::Allowed
        );
    }

    #[tokio::test]
    async fn host_blocked_rejects_private_ip_literals_when_local_binding_disabled() {
        let state = network_proxy_state_for_policy(network_settings(&["example.com"], &[]));

        assert_eq!(
            state.host_blocked("10.0.0.1", /*port*/ 80).await.unwrap(),
            HostBlockDecision::Blocked(HostBlockReason::NotAllowedLocal)
        );
    }

    #[tokio::test]
    async fn host_blocked_rejects_loopback_when_allowlist_empty() {
        let state = network_proxy_state_for_policy(NetworkProxyConfig::default());

        assert_eq!(
            state.host_blocked("127.0.0.1", /*port*/ 80).await.unwrap(),
            HostBlockDecision::Blocked(HostBlockReason::NotAllowedLocal)
        );
    }

    #[tokio::test]
    async fn host_blocked_rejects_allowlisted_hostname_when_dns_lookup_fails() {
        let mut network = NetworkProxyConfig::default();
        network.set_allowed_domains(vec!["does-not-resolve.invalid".to_string()]);
        let state = network_proxy_state_for_policy(network);

        assert_eq!(
            state
                .host_blocked("does-not-resolve.invalid", /*port*/ 80)
                .await
                .unwrap(),
            HostBlockDecision::Blocked(HostBlockReason::NotAllowedLocal)
        );
    }

    #[tokio::test]
    async fn host_resolves_to_non_public_ip_blocks_on_dns_lookup_timeout() {
        let blocked = host_resolves_to_non_public_ip(
            "slow.example",
            /*port*/ 80,
            Duration::from_millis(1),
            |_host, _port| async {
                std::future::pending::<std::io::Result<Vec<SocketAddr>>>().await
            },
        )
        .await;

        assert!(blocked);
    }

    #[tokio::test]
    async fn host_resolves_to_non_public_ip_blocks_on_dns_lookup_error() {
        let blocked = host_resolves_to_non_public_ip(
            "error.example",
            /*port*/ 80,
            Duration::from_millis(10),
            |_host, _port| async {
                Err::<Vec<SocketAddr>, std::io::Error>(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "forced failure",
                ))
            },
        )
        .await;

        assert!(blocked);
    }

    #[tokio::test]
    async fn host_blocked_checks_all_dns_answers_for_allowlisted_hostname() {
        let state = network_proxy_state_for_policy(network_settings(&["example.com"], &[]));
        let blocked = HostBlockDecision::Blocked(HostBlockReason::NotAllowedLocal);
        for (ip, expected) in [
            ("127.0.0.1", blocked),
            ("64:ff9b:1:c0a8:f0:a00::", blocked),
            ("64:ff9b::192.168.240.10", blocked),
            ("64:ff9b::8.8.8.8", HostBlockDecision::Allowed),
        ] {
            let decision = state
                .host_blocked_with_lookup(
                    "example.com",
                    /*port*/ 80,
                    /*allow_local_binding*/ None,
                    HostAuthorization::RequireAllowlist,
                    |_host, port| async move {
                        Ok(vec![
                            SocketAddr::from(([8, 8, 8, 8], port)),
                            SocketAddr::new(ip.parse().unwrap(), port),
                        ])
                    },
                )
                .await
                .unwrap();
            assert_eq!(decision, expected, "{ip}");
        }
    }

    #[tokio::test]
    async fn host_resolves_to_non_public_ip_allows_public_resolution() {
        let blocked = host_resolves_to_non_public_ip(
            "public.example",
            /*port*/ 80,
            Duration::from_millis(10),
            |_host, _port| async { Ok(vec!["8.8.8.8:80".parse().unwrap()]) },
        )
        .await;

        assert!(!blocked);
    }

    #[test]
    fn validate_policy_against_constraints_disallows_widening_allowed_domains() {
        let constraints = NetworkProxyConstraints {
            allowed_domains: Some(vec!["example.com".to_string()]),
            ..NetworkProxyConstraints::default()
        };

        let mut config = network_settings(&["example.com", "evil.com"], &[]);
        config.enabled = true;

        assert!(validate_policy_against_constraints(&config, &constraints).is_err());
    }

    #[test]
    fn validate_policy_against_constraints_allows_expanding_allowed_domains_when_enabled() {
        let constraints = NetworkProxyConstraints {
            allowed_domains: Some(vec!["example.com".to_string()]),
            allowlist_expansion_enabled: Some(true),
            ..NetworkProxyConstraints::default()
        };

        let mut config = network_settings(&["example.com", "api.openai.com"], &[]);
        config.enabled = true;

        assert!(validate_policy_against_constraints(&config, &constraints).is_ok());
    }

    #[test]
    fn validate_policy_against_constraints_disallows_widening_mode() {
        let constraints = NetworkProxyConstraints {
            mode: Some(NetworkMode::Limited),
            ..NetworkProxyConstraints::default()
        };

        let config = NetworkProxyConfig {
            enabled: true,
            mode: NetworkMode::Full,
            ..NetworkProxyConfig::default()
        };

        assert!(validate_policy_against_constraints(&config, &constraints).is_err());
    }

    #[test]
    fn validate_policy_against_constraints_allows_narrowing_wildcard_allowlist() {
        let constraints = NetworkProxyConstraints {
            allowed_domains: Some(vec!["*.example.com".to_string()]),
            ..NetworkProxyConstraints::default()
        };

        let mut config = network_settings(&["api.example.com"], &[]);
        config.enabled = true;

        assert!(validate_policy_against_constraints(&config, &constraints).is_ok());
    }

    #[test]
    fn validate_policy_against_constraints_rejects_widening_wildcard_allowlist() {
        let constraints = NetworkProxyConstraints {
            allowed_domains: Some(vec!["*.example.com".to_string()]),
            ..NetworkProxyConstraints::default()
        };

        let mut config = network_settings(&["**.example.com"], &[]);
        config.enabled = true;

        assert!(validate_policy_against_constraints(&config, &constraints).is_err());
    }

    #[test]
    fn validate_policy_against_constraints_rejects_global_wildcard_in_managed_allowlist() {
        let constraints = NetworkProxyConstraints {
            allowed_domains: Some(vec!["*".to_string()]),
            ..NetworkProxyConstraints::default()
        };

        let mut config = network_settings(&["api.example.com"], &[]);
        config.enabled = true;

        assert!(validate_policy_against_constraints(&config, &constraints).is_err());
    }

    #[test]
    fn validate_policy_against_constraints_rejects_bracketed_global_wildcard_in_managed_allowlist()
    {
        let constraints = NetworkProxyConstraints {
            allowed_domains: Some(vec!["[*]".to_string()]),
            ..NetworkProxyConstraints::default()
        };

        let mut config = network_settings(&["api.example.com"], &[]);
        config.enabled = true;

        assert!(validate_policy_against_constraints(&config, &constraints).is_err());
    }

    #[test]
    fn validate_policy_against_constraints_rejects_double_wildcard_bracketed_global_wildcard_in_managed_allowlist()
     {
        let constraints = NetworkProxyConstraints {
            allowed_domains: Some(vec!["**.[*]".to_string()]),
            ..NetworkProxyConstraints::default()
        };

        let mut config = network_settings(&["api.example.com"], &[]);
        config.enabled = true;

        assert!(validate_policy_against_constraints(&config, &constraints).is_err());
    }

    #[test]
    fn validate_policy_against_constraints_requires_managed_denied_domains_entries() {
        let constraints = NetworkProxyConstraints {
            denied_domains: Some(vec!["evil.com".to_string()]),
            ..NetworkProxyConstraints::default()
        };

        let config = NetworkProxyConfig {
            enabled: true,
            ..NetworkProxyConfig::default()
        };

        assert!(validate_policy_against_constraints(&config, &constraints).is_err());
    }

    #[test]
    fn validate_policy_against_constraints_disallows_expanding_denied_domains_when_fixed() {
        let constraints = NetworkProxyConstraints {
            denied_domains: Some(vec!["evil.com".to_string()]),
            denylist_expansion_enabled: Some(false),
            ..NetworkProxyConstraints::default()
        };

        let mut config = network_settings(&[], &["evil.com", "more-evil.com"]);
        config.enabled = true;

        assert!(validate_policy_against_constraints(&config, &constraints).is_err());
    }

    #[test]
    fn validate_policy_against_constraints_disallows_enabling_when_managed_disabled() {
        let constraints = NetworkProxyConstraints {
            enabled: Some(false),
            ..NetworkProxyConstraints::default()
        };

        let config = NetworkProxyConfig {
            enabled: true,
            ..NetworkProxyConfig::default()
        };

        assert!(validate_policy_against_constraints(&config, &constraints).is_err());
    }

    #[test]
    fn validate_policy_against_constraints_disallows_allow_local_binding_when_managed_disabled() {
        let constraints = NetworkProxyConstraints {
            allow_local_binding: Some(false),
            ..NetworkProxyConstraints::default()
        };

        let config = NetworkProxyConfig {
            enabled: true,
            allow_local_binding: Some(true),
            ..NetworkProxyConfig::default()
        };

        assert!(validate_policy_against_constraints(&config, &constraints).is_err());
    }

    #[test]
    fn validate_policy_against_constraints_disallows_allow_all_unix_sockets_without_managed_opt_in()
    {
        let constraints = NetworkProxyConstraints {
            dangerously_allow_all_unix_sockets: Some(false),
            ..NetworkProxyConstraints::default()
        };

        let config = NetworkProxyConfig {
            enabled: true,
            dangerously_allow_all_unix_sockets: Some(true),
            ..NetworkProxyConfig::default()
        };

        assert!(validate_policy_against_constraints(&config, &constraints).is_err());
    }

    #[test]
    fn validate_policy_against_constraints_disallows_allow_all_unix_sockets_when_allowlist_is_managed()
     {
        let constraints = NetworkProxyConstraints {
            allow_unix_sockets: Some(vec!["/tmp/allowed.sock".to_string()]),
            ..NetworkProxyConstraints::default()
        };

        let config = NetworkProxyConfig {
            enabled: true,
            dangerously_allow_all_unix_sockets: Some(true),
            ..NetworkProxyConfig::default()
        };

        assert!(validate_policy_against_constraints(&config, &constraints).is_err());
    }

    #[test]
    fn validate_policy_against_constraints_allows_allow_all_unix_sockets_with_managed_opt_in() {
        let constraints = NetworkProxyConstraints {
            dangerously_allow_all_unix_sockets: Some(true),
            ..NetworkProxyConstraints::default()
        };

        let config = NetworkProxyConfig {
            enabled: true,
            dangerously_allow_all_unix_sockets: Some(true),
            ..NetworkProxyConfig::default()
        };

        assert!(validate_policy_against_constraints(&config, &constraints).is_ok());
    }

    #[test]
    fn validate_policy_against_constraints_allows_allow_all_unix_sockets_when_unmanaged() {
        let constraints = NetworkProxyConstraints::default();

        let config = NetworkProxyConfig {
            enabled: true,
            dangerously_allow_all_unix_sockets: Some(true),
            ..NetworkProxyConfig::default()
        };

        assert!(validate_policy_against_constraints(&config, &constraints).is_ok());
    }

    #[test]
    fn compile_globset_is_case_insensitive() {
        let patterns = vec!["ExAmPle.CoM".to_string()];
        let set = compile_denylist(&patterns).unwrap();
        assert!(set.is_match("example.com"));
        assert!(set.is_match("EXAMPLE.COM"));
    }

    #[test]
    fn compile_globset_excludes_apex_for_subdomain_patterns() {
        let patterns = vec!["*.openai.com".to_string()];
        let set = compile_denylist(&patterns).unwrap();
        assert!(set.is_match("api.openai.com"));
        assert!(!set.is_match("openai.com"));
        assert!(!set.is_match("evilopenai.com"));
    }

    #[test]
    fn compile_globset_includes_apex_for_double_wildcard_patterns() {
        let patterns = vec!["**.openai.com".to_string()];
        let set = compile_denylist(&patterns).unwrap();
        assert!(set.is_match("openai.com"));
        assert!(set.is_match("api.openai.com"));
        assert!(!set.is_match("evilopenai.com"));
    }

    #[test]
    fn compile_globset_rejects_global_wildcard() {
        let patterns = vec!["*".to_string()];
        assert!(compile_denylist(&patterns).is_err());
    }

    #[test]
    fn compile_globset_allows_global_wildcard_when_enabled() {
        let patterns = vec!["*".to_string()];
        let set = compile_allowlist(&patterns).unwrap();
        assert!(set.is_match("example.com"));
        assert!(set.is_match("api.openai.com"));
        assert!(set.is_match("localhost"));
    }

    #[test]
    fn compile_globset_rejects_bracketed_global_wildcard() {
        let patterns = vec!["[*]".to_string()];
        assert!(compile_denylist(&patterns).is_err());
    }

    #[test]
    fn compile_globset_rejects_double_wildcard_bracketed_global_wildcard() {
        let patterns = vec!["**.[*]".to_string()];
        assert!(compile_denylist(&patterns).is_err());
    }

    #[test]
    fn compile_globset_dedupes_patterns_without_changing_behavior() {
        let patterns = vec!["example.com".to_string(), "example.com".to_string()];
        let set = compile_denylist(&patterns).unwrap();
        assert!(set.is_match("example.com"));
        assert!(set.is_match("EXAMPLE.COM"));
        assert!(!set.is_match("not-example.com"));
    }

    #[test]
    fn compile_globset_rejects_invalid_patterns() {
        let patterns = vec!["[".to_string()];
        assert!(compile_denylist(&patterns).is_err());
    }

    #[test]
    fn config_state_allows_global_wildcard_allowed_domains() {
        let mut config = network_settings(&["*"], &[]);
        config.enabled = true;

        assert!(
            ConfigState::new(
                config,
                NetworkProxyConstraints::default(),
                crate::Platform::native()
            )
            .is_ok()
        );
    }

    #[test]
    fn config_state_allows_bracketed_global_wildcard_allowed_domains() {
        let mut config = network_settings(&["[*]"], &[]);
        config.enabled = true;

        assert!(
            ConfigState::new(
                config,
                NetworkProxyConstraints::default(),
                crate::Platform::native()
            )
            .is_ok()
        );
    }

    #[test]
    fn config_state_rejects_global_wildcard_denied_domains() {
        let mut config = network_settings(&["example.com"], &["*"]);
        config.enabled = true;

        assert!(
            ConfigState::new(
                config,
                NetworkProxyConstraints::default(),
                crate::Platform::native()
            )
            .is_err()
        );
    }

    #[test]
    fn config_state_rejects_bracketed_global_wildcard_denied_domains() {
        let mut config = network_settings(&["example.com"], &["[*]"]);
        config.enabled = true;

        assert!(
            ConfigState::new(
                config,
                NetworkProxyConstraints::default(),
                crate::Platform::native()
            )
            .is_err()
        );
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn unix_socket_allowlist_is_respected_on_macos() {
        let socket_path = "/tmp/example.sock".to_string();
        let state = network_proxy_state_for_policy(network_settings_with_unix_sockets(
            &["example.com"],
            &[],
            std::slice::from_ref(&socket_path),
        ));

        assert!(state.is_unix_socket_allowed(&socket_path).await.unwrap());
        assert!(
            !state
                .is_unix_socket_allowed("/tmp/not-allowed.sock")
                .await
                .unwrap()
        );
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn unix_socket_allowlist_resolves_symlinks() {
        use std::os::unix::fs::symlink;
        use tempfile::tempdir;

        let temp_dir = tempdir().unwrap();
        let dir = temp_dir.path();

        let real = dir.join("real.sock");
        let link = dir.join("link.sock");

        // The allowlist mechanism is path-based; for test purposes we don't need an actual unix
        // domain socket. Any filesystem entry works for canonicalization.
        std::fs::write(&real, b"not a socket").unwrap();
        symlink(&real, &link).unwrap();

        let real_s = real.to_str().unwrap().to_string();
        let link_s = link.to_str().unwrap().to_string();

        let state = network_proxy_state_for_policy(network_settings_with_unix_sockets(
            &["example.com"],
            &[],
            std::slice::from_ref(&real_s),
        ));

        assert!(state.is_unix_socket_allowed(&link_s).await.unwrap());
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn unix_socket_allow_all_flag_bypasses_allowlist() {
        let state = network_proxy_state_for_policy({
            let mut network = network_settings(&["example.com"], &[]);
            network.dangerously_allow_all_unix_sockets = Some(true);
            network
        });

        assert!(state.is_unix_socket_allowed("/tmp/any.sock").await.unwrap());
        assert!(!state.is_unix_socket_allowed("relative.sock").await.unwrap());
    }

    #[cfg(not(target_os = "macos"))]
    #[tokio::test]
    async fn unix_socket_allowlist_is_rejected_on_non_macos() {
        let socket_path = "/tmp/example.sock".to_string();
        let state = network_proxy_state_for_policy({
            let mut network = network_settings_with_unix_sockets(
                &["example.com"],
                &[],
                std::slice::from_ref(&socket_path),
            );
            network.dangerously_allow_all_unix_sockets = Some(true);
            network
        });

        assert!(!state.is_unix_socket_allowed(&socket_path).await.unwrap());
    }
}

#[cfg(test)]
#[path = "host_policy_tests.rs"]
mod host_policy_tests;
