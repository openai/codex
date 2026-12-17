mod execution_scope;
#[cfg(test)]
#[path = "proxy/managed_routing_tests.rs"]
mod managed_routing_tests;

use crate::attribution::PROXY_ATTRIBUTION_TOKEN_ENV_KEY;
use crate::certs::PlatformRoots;
use crate::config;
use crate::connection_lifecycle::ProxyListeners;
use crate::credential_broker::BROKERED_CREDENTIALS_ENV_KEY;
use crate::credential_broker::CREDENTIAL_BROKER_ACTIVE_ENV_KEY;
use crate::http_proxy;
use crate::network_policy::NetworkDecision;
use crate::network_policy::NetworkDecisionSource;
use crate::network_policy::NetworkPolicyDecider;
use crate::remote_config::RemoteCredentialMasking;
use crate::runtime::BlockedRequestObserver;
use crate::runtime::ConfigState;
use crate::runtime::HostAuthorization;
use crate::runtime::HostBlockDecision;
use crate::runtime::HostBlockReason;
use crate::runtime::unix_socket_permissions_supported;
use crate::socks5;
use crate::state::NetworkProxyState;
#[cfg(target_os = "windows")]
use crate::windows_proxy_ingress::WindowsProxyIngress;
#[cfg(target_os = "windows")]
use crate::windows_proxy_ingress::WindowsProxyRoute;
#[cfg(target_os = "windows")]
use crate::windows_proxy_ingress::WindowsRouteService;
use anyhow::Context;
use anyhow::Result;
use clap::Parser;
use codex_utils_absolute_path::AbsolutePathBuf;
use rama_tcp::server::TcpListener;
use serde::Deserialize;
use serde::Serialize;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::net::TcpListener as StdTcpListener;
#[cfg(target_os = "windows")]
use std::ops::RangeInclusive;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::RwLock;
use tracing::warn;

use self::execution_scope::ExecutionScope;

#[cfg(target_os = "windows")]
const WINDOWS_MANAGED_HTTP_PROXY_PORTS: RangeInclusive<u16> = 3128..=3159;
#[cfg(target_os = "windows")]
const WINDOWS_MANAGED_SOCKS_PROXY_PORTS: RangeInclusive<u16> = 8081..=8112;

#[derive(Debug, Clone, Parser)]
#[command(name = "codex-network-proxy", about = "Codex network sandbox proxy")]
pub struct Args {}

#[derive(Debug)]
struct ReservedListeners {
    http: Mutex<Option<StdTcpListener>>,
    socks: Mutex<Option<StdTcpListener>>,
}

impl ReservedListeners {
    fn new(http: StdTcpListener, socks: Option<StdTcpListener>) -> Self {
        Self {
            http: Mutex::new(Some(http)),
            socks: Mutex::new(socks),
        }
    }

    fn take_http(&self) -> Option<StdTcpListener> {
        let mut guard = self
            .http
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.take()
    }

    fn take_socks(&self) -> Option<StdTcpListener> {
        let mut guard = self
            .socks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.take()
    }
}

pub(super) struct ReservedListenerSet {
    http_listener: StdTcpListener,
    socks_listener: Option<StdTcpListener>,
}

impl ReservedListenerSet {
    fn new(http_listener: StdTcpListener, socks_listener: Option<StdTcpListener>) -> Self {
        Self {
            http_listener,
            socks_listener,
        }
    }

    pub(super) fn http_addr(&self) -> Result<SocketAddr> {
        self.http_listener
            .local_addr()
            .context("failed to read reserved HTTP proxy address")
    }

    pub(super) fn socks_addr(&self, default_addr: SocketAddr) -> Result<SocketAddr> {
        self.socks_listener
            .as_ref()
            .map_or(Ok(default_addr), |listener| {
                listener
                    .local_addr()
                    .context("failed to read reserved SOCKS5 proxy address")
            })
    }

    fn into_reserved_listeners(self) -> Arc<ReservedListeners> {
        Arc::new(ReservedListeners::new(
            self.http_listener,
            self.socks_listener,
        ))
    }

    #[cfg(target_os = "windows")]
    pub(super) fn into_listeners(self) -> (StdTcpListener, Option<StdTcpListener>) {
        (self.http_listener, self.socks_listener)
    }
}

/// Selects how managed sandbox clients reach their logical proxy instance.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ManagedProxyRouting {
    /// Use shared SID-attributed ingress when available and dedicated listeners otherwise.
    #[default]
    SharedIngress,
    /// Reserve private loopback TCP ports for sandboxes that enforce endpoint access directly.
    DedicatedListeners,
}

/// Policy state and the platform roots prepared for one managed proxy launch.
pub struct ManagedProxyLaunch {
    state: NetworkProxyState,
    platform_roots: PlatformRoots,
}

impl ManagedProxyLaunch {
    /// Compiles local policy, keeping its platform roots for the child trust bundle.
    pub fn local(
        config: config::NetworkProxyConfig,
        constraints: crate::NetworkProxyConstraints,
        audit_metadata: crate::NetworkProxyAuditMetadata,
        local_binding_policy: crate::LocalBindingPolicy,
    ) -> Result<Self> {
        let platform_roots = PlatformRoots::new();
        let state = ConfigState::with_platform_roots(
            config,
            constraints,
            crate::Platform::native(),
            &platform_roots,
        )
        .map_err(|err| anyhow::anyhow!("failed to build network proxy state: {err}"))?;
        Ok(Self {
            state: NetworkProxyState::from_static_config(
                state,
                audit_metadata,
                local_binding_policy,
            ),
            platform_roots,
        })
    }
}

impl From<NetworkProxyState> for ManagedProxyLaunch {
    fn from(state: NetworkProxyState) -> Self {
        Self {
            state,
            platform_roots: PlatformRoots::new(),
        }
    }
}

#[derive(Clone)]
pub struct NetworkProxyBuilder {
    state: Option<Arc<NetworkProxyState>>,
    platform_roots: PlatformRoots,
    http_addr: Option<SocketAddr>,
    socks_addr: Option<SocketAddr>,
    managed_by_codex: bool,
    reserve_listeners: bool,
    managed_proxy_routing: ManagedProxyRouting,
    policy_decider: Option<Arc<dyn NetworkPolicyDecider>>,
    blocked_request_observer: Option<Arc<dyn BlockedRequestObserver>>,
}

impl Default for NetworkProxyBuilder {
    fn default() -> Self {
        Self {
            state: None,
            platform_roots: PlatformRoots::new(),
            http_addr: None,
            socks_addr: None,
            managed_by_codex: true,
            reserve_listeners: false,
            managed_proxy_routing: ManagedProxyRouting::default(),
            policy_decider: None,
            blocked_request_observer: None,
        }
    }
}

impl NetworkProxyBuilder {
    pub fn state(mut self, state: Arc<NetworkProxyState>) -> Self {
        self.state = Some(state);
        self
    }

    pub fn http_addr(mut self, addr: SocketAddr) -> Self {
        self.http_addr = Some(addr);
        self
    }

    pub fn socks_addr(mut self, addr: SocketAddr) -> Self {
        self.socks_addr = Some(addr);
        self
    }

    #[deprecated(
        note = "use build_for_executor() for executor hosting, build_standalone() for configured local addresses, or build() for managed listeners"
    )]
    pub fn managed_by_codex(mut self, managed_by_codex: bool) -> Self {
        self.managed_by_codex = managed_by_codex;
        self
    }

    /// Bind standalone listeners while building, so errors precede readiness and
    /// address accessors report actual ports when zero was requested.
    pub fn reserve_listeners(mut self) -> Self {
        self.reserve_listeners = true;
        self
    }

    pub fn managed_proxy_routing(mut self, managed_proxy_routing: ManagedProxyRouting) -> Self {
        self.managed_proxy_routing = managed_proxy_routing;
        self
    }

    pub fn policy_decider<D>(mut self, decider: D) -> Self
    where
        D: NetworkPolicyDecider,
    {
        self.policy_decider = Some(Arc::new(decider));
        self
    }

    pub fn policy_decider_arc(mut self, decider: Arc<dyn NetworkPolicyDecider>) -> Self {
        self.policy_decider = Some(decider);
        self
    }

    pub fn blocked_request_observer<O>(mut self, observer: O) -> Self
    where
        O: BlockedRequestObserver,
    {
        self.blocked_request_observer = Some(Arc::new(observer));
        self
    }

    pub fn blocked_request_observer_arc(
        mut self,
        observer: Arc<dyn BlockedRequestObserver>,
    ) -> Self {
        self.blocked_request_observer = Some(observer);
        self
    }

    const MISSING_STATE: &str =
        "NetworkProxyBuilder requires a state; supply one via builder.state(...)";

    /// Keep policy and approval callbacks on the controller. Only the executor hosts listeners.
    /// Use [`NetworkProxyState::from_executor_policy`] to avoid loading a CA on the controller.
    pub fn build_for_executor(self) -> Result<NetworkProxy> {
        Ok(NetworkProxy {
            state: self.state.context(Self::MISSING_STATE)?,
            policy_decider: self.policy_decider,
            execution_scope: None,
            local_runtime: None,
        })
    }

    /// Build a local proxy at the configured addresses without reserving managed listeners.
    pub async fn build_standalone(mut self) -> Result<NetworkProxy> {
        self.managed_by_codex = false;
        self.build().await
    }

    /// Build a local proxy with Codex-managed listeners by default.
    pub async fn build(self) -> Result<NetworkProxy> {
        let state = self.state.context(Self::MISSING_STATE)?;
        state
            .set_blocked_request_observer(self.blocked_request_observer.clone())
            .await;
        let (current_cfg, _, executor_os) = state.current_cfg_with_brokerage_provenance().await?;
        let current_cfg = state.local_binding_policy.resolved_config(&current_cfg);
        #[cfg(target_os = "windows")]
        let (current_cfg, runtime_settings, mut windows_ingress) = {
            let current_cfg = config::NetworkProxyConfig {
                dangerously_allow_all_unix_sockets: Some(false),
                unix_sockets: None,
                ..current_cfg
            };
            let runtime_settings =
                NetworkProxyRuntimeSettings::from_config(&current_cfg, &self.platform_roots)?;
            (current_cfg, runtime_settings, None)
        };
        let (requested_http_addr, requested_socks_addr, reserved_listeners) = if self
            .managed_by_codex
        {
            let runtime = config::resolve_runtime(&current_cfg, executor_os)?;
            #[cfg(target_os = "windows")]
            let shared_ingress_addrs = if self.managed_proxy_routing
                == ManagedProxyRouting::SharedIngress
            {
                let (managed_http_addr, managed_socks_addr) =
                    config::clamp_bind_addrs(runtime.http_addr, runtime.socks_addr, &current_cfg);
                let ingress = WindowsProxyIngress::shared(
                    managed_http_addr,
                    managed_socks_addr,
                    current_cfg.enable_socks5,
                )?;
                let http_addr = ingress.http_addr();
                let socks_addr = ingress.socks_addr();
                windows_ingress = Some(ingress);
                Some((http_addr, socks_addr))
            } else {
                None
            };
            #[cfg(not(target_os = "windows"))]
            let shared_ingress_addrs: Option<(SocketAddr, SocketAddr)> = None;
            if let Some((http_addr, socks_addr)) = shared_ingress_addrs {
                (http_addr, socks_addr, None)
            } else {
                let reserved = reserve_loopback_ephemeral_listeners(current_cfg.enable_socks5)
                    .context("reserve managed loopback proxy listeners")?;
                let http_addr = reserved.http_addr()?;
                let socks_addr = reserved.socks_addr(runtime.socks_addr)?;
                (
                    http_addr,
                    socks_addr,
                    Some(reserved.into_reserved_listeners()),
                )
            }
        } else {
            let runtime = config::resolve_runtime(&current_cfg, executor_os)?;
            (
                self.http_addr.unwrap_or(runtime.http_addr),
                self.socks_addr.unwrap_or(runtime.socks_addr),
                None,
            )
        };

        // Reapply bind clamping for caller overrides so unix-socket proxying stays loopback-only.
        let (http_addr, socks_addr) =
            config::clamp_bind_addrs(requested_http_addr, requested_socks_addr, &current_cfg);
        let (http_addr, socks_addr, reserved_listeners) = if self.reserve_listeners
            && reserved_listeners.is_none()
            && !self.managed_by_codex
        {
            let http = StdTcpListener::bind(http_addr).context("reserve HTTP proxy listener")?;
            let socks = current_cfg
                .enable_socks5
                .then(|| StdTcpListener::bind(socks_addr).context("reserve SOCKS5 proxy listener"))
                .transpose()?;
            let reserved = ReservedListenerSet::new(http, socks);
            (
                reserved.http_addr()?,
                reserved.socks_addr(socks_addr)?,
                Some(reserved.into_reserved_listeners()),
            )
        } else {
            (http_addr, socks_addr, reserved_listeners)
        };

        #[cfg(target_os = "windows")]
        let windows_runtime = windows_ingress.map(|ingress| {
            let http = http_proxy::http_proxy_service(
                Arc::clone(&state),
                self.policy_decider.clone(),
                /*environment_id*/ None,
            );
            let socks = current_cfg.enable_socks5.then(|| {
                socks5::socks5_proxy_service(
                    Arc::clone(&state),
                    self.policy_decider.clone(),
                    /*environment_id*/ None,
                    current_cfg.enable_socks5_udp,
                )
            });
            Arc::new(WindowsSharedProxyRuntime {
                ingress,
                http_service: http,
                socks_service: socks,
                active_route: Arc::new(Mutex::new(None)),
            })
        });

        #[cfg(not(target_os = "windows"))]
        let runtime_settings =
            NetworkProxyRuntimeSettings::from_config(&current_cfg, &self.platform_roots)?;

        Ok(NetworkProxy {
            state,
            policy_decider: self.policy_decider,
            execution_scope: None,
            local_runtime: Some(Arc::new(LocalNetworkProxy {
                http_addr,
                socks_addr,
                socks_enabled: current_cfg.enable_socks5,
                socks5_udp_enabled: current_cfg.enable_socks5_udp,
                runtime_settings: RwLock::new(runtime_settings),
                reserved_listeners,
                managed_proxy_routing: self.managed_proxy_routing,
                environment_proxies: Arc::new(Mutex::new(HashMap::new())),
                #[cfg(target_os = "windows")]
                windows_runtime,
            })),
        })
    }
}

fn reserve_loopback_ephemeral_listeners(
    reserve_socks_listener: bool,
) -> Result<ReservedListenerSet> {
    let http_listener =
        reserve_loopback_ephemeral_listener().context("reserve HTTP proxy listener")?;
    let socks_listener = if reserve_socks_listener {
        Some(reserve_loopback_ephemeral_listener().context("reserve SOCKS5 proxy listener")?)
    } else {
        None
    };
    Ok(ReservedListenerSet::new(http_listener, socks_listener))
}

#[cfg(target_os = "windows")]
pub(super) fn reserve_windows_managed_listeners(
    http_addr: SocketAddr,
    socks_addr: SocketAddr,
    reserve_socks_listener: bool,
) -> Result<ReservedListenerSet> {
    let http_addr = windows_managed_loopback_addr(http_addr);
    let socks_addr = windows_managed_loopback_addr(socks_addr);
    let http_listener =
        reserve_windows_managed_listener(http_addr, WINDOWS_MANAGED_HTTP_PROXY_PORTS, "HTTP")?;
    let socks_listener = if reserve_socks_listener {
        Some(reserve_windows_managed_listener(
            socks_addr,
            WINDOWS_MANAGED_SOCKS_PROXY_PORTS,
            "SOCKS5",
        )?)
    } else {
        None
    };
    Ok(ReservedListenerSet::new(http_listener, socks_listener))
}

#[cfg(target_os = "windows")]
pub(super) fn reserve_windows_managed_socks_listener(
    socks_addr: SocketAddr,
) -> Result<StdTcpListener> {
    reserve_windows_managed_listener(
        windows_managed_loopback_addr(socks_addr),
        WINDOWS_MANAGED_SOCKS_PROXY_PORTS,
        "SOCKS5",
    )
}

#[cfg(target_os = "windows")]
fn reserve_windows_managed_listener(
    requested_addr: SocketAddr,
    ports: RangeInclusive<u16>,
    protocol: &str,
) -> Result<StdTcpListener> {
    let requested_port = requested_addr.port();
    anyhow::ensure!(
        requested_port != 0,
        "managed Windows {protocol} proxy must use a fixed non-zero port"
    );
    let start = *ports.start();
    let end = *ports.end();

    for port in std::iter::once(requested_port).chain(ports.filter(|port| *port != requested_port))
    {
        let addr = SocketAddr::new(requested_addr.ip(), port);
        match StdTcpListener::bind(addr) {
            Ok(listener) => {
                if port != requested_port {
                    warn!(
                        "managed Windows {protocol} proxy port {requested_port} is unavailable; using bounded fallback port {port}"
                    );
                }
                return Ok(listener);
            }
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::AddrInUse | std::io::ErrorKind::PermissionDenied
                ) => {}
            Err(err) => {
                return Err(err).with_context(|| {
                    format!("reserve managed Windows {protocol} proxy listener on {addr}")
                });
            }
        }
    }

    warn!(
        "managed Windows {protocol} proxy port {requested_port} and preferred ports {start}-{end} are unavailable; falling back to an ephemeral loopback port"
    );
    reserve_loopback_ephemeral_listener()
        .with_context(|| format!("reserve fallback loopback Windows {protocol} proxy listener"))
}

#[cfg(target_os = "windows")]
pub(super) fn windows_managed_loopback_addr(addr: SocketAddr) -> SocketAddr {
    if !addr.ip().is_loopback() {
        warn!(
            "managed Windows proxies must bind to loopback; clamping {addr} to 127.0.0.1:{}",
            addr.port()
        );
    }
    SocketAddr::from(([127, 0, 0, 1], addr.port()))
}

fn reserve_loopback_ephemeral_listener() -> Result<StdTcpListener> {
    StdTcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .context("bind loopback ephemeral port")
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NetworkProxyRuntimeSettings {
    transparent_tcp: bool,
    allow_local_binding: bool,
    allow_unix_sockets: Arc<[String]>,
    dangerously_allow_all_unix_sockets: bool,
    mitm_ca_trust_bundle: Option<crate::certs::ManagedMitmCaTrustBundle>,
}

impl NetworkProxyRuntimeSettings {
    fn from_config(
        config: &config::NetworkProxyConfig,
        platform_roots: &PlatformRoots,
    ) -> Result<Self> {
        let mitm_ca_trust_bundle = if config.mitm {
            let env = crate::certs::ca_env_from_process();
            Some(match config.mitm_ca.as_ref() {
                Some(ca) => crate::certs::managed_ca_trust_bundle_for_external_cert_path(
                    std::path::Path::new(&ca.certificate_file),
                    &env,
                    platform_roots,
                )?,
                None => crate::certs::managed_ca_trust_bundle(&env, platform_roots)?,
            })
        } else {
            None
        };
        Ok(Self {
            transparent_tcp: config.transparent_tcp,
            allow_local_binding: config.allow_local_binding(),
            allow_unix_sockets: if cfg!(target_os = "windows") {
                Arc::default()
            } else {
                config.allow_unix_sockets().into()
            },
            dangerously_allow_all_unix_sockets: !cfg!(target_os = "windows")
                && config.dangerously_allow_all_unix_sockets.unwrap_or(false),
            mitm_ca_trust_bundle,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct EnvironmentProxyAddrs {
    http_addr: SocketAddr,
    socks_addr: SocketAddr,
}

/// Portable managed-network facts needed by an operating-system sandbox.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagedNetworkSandboxContext {
    /// Route outbound TCP from managed Linux sandbox commands through the managed SOCKS5 proxy.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub transparent_tcp: bool,
    /// Loopback proxy ports that sandboxed commands may connect to.
    #[serde(default)]
    pub loopback_ports: Vec<u16>,
    /// Whether the command may bind local sockets and exchange loopback traffic.
    #[serde(default)]
    pub allow_local_binding: bool,
    /// Unix-domain socket paths allowed by the effective managed-network policy.
    #[serde(default)]
    pub allow_unix_sockets: Vec<String>,
    /// Whether the effective policy permits connections to all Unix-domain sockets.
    #[serde(default)]
    pub dangerously_allow_all_unix_sockets: bool,
}

/// Environment-specific managed-network settings prepared for one command launch.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PreparedManagedNetwork {
    /// Complete command environment with managed proxy variables applied.
    pub env: HashMap<String, String>,
    /// Matching sandbox policy and executor-local CA grant.
    pub sandbox_context: PreparedNetworkRoute,
}

/// Sandbox inputs captured together when the proxy prepares a command environment.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PreparedNetworkRoute {
    /// Policy that can be sent to another executor.
    pub portable: ManagedNetworkSandboxContext,
    ca_bundle: CaBundleSource,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
enum CaBundleSource {
    #[default]
    None,
    Prepared(AbsolutePathBuf),
    ControllerEnvironment,
}

impl PreparedNetworkRoute {
    /// Controller-supplied routes carry the generated CA in the command environment.
    pub fn from_portable_context(portable: ManagedNetworkSandboxContext) -> Self {
        Self {
            portable,
            ca_bundle: CaBundleSource::ControllerEnvironment,
        }
    }

    /// Validate the CA when the sandbox grants access. A local proxy with no CA
    /// must never pick up an unrelated bundle from the command environment.
    pub fn into_sandbox_inputs(
        self,
        env: &HashMap<String, String>,
    ) -> (ManagedNetworkSandboxContext, Option<AbsolutePathBuf>) {
        let bundle = match self.ca_bundle {
            CaBundleSource::None => None,
            CaBundleSource::Prepared(path) => path
                .to_str()
                .is_some_and(crate::certs::is_managed_mitm_ca_trust_bundle_path)
                .then_some(path),
            CaBundleSource::ControllerEnvironment => crate::certs::managed_mitm_ca_from_env(env),
        };
        (self.portable, bundle)
    }
}

impl From<ManagedNetworkSandboxContext> for PreparedNetworkRoute {
    /// Portable sandbox inputs carry no executor-local file grant.
    fn from(portable: ManagedNetworkSandboxContext) -> Self {
        Self {
            portable,
            ca_bundle: CaBundleSource::None,
        }
    }
}

struct EnvironmentProxy {
    addrs: EnvironmentProxyAddrs,
    runtime: ProxyRuntime,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum EnvironmentProxyClient {
    SandboxedProcess,
    TrustedBridge,
}

enum ProxyRuntime {
    Listeners(ProxyListeners),
    #[cfg(target_os = "windows")]
    SharedIngress {
        route: Arc<WindowsProxyRoute>,
    },
}

impl ProxyRuntime {
    #[cfg(target_os = "windows")]
    fn network_proxy_restricting_sid(&self) -> Option<String> {
        match self {
            Self::Listeners(_) => None,
            Self::SharedIngress { route } => Some(route.sid().to_string()),
        }
    }

    async fn wait(&mut self) -> Result<()> {
        match self {
            Self::Listeners(listeners) => listeners.wait().await,
            #[cfg(target_os = "windows")]
            Self::SharedIngress { .. } => std::future::pending().await,
        }
    }

    fn stop(self) -> Option<ProxyListeners> {
        match self {
            Self::Listeners(mut listeners) => {
                listeners.cancel();
                Some(listeners)
            }
            // Shared ingress owns its listeners; dropping the route unregisters it.
            #[cfg(target_os = "windows")]
            Self::SharedIngress { .. } => None,
        }
    }
}

#[cfg(target_os = "windows")]
struct WindowsSharedProxyRuntime {
    ingress: Arc<WindowsProxyIngress>,
    http_service: WindowsRouteService,
    socks_service: Option<WindowsRouteService>,
    active_route: Arc<Mutex<Option<Arc<WindowsProxyRoute>>>>,
}

#[derive(Clone)]
pub struct NetworkProxy {
    state: Arc<NetworkProxyState>,
    policy_decider: Option<Arc<dyn NetworkPolicyDecider>>,
    execution_scope: Option<Arc<ExecutionScope>>,
    local_runtime: Option<Arc<LocalNetworkProxy>>,
}

/// Resources owned only by a process that hosts proxy listeners.
pub struct LocalNetworkProxy {
    http_addr: SocketAddr,
    socks_addr: SocketAddr,
    socks_enabled: bool,
    socks5_udp_enabled: bool,
    runtime_settings: RwLock<NetworkProxyRuntimeSettings>,
    reserved_listeners: Option<Arc<ReservedListeners>>,
    managed_proxy_routing: ManagedProxyRouting,
    environment_proxies: Arc<Mutex<HashMap<String, EnvironmentProxy>>>,
    #[cfg(target_os = "windows")]
    windows_runtime: Option<Arc<WindowsSharedProxyRuntime>>,
}

impl std::fmt::Debug for NetworkProxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Avoid logging internal state (config contents, derived globsets, etc.) which can be noisy
        // and may contain sensitive paths.
        f.debug_struct("NetworkProxy")
            .field(
                "local",
                &self
                    .local_runtime()
                    .map(|local| (local.http_addr(), local.socks_addr())),
            )
            .finish_non_exhaustive()
    }
}

impl PartialEq for NetworkProxy {
    fn eq(&self, other: &Self) -> bool {
        match (&self.local_runtime, &other.local_runtime) {
            (Some(left), Some(right)) => left == right,
            (None, None) => Arc::ptr_eq(&self.state, &other.state),
            _ => false,
        }
    }
}

impl PartialEq for LocalNetworkProxy {
    fn eq(&self, other: &Self) -> bool {
        self.http_addr == other.http_addr
            && self.socks_addr() == other.socks_addr()
            && self.managed_proxy_routing == other.managed_proxy_routing
            && self.runtime_settings() == other.runtime_settings()
    }
}

impl Eq for NetworkProxy {}

impl LocalNetworkProxy {
    pub fn http_addr(&self) -> SocketAddr {
        self.http_addr
    }

    pub fn managed_proxy_routing(&self) -> ManagedProxyRouting {
        self.managed_proxy_routing
    }

    pub fn socks_addr(&self) -> SocketAddr {
        #[cfg(target_os = "windows")]
        if let Some(runtime) = self.windows_runtime.as_ref() {
            return runtime.ingress.socks_addr();
        }
        self.socks_addr
    }

    pub fn allow_local_binding(&self) -> bool {
        self.runtime_settings().allow_local_binding
    }

    pub fn allow_unix_sockets(&self) -> Arc<[String]> {
        self.runtime_settings().allow_unix_sockets
    }

    pub fn dangerously_allow_all_unix_sockets(&self) -> bool {
        self.runtime_settings().dangerously_allow_all_unix_sockets
    }

    fn runtime_settings(&self) -> NetworkProxyRuntimeSettings {
        self.runtime_settings
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

pub const PROXY_URL_ENV_KEYS: &[&str] = &[
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "WS_PROXY",
    "WSS_PROXY",
    "ALL_PROXY",
    "FTP_PROXY",
    "YARN_HTTP_PROXY",
    "YARN_HTTPS_PROXY",
    "NPM_CONFIG_HTTP_PROXY",
    "NPM_CONFIG_HTTPS_PROXY",
    "NPM_CONFIG_PROXY",
    "BUNDLE_HTTP_PROXY",
    "BUNDLE_HTTPS_PROXY",
    "PIP_PROXY",
    "DOCKER_HTTP_PROXY",
    "DOCKER_HTTPS_PROXY",
];

pub const ALL_PROXY_ENV_KEYS: &[&str] = &["ALL_PROXY", "all_proxy"];
pub const PROXY_ACTIVE_ENV_KEY: &str = "CODEX_NETWORK_PROXY_ACTIVE";
pub const ALLOW_LOCAL_BINDING_ENV_KEY: &str = "CODEX_NETWORK_ALLOW_LOCAL_BINDING";
// Internal wire format shared with windows-sandbox-rs/src/setup.rs. The value is a
// comma-separated, sorted list of non-zero loopback proxy ports used only when computing the
// Windows offline sandbox setup marker.
#[cfg(target_os = "windows")]
const WINDOWS_SANDBOX_PROXY_PORTS_ENV_KEY: &str = "CODEX_WINDOWS_SANDBOX_PROXY_PORTS";
const ELECTRON_GET_USE_PROXY_ENV_KEY: &str = "ELECTRON_GET_USE_PROXY";
const NODE_USE_ENV_PROXY_ENV_KEY: &str = "NODE_USE_ENV_PROXY";
#[cfg(any(target_os = "macos", test))]
const GIT_SSH_COMMAND_ENV_KEY: &str = "GIT_SSH_COMMAND";
pub const PROXY_ENV_KEYS: &[&str] = &[
    PROXY_ACTIVE_ENV_KEY,
    CREDENTIAL_BROKER_ACTIVE_ENV_KEY,
    BROKERED_CREDENTIALS_ENV_KEY,
    ALLOW_LOCAL_BINDING_ENV_KEY,
    #[cfg(target_os = "windows")]
    WINDOWS_SANDBOX_PROXY_PORTS_ENV_KEY,
    PROXY_ATTRIBUTION_TOKEN_ENV_KEY,
    ELECTRON_GET_USE_PROXY_ENV_KEY,
    NODE_USE_ENV_PROXY_ENV_KEY,
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "http_proxy",
    "https_proxy",
    "YARN_HTTP_PROXY",
    "YARN_HTTPS_PROXY",
    "npm_config_http_proxy",
    "npm_config_https_proxy",
    "npm_config_proxy",
    "NPM_CONFIG_HTTP_PROXY",
    "NPM_CONFIG_HTTPS_PROXY",
    "NPM_CONFIG_PROXY",
    "BUNDLE_HTTP_PROXY",
    "BUNDLE_HTTPS_PROXY",
    "PIP_PROXY",
    "DOCKER_HTTP_PROXY",
    "DOCKER_HTTPS_PROXY",
    "WS_PROXY",
    "WSS_PROXY",
    "ws_proxy",
    "wss_proxy",
    "NO_PROXY",
    "no_proxy",
    "npm_config_noproxy",
    "NPM_CONFIG_NOPROXY",
    "YARN_NO_PROXY",
    "BUNDLE_NO_PROXY",
    "ALL_PROXY",
    "all_proxy",
    "FTP_PROXY",
    "ftp_proxy",
];

pub fn is_managed_proxy_env_var(key: &str, value: &str) -> bool {
    if PROXY_ENV_KEYS.contains(&key) {
        return true;
    }
    if key == crate::aws_sigv4::AWS_CA_BUNDLE
        || crate::certs::CUSTOM_CA_ENV_KEYS.contains(&key)
        || crate::certs::CHILD_ONLY_CA_ENV_KEYS.contains(&key)
    {
        return crate::certs::is_managed_mitm_ca_trust_bundle_path(value);
    }
    #[cfg(target_os = "macos")]
    {
        key == PROXY_GIT_SSH_COMMAND_ENV_KEY
            && value.starts_with(CODEX_PROXY_GIT_SSH_COMMAND_MARKER)
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

pub fn strip_managed_proxy_env(env: &mut HashMap<String, String>) {
    let brokered_credential_dummy_env_keys =
        crate::credential_broker::marked_credential_dummy_env_keys(env);
    env.retain(|key, value| {
        !brokered_credential_dummy_env_keys.contains(key) && !is_managed_proxy_env_var(key, value)
    });
}

#[cfg(target_os = "macos")]
pub const PROXY_GIT_SSH_COMMAND_ENV_KEY: &str = GIT_SSH_COMMAND_ENV_KEY;

const FTP_PROXY_ENV_KEYS: &[&str] = &["FTP_PROXY", "ftp_proxy"];
const WEBSOCKET_PROXY_ENV_KEYS: &[&str] = &["WS_PROXY", "WSS_PROXY", "ws_proxy", "wss_proxy"];

pub const NO_PROXY_ENV_KEYS: &[&str] = &[
    "NO_PROXY",
    "no_proxy",
    "npm_config_noproxy",
    "NPM_CONFIG_NOPROXY",
    "BUNDLE_NO_PROXY",
];

pub const DEFAULT_NO_PROXY_VALUE: &str = concat!(
    "localhost,127.0.0.1,::1,",
    "10.0.0.0/8,",
    "172.16.0.0/12,",
    "192.168.0.0/16"
);

#[cfg(target_os = "macos")]
pub const CODEX_PROXY_GIT_SSH_COMMAND_MARKER: &str = "CODEX_PROXY_GIT_SSH_COMMAND=1 ";
#[cfg(target_os = "macos")]
const CODEX_PROXY_GIT_SSH_COMMAND_PREFIX: &str =
    "CODEX_PROXY_GIT_SSH_COMMAND=1 ssh -o ProxyCommand='nc -X 5 -x ";
#[cfg(target_os = "macos")]
const CODEX_PROXY_GIT_SSH_COMMAND_SUFFIX: &str = " %h %p'";

pub fn proxy_url_env_value<'a>(
    env: &'a HashMap<String, String>,
    canonical_key: &str,
) -> Option<&'a str> {
    if let Some(value) = env.get(canonical_key) {
        return Some(value.as_str());
    }
    let lower_key = canonical_key.to_ascii_lowercase();
    env.get(lower_key.as_str()).map(String::as_str)
}

pub fn has_proxy_url_env_vars(env: &HashMap<String, String>) -> bool {
    PROXY_URL_ENV_KEYS
        .iter()
        .any(|key| proxy_url_env_value(env, key).is_some_and(|value| !value.trim().is_empty()))
}

fn set_env_keys(env: &mut HashMap<String, String>, keys: &[&str], value: &str) {
    for key in keys {
        env.insert((*key).to_string(), value.to_string());
    }
}

#[cfg(target_os = "macos")]
fn codex_proxy_git_ssh_command(socks_addr: SocketAddr) -> String {
    format!("{CODEX_PROXY_GIT_SSH_COMMAND_PREFIX}{socks_addr}{CODEX_PROXY_GIT_SSH_COMMAND_SUFFIX}")
}

#[cfg(target_os = "macos")]
fn is_codex_proxy_git_ssh_command(command: &str) -> bool {
    command.starts_with(CODEX_PROXY_GIT_SSH_COMMAND_PREFIX)
        && command.ends_with(CODEX_PROXY_GIT_SSH_COMMAND_SUFFIX)
}

fn apply_proxy_env_overrides(
    env: &mut HashMap<String, String>,
    http_addr: SocketAddr,
    socks_addr: SocketAddr,
    socks_enabled: bool,
    allow_local_binding: bool,
    mitm_ca_trust_bundle: Option<&crate::certs::ManagedMitmCaTrustBundle>,
) {
    let http_proxy_url = format!("http://{http_addr}");
    let socks_proxy_url = format!("socks5h://{socks_addr}");
    env.insert(PROXY_ACTIVE_ENV_KEY.to_string(), "1".to_string());
    env.insert(
        ALLOW_LOCAL_BINDING_ENV_KEY.to_string(),
        if allow_local_binding {
            "1".to_string()
        } else {
            "0".to_string()
        },
    );

    // HTTP-based clients are best served by explicit HTTP proxy URLs.
    set_env_keys(
        env,
        &[
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "http_proxy",
            "https_proxy",
            "YARN_HTTP_PROXY",
            "YARN_HTTPS_PROXY",
            "npm_config_http_proxy",
            "npm_config_https_proxy",
            "npm_config_proxy",
            "NPM_CONFIG_HTTP_PROXY",
            "NPM_CONFIG_HTTPS_PROXY",
            "NPM_CONFIG_PROXY",
            "BUNDLE_HTTP_PROXY",
            "BUNDLE_HTTPS_PROXY",
            "PIP_PROXY",
            "DOCKER_HTTP_PROXY",
            "DOCKER_HTTPS_PROXY",
        ],
        &http_proxy_url,
    );
    // Some websocket clients look for dedicated WS/WSS proxy environment variables instead of
    // HTTP(S)_PROXY. Keep them aligned with the managed HTTP proxy endpoint.
    set_env_keys(env, WEBSOCKET_PROXY_ENV_KEYS, &http_proxy_url);

    // Keep local targets direct only when local binding is enabled. Otherwise route them through
    // the proxy so explicit literal allowlists and local-network restrictions can be enforced.
    let no_proxy = if allow_local_binding {
        DEFAULT_NO_PROXY_VALUE
    } else {
        ""
    };
    set_env_keys(env, NO_PROXY_ENV_KEYS, no_proxy);

    env.insert(
        ELECTRON_GET_USE_PROXY_ENV_KEY.to_string(),
        "true".to_string(),
    );
    // Node.js built-in HTTP clients only honor proxy environment variables when this is enabled.
    env.insert(NODE_USE_ENV_PROXY_ENV_KEY.to_string(), "1".to_string());

    // Keep HTTP_PROXY/HTTPS_PROXY as HTTP endpoints. A lot of clients break if
    // those vars contain SOCKS URLs. We only switch ALL_PROXY here.
    //
    if socks_enabled {
        set_env_keys(env, ALL_PROXY_ENV_KEYS, &socks_proxy_url);
        set_env_keys(env, FTP_PROXY_ENV_KEYS, &socks_proxy_url);
    } else {
        set_env_keys(env, ALL_PROXY_ENV_KEYS, &http_proxy_url);
        set_env_keys(env, FTP_PROXY_ENV_KEYS, &http_proxy_url);
    }

    #[cfg(target_os = "macos")]
    if socks_enabled {
        // Preserve existing SSH wrappers (for example: Secretive/Teleport setups)
        // but refresh a previously injected Codex fallback so it cannot point
        // at a stale proxy port after the proxy is restarted.
        match env.get(GIT_SSH_COMMAND_ENV_KEY) {
            Some(command) if !is_codex_proxy_git_ssh_command(command) => {}
            _ => {
                env.insert(
                    GIT_SSH_COMMAND_ENV_KEY.to_string(),
                    codex_proxy_git_ssh_command(socks_addr),
                );
            }
        }
    }

    if let Some(mitm_ca_trust_bundle) = mitm_ca_trust_bundle {
        let managed_path = mitm_ca_trust_bundle.path.to_string_lossy().into_owned();
        for key in crate::certs::CUSTOM_CA_ENV_KEYS {
            if env
                .get(key)
                .filter(|value| !value.is_empty())
                .is_some_and(|value| {
                    value != &managed_path
                        && mitm_ca_trust_bundle.startup_env_values.get(key) != Some(value)
                })
            {
                // TODO(winston): Materialize policy-checked per-child bundles for readable
                // startup and command-scoped CA overrides. For now startup overrides are
                // replaced with the default bundle and later command-scoped overrides are
                // preserved, either of which can make intercepted TLS fail.
                continue;
            }
            env.insert(key.to_string(), managed_path.clone());
        }
        for key in crate::certs::CHILD_ONLY_CA_ENV_KEYS {
            if crate::credential_broker::env_value(env, key).is_none() {
                env.insert(key.to_string(), managed_path.clone());
            }
        }
    }
}

impl NetworkProxy {
    pub fn builder() -> NetworkProxyBuilder {
        NetworkProxyBuilder::default()
    }

    /// Starts a Codex-managed proxy from resolved policy. Keep the handle for as long as
    /// clients need the proxy. A disabled policy returns the proxy and an inactive handle.
    pub async fn start_managed(
        launch: ManagedProxyLaunch,
        routing: ManagedProxyRouting,
        policy_decider: Option<Arc<dyn NetworkPolicyDecider>>,
        blocked_request_observer: Option<Arc<dyn BlockedRequestObserver>>,
    ) -> Result<(Self, NetworkProxyHandle)> {
        // Startup errors can cross the executor RPC boundary. Keep the stage and immediate cause.
        let proxy = NetworkProxyBuilder {
            state: Some(Arc::new(launch.state)),
            platform_roots: launch.platform_roots,
            managed_by_codex: true,
            managed_proxy_routing: routing,
            policy_decider,
            blocked_request_observer,
            ..Default::default()
        }
        .build()
        .await
        .map_err(|err| anyhow::anyhow!("failed to build network proxy: {err}"))?;
        let handle = proxy
            .run()
            .await
            .map_err(|err| anyhow::anyhow!("failed to run network proxy: {err}"))?;
        Ok((proxy, handle))
    }

    /// Returns the listener resources and routing settings owned by this process.
    /// Returns `None` on executor-only controllers.
    pub fn local_runtime(&self) -> Option<&LocalNetworkProxy> {
        self.local_runtime.as_deref()
    }

    fn require_local_runtime(&self) -> Result<&LocalNetworkProxy> {
        self.local_runtime()
            .context("network policy requires an executor-hosted proxy")
    }

    /// Returns the restricting SID that identifies this logical proxy route to the shared
    /// Windows ingress. Environment routes are available after their proxy settings are prepared.
    #[cfg(target_os = "windows")]
    pub fn network_proxy_restricting_sid(&self, environment_id: Option<&str>) -> Option<String> {
        let local = self.local_runtime()?;
        match environment_id {
            Some(environment_id) => local
                .environment_proxies
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(environment_id)
                .and_then(|proxy| proxy.runtime.network_proxy_restricting_sid()),
            None => local.windows_runtime.as_ref().and_then(|runtime| {
                runtime
                    .active_route
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_ref()
                    .map(|route| route.sid().to_string())
            }),
        }
    }

    pub async fn current_cfg(&self) -> Result<config::NetworkProxyConfig> {
        self.state.current_cfg().await
    }

    /// Selects cached credentials for the startup environment without changing listeners or policy.
    /// Restore any existing placeholders before binding, then prepare the environment for execution.
    pub async fn bind_credential_broker_environment(
        &self,
        credential_brokers: &crate::RemoteCredentialBrokerCache,
        environment: &HashMap<String, String>,
    ) -> Result<()> {
        self.state
            .bind_credential_broker_environment(credential_brokers, environment)
            .await
    }

    /// Revision of credential configuration, excluding ordinary network policy changes.
    pub fn credential_broker_config_revision(&self) -> u64 {
        self.state.credential_broker_config_revision()
    }

    /// Captures the static inputs needed to launch a matching executor-local proxy.
    /// Credential masking requires an explicit caller opt-in and a capable executor.
    pub async fn remote_launch_config(
        &self,
        local_binding_policy: crate::LocalBindingPolicy,
        credential_masking: RemoteCredentialMasking,
    ) -> Result<crate::RemoteNetworkProxyLaunchConfig> {
        let (mut config, brokerage_created_default_allowlist, _) =
            self.state.current_cfg_with_brokerage_provenance().await?;
        let credential_masking = config.enabled
            && config.credential_broker
            && match credential_masking {
                RemoteCredentialMasking::Disabled => false,
                RemoteCredentialMasking::BuiltInOnly => config.credential_providers.is_empty(),
                RemoteCredentialMasking::WithConfiguredProviders => true,
            };
        anyhow::ensure!(
            !credential_masking
                || (!config.dangerously_allow_plaintext_credential_injection
                    && config.mitm_hooks.is_empty()
                    && config.mitm_ca.is_none()),
            "executor credential masking does not support plaintext injection, MITM hooks, or external CAs"
        );
        // Legacy controller-only brokerage must not enable a remote proxy by itself.
        let mut broker_only_config = config::NetworkProxyConfig {
            enabled: config.enabled,
            allow_local_binding: config.allow_local_binding.filter(|binding| !binding),
            credential_providers: config.credential_providers.clone(),
            credential_broker_openai_host: config.credential_broker_openai_host.clone(),
            credential_broker_context: config.credential_broker_context.clone(),
            dangerously_allow_plaintext_credential_injection: config
                .dangerously_allow_plaintext_credential_injection,
            ..config::NetworkProxyConfig::default()
        };
        broker_only_config.set_credential_broker_enabled(/*enabled*/ true);
        broker_only_config.set_allowed_domains(vec!["*".to_string()]);
        // Omission and explicit false have the same effective broker-only permissions.
        if !config.dangerously_allow_all_unix_sockets.unwrap_or(false) {
            broker_only_config.dangerously_allow_all_unix_sockets =
                config.dangerously_allow_all_unix_sockets;
        }
        if config
            .unix_sockets
            .as_ref()
            .is_some_and(|sockets| sockets.entries.is_empty())
        {
            broker_only_config
                .unix_sockets
                .clone_from(&config.unix_sockets);
        }
        let broker_only = brokerage_created_default_allowlist && config == broker_only_config;

        let environment_policy = self
            .execution_scope
            .as_ref()
            .and_then(|scope| scope.environment_policy.as_ref());
        if config.credential_broker {
            config.enabled &= !broker_only || credential_masking;
            config.credential_broker = false;
            config.dangerously_allow_plaintext_credential_injection = false;
            if config.mitm && config.mitm_hooks.is_empty() && config.mitm_ca.is_none() {
                config.mitm = false;
            }
        }
        if let Some(policy) = environment_policy {
            crate::apply_environment_policy(policy, &mut config);
        }
        config.allow_local_binding = Some(local_binding_policy.resolve(&config));
        anyhow::ensure!(
            environment_policy.is_none() || config.enabled,
            "environment network policy requires an enabled executor proxy"
        );
        anyhow::ensure!(
            !config.enabled
                || local_binding_policy != crate::LocalBindingPolicy::RequireTrue
                || config.allow_local_binding(),
            "MXC cannot enforce allow_local_binding=false: native host-loopback access is bidirectional; use true or a different sandbox backend"
        );
        let mut proxy = crate::RemoteNetworkProxyConfig::from_effective_config(&config)?;
        if credential_masking {
            proxy.enable_credential_masking(config.credential_providers);
        }
        tracing::debug!(network_config = ?proxy, "resolved remote execution network configuration");
        let (environment_id, execution_id) = self
            .execution_scope
            .as_ref()
            .map(|scope| {
                (
                    Some(scope.environment_id.clone()),
                    Some(scope.execution_id.clone()),
                )
            })
            .unwrap_or_default();
        Ok(crate::RemoteNetworkProxyLaunchConfig {
            proxy,
            audit_metadata: self.state.audit_metadata().clone(),
            environment_id,
            execution_id,
            policy_decision_timeout_ms: None,
        })
    }

    /// Returns the policy decider with executor local-binding policy and trusted attribution.
    pub fn remote_policy_decider(
        &self,
        allow_local_binding: bool,
    ) -> Option<Arc<dyn NetworkPolicyDecider>> {
        let scope = self.execution_scope.as_ref()?;
        self.state.for_execution_token(&scope.attribution_token)?;
        let decider = Arc::clone(self.policy_decider.as_ref()?);
        let state = Arc::clone(&self.state);
        let environment_id = scope.environment_id.clone();
        let execution_id = scope.execution_id.clone();
        let environment_policy_applies = scope.environment_policy.is_some();
        let execution_lifetime = scope.lifetime_tx.subscribe();
        Some(Arc::new(move |mut request: crate::NetworkPolicyRequest| {
            let decider = Arc::clone(&decider);
            let state = Arc::clone(&state);
            let mut execution_lifetime = execution_lifetime.clone();
            request.environment_id = Some(environment_id.clone());
            request.execution_id = Some(execution_id.clone());
            async move {
                tokio::select! {
                    biased;
                    _ = execution_lifetime.changed() => {
                        crate::NetworkDecision::deny(crate::reasons::REASON_NOT_ALLOWED)
                    }
                    decision = async {
                        let host_decision = state.host_blocked_with_local_binding(
                            &request.host, request.port, Some(allow_local_binding),
                            HostAuthorization::RequireAllowlist,
                        ).await;
                        let host_decision = match host_decision {
                            // Controller approval alone cannot bypass attachment policy.
                            Ok(HostBlockDecision::Allowed) if !environment_policy_applies => {
                                Ok(HostBlockDecision::Allowed)
                            }
                            Ok(HostBlockDecision::Allowed)
                            | Ok(HostBlockDecision::Blocked(HostBlockReason::NotAllowed)) => {
                                let decision = decider.decide(request.clone()).await;
                                if !matches!(decision, NetworkDecision::Allow) {
                                    return decision;
                                }
                                state.host_blocked_with_local_binding(
                                    &request.host, request.port, Some(allow_local_binding),
                                    HostAuthorization::Approved,
                                ).await
                            }
                            Ok(HostBlockDecision::Blocked(reason)) => Ok(HostBlockDecision::Blocked(reason)),
                            Err(err) => Err(err),
                        };
                        match host_decision {
                            Ok(HostBlockDecision::Allowed) => NetworkDecision::Allow,
                            Ok(HostBlockDecision::Blocked(reason)) => {
                                NetworkDecision::deny_with_source(
                                    reason.as_str(),
                                    NetworkDecisionSource::BaselinePolicy,
                                )
                            }
                            Err(err) => {
                                warn!("failed to evaluate controller network policy: {err}");
                                NetworkDecision::deny_with_source(
                                    crate::reasons::REASON_NOT_ALLOWED,
                                    NetworkDecisionSource::BaselinePolicy,
                                )
                            }
                        }
                    } => decision,
                }
            }
        }))
    }

    pub async fn add_allowed_domain(&self, host: &str) -> Result<()> {
        self.state.add_allowed_domain(host).await
    }

    pub async fn add_denied_domain(&self, host: &str) -> Result<()> {
        self.state.add_denied_domain(host).await
    }

    fn prepare_for_client(
        &self,
        env: &mut HashMap<String, String>,
        client: EnvironmentProxyClient,
        environment_id: Option<&str>,
    ) -> Result<PreparedNetworkRoute> {
        let local = self.require_local_runtime()?;
        let addrs = match environment_id {
            Some(id) => self.environment_proxy_addrs(local, id, client)?,
            None => EnvironmentProxyAddrs {
                http_addr: local.http_addr,
                socks_addr: local.socks_addr,
            },
        };
        #[cfg(target_os = "windows")]
        let shared_socks_addr = (client == EnvironmentProxyClient::SandboxedProcess)
            .then(|| {
                local
                    .windows_runtime
                    .as_ref()
                    .and_then(|runtime| runtime.ingress.active_socks_addr())
            })
            .flatten();
        #[cfg(target_os = "windows")]
        let addrs = EnvironmentProxyAddrs {
            socks_addr: shared_socks_addr.unwrap_or(addrs.socks_addr),
            ..addrs
        };
        let runtime_settings = local.runtime_settings();
        if client == EnvironmentProxyClient::SandboxedProcess {
            self.state.mask_local_aws_credentials(
                env,
                runtime_settings
                    .mitm_ca_trust_bundle
                    .as_ref()
                    .map(|bundle| bundle.path.as_path()),
            );
        }
        // Enforce proxying for child processes. Proxy endpoint values are always rewritten;
        // managed MITM CA vars preserve child-scoped overrides after proxy startup.
        apply_proxy_env_overrides(
            env,
            addrs.http_addr,
            addrs.socks_addr,
            local.socks_enabled,
            runtime_settings.allow_local_binding,
            runtime_settings.mitm_ca_trust_bundle.as_ref(),
        );
        let credential_environment_id = environment_id.or(self.credential_environment_id());
        self.state
            .virtualize_child_credentials_for_environment(env, credential_environment_id);
        if let Some(execution_scope) = self.execution_scope.as_ref() {
            env.insert(
                PROXY_ATTRIBUTION_TOKEN_ENV_KEY.to_string(),
                execution_scope.attribution_token.clone(),
            );
        } else {
            env.remove(PROXY_ATTRIBUTION_TOKEN_ENV_KEY);
        }
        let expose_socks_port = local.socks_enabled;
        #[cfg(target_os = "windows")]
        let expose_socks_port = expose_socks_port || shared_socks_addr.is_some();
        let mut loopback_ports = [
            Some(addrs.http_addr),
            expose_socks_port.then_some(addrs.socks_addr),
        ]
        .into_iter()
        .flatten()
        .filter(|addr| addr.ip().is_loopback())
        .map(|addr| addr.port())
        .collect::<Vec<_>>();
        loopback_ports.sort_unstable();
        loopback_ports.dedup();
        #[cfg(target_os = "windows")]
        if client == EnvironmentProxyClient::SandboxedProcess && local.windows_runtime.is_some() {
            env.insert(
                WINDOWS_SANDBOX_PROXY_PORTS_ENV_KEY.to_string(),
                loopback_ports
                    .iter()
                    .map(u16::to_string)
                    .collect::<Vec<_>>()
                    .join(","),
            );
        } else {
            env.remove(WINDOWS_SANDBOX_PROXY_PORTS_ENV_KEY);
        }
        Ok(PreparedNetworkRoute {
            ca_bundle: runtime_settings
                .mitm_ca_trust_bundle
                .and_then(|bundle| {
                    AbsolutePathBuf::from_absolute_path(bundle.path)
                        .map_err(|err| warn!("managed MITM CA trust bundle path is invalid: {err}"))
                        .ok()
                })
                .map_or(CaBundleSource::None, CaBundleSource::Prepared),
            portable: ManagedNetworkSandboxContext {
                loopback_ports,
                transparent_tcp: runtime_settings.transparent_tcp,
                allow_local_binding: runtime_settings.allow_local_binding,
                allow_unix_sockets: runtime_settings.allow_unix_sockets.to_vec(),
                dangerously_allow_all_unix_sockets: runtime_settings
                    .dangerously_allow_all_unix_sockets,
            },
        })
    }

    pub fn apply_to_env(&self, env: &mut HashMap<String, String>) -> Result<()> {
        self.apply_to_env_for_optional_environment(env, /*environment_id*/ None)
    }

    /// Prepares a snapshot for redaction, retaining dummies even for destinations that bypass
    /// the proxy. Actual child execution must use `apply_to_env` instead.
    pub fn apply_to_env_for_snapshot(&self, env: &mut HashMap<String, String>) -> Result<()> {
        self.apply_to_env(env)?;
        self.state
            .virtualize_snapshot_credentials(env, self.credential_environment_id());
        Ok(())
    }

    /// Checks a captured alias against registered child values, including scope-specific dummies
    /// and credentials restored for direct destinations. This does not authorize new destinations.
    pub fn child_credential_alias_matches(
        &self,
        key: &str,
        value: &str,
        snapshot_value: &str,
        environment_id: Option<&str>,
    ) -> bool {
        let environment_id = environment_id.or_else(|| {
            self.execution_scope
                .as_ref()
                .map(|scope| scope.environment_id.as_str())
        });
        self.state
            .child_credential_alias_matches(key, value, snapshot_value, environment_id)
    }

    /// Restores known dummy credentials before a child intentionally leaves managed networking.
    pub fn restore_brokered_credentials(
        &self,
        env: &mut HashMap<String, String>,
        command: &mut [String],
    ) {
        self.state.restore_child_credentials(env, command);
    }

    /// Restores real credentials and removes brokerage markers for a child that cannot safely
    /// consume brokered credentials while remaining on the managed network.
    pub fn restore_and_disable_brokered_credentials(
        &self,
        env: &mut HashMap<String, String>,
        command: &mut [String],
    ) {
        self.state
            .restore_and_disable_child_credentials(env, command);
    }

    /// Replaces allowed credentials and removes credentials excluded from the environment.
    pub fn virtualize_brokered_text(
        &self,
        text: &mut String,
        env: &HashMap<String, String>,
    ) -> bool {
        self.state.virtualize_brokered_text(text, env)
    }

    /// Bind the controller check for remote output to this broker and its current revision.
    pub fn remote_output_policy(&self) -> crate::RemoteOutputPolicy {
        crate::RemoteOutputPolicy::new(self.state.credential_broker())
    }

    /// Check each captured pipe and replay its masked bytes in read order under one broker snapshot.
    /// An unscoped proxy requires an explicit environment. A bound proxy rejects a different one.
    pub fn mask_process_output<'a>(
        &self,
        chunks: impl IntoIterator<Item = crate::ProcessOutputChunk<'a>>,
        environment_id: Option<&str>,
        unmatched: crate::UnmatchedCredential,
    ) -> Option<String> {
        let scope = self.credential_environment_id();
        if let (Some(scope), Some(requested)) = (scope, environment_id)
            && scope != requested
        {
            return None;
        }
        self.state.credential_broker().mask_process_output(
            chunks,
            scope.or(environment_id)?,
            unmatched,
        )
    }

    /// Masks one plaintext field using existing environment-scoped broker provider registrations.
    /// An unscoped controller supplies the environment that owns the field. A scoped proxy
    /// uses its own environment and refuses a conflicting caller-supplied identity.
    /// A disabled broker passes text through for its own scope.
    /// `None` means the entire field must be withheld, including on ambiguity or exceeded limits.
    pub fn mask_context_text_for_environment<'a>(
        &self,
        text: &'a str,
        environment_id: Option<&str>,
    ) -> Option<std::borrow::Cow<'a, str>> {
        let scope = self.credential_environment_id();
        if let (Some(scope), Some(requested)) = (scope, environment_id)
            && scope != requested
        {
            return None;
        }
        self.state.mask_context_text(text, scope.or(environment_id))
    }

    /// Checks adjacent text blocks both separately and joined, preserving block boundaries.
    /// Withhold the entire run on `None`, including a scope conflict or an ambiguous match.
    pub fn redact_context_blocks_for_environment(
        &self,
        blocks: &[&str],
        environment_id: Option<&str>,
    ) -> Option<Vec<String>> {
        let scope = self.credential_environment_id();
        if let (Some(scope), Some(requested)) = (scope, environment_id)
            && scope != requested
        {
            return None;
        }
        self.state
            .redact_context_blocks(blocks, scope.or(environment_id))
    }

    /// Reuses existing in-scope aliases and redacts other matches. Returns `None` for unchanged text.
    /// Pass `None` for text that must be withheld regardless of its contents, such as partial output.
    pub fn context_text_replacement(
        &self,
        text: Option<&str>,
        environment_id: Option<&str>,
    ) -> Option<String> {
        let scope = self.credential_environment_id();
        let conflicting = scope
            .zip(environment_id)
            .is_some_and(|(scope, id)| scope != id);
        self.state
            .context_text_replacement(text.filter(|_| !conflicting), scope.or(environment_id))
    }

    fn credential_environment_id(&self) -> Option<&str> {
        self.execution_scope
            .as_ref()
            .map(|scope| scope.environment_id.as_str())
            .or(self.state.environment_id())
    }

    /// Applies the selected failure mode to recognized credentials left unmasked after preparation.
    pub fn handle_unmasked_credentials(
        &self,
        env: &mut HashMap<String, String>,
        mode: crate::CredentialMaskingFailureMode,
    ) -> anyhow::Result<()> {
        self.state.handle_unmasked_credentials(env, mode)
    }

    /// Returns trusted provider metadata and active bindings for a child environment.
    pub fn credential_broker_environment(
        &self,
        env: &HashMap<String, String>,
    ) -> crate::CredentialBrokerEnvironment {
        self.state.credential_broker_environment(env)
    }

    /// Returns provider context for the dummy credentials contained in trusted text.
    pub fn credential_broker_environment_for_text(
        &self,
        text: &str,
        env: &HashMap<String, String>,
    ) -> crate::CredentialBrokerEnvironment {
        self.state.credential_broker_environment_for_text(text, env)
    }

    /// Checks whether a registered provider source occurs in trusted captured text.
    pub fn credential_broker_source_matches_text(
        &self,
        source: &str,
        source_value: &str,
        text: &str,
    ) -> bool {
        self.state
            .credential_broker_source_matches_text(source, source_value, text)
    }

    /// Checks whether recognized credentials originate from permitted provider variables.
    pub fn credential_broker_sources_allowed(
        &self,
        value: &str,
        virtualized: &str,
        source_env: &HashMap<String, String>,
        is_allowed: impl Fn(&str) -> bool,
    ) -> bool {
        self.state
            .credential_broker_sources_allowed(value, virtualized, source_env, is_allowed)
    }

    /// Restores known dummy credentials in trusted text captured for fail-open execution.
    pub fn restore_brokered_text(&self, text: &mut String) -> bool {
        self.state.restore_brokered_text(text)
    }

    pub fn apply_to_env_for_environment(
        &self,
        env: &mut HashMap<String, String>,
        environment_id: &str,
    ) -> Result<()> {
        self.apply_to_env_for_optional_environment(env, Some(environment_id))
    }

    pub fn apply_to_env_for_optional_environment(
        &self,
        env: &mut HashMap<String, String>,
        environment_id: Option<&str>,
    ) -> Result<()> {
        self.prepare_for_client(
            env,
            EnvironmentProxyClient::SandboxedProcess,
            environment_id,
        )?;
        Ok(())
    }

    /// Applies the environment-specific proxy settings and returns the matching portable sandbox
    /// projection from the same runtime configuration snapshot.
    pub fn prepare_for_optional_environment(
        &self,
        mut env: HashMap<String, String>,
        environment_id: Option<&str>,
    ) -> Result<PreparedManagedNetwork> {
        let sandbox_context = self.prepare_for_client(
            &mut env,
            EnvironmentProxyClient::SandboxedProcess,
            environment_id,
        )?;
        Ok(PreparedManagedNetwork {
            env,
            sandbox_context,
        })
    }

    /// Prepares proxy settings for a remote executor whose connection reaches this process through
    /// the trusted proxy bridge rather than directly from a locally spawned sandbox process.
    pub fn prepare_for_remote_environment(
        &self,
        mut env: HashMap<String, String>,
        environment_id: &str,
    ) -> Result<PreparedManagedNetwork> {
        let sandbox_context = self.prepare_for_client(
            &mut env,
            EnvironmentProxyClient::TrustedBridge,
            Some(environment_id),
        )?;
        Ok(PreparedManagedNetwork {
            env,
            sandbox_context,
        })
    }

    fn environment_proxy_addrs(
        &self,
        local: &LocalNetworkProxy,
        environment_id: &str,
        #[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
        client: EnvironmentProxyClient,
    ) -> Result<EnvironmentProxyAddrs> {
        if let Some(execution_scope) = self.execution_scope.as_ref() {
            anyhow::ensure!(
                execution_scope.environment_id == environment_id,
                "execution-scoped network proxy belongs to environment `{}`, not `{environment_id}`",
                execution_scope.environment_id
            );
        }

        let mut proxies = local
            .environment_proxies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(proxy) = proxies.get(environment_id) {
            #[cfg(target_os = "windows")]
            let uses_shared_ingress = client == EnvironmentProxyClient::SandboxedProcess
                && local.windows_runtime.is_some();
            #[cfg(target_os = "windows")]
            anyhow::ensure!(
                matches!(
                    (&proxy.runtime, uses_shared_ingress),
                    (ProxyRuntime::SharedIngress { .. }, true)
                        | (ProxyRuntime::Listeners(_), false)
                ),
                "network proxy for environment `{environment_id}` was prepared for a different client type"
            );
            return Ok(proxy.addrs);
        }

        #[cfg(target_os = "windows")]
        if client == EnvironmentProxyClient::SandboxedProcess
            && let Some(windows_runtime) = local.windows_runtime.as_ref()
        {
            let active_route = windows_runtime
                .active_route
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            anyhow::ensure!(
                active_route.is_some(),
                "shared managed Windows proxy route is not running"
            );
            let environment_id = environment_id.to_string();
            let http = http_proxy::http_proxy_service(
                Arc::clone(&self.state),
                self.policy_decider.clone(),
                Some(environment_id.clone()),
            );
            let socks = local.socks_enabled.then(|| {
                socks5::socks5_proxy_service(
                    Arc::clone(&self.state),
                    self.policy_decider.clone(),
                    Some(environment_id.clone()),
                    local.socks5_udp_enabled,
                )
            });
            let route = Arc::new(windows_runtime.ingress.register_route(http, socks));
            let addrs = EnvironmentProxyAddrs {
                http_addr: local.http_addr,
                socks_addr: local.socks_addr,
            };
            proxies.insert(
                environment_id,
                EnvironmentProxy {
                    addrs,
                    runtime: ProxyRuntime::SharedIngress { route },
                },
            );
            return Ok(addrs);
        }

        tokio::runtime::Handle::try_current().with_context(|| {
            format!("failed to create network proxy for environment `{environment_id}`")
        })?;
        let listeners =
            reserve_loopback_ephemeral_listeners(local.socks_enabled).with_context(|| {
                format!("failed to reserve network proxy for environment `{environment_id}`")
            })?;
        let http_addr = listeners.http_addr().with_context(|| {
            format!("failed to read HTTP proxy address for environment `{environment_id}`")
        })?;
        let socks_addr = listeners.socks_addr(local.socks_addr).with_context(|| {
            format!("failed to read SOCKS proxy address for environment `{environment_id}`")
        })?;
        let addrs = EnvironmentProxyAddrs {
            http_addr,
            socks_addr,
        };
        let ReservedListenerSet {
            http_listener,
            socks_listener,
        } = listeners;

        let mut listeners = ProxyListeners::new();
        let environment_id = environment_id.to_string();
        let http_state = self.state.clone();
        let http_decider = self.policy_decider.clone();
        let http_environment_id = Some(environment_id.clone());
        listeners.spawn(move |guard| async move {
            http_proxy::run_http_proxy_with_std_listener(
                http_state,
                http_listener,
                http_decider,
                http_environment_id,
                guard,
            )
            .await
        });

        if local.socks_enabled
            && let Some(listener) = socks_listener
        {
            let socks_state = self.state.clone();
            let socks_decider = self.policy_decider.clone();
            let socks_environment_id = Some(environment_id.clone());
            let socks5_udp_enabled = local.socks5_udp_enabled;
            listeners.spawn(move |guard| async move {
                socks5::run_socks5_with_std_listener(
                    socks_state,
                    listener,
                    socks_decider,
                    socks_environment_id,
                    socks5_udp_enabled,
                    guard,
                )
                .await
            });
        }

        proxies.insert(
            environment_id,
            EnvironmentProxy {
                addrs,
                runtime: ProxyRuntime::Listeners(listeners),
            },
        );
        Ok(addrs)
    }

    /// Verifies that an in-place reload preserves the running proxy's listeners.
    pub fn validate_config_update(
        current_cfg: &config::NetworkProxyConfig,
        next: &config::NetworkProxyConfig,
    ) -> Result<()> {
        anyhow::ensure!(
            next.enabled == current_cfg.enabled,
            "cannot update network.enabled on a running proxy"
        );
        anyhow::ensure!(
            next.proxy_url == current_cfg.proxy_url,
            "cannot update network.proxy_url on a running proxy"
        );
        anyhow::ensure!(
            next.socks_url == current_cfg.socks_url,
            "cannot update network.socks_url on a running proxy"
        );
        anyhow::ensure!(
            next.enable_socks5 == current_cfg.enable_socks5,
            "cannot update network.enable_socks5 on a running proxy"
        );
        anyhow::ensure!(
            next.enable_socks5_udp == current_cfg.enable_socks5_udp,
            "cannot update network.enable_socks5_udp on a running proxy"
        );
        Ok(())
    }

    /// Recompile a session policy without changing the location of its listeners.
    pub async fn replace_policy(
        &self,
        config: config::NetworkProxyConfig,
        constraints: crate::NetworkProxyConstraints,
        executor_os: crate::Platform,
    ) -> Result<()> {
        if self.local_runtime().is_none() {
            let policy = crate::state::build_policy_state(config, constraints, executor_os)?;
            return self.state.replace_config_state(policy).await;
        }
        self.replace_config_state(ConfigState::new(config, constraints, executor_os)?)
            .await
    }

    pub async fn replace_config_state(&self, new_state: ConfigState) -> Result<()> {
        let local = self.require_local_runtime()?;
        let current_cfg = self.state.current_cfg().await?;
        Self::validate_config_update(&current_cfg, &new_state.config)?;
        let config = self
            .state
            .local_binding_policy
            .resolved_config(&new_state.config);
        let settings = NetworkProxyRuntimeSettings::from_config(&config, &PlatformRoots::new())?;
        self.state.replace_config_state(new_state).await?;
        let mut guard = local
            .runtime_settings
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = settings;
        Ok(())
    }

    pub async fn run(&self) -> Result<NetworkProxyHandle> {
        let local = self.require_local_runtime()?;
        anyhow::ensure!(
            self.execution_scope.is_none(),
            "execution-scoped network proxy is already running"
        );
        let current_cfg = self.state.current_cfg().await?;
        if !current_cfg.enabled {
            warn!("network.enabled is false; skipping proxy listeners");
            return Ok(NetworkProxyHandle::noop());
        }

        if !cfg!(target_os = "windows") && !unix_socket_permissions_supported() {
            warn!(
                "allowUnixSockets and dangerouslyAllowAllUnixSockets are macOS-only; requests will be rejected on this platform"
            );
        }

        #[cfg(target_os = "windows")]
        if let Some(windows_runtime) = local.windows_runtime.as_ref() {
            let mut active_route = windows_runtime
                .active_route
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            anyhow::ensure!(
                active_route.is_none(),
                "shared managed Windows proxy route is already running"
            );
            let route = Arc::new(windows_runtime.ingress.register_route(
                windows_runtime.http_service.clone(),
                windows_runtime.socks_service.clone(),
            ));
            *active_route = Some(Arc::clone(&route));
            drop(active_route);
            return Ok(NetworkProxyHandle::windows_shared(
                self.clone(),
                route,
                Arc::clone(&windows_runtime.active_route),
                Arc::clone(&local.environment_proxies),
            ));
        }

        let reserved_listeners = local.reserved_listeners.as_ref();
        // A supervisor can publish readiness as soon as run() returns. Register both
        // reserved sockets with the runtime before starting either task.
        let http_listener = reserved_listeners
            .and_then(|listeners| listeners.take_http())
            .map(TcpListener::try_from)
            .transpose()
            .context("convert reserved HTTP proxy listener")?;
        let socks_listener = reserved_listeners
            .and_then(|listeners| listeners.take_socks())
            .map(TcpListener::try_from)
            .transpose()
            .context("convert reserved SOCKS5 proxy listener")?;

        let mut listeners = ProxyListeners::new();
        let http_state = self.state.clone();
        let http_decider = self.policy_decider.clone();
        let http_addr = local.http_addr;
        listeners.spawn(move |guard| async move {
            match http_listener {
                Some(listener) => {
                    http_proxy::run_http_proxy_with_listener(
                        http_state,
                        listener,
                        http_decider,
                        /*environment_id*/ None,
                        guard,
                    )
                    .await
                }
                None => {
                    http_proxy::run_http_proxy(
                        http_state,
                        http_addr,
                        http_decider,
                        /*environment_id*/ None,
                        guard,
                    )
                    .await
                }
            }
        });

        if current_cfg.enable_socks5 {
            let socks_state = self.state.clone();
            let socks_decider = self.policy_decider.clone();
            let socks_addr = local.socks_addr;
            let enable_socks5_udp = current_cfg.enable_socks5_udp;
            listeners.spawn(move |guard| async move {
                match socks_listener {
                    Some(listener) => {
                        socks5::run_socks5_with_listener(
                            socks_state,
                            listener,
                            socks_decider,
                            /*environment_id*/ None,
                            enable_socks5_udp,
                            guard,
                        )
                        .await
                    }
                    None => {
                        socks5::run_socks5(
                            socks_state,
                            socks_addr,
                            socks_decider,
                            /*environment_id*/ None,
                            enable_socks5_udp,
                            guard,
                        )
                        .await
                    }
                }
            });
        }

        Ok(NetworkProxyHandle {
            runtime: Some(ProxyRuntime::Listeners(listeners)),
            proxy: Some(self.clone()),
            environment_proxies: Some(Arc::clone(&local.environment_proxies)),
            #[cfg(target_os = "windows")]
            windows_active_route: None,
        })
    }
}

pub struct NetworkProxyHandle {
    runtime: Option<ProxyRuntime>,
    proxy: Option<NetworkProxy>,
    environment_proxies: Option<Arc<Mutex<HashMap<String, EnvironmentProxy>>>>,
    #[cfg(target_os = "windows")]
    windows_active_route: Option<Arc<Mutex<Option<Arc<WindowsProxyRoute>>>>>,
}

impl NetworkProxyHandle {
    fn noop() -> Self {
        Self {
            runtime: None,
            proxy: None,
            environment_proxies: None,
            #[cfg(target_os = "windows")]
            windows_active_route: None,
        }
    }

    #[cfg(target_os = "windows")]
    fn windows_shared(
        proxy: NetworkProxy,
        route: Arc<WindowsProxyRoute>,
        active_route: Arc<Mutex<Option<Arc<WindowsProxyRoute>>>>,
        environment_proxies: Arc<Mutex<HashMap<String, EnvironmentProxy>>>,
    ) -> Self {
        Self {
            runtime: Some(ProxyRuntime::SharedIngress { route }),
            proxy: Some(proxy),
            environment_proxies: Some(environment_proxies),
            windows_active_route: Some(active_route),
        }
    }

    /// Returns the running proxy. Disabled proxy handles return `None`.
    pub fn proxy(&self) -> Option<&NetworkProxy> {
        self.proxy.as_ref()
    }

    pub async fn wait(mut self) -> Result<()> {
        let result = match self.runtime.as_mut() {
            Some(runtime) => runtime.wait().await,
            None => Ok(()),
        };
        self.shutdown().await?;
        result
    }

    pub async fn shutdown(mut self) -> Result<()> {
        for listeners in self.stop_runtimes() {
            listeners.shutdown().await;
        }
        Ok(())
    }

    fn stop_runtimes(&mut self) -> Vec<ProxyListeners> {
        #[cfg(target_os = "windows")]
        if let Some(active_route) = self.windows_active_route.take() {
            active_route
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
        }

        let environments = self
            .environment_proxies
            .take()
            .map(|proxies| {
                std::mem::take(
                    &mut *proxies
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                )
            })
            .unwrap_or_default();
        // Stop every runtime before awaiting any one of them. Cancellation of this
        // cleanup future must not leave later environments accepting connections.
        self.runtime
            .take()
            .into_iter()
            .chain(environments.into_values().map(|proxy| proxy.runtime))
            .filter_map(ProxyRuntime::stop)
            .collect()
    }
}

impl Drop for NetworkProxyHandle {
    fn drop(&mut self) {
        drop(self.stop_runtimes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::LocalBindingPolicy::DefaultFalse;
    use crate::LocalBindingPolicy::RequireTrue;
    use crate::config::NetworkProxyConfig;
    use crate::state::network_proxy_state_for_policy;
    use pretty_assertions::assert_eq;
    use std::net::IpAddr;
    use std::net::Ipv4Addr;
    use std::path::Path;

    #[cfg(target_os = "windows")]
    static WINDOWS_INGRESS_TEST_LOCK: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

    fn https_request(host: &str) -> crate::NetworkPolicyRequest {
        crate::NetworkPolicyRequest::new(crate::NetworkPolicyRequestArgs {
            protocol: crate::NetworkProtocol::HttpsConnect,
            host: host.to_string(),
            port: 443,
            environment_id: None,
            client_addr: None,
            method: None,
            command: None,
            exec_policy_hint: None,
        })
    }

    #[tokio::test]
    async fn wait_fails_fast_when_either_listener_fails() {
        for failing_listener in ["http", "socks"] {
            let http_fails = failing_listener == "http";
            let mut listeners = ProxyListeners::new();
            listeners.spawn(move |_guard| async move {
                if http_fails {
                    anyhow::bail!("http proxy listener failed");
                }
                std::future::pending::<Result<()>>().await
            });
            listeners.spawn(move |_guard| async move {
                if !http_fails {
                    anyhow::bail!("socks proxy listener failed");
                }
                std::future::pending::<Result<()>>().await
            });
            let handle = NetworkProxyHandle {
                runtime: Some(ProxyRuntime::Listeners(listeners)),
                proxy: None,
                environment_proxies: Some(Arc::new(Mutex::new(HashMap::new()))),
                #[cfg(target_os = "windows")]
                windows_active_route: None,
            };

            let error = tokio::time::timeout(std::time::Duration::from_secs(1), handle.wait())
                .await
                .expect("proxy wait should not hang when a listener fails")
                .unwrap_err();

            assert_eq!(
                error.to_string(),
                format!("{failing_listener} proxy listener failed")
            );
        }
    }

    #[tokio::test]
    async fn proxy_startup_ignores_macos_unix_socket_permissions_on_windows() -> Result<()> {
        let unix_sockets = crate::config::NetworkUnixSocketPermissions {
            entries: [
                (
                    "/tmp/allowed.sock".to_string(),
                    crate::config::NetworkUnixSocketPermission::Allow,
                ),
                (
                    "/tmp/denied.sock".to_string(),
                    crate::config::NetworkUnixSocketPermission::Deny,
                ),
            ]
            .into_iter()
            .collect(),
        };
        let config = NetworkProxyConfig {
            enabled: true,
            proxy_url: "http://0.0.0.0:3128".to_string(),
            socks_url: "http://0.0.0.0:8081".to_string(),
            dangerously_allow_non_loopback_proxy: true,
            dangerously_allow_all_unix_sockets: Some(true),
            unix_sockets: Some(unix_sockets.clone()),
            ..NetworkProxyConfig::default()
        };
        let state = Arc::new(network_proxy_state_for_policy(config.clone()));

        let (result, events) = crate::network_policy::test_support::capture_events(|| async {
            NetworkProxy::builder()
                .state(state)
                .build_standalone()
                .await
        })
        .await;
        let proxy = result?;
        let local = proxy.local_runtime().unwrap();
        let expected_bind_host = if cfg!(target_os = "windows") {
            "0.0.0.0"
        } else {
            "127.0.0.1"
        };

        assert_eq!(
            (local.http_addr, local.socks_addr),
            (
                format!("{expected_bind_host}:3128").parse::<SocketAddr>()?,
                format!("{expected_bind_host}:8081").parse::<SocketAddr>()?,
            )
        );
        let replacement = ConfigState::new(
            config.clone(),
            Default::default(),
            crate::Platform::native(),
        )?;
        proxy.replace_config_state(replacement).await?;
        let expected_unix_sockets = if cfg!(target_os = "windows") {
            Vec::new()
        } else {
            vec!["/tmp/allowed.sock".to_string()]
        };
        assert_eq!(
            local.allow_unix_sockets().as_ref(),
            expected_unix_sockets.as_slice()
        );
        assert_eq!(
            local.dangerously_allow_all_unix_sockets(),
            !cfg!(target_os = "windows")
        );
        assert_eq!(proxy.current_cfg().await?, config);

        let remote = proxy
            .remote_launch_config(DefaultFalse, RemoteCredentialMasking::Disabled)
            .await?;
        assert_eq!(
            (
                remote.proxy.unix_sockets,
                remote.proxy.dangerously_allow_all_unix_sockets,
            ),
            (Some(unix_sockets), true)
        );
        let emitted_unix_socket_warning = events.iter().any(|event| {
            event.field("message").is_some_and(|message| {
                message.contains("unix socket proxying is enabled")
                    || message.contains("allowUnixSockets")
            })
        });
        assert_eq!(emitted_unix_socket_warning, !cfg!(target_os = "windows"));

        Ok(())
    }

    #[tokio::test]
    async fn remote_policy_decider_rechecks_live_policy_and_restores_attribution() -> Result<()> {
        let captured = Arc::new(Mutex::new(None));
        let captured_request = Arc::clone(&captured);
        let mut config = NetworkProxyConfig {
            enabled: true,
            allow_local_binding: Some(true),
            ..NetworkProxyConfig::default()
        };
        config.set_allowed_domains(vec!["controller.example".to_string()]);
        let mut owner_config = NetworkProxyConfig::default();
        owner_config.set_allowed_domains(vec!["owner.example".to_string()]);
        let fallback_policy_decider: Arc<dyn NetworkPolicyDecider> =
            Arc::new(move |request: crate::NetworkPolicyRequest| {
                let captured = Arc::clone(&captured_request);
                async move {
                    *captured
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                        Some((request.host, request.environment_id, request.execution_id));
                    crate::NetworkDecision::Allow
                }
            });
        let proxy = NetworkProxy::builder()
            .state(Arc::new(network_proxy_state_for_policy(config)))
            .build_for_executor()?;
        let scoped = proxy.for_execution(
            "remote",
            "execution-1",
            "token-1".to_string(),
            Some(crate::environment_policy_from_config(
                &owner_config,
                /*managed_allowed_domains_only*/ false,
            )),
            Some(Arc::clone(&fallback_policy_decider)),
        )?;
        let decider = scoped
            .remote_policy_decider(/*allow_local_binding*/ true)
            .expect("execution-scoped proxy should expose its policy decider");
        let mut request = https_request("controller.example");
        request.environment_id = Some("forged-environment".to_string());
        request.execution_id = Some("forged-execution".to_string());

        assert_eq!(decider.decide(request).await, crate::NetworkDecision::Allow);
        assert_eq!(
            *captured
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            Some((
                "controller.example".to_string(),
                Some("remote".to_string()),
                Some("execution-1".to_string())
            ))
        );

        scoped.add_denied_domain("denied.example").await?;
        assert_eq!(
            decider.decide(https_request("denied.example")).await,
            crate::NetworkDecision::deny_with_source(
                crate::reasons::REASON_DENIED,
                crate::NetworkDecisionSource::BaselinePolicy,
            )
        );
        assert_eq!(
            *captured
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            Some((
                "controller.example".to_string(),
                Some("remote".to_string()),
                Some("execution-1".to_string())
            ))
        );

        owner_config.set_denied_domains(vec!["denied.example".to_string()]);
        assert_eq!(
            scoped
                .remote_launch_config(DefaultFalse, RemoteCredentialMasking::Disabled)
                .await?
                .proxy
                .domains,
            owner_config.domains
        );
        let strict_scoped = proxy.for_execution(
            "owner-environment",
            "execution-3",
            "token-3".to_string(),
            Some(crate::environment_policy_from_config(
                &owner_config,
                /*managed_allowed_domains_only*/ true,
            )),
            Some(fallback_policy_decider),
        )?;
        assert!(
            strict_scoped
                .remote_policy_decider(/*allow_local_binding*/ true)
                .is_none()
        );
        Ok(())
    }

    #[tokio::test]
    async fn remote_policy_decider_stops_with_execution_scope() -> Result<()> {
        let decision_started = Arc::new(tokio::sync::Notify::new());
        let decision_started_for_decider = Arc::clone(&decision_started);
        let config = NetworkProxyConfig {
            allow_local_binding: Some(true),
            ..NetworkProxyConfig::default()
        };
        let proxy = NetworkProxy::builder()
            .state(Arc::new(network_proxy_state_for_policy(config)))
            .policy_decider(move |_request: crate::NetworkPolicyRequest| {
                let decision_started = Arc::clone(&decision_started_for_decider);
                async move {
                    decision_started.notify_one();
                    std::future::pending::<crate::NetworkDecision>().await
                }
            })
            .build_for_executor()?;
        let scoped = proxy.for_execution(
            "remote",
            "execution-1",
            "token-1".to_string(),
            /*environment_policy*/ None,
            /*fallback_policy_decider*/ None,
        )?;
        let decider = scoped
            .remote_policy_decider(/*allow_local_binding*/ true)
            .expect("execution-scoped proxy should expose its policy decider");
        let request = https_request("pending.example");
        let decision = tokio::spawn(async move { decider.decide(request).await });

        decision_started.notified().await;
        drop(scoped);

        let decision = tokio::time::timeout(std::time::Duration::from_secs(1), decision).await??;
        assert_eq!(
            decision,
            crate::NetworkDecision::deny(crate::reasons::REASON_NOT_ALLOWED)
        );
        Ok(())
    }

    #[tokio::test]
    async fn managed_proxy_builder_uses_loopback_ports() {
        #[cfg(target_os = "windows")]
        let _permit = WINDOWS_INGRESS_TEST_LOCK.acquire().await.unwrap();
        let http_listener = StdTcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let http_addr = http_listener.local_addr().unwrap();
        let socks_listener = StdTcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let socks_addr = socks_listener.local_addr().unwrap();
        drop(http_listener);
        drop(socks_listener);

        let state = Arc::new(network_proxy_state_for_policy(NetworkProxyConfig {
            enabled: true,
            proxy_url: format!("http://{http_addr}"),
            socks_url: format!("http://{socks_addr}"),
            ..NetworkProxyConfig::default()
        }));
        let proxy = match NetworkProxy::builder().state(state).build().await {
            Ok(proxy) => proxy,
            Err(err) => {
                if err
                    .chain()
                    .any(|cause| cause.to_string().contains("Operation not permitted"))
                {
                    return;
                }
                panic!("failed to build managed proxy: {err:#}");
            }
        };

        let local = proxy.local_runtime().unwrap();
        assert!(local.http_addr.ip().is_loopback());
        assert!(local.socks_addr.ip().is_loopback());
        #[cfg(target_os = "windows")]
        {
            assert_eq!(local.http_addr, http_addr);
            assert_eq!(local.socks_addr, socks_addr);
            assert_eq!(proxy.network_proxy_restricting_sid(None), None);
            let (result, events) =
                crate::network_policy::test_support::capture_events(|| async { proxy.run().await })
                    .await;
            let handle = result.expect("start stable ingress route");
            assert!(!events.iter().any(|event| {
                event
                    .field("message")
                    .is_some_and(|message| message.contains("allowUnixSockets"))
            }));
            let second_state = Arc::new(network_proxy_state_for_policy(NetworkProxyConfig {
                enabled: true,
                proxy_url: format!("http://{http_addr}"),
                socks_url: format!("http://{socks_addr}"),
                ..NetworkProxyConfig::default()
            }));
            let second = NetworkProxy::builder()
                .state(second_state)
                .build()
                .await
                .expect("second proxy should share the stable ingress");
            let second_local = second.local_runtime().unwrap();
            let second_handle = second
                .run()
                .await
                .expect("start second stable ingress route");
            assert_eq!(second_local.http_addr, local.http_addr);
            assert_eq!(second_local.socks_addr, local.socks_addr);
            assert_ne!(
                second.network_proxy_restricting_sid(None),
                proxy.network_proxy_restricting_sid(None)
            );
            let differently_configured =
                Arc::new(network_proxy_state_for_policy(NetworkProxyConfig {
                    enabled: true,
                    proxy_url: "http://127.0.0.1:1".to_string(),
                    socks_url: "http://127.0.0.1:2".to_string(),
                    allow_local_binding: Some(true),
                    ..NetworkProxyConfig::default()
                }));
            let third = NetworkProxy::builder()
                .state(differently_configured)
                .build()
                .await
                .expect("different route config should share the stable ingress");
            let third_local = third.local_runtime().unwrap();
            let third_handle = third
                .run()
                .await
                .expect("start differently configured stable route");
            assert_eq!(third_local.http_addr, local.http_addr);
            assert_eq!(third_local.socks_addr, local.socks_addr);
            assert!(third_local.allow_local_binding());
            let replacement = ConfigState::new(
                NetworkProxyConfig {
                    enabled: true,
                    proxy_url: format!("http://{http_addr}"),
                    socks_url: format!("http://{socks_addr}"),
                    allow_local_binding: Some(true),
                    ..NetworkProxyConfig::default()
                },
                Default::default(),
                crate::Platform::native(),
            )
            .expect("replacement config state");
            proxy
                .replace_config_state(replacement)
                .await
                .expect("live route should accept a local-binding policy change");
            assert!(local.allow_local_binding());
            third_handle
                .shutdown()
                .await
                .expect("stop differently configured stable route");
            second_handle
                .shutdown()
                .await
                .expect("stop second stable ingress route");
            handle.shutdown().await.expect("stop stable ingress route");
            assert_eq!(proxy.network_proxy_restricting_sid(None), None);
        }
        #[cfg(not(target_os = "windows"))]
        {
            assert_ne!(local.http_addr.port(), 0);
            assert_ne!(local.socks_addr.port(), 0);
        }
    }

    #[tokio::test]
    async fn non_codex_managed_proxy_builder_uses_configured_ports() {
        let settings = NetworkProxyConfig {
            proxy_url: "http://127.0.0.1:43128".to_string(),
            socks_url: "http://127.0.0.1:48081".to_string(),
            ..NetworkProxyConfig::default()
        };
        let state = Arc::new(network_proxy_state_for_policy(settings));
        let proxy = NetworkProxy::builder()
            .state(state)
            .build_standalone()
            .await
            .unwrap();
        let local = proxy.local_runtime().unwrap();

        assert_eq!(
            local.http_addr,
            "127.0.0.1:43128".parse::<SocketAddr>().unwrap()
        );
        assert_eq!(
            local.socks_addr,
            "127.0.0.1:48081".parse::<SocketAddr>().unwrap()
        );
    }

    #[tokio::test]
    async fn prepare_for_optional_environment_preserves_effective_unix_socket_permissions()
    -> Result<()> {
        let mut config = NetworkProxyConfig {
            enabled: true,
            proxy_url: "http://127.0.0.1:43128".to_string(),
            socks_url: "http://127.0.0.1:48081".to_string(),
            allow_local_binding: Some(true),
            unix_sockets: Some(crate::config::NetworkUnixSocketPermissions {
                entries: [
                    (
                        "/tmp/allowed.sock".to_string(),
                        crate::config::NetworkUnixSocketPermission::Allow,
                    ),
                    (
                        "/tmp/denied.sock".to_string(),
                        crate::config::NetworkUnixSocketPermission::Deny,
                    ),
                ]
                .into_iter()
                .collect(),
            }),
            ..NetworkProxyConfig::default()
        };
        let proxy = NetworkProxy::builder()
            .state(Arc::new(network_proxy_state_for_policy(config.clone())))
            .build_standalone()
            .await?;

        for allow_all in [false, true] {
            config.dangerously_allow_all_unix_sockets = Some(allow_all);
            let replacement = ConfigState::new(
                config.clone(),
                Default::default(),
                crate::Platform::native(),
            )?;
            proxy.replace_config_state(replacement).await?;
            let prepared = proxy
                .prepare_for_optional_environment(HashMap::new(), /*environment_id*/ None)?;
            assert_eq!(
                prepared.sandbox_context.portable,
                ManagedNetworkSandboxContext {
                    transparent_tcp: false,
                    loopback_ports: vec![43128, 48081],
                    allow_local_binding: true,
                    allow_unix_sockets: if cfg!(target_os = "windows") {
                        Vec::new()
                    } else {
                        vec!["/tmp/allowed.sock".to_string()]
                    },
                    dangerously_allow_all_unix_sockets: !cfg!(target_os = "windows") && allow_all,
                }
            );
        }

        Ok(())
    }

    #[tokio::test]
    async fn prepare_for_environment_keeps_env_and_sandbox_ports_in_sync() -> Result<()> {
        #[cfg(target_os = "windows")]
        let _permit = WINDOWS_INGRESS_TEST_LOCK.acquire().await.unwrap();
        let state = Arc::new(network_proxy_state_for_policy(NetworkProxyConfig {
            enabled: true,
            ..NetworkProxyConfig::default()
        }));
        let proxy = NetworkProxy::builder().state(state).build().await?;
        let proxy_addr = proxy.local_runtime().unwrap().http_addr();
        let handle = proxy.run().await?;

        let base_env = HashMap::from([("PRESERVED".to_string(), "value".to_string())]);
        let local = proxy.prepare_for_optional_environment(base_env.clone(), Some("local"))?;
        let remote = proxy.prepare_for_remote_environment(HashMap::new(), "remote")?;

        assert_eq!(
            local.env.get("PRESERVED").map(String::as_str),
            Some("value")
        );
        #[cfg(target_os = "windows")]
        {
            assert_eq!(
                local.env.get("HTTP_PROXY"),
                Some(&format!("http://{proxy_addr}"))
            );
            assert_ne!(local.env.get("HTTP_PROXY"), remote.env.get("HTTP_PROXY"));
            assert!(proxy.network_proxy_restricting_sid(Some("local")).is_some());
            assert_eq!(proxy.network_proxy_restricting_sid(Some("remote")), None);
        }
        #[cfg(not(target_os = "windows"))]
        {
            assert_ne!(local.env.get("HTTP_PROXY"), remote.env.get("HTTP_PROXY"));
            assert_ne!(
                local.env.get("HTTP_PROXY"),
                Some(&format!("http://{proxy_addr}"))
            );
            assert_ne!(
                remote.env.get("HTTP_PROXY"),
                Some(&format!("http://{proxy_addr}"))
            );
        }
        for prepared in [&local, &remote] {
            let http_port = prepared
                .env
                .get("HTTP_PROXY")
                .and_then(|value| value.strip_prefix("http://"))
                .and_then(|value| value.parse::<SocketAddr>().ok())
                .map(|addr| addr.port())
                .expect("managed HTTP proxy address");
            let socks_port = prepared
                .env
                .get("ALL_PROXY")
                .and_then(|value| value.strip_prefix("socks5h://"))
                .and_then(|value| value.parse::<SocketAddr>().ok())
                .map(|addr| addr.port())
                .expect("managed SOCKS proxy address");
            let mut expected_ports = vec![http_port, socks_port];
            expected_ports.sort_unstable();
            expected_ports.dedup();
            assert_eq!(
                prepared.sandbox_context.portable,
                ManagedNetworkSandboxContext {
                    loopback_ports: expected_ports,
                    allow_local_binding: false,
                    ..ManagedNetworkSandboxContext::default()
                }
            );
        }
        let mut legacy_env = base_env;
        proxy.apply_to_env_for_environment(&mut legacy_env, "local")?;
        assert_eq!(legacy_env, local.env);

        handle.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn private_credential_context_prepares_spawn_ready_env() -> Result<()> {
        #[cfg(target_os = "windows")]
        let _permit = WINDOWS_INGRESS_TEST_LOCK.acquire().await.unwrap();
        let mut config = NetworkProxyConfig {
            enabled: true,
            ..NetworkProxyConfig::default()
        };
        config.set_credential_broker_enabled(/*enabled*/ true);
        let state = Arc::new(network_proxy_state_for_policy(config));
        let proxy = NetworkProxy::builder()
            .state(Arc::clone(&state))
            .build()
            .await?;
        let handle = proxy.run().await?;
        let real = "ghp-private-context-test";
        let scoped = proxy.for_execution(
            "snapshot-context",
            "text-test",
            "text-test-attribution".to_string(),
            /*environment_policy*/ None,
            /*fallback_policy_decider*/ None,
        )?;
        for previous in [None, Some(""), Some("visible.example")] {
            let mut env = HashMap::from([("GH_ENTERPRISE_TOKEN".to_string(), real.to_string())]);
            if let Some(previous) = previous {
                env.insert("GH_HOST".to_string(), previous.to_string());
            }
            let context = crate::CredentialBrokerContext::from(HashMap::from([(
                "GH_HOST".to_string(),
                "private.enterprise.example".to_string(),
            )]));
            let prepared =
                context.prepare_child_environment(&proxy, env, Some("snapshot-context"))?;
            assert_eq!(prepared.env.get("GH_HOST").map(String::as_str), previous);
            let dummy = &prepared.env["GH_ENTERPRISE_TOKEN"];
            assert_ne!(dummy, real);
            assert_eq!(
                scoped
                    .mask_context_text_for_environment(real, /*environment_id*/ None)
                    .as_deref(),
                Some(dummy.as_str())
            );
            assert_eq!(
                scoped.mask_context_text_for_environment(real, Some("sibling")),
                None
            );
            assert_eq!(
                proxy.mask_context_text_for_environment(dummy, Some("sibling")),
                None
            );
            assert_eq!(
                scoped.redact_context_blocks_for_environment(&[real, ""], Some("sibling")),
                None
            );
            for (host, expected) in [
                ("private.enterprise.example", real),
                ("visible.example", dummy.as_str()),
            ] {
                let mut headers = rama_http::HeaderMap::new();
                headers.insert(
                    rama_http::header::AUTHORIZATION,
                    format!("Bearer {dummy}").parse()?,
                );
                state
                    .for_environment_id(Some("snapshot-context"))
                    .inject_request_credentials(host, &mut headers);
                assert_eq!(
                    headers[rama_http::header::AUTHORIZATION],
                    format!("Bearer {expected}")
                );
            }
        }
        handle.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn remote_launch_config_carries_execution_scope() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let ca = crate::certs::ManagedMitmCa::for_test(dir.path())?;
        crate::certs::TEST_MITM_CA
            .scope(ca, check_remote_launch_config_execution_scope())
            .await
    }

    async fn check_remote_launch_config_execution_scope() -> Result<()> {
        #[cfg(target_os = "windows")]
        let _permit = WINDOWS_INGRESS_TEST_LOCK.acquire().await.unwrap();
        let mut config = NetworkProxyConfig {
            dangerously_allow_plaintext_credential_injection: true,
            dangerously_allow_all_unix_sockets: Some(false),
            allow_local_binding: Some(false),
            ..NetworkProxyConfig::default()
        };
        config.set_allow_unix_sockets(Vec::new());
        config.set_credential_broker_enabled(/*enabled*/ true);
        config.configure_credential_broker_environment(&HashMap::from([(
            "GH_HOST".to_string(),
            "local-github.example".to_string(),
        )]));
        let state = Arc::new(network_proxy_state_for_policy(config.clone()));
        let proxy = match NetworkProxy::builder().state(state).build().await {
            Ok(proxy) => proxy,
            Err(err) => {
                if err
                    .chain()
                    .any(|cause| cause.to_string().contains("Operation not permitted"))
                {
                    return Ok(());
                }
                return Err(err);
            }
        };

        let scoped = proxy.for_execution(
            "remote-env",
            "execution-1",
            "token-1".to_string(),
            /*environment_policy*/ None,
            /*fallback_policy_decider*/ None,
        )?;
        let launch = scoped
            .remote_launch_config(RequireTrue, RemoteCredentialMasking::Disabled)
            .await?;
        let prepared = scoped.prepare_for_optional_environment(
            HashMap::from([(
                PROXY_ATTRIBUTION_TOKEN_ENV_KEY.to_string(),
                "foreign-token".to_string(),
            )]),
            /*environment_id*/ None,
        )?;

        assert_eq!(launch.environment_id.as_deref(), Some("remote-env"));
        assert_eq!(launch.execution_id.as_deref(), Some("execution-1"));
        assert!(!launch.proxy.enabled);
        assert!(
            scoped
                .remote_launch_config(DefaultFalse, RemoteCredentialMasking::BuiltInOnly)
                .await
                .is_err()
        );

        config.credential_providers.insert(
            "vendor".to_string(),
            crate::CredentialProviderConfig {
                env: vec!["VENDOR_TOKEN".to_string()],
                patterns: vec!["vendor_[a-z]{8}".to_string()],
                url_prefixes: vec!["https://api.vendor.example".to_string()],
                auth: vec![crate::CredentialAuthMethod::Bearer],
                ..crate::CredentialProviderConfig::default()
            },
        );
        let custom_provider_proxy = NetworkProxy::builder()
            .state(Arc::new(network_proxy_state_for_policy(config.clone())))
            .build()
            .await?;
        assert_eq!(
            custom_provider_proxy
                .remote_launch_config(DefaultFalse, RemoteCredentialMasking::BuiltInOnly)
                .await?
                .proxy,
            launch.proxy
        );
        assert!(
            custom_provider_proxy
                .remote_launch_config(
                    DefaultFalse,
                    RemoteCredentialMasking::WithConfiguredProviders
                )
                .await
                .is_err()
        );
        config.dangerously_allow_plaintext_credential_injection = false;
        let custom_provider_proxy = NetworkProxy::builder()
            .state(Arc::new(network_proxy_state_for_policy(config.clone())))
            .build()
            .await?;
        assert_eq!(
            custom_provider_proxy
                .remote_launch_config(DefaultFalse, RemoteCredentialMasking::Disabled)
                .await?
                .proxy,
            launch.proxy
        );
        let custom_launch = custom_provider_proxy
            .remote_launch_config(
                DefaultFalse,
                RemoteCredentialMasking::WithConfiguredProviders,
            )
            .await?;
        assert!(custom_launch.proxy.credential_masking_enabled());
        assert_eq!(
            custom_launch
                .proxy
                .into_network_proxy_config()
                .credential_providers,
            config.credential_providers,
        );

        let mut owner_config = NetworkProxyConfig::default();
        owner_config.set_allowed_domains(vec!["owner.example".to_string()]);
        let owner_scoped = proxy.for_execution(
            "remote-env",
            "execution-2",
            "token-2".to_string(),
            Some(crate::environment_policy_from_config(
                &owner_config,
                /*managed_allowed_domains_only*/ false,
            )),
            /*fallback_policy_decider*/ None,
        )?;
        assert!(
            owner_scoped
                .remote_launch_config(DefaultFalse, RemoteCredentialMasking::Disabled)
                .await
                .is_err()
        );
        for (enabled, mode, allowed_domain, proxy_url) in [
            (false, config::NetworkMode::Full, Some("*"), None),
            (false, config::NetworkMode::Full, Some("example.com"), None),
            (
                false,
                config::NetworkMode::Full,
                None,
                Some("http://127.0.0.1:8123"),
            ),
            (true, config::NetworkMode::Full, None, None),
            (true, config::NetworkMode::Limited, None, None),
        ] {
            let mut config = NetworkProxyConfig {
                enabled,
                mode,
                ..NetworkProxyConfig::default()
            };
            if let Some(domain) = allowed_domain {
                config.set_allowed_domains(vec![domain.to_string()]);
            }
            if let Some(proxy_url) = proxy_url {
                config.proxy_url = proxy_url.to_string();
            }
            config.set_credential_broker_enabled(/*enabled*/ true);
            let proxy = NetworkProxy::builder()
                .state(Arc::new(network_proxy_state_for_policy(config)))
                .build()
                .await?;
            for (credential_masking, expected_masking) in [
                (RemoteCredentialMasking::Disabled, false),
                (RemoteCredentialMasking::BuiltInOnly, true),
            ] {
                let launch = proxy
                    .remote_launch_config(DefaultFalse, credential_masking)
                    .await?;
                assert!(launch.proxy.enabled);
                assert_eq!(launch.proxy.mode, mode);
                assert_eq!(launch.proxy.credential_masking_enabled(), expected_masking);
            }
        }
        assert_eq!(
            prepared
                .env
                .get(PROXY_ATTRIBUTION_TOKEN_ENV_KEY)
                .map(String::as_str),
            Some("token-1")
        );
        Ok(())
    }

    #[tokio::test]
    async fn managed_proxy_builder_lazily_upgrades_disabled_socks() {
        #[cfg(target_os = "windows")]
        let _permit = WINDOWS_INGRESS_TEST_LOCK.acquire().await.unwrap();
        let http_listener = StdTcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let http_addr = http_listener.local_addr().unwrap();
        drop(http_listener);
        let occupied_socks = StdTcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let socks_addr = occupied_socks.local_addr().unwrap();
        let settings = NetworkProxyConfig {
            enabled: true,
            enable_socks5: false,
            proxy_url: format!("http://{http_addr}"),
            socks_url: format!("http://{socks_addr}"),
            ..NetworkProxyConfig::default()
        };
        let state = Arc::new(network_proxy_state_for_policy(settings));
        let proxy = match NetworkProxy::builder().state(state).build().await {
            Ok(proxy) => proxy,
            Err(err) => {
                if err
                    .chain()
                    .any(|cause| cause.to_string().contains("Operation not permitted"))
                {
                    return;
                }
                panic!("failed to build managed proxy: {err:#}");
            }
        };

        let local = proxy.local_runtime().unwrap();
        assert!(local.http_addr.ip().is_loopback());
        assert_ne!(local.http_addr.port(), 0);
        assert_eq!(local.socks_addr, socks_addr);
        #[cfg(target_os = "windows")]
        {
            assert_eq!(local.http_addr, http_addr);
            assert!(local.reserved_listeners.is_none());
            assert!(local.windows_runtime.is_some());
            assert_eq!(proxy.network_proxy_restricting_sid(None), None);
            let handle = proxy.run().await.expect("start HTTP-only stable route");
            assert!(proxy.network_proxy_restricting_sid(None).is_some());
            let prepared_before_upgrade = proxy
                .prepare_for_optional_environment(
                    HashMap::from([(
                        WINDOWS_SANDBOX_PROXY_PORTS_ENV_KEY.to_string(),
                        "1,2".to_string(),
                    )]),
                    None,
                )
                .expect("prepare stable Windows proxy");
            assert_eq!(
                prepared_before_upgrade
                    .sandbox_context
                    .portable
                    .loopback_ports,
                vec![local.http_addr.port()]
            );
            assert_eq!(
                prepared_before_upgrade
                    .env
                    .get(WINDOWS_SANDBOX_PROXY_PORTS_ENV_KEY),
                Some(&local.http_addr.port().to_string())
            );
            assert_eq!(
                prepared_before_upgrade.env.get("ALL_PROXY"),
                Some(&format!("http://{}", local.http_addr))
            );
            let environment_id = "cached-before-socks-upgrade";
            let environment_before_upgrade = proxy
                .prepare_for_optional_environment(HashMap::new(), Some(environment_id))
                .expect("prepare cached HTTP-only environment");
            assert_eq!(
                environment_before_upgrade
                    .sandbox_context
                    .portable
                    .loopback_ports,
                vec![local.http_addr.port()]
            );

            let requested_socks =
                StdTcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
            let requested_socks_addr = requested_socks.local_addr().unwrap();
            assert_ne!(requested_socks_addr, socks_addr);
            let socks_state = Arc::new(network_proxy_state_for_policy(NetworkProxyConfig {
                enabled: true,
                enable_socks5: true,
                proxy_url: format!("http://{http_addr}"),
                socks_url: format!("socks5://{requested_socks_addr}"),
                ..NetworkProxyConfig::default()
            }));
            let socks_proxy = NetworkProxy::builder()
                .state(socks_state)
                .build()
                .await
                .expect("upgrade stable ingress to SOCKS5");
            let socks_proxy_local = socks_proxy.local_runtime().unwrap();
            let actual_socks_addr = socks_proxy_local.socks_addr();
            assert_eq!(socks_proxy_local.http_addr(), local.http_addr());
            assert!(actual_socks_addr.ip().is_loopback());
            assert_ne!(actual_socks_addr, requested_socks_addr);
            assert!(WINDOWS_MANAGED_SOCKS_PROXY_PORTS.contains(&actual_socks_addr.port()));
            assert_eq!(local.socks_addr(), actual_socks_addr);
            let socks_handle = socks_proxy
                .run()
                .await
                .expect("start SOCKS-enabled stable route");

            let mut expected_ports = vec![local.http_addr.port(), actual_socks_addr.port()];
            expected_ports.sort_unstable();
            let prepared_after_upgrade = proxy
                .prepare_for_optional_environment(HashMap::new(), None)
                .expect("re-prepare HTTP-only route after SOCKS5 upgrade");
            let environment_after_upgrade = proxy
                .prepare_for_optional_environment(HashMap::new(), Some(environment_id))
                .expect("re-prepare cached environment after SOCKS5 upgrade");
            for prepared in [&prepared_after_upgrade, &environment_after_upgrade] {
                assert_eq!(
                    prepared.sandbox_context.portable.loopback_ports,
                    expected_ports
                );
                assert_eq!(
                    prepared.env.get(WINDOWS_SANDBOX_PROXY_PORTS_ENV_KEY),
                    Some(
                        &expected_ports
                            .iter()
                            .map(u16::to_string)
                            .collect::<Vec<_>>()
                            .join(",")
                    )
                );
                assert_eq!(
                    prepared.env.get("ALL_PROXY"),
                    Some(&format!("http://{}", local.http_addr))
                );
            }
            let socks_prepared = socks_proxy
                .prepare_for_optional_environment(HashMap::new(), None)
                .expect("prepare SOCKS-enabled route");
            assert_eq!(
                socks_prepared.sandbox_context.portable.loopback_ports,
                expected_ports
            );
            assert_eq!(
                socks_prepared.env.get("ALL_PROXY"),
                Some(&format!("socks5h://{actual_socks_addr}"))
            );
            let remote = proxy
                .prepare_for_remote_environment(
                    HashMap::from([(
                        WINDOWS_SANDBOX_PROXY_PORTS_ENV_KEY.to_string(),
                        "1,2".to_string(),
                    )]),
                    "remote",
                )
                .expect("prepare HTTP-only trusted bridge proxy");
            assert_eq!(remote.sandbox_context.portable.loopback_ports.len(), 1);
            assert_eq!(remote.env.get(WINDOWS_SANDBOX_PROXY_PORTS_ENV_KEY), None);
            assert_eq!(proxy.network_proxy_restricting_sid(Some("remote")), None);
            socks_handle
                .shutdown()
                .await
                .expect("stop SOCKS-enabled stable route");
            handle
                .shutdown()
                .await
                .expect("stop HTTP-only stable route");
            assert_eq!(proxy.network_proxy_restricting_sid(None), None);
        }
        #[cfg(not(target_os = "windows"))]
        assert!(
            local
                .reserved_listeners
                .as_ref()
                .expect("managed builder should reserve listeners")
                .take_socks()
                .is_none()
        );
        drop(proxy);
        drop(occupied_socks);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_managed_loopback_addr_clamps_non_loopback_inputs() {
        assert_eq!(
            windows_managed_loopback_addr("0.0.0.0:3128".parse::<SocketAddr>().unwrap()),
            "127.0.0.1:3128".parse::<SocketAddr>().unwrap()
        );
        assert_eq!(
            windows_managed_loopback_addr("[::]:8081".parse::<SocketAddr>().unwrap()),
            "127.0.0.1:8081".parse::<SocketAddr>().unwrap()
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn reserve_windows_managed_listeners_falls_back_when_http_port_is_busy() {
        let occupied = StdTcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let busy_port = occupied.local_addr().unwrap().port();

        let reserved = reserve_windows_managed_listeners(
            SocketAddr::from(([127, 0, 0, 1], busy_port)),
            SocketAddr::from(([127, 0, 0, 1], 48081)),
            /*reserve_socks_listener*/ false,
        )
        .unwrap();

        assert!(reserved.socks_listener.is_none());
        assert!(
            reserved
                .http_listener
                .local_addr()
                .unwrap()
                .ip()
                .is_loopback()
        );
        let fallback_port = reserved.http_listener.local_addr().unwrap().port();
        assert_ne!(fallback_port, busy_port);
        assert!(WINDOWS_MANAGED_HTTP_PROXY_PORTS.contains(&fallback_port));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn reserve_windows_managed_listeners_preserves_http_when_socks_port_is_busy() {
        let http_listener = StdTcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let http_addr = http_listener.local_addr().unwrap();
        drop(http_listener);
        let occupied_socks = StdTcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();

        let reserved = reserve_windows_managed_listeners(
            http_addr,
            occupied_socks.local_addr().unwrap(),
            /*reserve_socks_listener*/ true,
        )
        .unwrap();

        assert_eq!(reserved.http_listener.local_addr().unwrap(), http_addr);
        assert!(
            WINDOWS_MANAGED_SOCKS_PROXY_PORTS.contains(
                &reserved
                    .socks_listener
                    .unwrap()
                    .local_addr()
                    .unwrap()
                    .port()
            )
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn reserve_windows_managed_listener_uses_ephemeral_port_when_preferred_ports_are_busy() {
        let occupied = StdTcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let occupied_addr = occupied.local_addr().unwrap();
        let occupied_port = occupied_addr.port();

        let listener =
            reserve_windows_managed_listener(occupied_addr, occupied_port..=occupied_port, "HTTP")
                .unwrap();

        let fallback_addr = listener.local_addr().unwrap();
        assert!(fallback_addr.ip().is_loopback());
        assert_ne!(fallback_addr.port(), occupied_port);
    }

    #[test]
    fn proxy_url_env_value_resolves_lowercase_aliases() {
        let mut env = HashMap::new();
        env.insert(
            "http_proxy".to_string(),
            "http://127.0.0.1:3128".to_string(),
        );

        assert_eq!(
            proxy_url_env_value(&env, "HTTP_PROXY"),
            Some("http://127.0.0.1:3128")
        );
    }

    #[test]
    fn has_proxy_url_env_vars_detects_lowercase_aliases() {
        let mut env = HashMap::new();
        env.insert(
            "all_proxy".to_string(),
            "socks5h://127.0.0.1:8081".to_string(),
        );

        assert_eq!(has_proxy_url_env_vars(&env), true);
    }

    #[test]
    fn has_proxy_url_env_vars_detects_websocket_proxy_keys() {
        let mut env = HashMap::new();
        env.insert("wss_proxy".to_string(), "http://127.0.0.1:3128".to_string());

        assert_eq!(has_proxy_url_env_vars(&env), true);
    }

    #[test]
    fn apply_proxy_env_overrides_sets_common_tool_vars() {
        let mut env = HashMap::new();
        apply_proxy_env_overrides(
            &mut env,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 3128),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8081),
            /*socks_enabled*/ true,
            /*allow_local_binding*/ false,
            /*mitm_ca_trust_bundle*/ None,
        );

        assert_eq!(
            env.get("HTTP_PROXY"),
            Some(&"http://127.0.0.1:3128".to_string())
        );
        assert_eq!(
            env.get("WS_PROXY"),
            Some(&"http://127.0.0.1:3128".to_string())
        );
        assert_eq!(
            env.get("WSS_PROXY"),
            Some(&"http://127.0.0.1:3128".to_string())
        );
        assert_eq!(
            env.get("npm_config_proxy"),
            Some(&"http://127.0.0.1:3128".to_string())
        );
        assert_eq!(
            env.get("ALL_PROXY"),
            Some(&"socks5h://127.0.0.1:8081".to_string())
        );
        assert_eq!(
            env.get("FTP_PROXY"),
            Some(&"socks5h://127.0.0.1:8081".to_string())
        );
        assert_eq!(env.get("NO_PROXY"), Some(&String::new()));
        assert_eq!(env.get(PROXY_ACTIVE_ENV_KEY), Some(&"1".to_string()));
        assert_eq!(env.get(ALLOW_LOCAL_BINDING_ENV_KEY), Some(&"0".to_string()));
        assert_eq!(
            env.get(ELECTRON_GET_USE_PROXY_ENV_KEY),
            Some(&"true".to_string())
        );
        assert_eq!(env.get(NODE_USE_ENV_PROXY_ENV_KEY), Some(&"1".to_string()));
        #[cfg(target_os = "macos")]
        assert_eq!(
            env.get(GIT_SSH_COMMAND_ENV_KEY),
            Some(
                &"CODEX_PROXY_GIT_SSH_COMMAND=1 ssh -o ProxyCommand='nc -X 5 -x 127.0.0.1:8081 %h %p'"
                    .to_string()
            )
        );
        #[cfg(not(target_os = "macos"))]
        assert_eq!(env.get(GIT_SSH_COMMAND_ENV_KEY), None);
    }

    #[test]
    fn apply_proxy_env_overrides_keeps_local_targets_direct_when_local_binding_enabled() {
        let mut env = HashMap::new();
        apply_proxy_env_overrides(
            &mut env,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 3128),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8081),
            /*socks_enabled*/ true,
            /*allow_local_binding*/ true,
            /*mitm_ca_trust_bundle*/ None,
        );

        assert_eq!(
            env.get("NO_PROXY"),
            Some(&DEFAULT_NO_PROXY_VALUE.to_string())
        );
    }

    #[test]
    fn apply_proxy_env_overrides_sets_only_expected_env_keys() {
        let mut env = HashMap::new();
        apply_proxy_env_overrides(
            &mut env,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 3128),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8081),
            /*socks_enabled*/ true,
            /*allow_local_binding*/ false,
            /*mitm_ca_trust_bundle*/ None,
        );

        for key in env.keys() {
            let is_managed_git_ssh_key =
                cfg!(target_os = "macos") && key == GIT_SSH_COMMAND_ENV_KEY;
            assert!(
                PROXY_ENV_KEYS.contains(&key.as_str()) || is_managed_git_ssh_key,
                "proxy env writer set unexpected key: {key}"
            );
        }
    }

    #[test]
    fn apply_proxy_env_overrides_sets_mitm_ca_trust_bundle_vars() {
        let mut env = HashMap::new();
        let mitm_ca_trust_bundle_path = Path::new("/tmp/codex-proxy/ca-bundle.pem");
        let mitm_ca_trust_bundle = crate::certs::ManagedMitmCaTrustBundle {
            path: mitm_ca_trust_bundle_path.to_path_buf(),
            startup_env_values: HashMap::new(),
        };
        apply_proxy_env_overrides(
            &mut env,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 3128),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8081),
            /*socks_enabled*/ true,
            /*allow_local_binding*/ false,
            Some(&mitm_ca_trust_bundle),
        );

        assert!(!env.contains_key("NIX_SSL_CERT_FILE"));
        for key in crate::certs::CUSTOM_CA_ENV_KEYS
            .into_iter()
            .chain(["DENO_CERT", "CLOUDSDK_CORE_CUSTOM_CA_CERTS_FILE"])
        {
            assert_eq!(
                env.get(key),
                Some(&mitm_ca_trust_bundle_path.display().to_string())
            );
        }
    }

    #[test]
    fn apply_proxy_env_overrides_preserves_command_scoped_mitm_ca_override() {
        let command_ca_bundle_path = "/tmp/command-ca.pem".to_string();
        let mut env = HashMap::from([
            (
                "REQUESTS_CA_BUNDLE".to_string(),
                command_ca_bundle_path.clone(),
            ),
            (
                "CLOUDSDK_CORE_CUSTOM_CA_CERTS_FILE".to_string(),
                command_ca_bundle_path.clone(),
            ),
            ("DENO_CERT".to_string(), String::new()),
            (
                "NIX_SSL_CERT_FILE".to_string(),
                command_ca_bundle_path.clone(),
            ),
        ]);
        let mitm_ca_trust_bundle_path = Path::new("/tmp/codex-proxy/ca-bundle.pem");
        let mitm_ca_trust_bundle = crate::certs::ManagedMitmCaTrustBundle {
            path: mitm_ca_trust_bundle_path.to_path_buf(),
            startup_env_values: HashMap::new(),
        };

        apply_proxy_env_overrides(
            &mut env,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 3128),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8081),
            /*socks_enabled*/ true,
            /*allow_local_binding*/ false,
            Some(&mitm_ca_trust_bundle),
        );

        for key in [
            "REQUESTS_CA_BUNDLE",
            "CLOUDSDK_CORE_CUSTOM_CA_CERTS_FILE",
            "NIX_SSL_CERT_FILE",
        ] {
            assert_eq!(env.get(key), Some(&command_ca_bundle_path));
        }
        assert_eq!(env.get("DENO_CERT").map(String::as_str), Some(""));
        assert_eq!(
            env.get("SSL_CERT_FILE"),
            Some(&mitm_ca_trust_bundle_path.display().to_string())
        );
    }

    #[test]
    fn apply_proxy_env_overrides_uses_http_for_all_proxy_without_socks() {
        let mut env = HashMap::new();
        apply_proxy_env_overrides(
            &mut env,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 3128),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8081),
            /*socks_enabled*/ false,
            /*allow_local_binding*/ true,
            /*mitm_ca_trust_bundle*/ None,
        );

        assert_eq!(
            env.get("ALL_PROXY"),
            Some(&"http://127.0.0.1:3128".to_string())
        );
        assert_eq!(env.get(ALLOW_LOCAL_BINDING_ENV_KEY), Some(&"1".to_string()));
    }

    #[test]
    fn apply_proxy_env_overrides_uses_plain_http_proxy_url() {
        let mut env = HashMap::new();
        apply_proxy_env_overrides(
            &mut env,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 3128),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8081),
            /*socks_enabled*/ true,
            /*allow_local_binding*/ false,
            /*mitm_ca_trust_bundle*/ None,
        );

        assert_eq!(
            env.get("HTTP_PROXY"),
            Some(&"http://127.0.0.1:3128".to_string())
        );
        assert_eq!(
            env.get("HTTPS_PROXY"),
            Some(&"http://127.0.0.1:3128".to_string())
        );
        assert_eq!(
            env.get("WS_PROXY"),
            Some(&"http://127.0.0.1:3128".to_string())
        );
        assert_eq!(
            env.get("WSS_PROXY"),
            Some(&"http://127.0.0.1:3128".to_string())
        );
        assert_eq!(
            env.get("ALL_PROXY"),
            Some(&"socks5h://127.0.0.1:8081".to_string())
        );
        #[cfg(target_os = "macos")]
        assert_eq!(
            env.get(GIT_SSH_COMMAND_ENV_KEY),
            Some(
                &"CODEX_PROXY_GIT_SSH_COMMAND=1 ssh -o ProxyCommand='nc -X 5 -x 127.0.0.1:8081 %h %p'"
                    .to_string()
            )
        );
        #[cfg(not(target_os = "macos"))]
        assert_eq!(env.get(GIT_SSH_COMMAND_ENV_KEY), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn apply_proxy_env_overrides_preserves_existing_git_ssh_command() {
        let mut env = HashMap::new();
        env.insert(
            GIT_SSH_COMMAND_ENV_KEY.to_string(),
            "ssh -o ProxyCommand='tsh proxy ssh --cluster=dev %r@%h:%p'".to_string(),
        );
        apply_proxy_env_overrides(
            &mut env,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 3128),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8081),
            /*socks_enabled*/ true,
            /*allow_local_binding*/ false,
            /*mitm_ca_trust_bundle*/ None,
        );

        assert_eq!(
            env.get(GIT_SSH_COMMAND_ENV_KEY),
            Some(&"ssh -o ProxyCommand='tsh proxy ssh --cluster=dev %r@%h:%p'".to_string())
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn apply_proxy_env_overrides_preserves_unmarked_git_ssh_command_with_proxy_shape() {
        let mut env = HashMap::new();
        env.insert(
            GIT_SSH_COMMAND_ENV_KEY.to_string(),
            "ssh -o ProxyCommand='nc -X 5 -x 127.0.0.1:8081 %h %p'".to_string(),
        );
        apply_proxy_env_overrides(
            &mut env,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 3128),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 48081),
            /*socks_enabled*/ true,
            /*allow_local_binding*/ false,
            /*mitm_ca_trust_bundle*/ None,
        );

        assert_eq!(
            env.get(GIT_SSH_COMMAND_ENV_KEY),
            Some(&"ssh -o ProxyCommand='nc -X 5 -x 127.0.0.1:8081 %h %p'".to_string())
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn apply_proxy_env_overrides_refreshes_previous_codex_proxy_git_ssh_command() {
        let mut env = HashMap::new();
        env.insert(
            GIT_SSH_COMMAND_ENV_KEY.to_string(),
            codex_proxy_git_ssh_command(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8081)),
        );

        apply_proxy_env_overrides(
            &mut env,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 43128),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 48081),
            /*socks_enabled*/ true,
            /*allow_local_binding*/ false,
            /*mitm_ca_trust_bundle*/ None,
        );

        assert_eq!(
            env.get(GIT_SSH_COMMAND_ENV_KEY),
            Some(&codex_proxy_git_ssh_command(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                48081,
            )))
        );
    }
}
