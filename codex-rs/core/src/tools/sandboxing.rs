//! Shared approvals and sandboxing traits used by tool runtimes.
//!
//! Consolidates the approval flow primitives (`ApprovalDecision`, `ApprovalStore`,
//! `Approvable`) together with the sandbox orchestration traits
//! and helpers (`Sandboxable`, `ToolRuntime`, `SandboxAttempt`, etc.).

use crate::sandboxing::ExecOptions;
use crate::sandboxing::SandboxPermissions;
use crate::session::command_approval::CommandApproval;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnEnvironment;
use crate::state::SessionServices;
use crate::tools::hook_names::HookToolName;
use crate::tools::network_approval::NetworkApprovalSpec;
use codex_file_system::FileSystemSandboxContext;
use codex_file_system::WindowsSandboxSelection;
use codex_network_proxy::ManagedNetworkSandboxContext;
use codex_network_proxy::NetworkProxy;
use codex_network_proxy::RemoteNetworkProxyLaunchConfig;
use codex_protocol::approvals::ExecPolicyAmendment;
use codex_protocol::config_types::WindowsSandboxLevel;
use codex_protocol::error::CodexErr;
use codex_protocol::models::AdditionalPermissionProfile;
use codex_protocol::permissions::FileSystemSandboxKind;
use codex_protocol::permissions::FileSystemSandboxPolicy;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::ReviewDecision;
pub(crate) use codex_protocol::sandbox::SandboxOverride;
use codex_sandboxing::SandboxCommand;
use codex_sandboxing::SandboxExecRequest;
use codex_sandboxing::SandboxExecutables;
use codex_sandboxing::SandboxManager;
use codex_sandboxing::SandboxNetwork;
use codex_sandboxing::SandboxSelection;
use codex_sandboxing::SandboxTransformRequest;
use codex_sandboxing::SandboxType;
use codex_sandboxing::SandboxablePreference;
use codex_sandboxing::policy_transforms::effective_permission_profile;
use codex_tools::ToolName;
use codex_utils_path_uri::PathConvention;
use codex_utils_path_uri::PathUri;
use futures::Future;
use serde::Serialize;
use std::collections::HashMap;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Default, Debug)]
pub(crate) struct ApprovalStore {
    // Store serialized keys for generic caching across requests.
    map: HashMap<String, ReviewDecision>,
}

impl ApprovalStore {
    pub(crate) fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub fn get<K>(&self, key: &K) -> Option<ReviewDecision>
    where
        K: Serialize,
    {
        let s = serde_json::to_string(key).ok()?;
        self.map.get(&s).cloned()
    }

    pub fn put<K>(&mut self, key: K, value: ReviewDecision)
    where
        K: Serialize,
    {
        if let Ok(s) = serde_json::to_string(&key) {
            self.map.insert(s, value);
        }
    }
}

/// Takes a vector of approval keys and returns a ReviewDecision.
/// There will be one key in most cases, but apply_patch can modify multiple files at once.
///
/// - If all keys are already approved for session, we skip prompting.
/// - If the user approves for session, we store the decision for each key individually
///   so future requests touching any subset can also skip prompting.
pub(crate) async fn with_cached_approval<K, F, Fut>(
    services: &SessionServices,
    // Name of the tool, used for metrics collection.
    tool_name: &str,
    keys: Vec<K>,
    fetch: F,
) -> ReviewDecision
where
    K: Serialize,
    F: FnOnce() -> Fut,
    Fut: Future<Output = ReviewDecision>,
{
    // To be defensive here, don't bother with checking the cache if keys are empty.
    if keys.is_empty() {
        return fetch().await;
    }

    let already_approved = {
        let store = services.tool_approvals.lock().await;
        keys.iter()
            .all(|key| matches!(store.get(key), Some(ReviewDecision::ApprovedForSession)))
    };

    if already_approved {
        return ReviewDecision::ApprovedForSession;
    }

    let decision = fetch().await;

    services.session_telemetry.counter(
        "codex.approval.requested",
        /*inc*/ 1,
        &[
            ("tool", tool_name),
            ("approved", decision.to_opaque_string()),
        ],
    );

    if matches!(decision, ReviewDecision::ApprovedForSession) {
        let mut store = services.tool_approvals.lock().await;
        for key in keys {
            store.put(key, ReviewDecision::ApprovedForSession);
        }
    }

    decision
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ApprovalRequestReasons {
    pub(crate) approval: Option<String>,
    pub(crate) retry: Option<String>,
}

pub(crate) use super::approvals::ApprovalAction;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PermissionRequestPayload {
    pub tool_name: HookToolName,
    pub tool_input: serde_json::Value,
    pub tool_cwd: Option<PathUri>,
}

impl PermissionRequestPayload {
    pub(crate) fn bash(command: String, description: Option<String>, cwd: PathUri) -> Self {
        let mut tool_input = serde_json::Map::new();
        tool_input.insert("command".to_string(), serde_json::Value::String(command));
        if let Some(description) = description {
            tool_input.insert(
                "description".to_string(),
                serde_json::Value::String(description),
            );
        }

        Self {
            tool_name: HookToolName::bash(),
            tool_input: serde_json::Value::Object(tool_input),
            tool_cwd: Some(cwd),
        }
    }
}

// Specifies what tool orchestrator should do with a given tool call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ExecApprovalRequirement {
    /// No approval required for this tool call.
    Skip {
        /// The first attempt should skip sandboxing (e.g., when explicitly
        /// greenlit by policy).
        bypass_sandbox: bool,
        /// Proposed execpolicy amendment to skip future approvals for similar commands
        /// Only applies if the command fails to run in sandbox and codex prompts the user to run outside the sandbox.
        proposed_execpolicy_amendment: Option<ExecPolicyAmendment>,
    },
    /// Approval required for this tool call.
    NeedsApproval {
        reason: Option<String>,
        /// Proposed execpolicy amendment to skip future approvals for similar commands
        /// See core/src/exec_policy.rs for more details on how proposed_execpolicy_amendment is determined.
        proposed_execpolicy_amendment: Option<ExecPolicyAmendment>,
    },
    /// A fresh human decision is required for each execution attempt.
    NeedsHumanApproval { reason: Option<String> },
    /// Execution forbidden for this tool call.
    Forbidden { reason: String },
}

impl ExecApprovalRequirement {
    pub fn proposed_execpolicy_amendment(&self) -> Option<&ExecPolicyAmendment> {
        match self {
            Self::NeedsApproval {
                proposed_execpolicy_amendment: Some(prefix),
                ..
            } => Some(prefix),
            Self::Skip {
                proposed_execpolicy_amendment: Some(prefix),
                ..
            } => Some(prefix),
            _ => None,
        }
    }
}

/// - Never: do not ask
/// - OnRequest: ask unless filesystem access is unrestricted
/// - Granular: ask unless filesystem access is unrestricted, but auto-reject
///   when granular sandbox approval is disabled.
/// - UnlessTrusted: always ask
pub(crate) fn default_exec_approval_requirement(
    policy: AskForApproval,
    file_system_sandbox_policy: &FileSystemSandboxPolicy,
) -> ExecApprovalRequirement {
    let needs_approval = match policy {
        AskForApproval::Never => false,
        AskForApproval::OnRequest | AskForApproval::Granular(_) => {
            matches!(
                file_system_sandbox_policy.kind,
                FileSystemSandboxKind::Restricted
            )
        }
        AskForApproval::UnlessTrusted => true,
    };

    if needs_approval
        && matches!(
            policy,
            AskForApproval::Granular(granular_config)
                if !granular_config.allows_sandbox_approval()
        )
    {
        ExecApprovalRequirement::Forbidden {
            reason: "approval policy disallowed sandbox approval prompt".to_string(),
        }
    } else if needs_approval {
        ExecApprovalRequirement::NeedsApproval {
            reason: None,
            proposed_execpolicy_amendment: None,
        }
    } else {
        ExecApprovalRequirement::Skip {
            bypass_sandbox: false,
            proposed_execpolicy_amendment: None,
        }
    }
}

pub(crate) fn ensure_native_sandbox(
    sandbox_override: SandboxOverride,
    sandbox: SandboxType,
) -> Result<(), ToolError> {
    if sandbox_override == SandboxOverride::EscalatedSandboxWithRestrictions
        && sandbox == SandboxType::None
    {
        return Err(ToolError::Rejected(
            "command escalation with denied reads requires an available filesystem sandbox"
                .to_string(),
        ));
    }
    Ok(())
}

pub(crate) fn sandbox_override_for_first_attempt(
    sandbox_permissions: SandboxPermissions,
    exec_approval_requirement: &ExecApprovalRequirement,
    has_denied_reads: bool,
    already_approved: bool,
) -> SandboxOverride {
    // Only actual approval of an explicit escalation may widen the filesystem;
    // a command allow rule does not authorize removing filesystem restrictions.
    if has_denied_reads {
        return if sandbox_permissions.requires_escalated_permissions() && already_approved {
            SandboxOverride::EscalatedSandboxWithRestrictions
        } else {
            SandboxOverride::NoOverride
        };
    }

    // ExecPolicy `Allow` can intentionally imply full trust (Skip + bypass_sandbox=true),
    // which supersedes `with_additional_permissions` sandboxed execution hints.
    if matches!(
        exec_approval_requirement,
        ExecApprovalRequirement::Skip {
            bypass_sandbox: true,
            ..
        }
    ) {
        return SandboxOverride::BypassSandboxFirstAttempt;
    }

    if sandbox_permissions.requires_escalated_permissions() {
        SandboxOverride::BypassSandboxFirstAttempt
    } else {
        SandboxOverride::NoOverride
    }
}

pub(crate) async fn ensure_executor_can_escalate_with_denied_reads(
    environment: &codex_exec_server::Environment,
) -> Result<(), ToolError> {
    if !environment.is_remote() {
        return Ok(());
    }
    let info = environment.info().await.map_err(|err| {
        ToolError::Rejected(format!(
            "could not verify exec-server support for escalation with denied reads: {err}"
        ))
    })?;
    if !matches!(info.platform_os.as_deref(), Some("windows" | "macos"))
        && !info
            .capabilities
            .linux_approved_root_write_preserves_restrictions
    {
        return Err(ToolError::Rejected(
            "this exec-server cannot safely escalate with denied reads; upgrade the exec-server and retry"
                .to_string(),
        ));
    }
    Ok(())
}

pub(crate) fn sandbox_permissions_preserving_denied_reads(
    sandbox_permissions: SandboxPermissions,
    has_denied_reads: bool,
) -> SandboxPermissions {
    if sandbox_permissions.requires_escalated_permissions() && has_denied_reads {
        // `RequireEscalated` normally asks the executor to bypass the sandbox.
        // When denied reads are active, that would drop the only mechanism that
        // enforces them, so fall back to the default sandboxed attempt instead.
        SandboxPermissions::UseDefault
    } else {
        sandbox_permissions
    }
}

pub(crate) fn managed_network_for_sandbox_permissions(
    network: Option<&NetworkProxy>,
    sandbox_permissions: SandboxPermissions,
) -> Option<&NetworkProxy> {
    if sandbox_permissions.requires_escalated_permissions() {
        None
    } else {
        network
    }
}

pub(crate) trait Approvable<Req> {
    /// Return per-request sandbox permissions for first-attempt sandbox
    /// selection. Most tools use the ambient sandbox policy unchanged.
    fn sandbox_permissions(&self, _req: &Req) -> SandboxPermissions {
        SandboxPermissions::UseDefault
    }

    fn should_bypass_approval(&self, policy: AskForApproval, already_approved: bool) -> bool {
        if already_approved {
            // We do not ask one more time
            return true;
        }
        matches!(policy, AskForApproval::Never)
    }

    /// Return `Some(_)` to specify a custom exec approval requirement, or `None`
    /// to fall back to policy-based default.
    fn exec_approval_requirement(&self, _req: &Req) -> Option<ExecApprovalRequirement> {
        None
    }

    /// Decide we can request an approval for no-sandbox execution.
    fn wants_no_sandbox_approval(&self, policy: AskForApproval) -> bool {
        match policy {
            AskForApproval::UnlessTrusted => true,
            AskForApproval::Never => false,
            AskForApproval::OnRequest => false,
            AskForApproval::Granular(granular_config) => granular_config.sandbox_approval,
        }
    }

    fn approval_action(&self, req: &Req, call_id: &str) -> std::io::Result<ApprovalAction>;
}

pub(crate) trait Sandboxable {
    fn sandbox_preference(&self) -> SandboxablePreference;
    fn escalate_on_failure(&self) -> bool {
        true
    }
}

pub(crate) struct ToolCtx {
    pub session: Arc<Session>,
    pub step_context: Arc<StepContext>,
    pub cancellation_token: CancellationToken,
    pub call_id: String,
    pub tool_name: ToolName,
}

#[derive(Debug)]
pub(crate) enum ToolError {
    Rejected(String),
    Codex(CodexErr),
}

pub(crate) trait ToolRuntime<Req, Out>: Approvable<Req> + Sandboxable {
    fn command_approval(&mut self) -> Option<&mut CommandApproval> {
        None
    }

    fn turn_environment<'a>(&self, req: &'a Req) -> &'a TurnEnvironment;

    fn uses_executor_managed_process_sandbox(&self, _req: &Req) -> bool {
        false
    }

    fn network_approval_spec(&self, _req: &Req, _ctx: &ToolCtx) -> Option<NetworkApprovalSpec> {
        None
    }

    fn sandbox_cwd<'a>(&self, _req: &'a Req) -> Option<&'a PathUri> {
        None
    }

    async fn run(
        &mut self,
        req: &Req,
        attempt: &SandboxAttempt<'_>,
        ctx: &ToolCtx,
    ) -> Result<Out, ToolError>;
}

pub(crate) struct SandboxAttempt<'a> {
    pub sandbox_override: SandboxOverride,
    pub(crate) local_selection: SandboxSelection,
    /// Whether this attempt requests a sandbox, after applying any approved bypass.
    pub sandbox_requested: bool,
    pub permissions: &'a codex_protocol::models::PermissionProfile,
    /// Canonical permissions before this host materializes workspace roots.
    pub exec_server_permissions: &'a codex_protocol::models::PermissionProfile,
    pub enforce_managed_network: bool,
    pub(crate) manager: &'a SandboxManager,
    pub(crate) sandbox_cwd: &'a PathUri,
    pub(crate) workspace_roots: &'a [PathUri],
    pub sandbox_exe: Option<&'a std::path::PathBuf>,
    // TODO(anp): Reconcile these attempt settings with TurnEnvironment::sandbox_context
    // so process execution and patch writes honor the selected environment's backend.
    pub use_legacy_landlock: bool,
    pub windows_sandbox_type: SandboxType,
    pub windows_sandbox_level: codex_protocol::config_types::WindowsSandboxLevel,
    pub network_denial_cancellation_token: Option<CancellationToken>,
    pub(crate) network_proxy: Option<&'a NetworkProxy>,
}

pub(crate) fn executor_windows_sandbox_level(
    windows_sandbox_type: SandboxType,
    windows_sandbox_level: WindowsSandboxLevel,
    cwd: &PathUri,
) -> WindowsSandboxLevel {
    if windows_sandbox_type != SandboxType::WindowsMxc
        && windows_sandbox_level == WindowsSandboxLevel::Disabled
        && cwd.infer_path_convention() == Some(PathConvention::Windows)
    {
        WindowsSandboxLevel::RestrictedToken
    } else {
        windows_sandbox_level
    }
}

pub(crate) fn executor_windows_sandbox_selection(
    windows_sandbox_type: SandboxType,
    windows_sandbox_level: WindowsSandboxLevel,
    cwd: &PathUri,
) -> WindowsSandboxSelection {
    configured_windows_sandbox_selection(
        windows_sandbox_type,
        executor_windows_sandbox_level(windows_sandbox_type, windows_sandbox_level, cwd),
        cwd,
    )
}

pub(crate) fn configured_windows_sandbox_selection(
    windows_sandbox_type: SandboxType,
    windows_sandbox_level: WindowsSandboxLevel,
    cwd: &PathUri,
) -> WindowsSandboxSelection {
    if cwd.infer_path_convention() != Some(PathConvention::Windows) {
        return WindowsSandboxSelection::Disabled;
    }

    if windows_sandbox_type == SandboxType::WindowsMxc {
        WindowsSandboxSelection::Mxc
    } else {
        windows_sandbox_level.into()
    }
}

impl<'a> SandboxAttempt<'a> {
    /// Whether this attempt bypasses sandboxing required by its ambient policy.
    /// Use the requested policy, not the controller's wrapper, for remote executors.
    pub(crate) fn is_escalated(&self) -> bool {
        !self.sandbox_requested
            && self.manager.should_sandbox(
                self.permissions,
                SandboxablePreference::Auto,
                self.enforce_managed_network,
            )
    }

    pub(crate) fn network_proxy<'b>(
        &'b self,
        fallback: Option<&'b NetworkProxy>,
    ) -> Option<&'b NetworkProxy> {
        // Execution-only proxies need no fallback; offline attempts must not revive one.
        if self.enforce_managed_network {
            self.network_proxy.or(fallback)
        } else {
            None
        }
    }

    pub async fn env_for(
        &self,
        command: SandboxCommand,
        options: ExecOptions,
        network: Option<&NetworkProxy>,
        environment_id: Option<&str>,
    ) -> Result<crate::sandboxing::ExecRequest, CodexErr> {
        crate::sandboxing::ExecRequest::prepare_local_sandbox(
            self.manager,
            SandboxTransformRequest {
                command,
                permissions: self.permissions,
                workspace_roots: Some(self.workspace_roots),
                selection: self.local_selection,
                network: SandboxNetwork::new(self.enforce_managed_network, network, environment_id),
                sandbox_policy_cwd: self.sandbox_cwd,
                executables: SandboxExecutables::Launcher(
                    self.sandbox_exe.map(std::path::PathBuf::as_path),
                ),
                use_legacy_landlock: self.use_legacy_landlock,
                windows_sandbox_level: self.windows_sandbox_level,
            },
            options,
            self.sandbox_override,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn env_for_exec_server(
        &self,
        argv: Vec<String>,
        cwd: PathUri,
        env: HashMap<String, String>,
        managed_network: Option<ManagedNetworkSandboxContext>,
        network_proxy_launch: Option<RemoteNetworkProxyLaunchConfig>,
        additional_permissions: Option<&AdditionalPermissionProfile>,
        options: ExecOptions,
    ) -> Result<crate::sandboxing::ExecRequest, CodexErr> {
        let exec_server_permissions =
            effective_permission_profile(self.exec_server_permissions, additional_permissions);
        let request = SandboxExecRequest {
            native_program: None,
            attached_fds: Vec::new(),
            command: argv,
            cwd,
            env,
            network: None,
            network_environment_id: None,
            sandbox: SandboxType::None,
            sandbox_override: self.sandbox_override,
            sandbox_policy_cwd: self.sandbox_cwd.clone(),
            windows_sandbox_level: self.windows_sandbox_level,
            permission_profile: exec_server_permissions.clone(),
            arg0: None,
        };
        let mut exec_request =
            crate::sandboxing::ExecRequest::from_sandbox_exec_request(request, options, &[])
                .await?;
        exec_request.exec_server_managed_network = managed_network;
        // A controller-only proxy may be disabled on the executor. With no launch config,
        // a sandboxed attempt can still require managed networking.
        let proxy_disabled = network_proxy_launch
            .as_ref()
            .is_some_and(|launch| !launch.proxy.enabled);
        if !proxy_disabled {
            exec_request.exec_server_network_proxy = network_proxy_launch;
        }
        if self.sandbox_requested {
            exec_request.exec_server_enforce_managed_network =
                self.enforce_managed_network && !proxy_disabled;
            exec_request.exec_server_sandbox = Some(FileSystemSandboxContext {
                permissions: exec_server_permissions,
                sandbox_override: self.sandbox_override,
                cwd: exec_request.sandbox_policy_cwd().clone(),
                workspace_roots: self.workspace_roots.to_vec(),
                user_home_dir: None,
                temporary_directories: None,
                windows_sandbox_selection: executor_windows_sandbox_selection(
                    self.windows_sandbox_type,
                    self.windows_sandbox_level,
                    self.sandbox_cwd,
                ),
                windows_sandbox_proxy_settings_mode: None,
                use_legacy_landlock: self.use_legacy_landlock,
            });
        }
        Ok(exec_request)
    }
}

#[cfg(test)]
#[path = "sandboxing_tests.rs"]
mod tests;
