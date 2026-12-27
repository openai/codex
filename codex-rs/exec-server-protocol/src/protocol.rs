use std::collections::HashMap;
use std::sync::Arc;

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use codex_file_system::FileSystemSandboxContext;
pub use codex_file_system::WalkOptions;
pub use codex_file_system::WalkOutcome;
use codex_file_system::WireFileSystemSandboxContext;
use codex_install_context::InstallContext;
use codex_network_proxy::ManagedNetworkSandboxContext;
use codex_network_proxy::RemoteCredentialMasking;
use codex_network_proxy::RemoteNetworkProxyLaunchConfig;
use codex_protocol::ThreadId;
use codex_protocol::capabilities::SelectedCapabilityRoot;
use codex_protocol::config_types::ShellEnvironmentPolicyInherit;
use codex_shell_command::shell_detect::DetectedShell;
use codex_shell_command::shell_detect::ShellType;
use codex_utils_path_uri::PathUri;
use serde::Deserialize;
use serde::Serialize;

use crate::EnvironmentConfigReadParams;
use crate::EnvironmentConfigReadResponse;
use crate::JSONRPCErrorError;
use crate::ProcessId;

pub const INITIALIZE_METHOD: &str = "initialize";
pub const INITIALIZED_METHOD: &str = "initialized";
pub const EXEC_METHOD: &str = "process/start";
pub const EXEC_READ_METHOD: &str = "process/read";
pub const EXEC_WRITE_METHOD: &str = "process/write";
pub const EXEC_SIGNAL_METHOD: &str = "process/signal";
pub const EXEC_TERMINATE_METHOD: &str = "process/terminate";
pub const EXEC_OUTPUT_DELTA_METHOD: &str = "process/output";
pub const EXEC_EXITED_METHOD: &str = "process/exited";
pub const EXEC_CLOSED_METHOD: &str = "process/closed";
pub const PLUGIN_RECONCILE_METHOD: &str = "plugin/reconcile";

/// The RPC cannot override the account, service URL, or installation root.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginReconcileParams {}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginReconcileResponse {
    pub changed: bool,
    pub failed_remote_plugin_ids: Vec<String>,
}

pub const ENVIRONMENT_INFO_METHOD: &str = "environment/info";
pub const ENVIRONMENT_STATUS_METHOD: &str = "environment/status";
pub const FS_READ_FILE_METHOD: &str = "fs/readFile";
pub const FS_OPEN_METHOD: &str = "fs/open";
pub const FS_READ_BLOCK_METHOD: &str = "fs/readBlock";
pub const FS_WRITE_BLOCK_METHOD: &str = "fs/writeBlock";
pub const FS_CLOSE_METHOD: &str = "fs/close";
pub const FS_WRITE_FILE_METHOD: &str = "fs/writeFile";
pub const FS_CREATE_DIRECTORY_METHOD: &str = "fs/createDirectory";
pub const FS_GET_METADATA_METHOD: &str = "fs/getMetadata";
pub const FS_GET_METADATA_BATCH_METHOD: &str = "fs/getMetadataBatch";
pub const FS_WATCH_MISSING_METHOD: &str = "fs/watchMissing";
pub const FS_MISSING_CHANGED_METHOD: &str = "fs/missingChanged";
pub const FS_CANONICALIZE_METHOD: &str = "fs/canonicalize";
pub const FS_READ_DIRECTORY_METHOD: &str = "fs/readDirectory";
pub const FS_WALK_METHOD: &str = "fs/walk";
pub const FS_REMOVE_METHOD: &str = "fs/remove";
pub const FS_COPY_METHOD: &str = "fs/copy";
/// Discovers capability manifests below selected roots using executor-local filesystem access.
pub const CAPABILITY_ROOTS_DISCOVER_METHOD: &str = "capabilityRoots/discoverV1";
/// Ordered plugin manifest paths recognized beneath a plugin root.
pub const DISCOVERABLE_PLUGIN_MANIFEST_PATHS: &[&str] = &[
    ".codex-plugin/plugin.json",
    ".claude-plugin/plugin.json",
    ".cursor-plugin/plugin.json",
];
/// JSON-RPC request method for executor-side HTTP requests.
pub const HTTP_REQUEST_METHOD: &str = "http/request";
/// JSON-RPC notification method for streamed executor HTTP response bodies.
pub const HTTP_REQUEST_BODY_DELTA_METHOD: &str = "http/request/bodyDelta";
/// Maximum decoded response-body bytes carried by one streamed HTTP notification.
pub const MAX_HTTP_BODY_DELTA_BYTES: usize = 1024 * 1024;

/// Shared immutable bytes, encoded as a base64 string on the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ByteChunk(#[serde(with = "base64_bytes")] pub Arc<Vec<u8>>);

impl ByteChunk {
    pub fn into_inner(self) -> Vec<u8> {
        Arc::unwrap_or_clone(self.0)
    }
}

impl From<Vec<u8>> for ByteChunk {
    fn from(value: Vec<u8>) -> Self {
        Self(Arc::new(value))
    }
}

impl AsRef<[u8]> for ByteChunk {
    fn as_ref(&self) -> &[u8] {
        self.0.as_slice()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeParams {
    pub client_name: String,
    #[serde(default)]
    pub resume_session_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeResponse {
    pub session_id: String,
    /// This connection supports sandboxed, no-follow `fs/readFile` with
    /// `streamResponse`, config checks, binary data frames and RPC stream control.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub checked_binary_file_read: bool,
    /// Executor metadata at initialization, with the same shape as `environment/info`.
    // TODO: Make this required once all supported exec-server versions return environmentInfo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment_info: Option<EnvironmentInfo>,
}

/// Information about an execution/filesystem environment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentInfo {
    pub shell: ShellInfo,
    /// Executor release version for version-based compatibility decisions.
    /// `0.0.0` when unknown, including responses from legacy executors.
    #[serde(default = "unknown_executor_version")]
    pub executor_version: String,
    /// Opaque executor build identity for looking up behavioral verification.
    /// Derived from the compiled commit and target for standard builds;
    /// absent for legacy or unstamped builds. This is not an artifact checksum
    /// or a security attestation, and evidence must not be shared across build variants.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    /// Working directory inherited by the exec-server process.
    #[serde(default)]
    pub cwd: Option<PathUri>,
    /// Executor user home used to expand `~` in path-bearing values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_home_dir: Option<PathUri>,
    /// Operating system reported by the executor; absent for legacy exec-servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform_os: Option<String>,
    /// Executor directories to prepend to `PATH` when missing, in priority order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prepend_path_dirs: Vec<PathUri>,
    /// Executor-local default directories for resolving `:tmpdir`, when reported.
    /// On Windows, a command's `TEMP` or `TMP` overrides take precedence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temporary_directories: Option<Vec<PathUri>>,
    /// Executor-native temporary directory for child-visible sidecars.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temp_dir: Option<PathUri>,
    /// Optional executor features that clients must gate before sending newer request fields.
    #[serde(default)]
    pub capabilities: EnvironmentCapabilities,
}

fn unknown_executor_version() -> String {
    "0.0.0".to_string()
}

/// Features supported by the selected exec-server environment.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentCapabilities {
    /// Whether `exec` accepts instructions for launching an executor-local network proxy.
    #[serde(default)]
    network_proxy_launch: bool,
    /// Whether executor proxies enforce managed review domains before ordinary allows.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub network_proxy_review_domains: bool,
    /// Whether the executor can capture TCP for a managed Linux sandbox launch.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub network_proxy_transparent_tcp: bool,
    /// Whether the selected shell can mask executor environment credentials.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    credential_masking: bool,
    /// Whether credential masking also supports configured providers.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    credential_masking_custom_providers: bool,
    /// Whether capability discovery applies the filesystem sandbox sent with each root.
    #[serde(default)]
    pub capability_discovery_sandbox: bool,
    /// Whether this executor supports ordered per-path metadata results in one request.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fs_metadata_batch: bool,
    /// Whether missing metadata paths can be watched on this physical connection.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fs_watch_missing: bool,
    /// Whether this executor supports V2 capability discovery.
    #[serde(default)]
    pub capability_discovery_v2: bool,
    /// Supports plugin/reconcile. Account access is checked when it is called.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub plugin_reconcile: bool,
    /// Whether this executor supports the `environmentConfig/read` request.
    #[serde(default)]
    pub environment_config_read: bool,
    /// Whether HTTP headers can resolve values from the executor environment.
    #[serde(default)]
    pub http_header_env_vars: bool,
    /// Whether filesystem streams can use the requested platform sandbox.
    #[serde(default)]
    pub sandboxed_file_streaming: bool,
    /// Whether `fs/open` supports replacement mode and `fs/writeBlock` is supported.
    #[serde(default)]
    pub file_write_streaming: bool,
    /// Whether shell state can be cached and restored entirely inside the executor.
    #[serde(default)]
    pub shell_snapshot_v2: bool,
    /// Whether requests may explicitly select the MXC Windows sandbox backend.
    #[serde(default)]
    pub windows_mxc: bool,
    /// Whether a Linux filesystem sandbox preserves standard devices when `/` is writable.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub linux_root_write_preserves_devices: bool,
    /// Whether approved Linux root writes preserve devices and denied root-metadata symlink targets.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub linux_approved_root_write_preserves_restrictions: bool,
}

impl EnvironmentCapabilities {
    /// Network proxy features available through this executor.
    pub fn network_proxy(&self) -> NetworkProxyCapabilities {
        NetworkProxyCapabilities {
            launch: self.network_proxy_launch,
            credential_masking: if !self.credential_masking {
                RemoteCredentialMasking::Disabled
            } else if self.credential_masking_custom_providers {
                RemoteCredentialMasking::WithConfiguredProviders
            } else {
                RemoteCredentialMasking::BuiltInOnly
            },
        }
    }
}

/// Features supported by an executor-local network proxy.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NetworkProxyCapabilities {
    /// Whether `exec` accepts instructions for launching an executor-local network proxy.
    pub launch: bool,
    /// Credential masking support available through the selected shell.
    pub credential_masking: RemoteCredentialMasking,
}

/// Status returned by an initialized exec-server connection.
///
/// The response is intentionally small today. New status details can be added
/// without changing the method used by clients to verify that an initialized
/// exec-server connection is still responsive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentStatus {
    pub status: EnvironmentStatusKind,
}

/// High-level status reported by exec-server itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EnvironmentStatusKind {
    /// The connection is initialized and exec-server can handle requests.
    Ready,
}

impl EnvironmentInfo {
    /// Returns executor-local default directories used to resolve `:tmpdir`.
    ///
    /// This is separate from `local` so orchestrator startup can cache the
    /// directories without repeating local shell detection.
    pub fn local_temporary_directories() -> Vec<PathUri> {
        let cwd = std::env::current_dir().ok();
        Self::local_temporary_directories_with_cwd(cwd.as_deref())
    }

    fn local_temporary_directories_with_cwd(cwd: Option<&std::path::Path>) -> Vec<PathUri> {
        let temporary_directory_env_vars: &[&str] = if cfg!(windows) {
            &["TEMP", "TMP"]
        } else {
            &["TMPDIR"]
        };
        let normalize_temp_path = |path: std::ffi::OsString| {
            PathUri::from_host_native_path(&path).ok().or_else(|| {
                if cfg!(unix) {
                    PathUri::from_host_native_path(cwd.as_ref()?.join(path)).ok()
                } else {
                    None
                }
            })
        };
        let mut temporary_directories = Vec::new();
        for name in temporary_directory_env_vars {
            if let Some(path) = std::env::var_os(name)
                .filter(|path| !path.is_empty())
                .filter(|path| cfg!(unix) || std::path::Path::new(path).is_absolute())
                .and_then(normalize_temp_path)
                && !temporary_directories.contains(&path)
            {
                temporary_directories.push(path);
            }
        }
        temporary_directories
    }

    /// Returns information about the current local exec-server process.
    pub fn local() -> Self {
        #[cfg(windows)]
        let windows_mxc = codex_mxc_sandbox::is_available();
        #[cfg(not(windows))]
        let windows_mxc = false;
        let cwd = std::env::current_dir().ok();
        let temporary_directories = Self::local_temporary_directories_with_cwd(cwd.as_deref());
        let normalize_temp_path = |path: std::ffi::OsString| {
            PathUri::from_host_native_path(&path).ok().or_else(|| {
                if cfg!(unix) {
                    PathUri::from_host_native_path(cwd.as_ref()?.join(path)).ok()
                } else {
                    None
                }
            })
        };
        let temp_dir = normalize_temp_path(std::env::temp_dir().into_os_string());

        let shell = codex_shell_command::shell_detect::default_user_shell();
        let credential_masking = cfg!(any(target_os = "linux", target_os = "macos"))
            && matches!(shell.shell_type, ShellType::Bash | ShellType::Zsh);
        Self {
            shell: shell.into(),
            executor_version: unknown_executor_version(),
            provider_id: None,
            cwd: cwd.and_then(|cwd| PathUri::from_host_native_path(cwd).ok()),
            user_home_dir: PathUri::from_host_native_path("~").ok(),
            platform_os: Some(std::env::consts::OS.to_string()),
            prepend_path_dirs: InstallContext::current()
                .package_layout
                .as_ref()
                .and_then(|layout| layout.path_dir.as_ref())
                .into_iter()
                .map(PathUri::from_abs_path)
                .collect(),
            temporary_directories: Some(temporary_directories),
            temp_dir,
            capabilities: EnvironmentCapabilities {
                network_proxy_launch: true,
                network_proxy_review_domains: true,
                network_proxy_transparent_tcp: cfg!(target_os = "linux"),
                credential_masking,
                credential_masking_custom_providers: credential_masking,
                capability_discovery_sandbox: true,
                fs_metadata_batch: true,
                fs_watch_missing: cfg!(target_os = "linux"),
                capability_discovery_v2: true,
                plugin_reconcile: false,
                environment_config_read: true,
                http_header_env_vars: true,
                sandboxed_file_streaming: true,
                file_write_streaming: true,
                shell_snapshot_v2: cfg!(unix),
                windows_mxc,
                linux_root_write_preserves_devices: cfg!(target_os = "linux"),
                linux_approved_root_write_preserves_restrictions: cfg!(target_os = "linux"),
            },
        }
    }
}

/// Shell detected for an execution/filesystem environment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShellInfo {
    /// Stable shell name, for example `zsh`, `bash`, `powershell`, `sh`, or `cmd`.
    pub name: String,
    /// Target-native shell executable path or command name. Fallbacks such as `cmd.exe` need not
    /// be absolute, so this is not a [`PathUri`].
    pub path: String,
}

impl From<DetectedShell> for ShellInfo {
    fn from(shell: DetectedShell) -> Self {
        Self {
            name: shell.name().to_string(),
            path: shell.shell_path.to_string_lossy().into_owned(),
        }
    }
}

/// Optional tool attribution for executor telemetry and child environments, not authorization.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<ThreadId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecParams {
    /// Client-chosen logical process handle scoped to this connection/session.
    /// This is a protocol key, not an OS pid.
    pub process_id: ProcessId,
    /// Optional attribution; older clients omit it and older executors ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<ExecMetadata>,
    pub argv: Vec<String>,
    /// Working directory URI, interpreted using the exec-server host's path rules at launch time.
    pub cwd: PathUri,
    #[serde(default)]
    pub env_policy: Option<ExecEnvPolicy>,
    /// Optional request to restore executor-owned, attachment-scoped shell state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell_snapshot: Option<ShellSnapshotRequest>,
    pub env: HashMap<String, String>,
    pub tty: bool,
    /// Keep non-tty stdin writable through `process/write`.
    #[serde(default)]
    pub pipe_stdin: bool,
    /// Optional process-visible argv0 override. Values such as `codex-linux-sandbox` are command
    /// names rather than paths, so this is not a [`PathUri`].
    pub arg0: Option<String>,
    /// Portable sandbox intent. Concrete wrapper argv is resolved by the exec-server.
    #[serde(default)]
    pub sandbox: Option<FileSystemSandboxContext>,
    /// Whether the eventual executor-side sandbox must enforce managed networking.
    #[serde(default)]
    pub enforce_managed_network: bool,
    /// Optional details for enforcing managed networking without a live proxy object.
    ///
    /// When `enforce_managed_network` is true and these details are absent, the executor must
    /// continue to fail closed. This preserves compatibility with older clients.
    #[serde(default)]
    pub managed_network: Option<ManagedNetworkSandboxContext>,
    /// Optional instructions for starting an executor-local managed-network proxy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_proxy: Option<RemoteNetworkProxyLaunchConfig>,
}

impl ExecParams {
    pub fn requests_transparent_tcp(&self) -> bool {
        self.network_proxy
            .as_ref()
            .is_some_and(|launch| launch.proxy.transparent_tcp)
            || self
                .managed_network
                .as_ref()
                .is_some_and(|ctx| ctx.transparent_tcp)
    }
}

/// Executor ingress for process requests from clients that may omit the sandbox policy cwd.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireExecParams {
    process_id: ProcessId,
    metadata: Option<ExecMetadata>,
    argv: Vec<String>,
    cwd: PathUri,
    env_policy: Option<ExecEnvPolicy>,
    shell_snapshot: Option<ShellSnapshotRequest>,
    env: HashMap<String, String>,
    tty: bool,
    #[serde(default)]
    pipe_stdin: bool,
    arg0: Option<String>,
    sandbox: Option<WireFileSystemSandboxContext>,
    #[serde(default)]
    enforce_managed_network: bool,
    managed_network: Option<ManagedNetworkSandboxContext>,
    network_proxy: Option<RemoteNetworkProxyLaunchConfig>,
}

impl From<WireExecParams> for ExecParams {
    fn from(wire: WireExecParams) -> Self {
        let WireExecParams {
            process_id,
            metadata,
            argv,
            cwd,
            env_policy,
            shell_snapshot,
            env,
            tty,
            pipe_stdin,
            arg0,
            sandbox,
            enforce_managed_network,
            managed_network,
            network_proxy,
        } = wire;
        let sandbox = sandbox.map(|sandbox| {
            // Legacy processes used the required process cwd as their sandbox policy cwd.
            let policy_cwd = sandbox.cwd().unwrap_or(&cwd).clone();
            sandbox.into_context(policy_cwd)
        });
        Self {
            process_id,
            metadata,
            argv,
            cwd,
            env_policy,
            shell_snapshot,
            env,
            tty,
            pipe_stdin,
            arg0,
            sandbox,
            enforce_managed_network,
            managed_network,
            network_proxy,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecEnvPolicy {
    pub inherit: ShellEnvironmentPolicyInherit,
    pub ignore_default_excludes: bool,
    pub exclude: Vec<String>,
    pub r#set: HashMap<String, String>,
    pub include_only: Vec<String>,
}

/// Identifies shell state owned by one attachment within an executor session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShellSnapshotRequest {
    /// Attachment identity; executor sessions independently scope every cache.
    pub scope_id: String,
    /// Executor-native shell used to capture and restore the snapshot.
    pub shell: ShellInfo,
}

/// Optional JSON-RPC error data for a rejected `process/start`.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ProcessStartErrorData {
    SpawnNotFound,
    SpawnPermissionDenied,
    SpawnFailed,
    SandboxUnavailable,
    SandboxPreparation,
}

impl ProcessStartErrorData {
    pub fn attach_to(self, mut error: JSONRPCErrorError) -> JSONRPCErrorError {
        error.data = Some(serde_json::json!(self));
        error
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecResponse {
    pub process_id: ProcessId,
    /// `None` means the peer did not report its sandbox type. Current peers
    /// report [`ProcessSandboxType::None`] when the process was not sandboxed.
    #[serde(default)]
    pub sandbox_type: Option<ProcessSandboxType>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ProcessSandboxType {
    /// The process was explicitly started without a platform sandbox.
    None,
    MacosSeatbelt,
    LinuxSeccomp,
    WindowsRestrictedToken,
    WindowsMxc,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadParams {
    pub process_id: ProcessId,
    pub after_seq: Option<u64>,
    pub max_bytes: Option<usize>,
    pub wait_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessOutputChunk {
    pub seq: u64,
    pub stream: ExecOutputStream,
    pub chunk: ByteChunk,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadResponse {
    pub chunks: Vec<ProcessOutputChunk>,
    pub next_seq: u64,
    pub exited: bool,
    pub exit_code: Option<i32>,
    pub closed: bool,
    pub failure: Option<String>,
    /// Whether the executor classified the process failure as a sandbox denial.
    #[serde(default)]
    pub sandbox_denied: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WriteParams {
    pub process_id: ProcessId,
    pub chunk: ByteChunk,
    pub write_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WriteStatus {
    Accepted,
    UnknownProcess,
    StdinClosed,
    Starting,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WriteResponse {
    pub status: WriteStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ProcessSignal {
    Interrupt,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SignalParams {
    pub process_id: ProcessId,
    pub signal: ProcessSignal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SignalResponse {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminateParams {
    pub process_id: ProcessId,
    /// Give the process group a chance to clean up before killing it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub graceful: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminateResponse {
    pub running: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsReadFileParams {
    pub path: PathUri,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follow_symlinks: Option<bool>,
    pub sandbox: Option<FileSystemSandboxContext>,
}

/// Filesystem RPC wire request with legacy optional sandbox policy cwd.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireFsReadFileParams {
    path: PathUri,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    follow_symlinks: Option<bool>,
    sandbox: Option<WireFileSystemSandboxContext>,
    /// Negotiate on this connection first. Legacy readers ignore unknown options.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stream_response: bool,
    /// Resolve both paths and check local policy before using a conditional grant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_config: Option<EnvironmentConfigReadParams>,
}

/// Policy inputs instead of a stream. The file has not been opened.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileReadContext {
    pub path: PathUri,
    pub root: PathUri,
    pub config: EnvironmentConfigReadResponse,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsReadFileResponse {
    pub data_base64: String,
}

/// Defaults preserve read-only opens for legacy callers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FsOpenMode {
    /// Open an existing file for reading.
    #[default]
    Read,
    /// Open for writing, creating a missing file or truncating an existing file.
    Replace,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsOpenParams {
    pub handle_id: String,
    pub path: PathUri,
    #[serde(default)]
    pub mode: FsOpenMode,
    pub sandbox: Option<FileSystemSandboxContext>,
}

/// Filesystem RPC wire request with legacy optional sandbox policy cwd.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireFsOpenParams {
    pub handle_id: String,
    path: PathUri,
    #[serde(default)]
    mode: FsOpenMode,
    sandbox: Option<WireFileSystemSandboxContext>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsOpenResponse {
    pub handle_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsReadBlockParams {
    pub handle_id: String,
    pub offset: u64,
    pub len: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsReadBlockResponse {
    pub chunk: ByteChunk,
    pub eof: bool,
}

/// Writes a nonempty block of at most [`codex_file_system::FILE_WRITE_CHUNK_SIZE`] decoded bytes at `offset`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsWriteBlockParams {
    pub handle_id: String,
    pub offset: u64,
    pub chunk: ByteChunk,
}

/// A successful response confirms that every byte in the requested block was written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsWriteBlockResponse {}

/// `fs/close` prevents a pending `fs/open` from installing its handle. A replacement
/// that already started can still truncate the file after `fs/close` succeeds.
/// Wait for the original `fs/open` response before retrying the replacement.
///
/// Older executors may still install the handle after acknowledging
/// the close. If the open succeeds, close the handle again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsCloseParams {
    pub handle_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsCloseResponse {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsWriteFileParams {
    pub path: PathUri,
    pub data_base64: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follow_symlinks: Option<bool>,
    pub sandbox: Option<FileSystemSandboxContext>,
}

/// Filesystem RPC wire request with legacy optional sandbox policy cwd.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireFsWriteFileParams {
    path: PathUri,
    data_base64: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    follow_symlinks: Option<bool>,
    sandbox: Option<WireFileSystemSandboxContext>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsWriteFileResponse {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsCreateDirectoryParams {
    pub path: PathUri,
    pub recursive: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follow_symlinks: Option<bool>,
    pub sandbox: Option<FileSystemSandboxContext>,
}

/// Filesystem RPC wire request with legacy optional sandbox policy cwd.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireFsCreateDirectoryParams {
    path: PathUri,
    recursive: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    follow_symlinks: Option<bool>,
    sandbox: Option<WireFileSystemSandboxContext>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsCreateDirectoryResponse {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsGetMetadataParams {
    pub path: PathUri,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follow_symlinks: Option<bool>,
    pub sandbox: Option<FileSystemSandboxContext>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsGetMetadataBatchParams {
    pub paths: Vec<PathUri>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follow_symlinks: Option<bool>,
    pub sandbox: Option<FileSystemSandboxContext>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsGetMetadataBatchResponse {
    pub results: Vec<Result<codex_file_system::FileMetadata, JSONRPCErrorError>>,
}

/// One unsandboxed metadata observation per connection. A newer id supersedes the prior watch.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsWatchMissingParams {
    pub watch_id: u64,
    pub missing: Vec<PathUri>,
    pub present: Option<PathUri>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsWatchMissingResponse {
    pub watching: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsMissingChangedNotification {
    pub watch_id: u64,
}

/// Filesystem RPC wire request with legacy optional sandbox policy cwd.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireFsGetMetadataParams {
    path: PathUri,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    follow_symlinks: Option<bool>,
    sandbox: Option<WireFileSystemSandboxContext>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsGetMetadataResponse {
    pub is_directory: bool,
    pub is_file: bool,
    pub is_symlink: bool,
    pub size: u64,
    pub created_at_ms: i64,
    pub modified_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsCanonicalizeParams {
    pub path: PathUri,
    pub sandbox: Option<FileSystemSandboxContext>,
}

/// Filesystem RPC wire request with legacy optional sandbox policy cwd.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireFsCanonicalizeParams {
    path: PathUri,
    sandbox: Option<WireFileSystemSandboxContext>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsCanonicalizeResponse {
    pub path: PathUri,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsReadDirectoryParams {
    pub path: PathUri,
    pub sandbox: Option<FileSystemSandboxContext>,
}

/// Filesystem RPC wire request with legacy optional sandbox policy cwd.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireFsReadDirectoryParams {
    path: PathUri,
    sandbox: Option<WireFileSystemSandboxContext>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsReadDirectoryEntry {
    pub file_name: String,
    pub is_directory: bool,
    pub is_file: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsReadDirectoryResponse {
    pub entries: Vec<FsReadDirectoryEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsWalkParams {
    pub path: PathUri,
    pub options: WalkOptions,
    pub sandbox: Option<FileSystemSandboxContext>,
}

/// Filesystem RPC wire request with legacy optional sandbox policy cwd.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireFsWalkParams {
    path: PathUri,
    options: WalkOptions,
    sandbox: Option<WireFileSystemSandboxContext>,
}

pub type FsWalkResponse = WalkOutcome;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsRemoveParams {
    pub path: PathUri,
    pub recursive: Option<bool>,
    pub force: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follow_symlinks: Option<bool>,
    pub sandbox: Option<FileSystemSandboxContext>,
}

/// Filesystem RPC wire request with legacy optional sandbox policy cwd.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireFsRemoveParams {
    path: PathUri,
    recursive: Option<bool>,
    force: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    follow_symlinks: Option<bool>,
    sandbox: Option<WireFileSystemSandboxContext>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsRemoveResponse {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsCopyParams {
    pub source_path: PathUri,
    pub destination_path: PathUri,
    pub recursive: bool,
    pub sandbox: Option<FileSystemSandboxContext>,
}

/// Filesystem RPC wire request with legacy optional sandbox policy cwd.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireFsCopyParams {
    source_path: PathUri,
    destination_path: PathUri,
    recursive: bool,
    sandbox: Option<WireFileSystemSandboxContext>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsCopyResponse {}

/// Roots to inspect for plugin and skill capability manifests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapabilityRootsDiscoverParams {
    pub roots: Vec<CapabilityRootDiscoverRequest>,
}

/// Executor ingress for capability roots whose sandbox policy cwd may be absent.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireCapabilityRootsDiscoverParams {
    roots: Vec<WireCapabilityRootDiscoverRequest>,
}

/// One caller-selected capability root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapabilityRootDiscoverRequest {
    /// Opaque caller identity returned unchanged in the response.
    pub id: String,
    /// Absolute root URI interpreted using the exec-server host's path rules.
    pub path: PathUri,
    /// Filesystem permissions for this root and its symlink targets.
    #[serde(default)]
    pub sandbox: Option<FileSystemSandboxContext>,
}

/// One executor-ingress capability root with legacy optional sandbox policy cwd.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireCapabilityRootDiscoverRequest {
    id: String,
    path: PathUri,
    sandbox: Option<WireFileSystemSandboxContext>,
}

// Destructuring both types makes adding a request field require updating the wire conversion.
macro_rules! impl_wire_filesystem_request {
    // Wire-only options are consumed by the transport. Buffered callers omit them.
    ($($wire:ident => $request:ident { $($field:ident),+ $(,)? $(; $($wire_only:ident),+)? }),+ $(,)?) => {$(
        impl From<$request> for $wire {
            fn from(request: $request) -> Self {
                let $request { $($field,)+ sandbox } = request;
                Self {
                    $($field,)+
                    sandbox: sandbox.map(Into::into),
                    $($($wire_only: Default::default(),)+)?
                }
            }
        }

        impl $wire {
            /// Resolves optional wire sandbox intent before it reaches an executor handler.
            pub fn try_into_request(
                self,
                resolve: fn(WireFileSystemSandboxContext) -> Result<FileSystemSandboxContext, JSONRPCErrorError>,
            ) -> Result<$request, JSONRPCErrorError> {
                let Self { $($field,)+ sandbox, $($($wire_only: _,)+)? } = self;
                Ok($request { $($field,)+ sandbox: sandbox.map(resolve).transpose()? })
            }
        }
    )+};
}

impl_wire_filesystem_request! {
    WireFsReadFileParams => FsReadFileParams { path, follow_symlinks; stream_response, check_config },
    WireFsOpenParams => FsOpenParams { handle_id, path, mode },
    WireFsWriteFileParams => FsWriteFileParams { path, data_base64, follow_symlinks },
    WireFsCreateDirectoryParams => FsCreateDirectoryParams { path, recursive, follow_symlinks },
    WireFsGetMetadataParams => FsGetMetadataParams { path, follow_symlinks },
    WireFsCanonicalizeParams => FsCanonicalizeParams { path },
    WireFsReadDirectoryParams => FsReadDirectoryParams { path },
    WireFsWalkParams => FsWalkParams { path, options },
    WireFsRemoveParams => FsRemoveParams { path, recursive, force, follow_symlinks },
    WireFsCopyParams => FsCopyParams { source_path, destination_path, recursive },
}

impl WireCapabilityRootDiscoverRequest {
    /// Resolves optional wire sandbox intent before it reaches an executor handler.
    pub fn try_into_request(
        self,
        resolve: fn(
            WireFileSystemSandboxContext,
        ) -> Result<FileSystemSandboxContext, JSONRPCErrorError>,
    ) -> Result<CapabilityRootDiscoverRequest, JSONRPCErrorError> {
        let Self { id, path, sandbox } = self;
        Ok(CapabilityRootDiscoverRequest {
            id,
            path,
            sandbox: sandbox.map(resolve).transpose()?,
        })
    }
}

impl WireCapabilityRootsDiscoverParams {
    /// Resolves each root's optional wire sandbox before it reaches an executor handler.
    pub fn try_into_request(
        self,
        resolve: fn(
            WireFileSystemSandboxContext,
        ) -> Result<FileSystemSandboxContext, JSONRPCErrorError>,
    ) -> Result<CapabilityRootsDiscoverParams, JSONRPCErrorError> {
        let mut roots = Vec::with_capacity(self.roots.len());
        for root in self.roots {
            roots.push(root.try_into_request(resolve)?);
        }
        Ok(CapabilityRootsDiscoverParams { roots })
    }
}

/// Executor-local discovery results in request order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapabilityRootsDiscoverResponse {
    pub roots: Vec<CapabilityRootDiscovery>,
}

/// UTF-8 capability contents materialized by the exec-server.
/// `path` identifies the source file; V2 inline MCP contents are extracted from its manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapabilityTextFile {
    pub path: PathUri,
    pub contents: String,
}

/// Plugin files declared directly by a selected root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredPluginFiles {
    pub manifest: CapabilityTextFile,
    /// MCP declarations from a selected file, including the conventional `.mcp.json` fallback.
    /// V2 also materializes inline declarations, using the manifest as the source path.
    /// V1 leaves inline declarations only in `manifest`.
    #[serde(default)]
    pub mcp_config: Option<CapabilityTextFile>,
    /// File-backed connector declarations.
    #[serde(default)]
    pub apps_config: Option<CapabilityTextFile>,
}

/// A skill instructions file and its optional sibling metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredSkillFiles {
    pub instructions: CapabilityTextFile,
    #[serde(default)]
    pub metadata: Option<CapabilityTextFile>,
}

/// Manifest bundle for one selected root.
///
/// Discovery failures are root-local so one broken package does not discard valid siblings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapabilityRootDiscovery {
    pub id: String,
    pub path: PathUri,
    #[serde(default)]
    pub plugin: Option<DiscoveredPluginFiles>,
    #[serde(default)]
    pub skills: Vec<DiscoveredSkillFiles>,
    /// Plugin manifests found while scanning the root, used to namespace nested skills.
    #[serde(default)]
    pub namespace_manifests: Vec<CapabilityTextFile>,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default)]
    pub error: Option<String>,
}

/// Immutable results for the selected capability roots visible in one model step.
#[derive(Clone, Debug)]
pub struct ExecutorCapabilityDiscoverySnapshot {
    roots: Arc<[ExecutorCapabilityDiscoverySnapshotEntry]>,
    sandbox_contexts: Arc<HashMap<String, FileSystemSandboxContext>>,
}

#[derive(Clone, Debug)]
pub struct ExecutorCapabilityDiscoverySnapshotEntry {
    pub selected_root: SelectedCapabilityRoot,
    pub result: Result<Arc<CapabilityRootDiscovery>, String>,
}

impl ExecutorCapabilityDiscoverySnapshot {
    pub fn new(
        selected_roots: &[SelectedCapabilityRoot],
        discoveries: Vec<Result<Arc<CapabilityRootDiscovery>, String>>,
        sandbox_contexts: HashMap<String, FileSystemSandboxContext>,
    ) -> Self {
        debug_assert_eq!(selected_roots.len(), discoveries.len());
        Self {
            roots: selected_roots
                .iter()
                .cloned()
                .zip(discoveries)
                .map(
                    |(selected_root, result)| ExecutorCapabilityDiscoverySnapshotEntry {
                        selected_root,
                        result,
                    },
                )
                .collect(),
            sandbox_contexts: Arc::new(sandbox_contexts),
        }
    }

    pub fn roots(&self) -> &[ExecutorCapabilityDiscoverySnapshotEntry] {
        &self.roots
    }

    pub fn sandbox_contexts(&self) -> &HashMap<String, FileSystemSandboxContext> {
        self.sandbox_contexts.as_ref()
    }
}

/// HTTP header represented in the executor protocol.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HttpHeader {
    /// Header name as it appears on the HTTP wire.
    pub name: String,
    /// Literal header value, or prefix for an executor-local environment value.
    pub value: String,
    /// Environment variable resolved by the process that sends the HTTP request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value_env_var: Option<String>,
}

/// Redirect behavior for an executor-side HTTP request.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HttpRedirectPolicy {
    /// Follow redirects using the HTTP client's normal limits.
    #[default]
    Follow,
    /// Return the redirect response without following its location.
    Stop,
}

/// Executor-side HTTP request envelope.
///
/// This intentionally stays transport-shaped rather than MCP-shaped so callers
/// can use it for Streamable HTTP, OAuth discovery, and future executor-owned
/// HTTP probes without introducing one protocol method per higher-level use.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HttpRequestParams {
    /// HTTP method, for example `GET`, `POST`, or `DELETE`.
    pub method: String,
    /// Absolute `http://` or `https://` URL.
    pub url: String,
    /// Ordered request headers. Repeated header names are preserved.
    #[serde(default)]
    pub headers: Vec<HttpHeader>,
    /// Optional request body bytes.
    #[serde(default, rename = "bodyBase64")]
    pub body: Option<ByteChunk>,
    /// Request timeout in milliseconds.
    ///
    /// Omitted or `null` disables the timeout. A number applies that exact
    /// millisecond deadline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// Whether the executor should follow HTTP redirects.
    #[serde(default)]
    pub redirect_policy: HttpRedirectPolicy,
    /// Caller-chosen stream id for `http/request/bodyDelta` notifications.
    ///
    /// The id must remain unique on a connection until the terminal body delta
    /// arrives, even if the caller stops reading the stream earlier. Buffered
    /// requests still send an id so callers can keep one consistent request
    /// envelope shape.
    pub request_id: String,
    /// Return after response headers and stream the response body as deltas.
    #[serde(default)]
    pub stream_response: bool,
}

/// HTTP response envelope returned from an executor `http/request` call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HttpRequestResponse {
    /// Numeric HTTP response status code.
    pub status: u16,
    /// Ordered response headers. Repeated header names are preserved.
    pub headers: Vec<HttpHeader>,
    /// Buffered response body bytes. Empty when `streamResponse` is true.
    #[serde(rename = "bodyBase64")]
    pub body: ByteChunk,
}

/// Ordered response-body frame for `streamResponse` HTTP requests.
///
/// Headers are returned in the `http/request` response so the caller can choose
/// a parser immediately; body bytes then arrive on this notification stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HttpRequestBodyDeltaNotification {
    /// Request id from the streamed `http/request` call.
    pub request_id: String,
    /// Monotonic one-based body frame sequence number.
    pub seq: u64,
    /// Response-body bytes carried by this frame.
    #[serde(rename = "deltaBase64")]
    pub delta: ByteChunk,
    /// Marks response-body EOF. No later deltas are expected for this request.
    #[serde(default)]
    pub done: bool,
    /// Terminal stream error. Set only on the final notification.
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ExecOutputStream {
    Stdout,
    Stderr,
    Pty,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecOutputDeltaNotification {
    pub process_id: ProcessId,
    pub seq: u64,
    pub stream: ExecOutputStream,
    pub chunk: ByteChunk,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecExitedNotification {
    pub process_id: ProcessId,
    pub seq: u64,
    pub exit_code: i32,
    #[serde(default)]
    pub sandbox_denied: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecClosedNotification {
    pub process_id: ProcessId,
    pub seq: u64,
}

mod base64_bytes {
    use super::BASE64_STANDARD;
    use base64::Engine as _;
    use serde::Deserialize;
    use serde::Deserializer;
    use serde::Serializer;
    use std::sync::Arc;

    pub fn serialize<S>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&BASE64_STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Arc<Vec<u8>>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let encoded = String::deserialize(deserializer)?;
        BASE64_STANDARD
            .decode(encoded)
            .map(Arc::new)
            .map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::CapabilityRootDiscoverRequest;
    use super::WireExecParams;
    #[test]
    fn discovery_v2_support_defaults_off_for_older_executors() -> serde_json::Result<()> {
        let legacy: super::EnvironmentCapabilities = serde_json::from_value(serde_json::json!({}))?;
        assert!(!legacy.capability_discovery_v2);
        assert!(!legacy.fs_watch_missing);
        let capabilities = super::EnvironmentInfo::local().capabilities;
        assert_eq!(
            serde_json::from_value::<super::EnvironmentCapabilities>(serde_json::to_value(
                &capabilities
            )?)?,
            capabilities
        );
        Ok(())
    }

    use super::EnvironmentCapabilities;
    use super::EnvironmentInfo;
    use super::ExecExitedNotification;
    use super::ExecMetadata;
    use super::ExecParams;
    use super::ExecResponse;
    use super::FsOpenMode;
    use super::FsOpenParams;
    use super::FsReadFileParams;
    use super::HttpRequestParams;
    use super::NetworkProxyCapabilities;
    use super::ProcessId;
    use super::ProcessSandboxType;
    use super::ShellInfo;
    use super::WireFsOpenParams;
    use super::WireFsReadFileParams;
    use codex_file_system::FileSystemSandboxContext;
    use codex_file_system::WindowsSandboxSelection;
    use codex_network_proxy::ManagedNetworkSandboxContext;
    use codex_network_proxy::NetworkProxyAuditMetadata;
    use codex_network_proxy::NetworkProxyConfig;
    use codex_network_proxy::RemoteCredentialMasking;
    use codex_network_proxy::RemoteNetworkProxyConfig;
    use codex_network_proxy::RemoteNetworkProxyLaunchConfig;
    use codex_protocol::config_types::WindowsSandboxProxySettingsMode;
    use codex_protocol::models::ManagedFileSystemPermissions;
    use codex_protocol::models::PermissionProfile;
    use codex_protocol::permissions::FileSystemAccessMode;
    use codex_protocol::permissions::FileSystemPath;
    use codex_protocol::permissions::FileSystemSandboxEntry;
    use codex_protocol::permissions::FileSystemSandboxPolicy;
    use codex_protocol::permissions::FileSystemSpecialPath;
    use codex_protocol::permissions::NetworkSandboxPolicy;
    use codex_protocol::sandbox::SandboxOverride;
    use codex_utils_path_uri::PathUri;
    use pretty_assertions::assert_eq;
    use std::collections::HashMap;

    #[test]
    fn shared_byte_chunks_preserve_base64_and_owned_bytes() {
        let chunk = super::ByteChunk::from(vec![0, 255, 10]);
        let shared = chunk.clone();
        assert_eq!(serde_json::to_string(&shared).unwrap(), r#""AP8K""#);
        assert_eq!(
            serde_json::from_str::<super::ByteChunk>(r#""AP8K""#).unwrap(),
            chunk,
        );

        let mut owned = shared.into_inner();
        owned[0] = 1;
        assert_eq!(
            (owned, chunk.into_inner()),
            (vec![1, 255, 10], vec![0, 255, 10])
        );
    }

    #[test]
    fn exec_params_keeps_proxy_launch_separate_from_sandbox_facts() {
        let cwd =
            PathUri::from_host_native_path(std::env::current_dir().expect("current directory"))
                .expect("cwd URI");
        let params = ExecParams {
            process_id: ProcessId::from("managed-network"),
            metadata: Some(ExecMetadata {
                thread_id: Some(codex_protocol::ThreadId::new()),
                tool_call_id: Some("call-1".to_string()),
            }),
            argv: vec!["true".to_string()],
            cwd,
            env_policy: None,
            shell_snapshot: None,
            env: HashMap::new(),
            tty: false,
            pipe_stdin: false,
            arg0: None,
            sandbox: None,
            enforce_managed_network: true,
            managed_network: Some(ManagedNetworkSandboxContext {
                transparent_tcp: false,
                loopback_ports: vec![43123, 48081],
                allow_local_binding: false,
                allow_unix_sockets: vec!["/tmp/allowed.sock".to_string()],
                dangerously_allow_all_unix_sockets: true,
            }),
            network_proxy: Some(
                RemoteNetworkProxyLaunchConfig::new(
                    RemoteNetworkProxyConfig::from_effective_config(&NetworkProxyConfig::default())
                        .expect("supported remote config"),
                )
                .with_audit_metadata(NetworkProxyAuditMetadata {
                    conversation_id: Some("conversation-1".to_string()),
                    ..NetworkProxyAuditMetadata::default()
                })
                .for_execution("remote".to_string(), "execution-1".to_string()),
            ),
        };

        let mut serialized = serde_json::to_value(&params).expect("serialize exec params");
        assert_eq!(
            (
                serialized.get("threadId").cloned(),
                serialized.get("toolCallId").cloned(),
                serialized.get("metadata").cloned(),
            ),
            (None, None, Some(serde_json::json!(params.metadata)),)
        );
        assert_eq!(
            serialized["managedNetwork"],
            serde_json::json!({
                "loopbackPorts": [43123, 48081],
                "allowLocalBinding": false,
                "allowUnixSockets": ["/tmp/allowed.sock"],
                "dangerouslyAllowAllUnixSockets": true,
            })
        );
        assert_eq!(
            serialized["networkProxy"]["auditMetadata"]["conversationId"],
            "conversation-1"
        );
        let round_trip: ExecParams =
            serde_json::from_value(serialized.clone()).expect("deserialize exec params");
        assert_eq!(round_trip, params);

        serialized
            .as_object_mut()
            .expect("exec params object")
            .remove("managedNetwork");
        serialized
            .as_object_mut()
            .expect("exec params object")
            .remove("networkProxy");
        serialized.as_object_mut().unwrap().remove("metadata");
        let legacy: ExecParams =
            serde_json::from_value(serialized).expect("deserialize legacy exec params");
        assert!(legacy.enforce_managed_network);
        assert_eq!(legacy.managed_network, None);
        assert_eq!(legacy.network_proxy, None);
        assert_eq!(legacy.metadata, None);
        let legacy_serialized =
            serde_json::to_value(&legacy).expect("serialize exec params without proxy launch");
        assert!(legacy_serialized.get("networkProxy").is_none());
        assert!(legacy_serialized.get("threadId").is_none());
        assert!(legacy_serialized.get("toolCallId").is_none());
        assert!(legacy_serialized.get("metadata").is_none());

        for sandbox_override in [
            SandboxOverride::NoOverride,
            SandboxOverride::EscalatedSandboxWithRestrictions,
            SandboxOverride::BypassSandboxFirstAttempt,
        ] {
            let mut params = params.clone();
            let mut sandbox = FileSystemSandboxContext::from_permission_profile(
                PermissionProfile::read_only(),
                params.cwd.clone(),
            );
            sandbox.sandbox_override = sandbox_override;
            params.sandbox = Some(sandbox);
            let mut json = serde_json::to_value(&params).expect("serialize sandboxed exec");
            assert_eq!(
                json["sandbox"].get("sandboxOverride").is_none(),
                sandbox_override.is_no_override(),
            );
            let wire: WireExecParams = serde_json::from_value(json.clone()).expect("wire exec");
            assert_eq!(ExecParams::from(wire), params);

            json["sandbox"]
                .as_object_mut()
                .unwrap()
                .remove("sandboxOverride");
            params.sandbox.as_mut().unwrap().sandbox_override = SandboxOverride::NoOverride;
            let legacy: WireExecParams = serde_json::from_value(json).expect("legacy wire exec");
            assert_eq!(ExecParams::from(legacy), params);
        }
    }

    #[test]
    fn exec_params_defaults_legacy_managed_network_unix_socket_policy() {
        let cwd =
            PathUri::from_host_native_path(std::env::current_dir().expect("current directory"))
                .expect("cwd URI");
        let legacy: ExecParams = serde_json::from_value(serde_json::json!({
            "processId": "legacy-managed-network",
            "argv": ["true"],
            "cwd": cwd,
            "env": {},
            "tty": false,
            "arg0": null,
            "enforceManagedNetwork": true,
            "managedNetwork": {
                "loopbackPorts": [43123],
                "allowLocalBinding": true,
            },
        }))
        .expect("deserialize legacy managed network context");

        assert_eq!(
            legacy,
            ExecParams {
                process_id: ProcessId::from("legacy-managed-network"),
                metadata: None,
                argv: vec!["true".to_string()],
                cwd,
                env_policy: None,
                shell_snapshot: None,
                env: HashMap::new(),
                tty: false,
                pipe_stdin: false,
                arg0: None,
                sandbox: None,
                enforce_managed_network: true,
                managed_network: Some(ManagedNetworkSandboxContext {
                    transparent_tcp: false,
                    loopback_ports: vec![43123],
                    allow_local_binding: true,
                    allow_unix_sockets: Vec::new(),
                    dangerously_allow_all_unix_sockets: false,
                }),
                network_proxy: None,
            }
        );
    }

    #[test]
    fn environment_info_accepts_legacy_response_without_cwd() {
        let info: EnvironmentInfo = serde_json::from_value(serde_json::json!({
            "shell": { "name": "zsh", "path": "/bin/zsh" }
        }))
        .expect("legacy environment info should deserialize");

        assert_eq!(
            info,
            EnvironmentInfo {
                shell: ShellInfo {
                    name: "zsh".to_string(),
                    path: "/bin/zsh".to_string(),
                },
                executor_version: "0.0.0".to_string(),
                provider_id: None,
                cwd: None,
                user_home_dir: None,
                platform_os: None,
                prepend_path_dirs: Vec::new(),
                temporary_directories: None,
                temp_dir: None,
                capabilities: EnvironmentCapabilities::default(),
            }
        );
    }

    #[test]
    fn environment_capabilities_accept_legacy_response_without_environment_config_read() {
        let capabilities: EnvironmentCapabilities = serde_json::from_value(serde_json::json!({
            "networkProxyLaunch": true,
            "capabilityDiscoverySandbox": true,
        }))
        .expect("legacy environment capabilities should deserialize");

        assert_eq!(
            capabilities,
            EnvironmentCapabilities {
                network_proxy_launch: true,
                network_proxy_review_domains: false,
                network_proxy_transparent_tcp: false,
                credential_masking: false,
                credential_masking_custom_providers: false,
                capability_discovery_sandbox: true,
                fs_metadata_batch: false,
                fs_watch_missing: false,
                capability_discovery_v2: false,
                plugin_reconcile: false,
                environment_config_read: false,
                http_header_env_vars: false,
                sandboxed_file_streaming: false,
                file_write_streaming: false,
                shell_snapshot_v2: false,
                windows_mxc: false,
                linux_root_write_preserves_devices: false,
                linux_approved_root_write_preserves_restrictions: false,
            }
        );

        for (input_masking, expected_masking, output_masking) in [
            (
                serde_json::json!({}),
                RemoteCredentialMasking::Disabled,
                serde_json::json!({}),
            ),
            (
                serde_json::json!({ "credentialMasking": true }),
                RemoteCredentialMasking::BuiltInOnly,
                serde_json::json!({ "credentialMasking": true }),
            ),
            (
                serde_json::json!({
                    "credentialMasking": true,
                    "credentialMaskingCustomProviders": false,
                }),
                RemoteCredentialMasking::BuiltInOnly,
                serde_json::json!({ "credentialMasking": true }),
            ),
            (
                serde_json::json!({
                    "credentialMasking": true,
                    "credentialMaskingCustomProviders": true,
                }),
                RemoteCredentialMasking::WithConfiguredProviders,
                serde_json::json!({
                    "credentialMasking": true,
                    "credentialMaskingCustomProviders": true,
                }),
            ),
            (
                serde_json::json!({ "credentialMaskingCustomProviders": true }),
                RemoteCredentialMasking::Disabled,
                serde_json::json!({ "credentialMaskingCustomProviders": true }),
            ),
            (
                serde_json::json!({
                    "credentialMasking": false,
                    "credentialMaskingCustomProviders": true,
                }),
                RemoteCredentialMasking::Disabled,
                serde_json::json!({ "credentialMaskingCustomProviders": true }),
            ),
        ] {
            for launch in [None, Some(false), Some(true)] {
                let mut input = serde_json::json!({
                    "capabilityDiscoverySandbox": true,
                });
                if let Some(launch) = launch {
                    input["networkProxyLaunch"] = launch.into();
                }
                input
                    .as_object_mut()
                    .unwrap()
                    .extend(input_masking.as_object().unwrap().clone());
                let decoded: EnvironmentCapabilities = serde_json::from_value(input).unwrap();
                assert_eq!(
                    decoded.network_proxy(),
                    NetworkProxyCapabilities {
                        launch: launch.unwrap_or_default(),
                        credential_masking: expected_masking,
                    }
                );
                let mut expected_wire = serde_json::json!({
                    "networkProxyLaunch": launch.unwrap_or_default(),
                    "capabilityDiscoverySandbox": true,
                    "capabilityDiscoveryV2": false,
                    "environmentConfigRead": false,
                    "httpHeaderEnvVars": false,
                    "sandboxedFileStreaming": false,
                    "fileWriteStreaming": false,
                    "shellSnapshotV2": false,
                    "windowsMxc": false,
                });
                expected_wire
                    .as_object_mut()
                    .unwrap()
                    .extend(output_masking.as_object().unwrap().clone());
                assert_eq!(serde_json::to_value(decoded).unwrap(), expected_wire);
            }
        }
    }

    #[test]
    fn linux_approved_root_write_support_is_opt_in_on_the_wire() {
        let mut capabilities = EnvironmentCapabilities::default();
        let legacy = serde_json::to_value(&capabilities).unwrap();
        assert!(legacy.get("linuxRootWritePreservesDevices").is_none());
        assert!(
            legacy
                .get("linuxApprovedRootWritePreservesRestrictions")
                .is_none()
        );
        capabilities.linux_root_write_preserves_devices = true;
        let device_only = serde_json::from_value::<EnvironmentCapabilities>(
            serde_json::to_value(&capabilities).unwrap(),
        )
        .unwrap();
        assert!(!device_only.linux_approved_root_write_preserves_restrictions);
        capabilities.linux_approved_root_write_preserves_restrictions = true;
        assert_eq!(
            serde_json::from_value::<EnvironmentCapabilities>(
                serde_json::to_value(&capabilities).unwrap()
            )
            .unwrap(),
            capabilities
        );
        let local = EnvironmentInfo::local().capabilities;
        assert_eq!(
            (
                local.linux_root_write_preserves_devices,
                local.linux_approved_root_write_preserves_restrictions,
            ),
            (cfg!(target_os = "linux"), cfg!(target_os = "linux"))
        );
    }

    #[test]
    fn environment_info_preserves_executor_metadata() {
        let expected = serde_json::json!({
            "shell": { "name": "powershell", "path": "powershell.exe" },
            "executorVersion": "1.2.3-alpha.4",
            "providerId": "sha256:e0a0cebe63ab8189ffe3eed378ccf6aa89ef15bc75e39dbbf1fc55951ec6888b",
            "cwd": null,
            "userHomeDir": "file:///C:/Users/remote",
            "platformOs": "windows",
            "prependPathDirs": ["file:///C:/tools/bin", "file:///D:/tools/bin"],
            "temporaryDirectories": ["file:///C:/Temp", "file:///D:/Temp"],
            "capabilities": {
                "networkProxyLaunch": false,
                "capabilityDiscoverySandbox": false,
                "capabilityDiscoveryV2": false,
                "environmentConfigRead": false,
                "httpHeaderEnvVars": false,
                "sandboxedFileStreaming": false,
                "fileWriteStreaming": false,
                "shellSnapshotV2": false,
                "windowsMxc": false,
            },
        });
        let info: EnvironmentInfo = serde_json::from_value(expected.clone())
            .expect("environment info with executor metadata should deserialize");

        assert_eq!(
            serde_json::to_value(info).expect("environment info should serialize"),
            expected,
        );
    }

    #[test]
    fn local_environment_info_reads_platform_temporary_directories() {
        let cwd = std::env::current_dir().expect("current directory");
        let names: &[&str] = if cfg!(windows) {
            &["TEMP", "TMP"]
        } else {
            &["TMPDIR"]
        };
        let mut expected = names
            .iter()
            .filter_map(std::env::var_os)
            .filter(|path| !path.is_empty())
            .filter(|path| cfg!(unix) || std::path::Path::new(path).is_absolute())
            .filter_map(|path| {
                PathUri::from_host_native_path(&path).ok().or_else(|| {
                    if cfg!(unix) {
                        PathUri::from_host_native_path(cwd.join(path)).ok()
                    } else {
                        None
                    }
                })
            })
            .collect::<Vec<_>>();
        expected.dedup();

        let info = EnvironmentInfo::local();
        assert_eq!(info.temporary_directories, Some(expected));
        assert_eq!(info.user_home_dir, PathUri::from_host_native_path("~").ok());
    }

    #[cfg(unix)]
    #[test]
    fn local_environment_info_resolves_relative_temporary_directory() {
        if std::env::var_os("CODEX_TEST_RELATIVE_TMPDIR").is_none() {
            let status = std::process::Command::new(std::env::current_exe().expect("test binary"))
                .arg("--exact")
                .arg(
                    "protocol::tests::local_environment_info_resolves_relative_temporary_directory",
                )
                .env("CODEX_TEST_RELATIVE_TMPDIR", "1")
                .env("TMPDIR", "relative-temp")
                .status()
                .expect("run relative TMPDIR subprocess");
            assert!(status.success(), "relative TMPDIR subprocess failed");
            return;
        }

        let expected = PathUri::from_host_native_path(
            std::env::current_dir()
                .expect("current directory")
                .join("relative-temp"),
        )
        .expect("absolute temporary directory URI");
        let info = EnvironmentInfo::local();
        assert_eq!(info.temporary_directories, Some(vec![expected.clone()]));
        assert_eq!(info.temp_dir, Some(expected));
    }

    #[test]
    fn filesystem_protocol_rejects_native_absolute_paths() {
        let native_path = std::env::current_dir()
            .expect("current directory")
            .join("native-file.txt");
        let native_cwd = std::env::current_dir().expect("current directory");

        serde_json::from_value::<FsReadFileParams>(serde_json::json!({
            "path": native_path.to_string_lossy(),
            "sandbox": null,
        }))
        .expect_err("native absolute path should not deserialize as a URI");

        let sandbox = FileSystemSandboxContext::from_permission_profile(
            PermissionProfile::default(),
            PathUri::from_host_native_path(&native_cwd).expect("cwd URI"),
        );
        let mut native_path_sandbox =
            serde_json::to_value(sandbox).expect("sandbox should serialize");
        native_path_sandbox["cwd"] = serde_json::json!(native_cwd.to_string_lossy());

        serde_json::from_value::<FsReadFileParams>(serde_json::json!({
            "path": PathUri::from_host_native_path(native_path)
                .expect("path URI")
                .to_string(),
            "sandbox": native_path_sandbox,
        }))
        .expect_err("native absolute sandbox cwd should not deserialize as a URI");
    }

    #[test]
    fn filesystem_protocol_round_trips_permission_entries() {
        let native_cwd = std::env::current_dir().expect("current directory");
        let cwd = PathUri::from_host_native_path(&native_cwd).expect("cwd URI");
        let file_system = ManagedFileSystemPermissions::Restricted {
            entries: vec![
                FileSystemSandboxEntry {
                    path: FileSystemPath::Path { path: cwd.clone() },
                    access: FileSystemAccessMode::Read,
                    missing_path_behavior: None,
                },
                FileSystemSandboxEntry::skip_missing_path(
                    FileSystemPath::Path {
                        path: PathUri::from_host_native_path(native_cwd.join(".git"))
                            .expect("absolute path"),
                    },
                    FileSystemAccessMode::Read,
                ),
                FileSystemSandboxEntry::skip_missing_path(
                    FileSystemPath::Special {
                        value: FileSystemSpecialPath::ProjectRoots {
                            subpath: Some(".codex".into()),
                        },
                    },
                    FileSystemAccessMode::Read,
                ),
            ],
            glob_scan_max_depth: Some(2.try_into().expect("non-zero depth")),
        };
        let permissions = PermissionProfile::Managed {
            file_system,
            network: NetworkSandboxPolicy::Restricted,
        };
        let mut sandbox =
            FileSystemSandboxContext::from_permission_profile(permissions, cwd.clone());
        sandbox.user_home_dir = Some(cwd.clone());
        sandbox.windows_sandbox_selection = WindowsSandboxSelection::Mxc;

        let serialized = serde_json::to_value(&sandbox).expect("serialize sandbox");

        assert_eq!(serialized["windowsSandboxLevel"], "mxc");
        assert_eq!(serialized["cwd"], serde_json::json!(cwd.to_string()));
        assert_eq!(
            serialized["userHomeDir"],
            serde_json::json!(cwd.to_string())
        );
        assert_eq!(
            serialized["permissions"]["file_system"]["entries"][0]["path"]["path"],
            serde_json::json!(cwd.to_string())
        );
        assert_eq!(
            serialized["permissions"]["file_system"]["entries"][1]["path"]["type"],
            serde_json::json!("path")
        );
        assert_eq!(
            serialized["permissions"]["file_system"]["entries"][1]["missing_path_behavior"],
            serde_json::json!("skip")
        );
        assert_eq!(
            serialized["permissions"]["file_system"]["entries"][2]["path"]["type"],
            serde_json::json!("special")
        );
        assert_eq!(
            serialized["permissions"]["file_system"]["entries"][2]["missing_path_behavior"],
            serde_json::json!("skip")
        );
        assert!(!serialized.to_string().contains("generated_default_path"));
        assert!(!serialized.to_string().contains("generated_default_special"));
        assert_eq!(
            serde_json::from_value::<FileSystemSandboxContext>(serialized)
                .expect("deserialize sandbox"),
            sandbox
        );
        let preserve = FileSystemSandboxContext {
            windows_sandbox_proxy_settings_mode: Some(WindowsSandboxProxySettingsMode::Preserve),
            ..sandbox
        };
        let serialized = serde_json::to_value(&preserve).expect("serialize preserve mode");
        assert_eq!(serialized["windowsSandboxProxySettingsMode"], "preserve");
        assert_eq!(
            serde_json::from_value::<FileSystemSandboxContext>(serialized)
                .expect("deserialize preserve mode"),
            preserve
        );
    }

    /// The filesystem RPC preserves Windows drive and UNC permission URIs on any host.
    #[test]
    fn filesystem_protocol_preserves_foreign_permission_path_json() {
        let cwd = PathUri::parse("file:///C:/a%20b").expect("drive cwd URI");
        let unc = PathUri::parse("file://host/s/a%20b").expect("UNC path URI");
        let permissions = PermissionProfile::Managed {
            file_system: ManagedFileSystemPermissions::Restricted {
                entries: [cwd.clone(), unc.clone()]
                    .into_iter()
                    .map(|path| {
                        FileSystemSandboxEntry::new(path.into(), FileSystemAccessMode::Read)
                    })
                    .collect(),
                glob_scan_max_depth: None,
            },
            network: NetworkSandboxPolicy::Restricted,
        };
        let params = FsReadFileParams {
            path: unc,
            follow_symlinks: None,
            sandbox: Some(FileSystemSandboxContext::from_permission_profile(
                permissions,
                cwd,
            )),
        };
        let serialized = serde_json::to_value(WireFsReadFileParams::from(params.clone()))
            .expect("serialize filesystem wire request");
        assert!(serialized.get("streamResponse").is_none());
        assert_eq!(
            serialized["sandbox"]["permissions"],
            serde_json::json!({
                "type": "managed",
                "file_system": {
                    "type": "restricted",
                    "entries": [
                        {"path": {"type": "path", "path": "file:///C:/a%20b"}, "access": "read"},
                        {"path": {"type": "path", "path": "file://host/s/a%20b"}, "access": "read"}
                    ]
                },
                "network": "restricted"
            }),
        );
        assert_eq!(
            serde_json::from_value::<WireFsReadFileParams>(serialized)
                .expect("deserialize filesystem wire request")
                .try_into_request(|wire| {
                    let cwd = wire.cwd().expect("explicit client policy cwd").clone();
                    Ok(wire.into_context(cwd))
                })
                .expect("resolve filesystem request"),
            params,
        );
    }

    /// Executor ingress must use the full policy context instead of interpreting legacy helper fields.
    #[test]
    fn filesystem_protocol_prefers_explicit_policy_paths_over_legacy_fields() {
        let cwd = PathUri::parse("file:///workspace/selected").expect("selected policy cwd");
        let workspace = PathUri::parse("file:///workspace/other").expect("selected workspace");
        let path = cwd.join("note.txt").expect("read path");
        let sandbox = FileSystemSandboxContext {
            sandbox_override: SandboxOverride::EscalatedSandboxWithRestrictions,
            workspace_roots: vec![workspace],
            ..FileSystemSandboxContext::from_permission_profile(PermissionProfile::Disabled, cwd)
        };
        let params = FsReadFileParams {
            path,
            follow_symlinks: None,
            sandbox: Some(sandbox),
        };
        let mut json = serde_json::to_value(WireFsReadFileParams::from(params.clone()))
            .expect("serialize wire read");
        json["sandbox"]["cwd"] = serde_json::json!("file:///legacy");
        json["sandbox"]["workspaceRoots"] = serde_json::json!(["file:///legacy"]);
        let wire: WireFsReadFileParams = serde_json::from_value(json).expect("wire read");
        let request = wire
            .try_into_request(|wire| {
                let cwd = wire.cwd().expect("explicit policy cwd").clone();
                Ok(wire.into_context(cwd))
            })
            .expect("strict executor read");
        assert_eq!(request, params);
    }

    /// Legacy `fs/open` callers continue to open existing files for reading only.
    #[test]
    fn filesystem_open_accepts_legacy_request_without_mode() {
        let wire: WireFsOpenParams = serde_json::from_value(serde_json::json!({
            "handleId": "legacy-handle",
            "path": "file:///tmp/existing.txt",
        }))
        .expect("legacy open should deserialize");
        assert_eq!(
            wire.try_into_request(|_| panic!("no sandbox to resolve"))
                .expect("legacy open should resolve"),
            FsOpenParams {
                handle_id: "legacy-handle".to_string(),
                path: PathUri::parse("file:///tmp/existing.txt").expect("file URI"),
                mode: FsOpenMode::Read,
                sandbox: None,
            }
        );
    }

    /// Only filesystem RPCs need the additive policy field; capability discovery keeps its original wire cwd.
    #[test]
    fn filesystem_open_and_capability_discovery_keep_their_existing_cwd_contracts() {
        let cwd = PathUri::parse("file:///D:/selected").expect("Windows policy cwd");
        let path = cwd.join("note.txt").expect("read path");
        let mut sandbox = FileSystemSandboxContext::from_permission_profile(
            PermissionProfile::Disabled,
            cwd.clone(),
        );
        sandbox.windows_sandbox_selection = WindowsSandboxSelection::Mxc;
        let open = FsOpenParams {
            handle_id: "handle".to_owned(),
            path: path.clone(),
            mode: FsOpenMode::Read,
            sandbox: Some(sandbox.clone()),
        };
        let capability = CapabilityRootDiscoverRequest {
            id: "root".to_owned(),
            path,
            sandbox: Some(sandbox),
        };
        let open_wire =
            serde_json::to_value(WireFsOpenParams::from(open.clone())).expect("serialize open");
        let capability_wire = serde_json::to_value(&capability).expect("serialize capability");
        assert_eq!(
            (
                open_wire["sandbox"].get("cwd"),
                open_wire["sandbox"].get("workspaceRoots"),
                open_wire["sandbox"].get("policyContext"),
                open_wire["sandbox"].get("windowsSandboxLevel"),
                capability_wire["sandbox"].get("cwd"),
                capability_wire["sandbox"].get("workspaceRoots"),
                capability_wire["sandbox"].get("policyContext"),
                capability_wire["sandbox"].get("windowsSandboxLevel"),
            ),
            (
                None,
                None,
                Some(&serde_json::json!({"cwd": cwd, "workspaceRoots": [cwd]})),
                Some(&serde_json::json!("mxc")),
                Some(&serde_json::json!(cwd)),
                Some(&serde_json::json!([cwd])),
                None,
                Some(&serde_json::json!("mxc")),
            )
        );
        assert_eq!(
            serde_json::from_value::<WireFsOpenParams>(open_wire)
                .expect("deserialize wire open")
                .try_into_request(|wire| {
                    let cwd = wire.cwd().expect("explicit client policy cwd").clone();
                    Ok(wire.into_context(cwd))
                })
                .expect("resolve open"),
            open
        );
        assert_eq!(
            serde_json::from_value::<CapabilityRootDiscoverRequest>(capability_wire)
                .expect("deserialize capability"),
            capability
        );
    }

    #[test]
    fn filesystem_protocol_round_trips_legacy_policy_paths_as_uris() {
        let native_cwd = std::env::current_dir().expect("current directory");
        let cwd = PathUri::from_host_native_path(&native_cwd).expect("cwd URI");
        let mut file_system_policy =
            FileSystemSandboxPolicy::restricted(vec![FileSystemSandboxEntry {
                path: FileSystemPath::Path { path: cwd.clone() },
                access: FileSystemAccessMode::Read,
                missing_path_behavior: None,
            }]);
        file_system_policy.glob_scan_max_depth = Some(2);
        let permissions = PermissionProfile::from_runtime_permissions(
            &file_system_policy,
            NetworkSandboxPolicy::Restricted,
        );
        let sandbox = FileSystemSandboxContext::from_permission_profile(permissions, cwd.clone());

        let serialized = serde_json::to_value(&sandbox).expect("serialize sandbox");

        assert_eq!(
            serialized["permissions"]["file_system"]["entries"][0]["path"]["path"],
            serde_json::json!(cwd.to_string())
        );
        assert_eq!(
            serde_json::from_value::<FileSystemSandboxContext>(serialized)
                .expect("deserialize sandbox"),
            sandbox
        );
    }

    #[test]
    fn http_request_timeout_treats_omitted_and_null_as_no_timeout() {
        let omitted: HttpRequestParams = serde_json::from_value(serde_json::json!({
            "method": "GET",
            "url": "https://example.test",
            "requestId": "req-omitted-timeout",
        }))
        .expect("omitted timeout should deserialize");
        let null_timeout: HttpRequestParams = serde_json::from_value(serde_json::json!({
            "method": "GET",
            "url": "https://example.test",
            "requestId": "req-null-timeout",
            "timeoutMs": null,
        }))
        .expect("null timeout should deserialize");
        let explicit_timeout: HttpRequestParams = serde_json::from_value(serde_json::json!({
            "method": "GET",
            "url": "https://example.test",
            "requestId": "req-explicit-timeout",
            "timeoutMs": 1234,
        }))
        .expect("numeric timeout should deserialize");

        assert_eq!(
            (omitted.request_id.as_str(), omitted.timeout_ms),
            ("req-omitted-timeout", None)
        );
        assert_eq!(
            (null_timeout.request_id.as_str(), null_timeout.timeout_ms),
            ("req-null-timeout", None)
        );
        assert_eq!(
            (
                explicit_timeout.request_id.as_str(),
                explicit_timeout.timeout_ms
            ),
            ("req-explicit-timeout", Some(1234))
        );
    }

    #[test]
    fn exited_notification_accepts_legacy_payload_without_sandbox_denied() {
        let notification: ExecExitedNotification = serde_json::from_value(serde_json::json!({
            "processId": "proc-1",
            "seq": 3,
            "exitCode": 1,
        }))
        .expect("legacy exited notification should deserialize");

        assert_eq!(notification.sandbox_denied, None);
    }

    #[test]
    fn exec_response_distinguishes_unknown_from_explicitly_unsandboxed() {
        let unknown: ExecResponse = serde_json::from_value(serde_json::json!({
            "processId": "legacy",
        }))
        .expect("legacy response should deserialize");
        let unsandboxed: ExecResponse = serde_json::from_value(serde_json::json!({
            "processId": "current",
            "sandboxType": "none",
        }))
        .expect("explicitly unsandboxed response should deserialize");

        assert_eq!(
            (unknown.sandbox_type, unsandboxed.sandbox_type),
            (None, Some(ProcessSandboxType::None))
        );
    }
}
