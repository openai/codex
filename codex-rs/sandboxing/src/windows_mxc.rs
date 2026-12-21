//! Prepare the MXC launch command and report native Windows capability.
//! Count preparations separately from parents that use MXC or observe a helper change.

use crate::SandboxExecRequest;
use crate::SandboxTransformError;
use crate::manager::SandboxBackend;
use codex_network_proxy::ManagedNetworkSandboxContext;
use codex_utils_absolute_path::AbsolutePathBuf;
use std::path::Path;

pub(super) struct Mxc<'a> {
    pub(super) sandbox_exe: Option<&'a Path>,
    pub(super) route: Option<&'a ManagedNetworkSandboxContext>,
}

impl SandboxBackend for Mxc<'_> {
    fn prepare(
        &mut self,
        exec: &mut SandboxExecRequest,
        _cwd: &AbsolutePathBuf,
        policy_cwd: &AbsolutePathBuf,
    ) -> Result<(), SandboxTransformError> {
        let exe = self.sandbox_exe.ok_or_else(|| {
            SandboxTransformError::WindowsMxcPreparation("missing Codex executable path".into())
        })?;
        let args =
            codex_mxc_sandbox::create_command_args(codex_mxc_sandbox::CreateMxcCommandArgsParams {
                command: std::mem::take(&mut exec.command),
                permission_profile: &exec.permission_profile,
                sandbox_policy_cwd: policy_cwd,
                managed_network: self.route,
                env: &mut exec.env,
            })
            .map_err(|err| SandboxTransformError::WindowsMxcPreparation(err.to_string()))?;
        #[cfg(windows)]
        if let Some(metrics) = codex_otel::global() {
            let install = codex_install_context::InstallContext::current();
            let matches = install.matches_executable_stamp(exe);
            let outcome = match matches {
                Some(true) => "same",
                Some(false) => "changed",
                None => "unknown",
            };
            let _ = metrics.counter(
                "codex.windows_mxc.helper_metadata",
                /*inc*/ 1,
                &[("outcome", outcome)],
            );
            if first_report(Report::Used) {
                let _ = metrics.counter("codex.windows_mxc.parents", /*inc*/ 1, &[]);
            }
            if matches == Some(false) && first_report(Report::Changed) {
                let _ = metrics.counter("codex.windows_mxc.parents_changed", /*inc*/ 1, &[]);
            }
        }
        exec.command = std::iter::once(exe.to_string_lossy().into_owned())
            .chain(args)
            .collect();
        Ok(())
    }
}

#[cfg(windows)]
enum Report {
    Availability = 1,
    Used = 2,
    Changed = 4,
}

#[cfg(windows)]
fn first_report(report: Report) -> bool {
    use std::sync::atomic::AtomicU8;
    use std::sync::atomic::Ordering;

    static RECORDED: AtomicU8 = AtomicU8::new(0);
    let bit = report as u8;
    RECORDED.fetch_or(bit, Ordering::Relaxed) & bit == 0
}

#[cfg(windows)]
pub(super) fn record_availability_once() {
    // Probe actual PSEC create/close support; symbol presence alone also
    // succeeds on transitional Windows builds where MXC is not enabled.
    let available = codex_mxc_sandbox::is_available();
    if let Some(metrics) = codex_otel::global()
        && first_report(Report::Availability)
    {
        let _ = metrics.counter(
            "codex.windows_mxc.available",
            /*inc*/ 1,
            &[("available", if available { "true" } else { "false" })],
        );
    }
}
