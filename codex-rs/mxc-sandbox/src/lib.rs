//! Native Windows MXC helper. Policy conversion is portable; execution requires
//! a usable process security environment and never enters MXC's ACL fallbacks.

#[cfg(windows)]
mod availability;
#[cfg(windows)]
mod native;
#[cfg(any(windows, test))]
mod policy;
mod transport;
#[cfg(windows)]
mod windows;

use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use codex_network_proxy::ManagedNetworkSandboxContext;
use codex_protocol::models::PermissionProfile;
use codex_utils_absolute_path::AbsolutePathBuf;
#[cfg(windows)]
use codex_utils_absolute_path::AbsolutePathBufGuard;
use codex_windows_sandbox::environment_transport;
use serde::Deserialize;
use serde::Serialize;

pub const CODEX_WINDOWS_MXC_ARG1: &str = "--__codex-windows-mxc";
const CLIENT_ONLY_LOOPBACK_UNSUPPORTED: &str = "MXC cannot enforce managed networking with allow_local_binding=false: native host-loopback access is bidirectional";

fn validate_managed_network(network: &ManagedNetworkSandboxContext) -> Result<()> {
    ensure!(
        !network.loopback_ports.is_empty(),
        "MXC managed networking requires dedicated proxy ports"
    );
    ensure!(
        !network.loopback_ports.contains(&0),
        "MXC proxy ports must be nonzero"
    );
    ensure!(
        network.allow_local_binding,
        CLIENT_ONLY_LOOPBACK_UNSUPPORTED
    );
    Ok(())
}

#[derive(Serialize, Deserialize)]
struct MxcCommand {
    permissions: PermissionProfile,
    sandbox_policy_cwd: PathBuf,
    managed_network: Option<ManagedNetworkSandboxContext>,
    command: Vec<String>,
    #[serde(default)]
    default_child_env: bool,
}

/// Inputs used to build an MXC helper invocation.
#[derive(Debug)]
pub struct CreateMxcCommandArgsParams<'a> {
    pub command: Vec<String>,
    pub permission_profile: &'a PermissionProfile,
    pub sandbox_policy_cwd: &'a Path,
    pub managed_network: Option<&'a ManagedNetworkSandboxContext>,
    pub env: &'a mut HashMap<String, String>,
}

/// Wrap exact argv and add bounded launcher-only environment variables. The
/// helper removes these variables before starting the sandboxed command.
pub fn create_command_args(args: CreateMxcCommandArgsParams<'_>) -> Result<Vec<String>> {
    let CreateMxcCommandArgsParams {
        command,
        permission_profile,
        sandbox_policy_cwd,
        managed_network,
        env,
    } = args;
    sandbox_policy_cwd
        .to_str()
        .context("MXC requires a Unicode policy working directory")?;
    if let Some(network) = managed_network {
        validate_managed_network(network)?;
    }
    transport::encode(
        &MxcCommand {
            permissions: permission_profile.clone(),
            sandbox_policy_cwd: sandbox_policy_cwd.to_owned(),
            managed_network: managed_network.cloned(),
            command,
            default_child_env: env
                .keys()
                .all(|key| environment_transport::is_key(key.as_ref())),
        },
        env,
    )?;
    // The workload environment can omit or override the host's CODEX_HOME.
    #[cfg(windows)]
    let codex_home = match std::env::var("CODEX_HOME").as_deref() {
        Ok(home) if !home.is_empty() => std::fs::canonicalize(home)
            .ok()
            .filter(|home| home.is_dir()),
        _ => AbsolutePathBufGuard::home_directory().map(|home| home.join(".codex")),
    }
    .and_then(|home| AbsolutePathBuf::from_absolute_path(home).ok());
    #[cfg(not(windows))]
    let codex_home: Option<AbsolutePathBuf> = None;
    Ok(std::iter::once(CODEX_WINDOWS_MXC_ARG1)
        .chain(codex_home.as_deref().and_then(Path::to_str))
        .map(str::to_owned)
        .collect())
}

/// Whether the executor can create a native MXC process security environment.
/// This deliberately excludes MXC's older AppContainer fallback backends.
pub fn is_available() -> bool {
    #[cfg(windows)]
    {
        availability::is_available()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Resolve configured symbols and snapshot deny globs for policy inspection.
/// Reuses MXC's resolution without adding native grants or protections.
#[cfg(windows)]
pub fn prepare_file_system_policy(
    policy: codex_protocol::permissions::FileSystemSandboxPolicy,
    env: &HashMap<String, String>,
    policy_cwd: &AbsolutePathBuf,
    command_cwd: &Path,
) -> Result<codex_protocol::permissions::FileSystemSandboxPolicy> {
    use codex_utils_path_uri::PathUri;

    let env_entries = env
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>();
    let mut policy = policy::materialize_temporary_paths(policy, &env_entries)?;
    let denied = codex_windows_sandbox::resolve_windows_deny_read_paths(&policy, policy_cwd)
        .map_err(anyhow::Error::msg)?;
    policy = policy.with_expanded_deny_globs(denied);
    if policy.has_full_disk_write_access() {
        return Ok(policy);
    }
    let volumes = windows::volume_roots(policy_cwd.as_path(), command_cwd)?;
    let read_volumes = windows::implicit_read_roots(&volumes, policy_cwd.as_path(), command_cwd)?;
    let volumes = volumes
        .into_iter()
        .map(PathUri::from_host_native_path)
        .collect::<std::io::Result<Vec<_>>>()?;
    Ok(policy::materialize_volume_roots(
        policy,
        &volumes,
        &read_volumes,
    )?)
}

// The parent already records the Windows process exit code with the command's
// workspace. Keep launcher diagnostics outside common command exit codes. A
// child can return any i32, so these values are diagnostic only (see README).
#[cfg(any(windows, test))]
fn spawn_exit_code(error: &mxc_sdk::v1::Error) -> i32 {
    use mxc_sdk::v1::ErrorCode;

    if error.operation.as_deref() == Some("CreateProcessSecurityEnvironment") {
        // Preserve the Win32 error number only for HRESULT_FROM_WIN32 failures.
        if let Some(code) = error.native_code.as_deref()
            && let Some(hex) = code.strip_prefix("0x8007")
            && hex.len() == 4
            && let Ok(win32) = u16::from_str_radix(hex, 16)
        {
            return 1_100_000 + i32::from(win32);
        }
        return 1_000_006;
    }

    match error.code {
        ErrorCode::BackendUnavailable => 1_000_002,
        ErrorCode::PolicyValidation => 1_000_003,
        ErrorCode::MalformedRequest => 1_000_004,
        _ => 1_000_005,
    }
}

#[cfg(windows)]
fn exit_with_error(code: i32, error: impl std::fmt::Display) -> ! {
    windows::log_launch(format_args!("launch failed: {error:#}"));
    eprintln!("MXC launcher: {error:#}");
    std::process::exit(code);
}

/// Entry point dispatched before ordinary Codex CLI parsing.
pub fn run_main() -> ! {
    #[cfg(windows)]
    {
        let request = windows::prepare()
            .unwrap_or_else(|error| exit_with_error(/*code*/ 1_000_001, error));
        // Waiting can fail after the child started. Keep that separate from launch failures.
        let code =
            native::launch(request).unwrap_or_else(|error| exit_with_error(/*code*/ 1, error));
        std::process::exit(code);
    }
    #[cfg(not(windows))]
    {
        eprintln!("MXC sandbox execution requires Windows");
        std::process::exit(1);
    }
}

#[cfg(test)]
#[path = "policy_tests.rs"]
mod tests;
