use crate::config::NetworkProxySpec;
use crate::environment_selection::TurnEnvironmentSnapshot;
use crate::guardian::GuardianNetworkAccessTrigger;
use crate::guardian::GuardianReviewContext;
use crate::network_policy_decision::denied_network_policy_message;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::session::turn_context::TurnEnvironment;
use crate::tools::approvals::ApprovalAction;
use crate::tools::approvals::ApprovalContext;
use crate::tools::approvals::ApprovalResolution;
use crate::tools::events::truncate_rejection_message;
use crate::tools::sandboxing::ToolError;
use codex_features::Feature;
use codex_network_proxy::BlockedRequest;
use codex_network_proxy::BlockedRequestObserver;
use codex_network_proxy::EnvironmentNetworkPolicy;
use codex_network_proxy::NetworkDecision;
use codex_network_proxy::NetworkPolicyDecider;
use codex_network_proxy::NetworkPolicyRequest;
use codex_network_proxy::NetworkProtocol;
use codex_network_proxy::NetworkProxy;
use codex_network_proxy::NetworkRequestCancellation;
use codex_network_proxy::NetworkRequestCancellationReason;
use codex_network_proxy::NetworkRequestDisconnect;
use codex_network_proxy::RemoteCredentialMasking;
use codex_network_proxy::RemoteNetworkProxyLaunchConfig;
use codex_protocol::approvals::NetworkApprovalContext;
use codex_protocol::approvals::NetworkApprovalProtocol;
use codex_protocol::approvals::NetworkPolicyRuleAction;
use codex_protocol::error::CodexErr;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ReviewDecision;
use codex_protocol::protocol::WarningEvent;
use codex_sandboxing::record_network_sandbox_violation;
use codex_tools::ToolName;
use codex_utils_path_uri::Platform;
use indexmap::IndexMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::io;
use std::sync::Arc;
use std::sync::Mutex as SyncMutex;
use std::sync::OnceLock as SyncOnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use tokio::sync::Mutex;
use tokio::sync::Notify;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::RwLock;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use tracing::error;
use tracing::warn;
use uuid::Uuid;

const REASON_NOT_ALLOWED: &str = "not_allowed";
const ABANDONED_NETWORK_APPROVAL_MESSAGE: &str =
    "network approval was cancelled before a decision was returned";

#[derive(Debug)]
pub(crate) struct NetworkApprovalSpec {
    pub network: Option<NetworkProxy>,
    pub trigger: GuardianNetworkAccessTrigger,
    /// Preserve the typed identity independently of Guardian's display-name payload.
    pub tool_name: ToolName,
    pub command: String,
    pub environment_id: String,
    pub permission_profile: PermissionProfile,
    pub network_policy: Option<EnvironmentNetworkPolicy>,
}

#[derive(Clone, Debug)]
struct NetworkApprovalProxy {
    proxy: NetworkProxy,
    // Only an executor-owned remote proxy can drain its decisions. A shared listener
    // can also attribute untagged traffic to this execution, even after a config refresh.
    shared_ingress_for_remote: Option<Arc<AtomicBool>>,
}

/// Owns the service entry from registration through command completion.
/// The map never owns this guard; cancelling startup therefore removes its entry on drop.
#[derive(Debug)]
struct NetworkApprovalRegistration {
    registration_id: String,
    calls: std::sync::Weak<SyncMutex<NetworkApprovalCallState>>,
    finish_outcome: SyncOnceLock<Option<String>>,
}

impl NetworkApprovalRegistration {
    fn finish(&self) -> &Option<String> {
        self.finish_outcome.get_or_init(|| {
            let calls = self.calls.upgrade()?;
            let mut calls = calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            calls.active_calls.shift_remove(&self.registration_id);
            calls.call_outcomes.remove(&self.registration_id)
        })
    }
}

impl Drop for NetworkApprovalRegistration {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

#[derive(Clone, Debug)]
pub(crate) struct DeferredNetworkApproval {
    registration: Arc<NetworkApprovalRegistration>,
    cancellation_token: CancellationToken,
    _execution_proxy: Option<NetworkApprovalProxy>,
}

impl DeferredNetworkApproval {
    pub(crate) fn cancellation_token(&self) -> CancellationToken {
        self.cancellation_token.clone()
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancellation_token.is_cancelled()
    }

    pub(crate) async fn remote_decisions_drained(&self) {
        if let Some(NetworkApprovalProxy {
            proxy,
            shared_ingress_for_remote: Some(shared_ingress),
        }) = &self._execution_proxy
        {
            proxy.wait_for_remote_policy_deciders().await;
            if !shared_ingress.load(Ordering::Acquire) {
                return;
            }
        }
        std::future::pending().await
    }

    pub(crate) fn finish(&self) -> Result<(), ToolError> {
        let outcome = self
            .registration
            .finish()
            .clone()
            .or_else(|| abandoned_network_approval_outcome(&self.cancellation_token));
        network_approval_outcome_to_result(outcome)
    }
}

#[derive(Debug)]
pub(crate) struct ActiveNetworkApproval {
    registration: NetworkApprovalRegistration,
    cancellation_token: CancellationToken,
    execution_proxy: NetworkApprovalProxy,
}

impl ActiveNetworkApproval {
    pub(crate) fn cancellation_token(&self) -> CancellationToken {
        self.cancellation_token.clone()
    }

    pub(crate) fn execution_proxy(&self) -> &NetworkProxy {
        &self.execution_proxy.proxy
    }

    pub(crate) fn into_deferred(self) -> DeferredNetworkApproval {
        let ActiveNetworkApproval {
            registration,
            cancellation_token,
            execution_proxy,
        } = self;
        DeferredNetworkApproval {
            registration: Arc::new(registration),
            cancellation_token,
            _execution_proxy: Some(execution_proxy),
        }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct HostApprovalKey {
    environment_id: String,
    host: String,
    protocol: &'static str,
    port: u16,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct PendingHostApprovalKey {
    host: HostApprovalKey,
    turn_id: String,
    execution_id: Option<String>,
}

impl HostApprovalKey {
    fn from_request(
        request: &NetworkPolicyRequest,
        protocol: NetworkApprovalProtocol,
        environment_id: String,
    ) -> Self {
        Self {
            environment_id,
            host: request.host.to_ascii_lowercase(),
            protocol: protocol_key_label(protocol),
            port: request.port,
        }
    }
}

fn protocol_key_label(protocol: NetworkApprovalProtocol) -> &'static str {
    match protocol {
        NetworkApprovalProtocol::Http => "http",
        NetworkApprovalProtocol::Https => "https",
        NetworkApprovalProtocol::Socks5Tcp => "socks5-tcp",
        NetworkApprovalProtocol::Socks5Udp => "socks5-udp",
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PendingApprovalDecision {
    AllowOnce,
    AllowForSession,
    Deny,
}

fn network_approval_outcome_to_result(outcome: Option<String>) -> Result<(), ToolError> {
    match outcome {
        Some(rejection) => Err(ToolError::Rejected(truncate_rejection_message(&rejection))),
        None => Ok(()),
    }
}

fn abandoned_network_approval_outcome(cancellation_token: &CancellationToken) -> Option<String> {
    cancellation_token
        .is_cancelled()
        .then(|| ABANDONED_NETWORK_APPROVAL_MESSAGE.to_string())
}

/// Whether an allowlist miss may be reviewed instead of hard-denied.
fn allows_network_approval_flow(policy: AskForApproval) -> bool {
    !matches!(policy, AskForApproval::Never)
}

fn permission_profile_allows_network_approval_flow(permission_profile: &PermissionProfile) -> bool {
    matches!(permission_profile, PermissionProfile::Managed { .. })
}

impl PendingApprovalDecision {
    fn to_network_decision(self) -> NetworkDecision {
        match self {
            Self::AllowOnce | Self::AllowForSession => NetworkDecision::Allow,
            Self::Deny => NetworkDecision::deny(REASON_NOT_ALLOWED),
        }
    }
}

struct PendingHostApproval {
    decision: SyncOnceLock<PendingApprovalDecision>,
    notify: Notify,
}

impl PendingHostApproval {
    fn new() -> Self {
        Self {
            decision: SyncOnceLock::new(),
            notify: Notify::new(),
        }
    }

    async fn wait_for_decision(&self) -> PendingApprovalDecision {
        loop {
            let notified = self.notify.notified();
            if let Some(decision) = self.decision.get() {
                return *decision;
            }
            notified.await;
        }
    }

    fn set_decision(&self, decision: PendingApprovalDecision) {
        if self.decision.set(decision).is_ok() {
            self.notify.notify_waiters();
        }
    }
}

struct ActiveNetworkApprovalCall {
    registration_id: String,
    turn_id: String,
    root_turn_id: Option<String>,
    trigger: GuardianNetworkAccessTrigger,
    tool_name: ToolName,
    command: String,
    environment_id: String,
    permission_profile: PermissionProfile,
    environments: TurnEnvironmentSnapshot,
    cancellation_token: CancellationToken,
}

enum ActiveNetworkApprovalAttribution {
    None,
    Single(Arc<ActiveNetworkApprovalCall>),
    Ambiguous,
}

struct NetworkRequestAttribution {
    owner_call: Option<Arc<ActiveNetworkApprovalCall>>,
    environment_id: Option<String>,
    /// Only a verified execution tag establishes the action's root.
    reviewed_action_root_turn_id: Option<String>,
}

#[derive(Default)]
struct NetworkApprovalCallState {
    active_calls: IndexMap<String, Arc<ActiveNetworkApprovalCall>>,
    call_outcomes: HashMap<String, String>,
}

#[derive(Default)]
struct PendingNetworkApprovals {
    executions: HashMap<PendingHostApprovalKey, Arc<PendingHostApproval>>,
    manual_prompts: HashMap<HostApprovalKey, Arc<Semaphore>>,
}

pub(crate) struct NetworkApprovalService {
    shared_ingress_registered: Arc<AtomicBool>,
    // Pending-request cleanup must publish a tool outcome synchronously before cancelling it.
    calls: Arc<SyncMutex<NetworkApprovalCallState>>,
    // Owner cleanup runs from Drop, so this lock cannot require an async task.
    pending_host_approvals: SyncMutex<PendingNetworkApprovals>,
    // Keep persisted session policy and the in-memory approval caches in the same order.
    session_policy_commit_lock: Mutex<()>,
    session_approved_hosts: Mutex<HashSet<HostApprovalKey>>,
    session_denied_hosts: Mutex<HashSet<HostApprovalKey>>,
}

/// Removes and resolves the exact pending generation created by one request.
///
/// Dropping an unfinished owner fails its existing waiters closed without
/// deleting a newer same-host request.
struct PendingHostApprovalOwner<'a> {
    service: &'a NetworkApprovalService,
    key: PendingHostApprovalKey,
    pending: Arc<PendingHostApproval>,
    execution_cancellation: Option<CancellationToken>,
    disconnect: Option<NetworkRequestDisconnect>,
    cancellation: Option<NetworkRequestCancellation>,
    decision_on_drop: PendingApprovalDecision,
    prompt_permit: Option<OwnedSemaphorePermit>,
    completed: bool,
}

impl<'a> PendingHostApprovalOwner<'a> {
    fn new(
        service: &'a NetworkApprovalService,
        key: PendingHostApprovalKey,
        pending: Arc<PendingHostApproval>,
        execution_cancellation: Option<CancellationToken>,
    ) -> Self {
        Self {
            service,
            key,
            pending,
            execution_cancellation,
            disconnect: None,
            cancellation: None,
            decision_on_drop: PendingApprovalDecision::Deny,
            prompt_permit: None,
            completed: false,
        }
    }

    /// Keep the endpoint's prompt until this execution commits or abandons its decision.
    async fn review_user_prompt(
        &mut self,
        session: &Session,
        turn: &TurnContext,
        timing_call_id: Option<&str>,
        policy_denial: &str,
        prompt: impl Future<Output = ApprovalResolution>,
    ) -> ApprovalResolution {
        let queued = {
            let mut approvals = self
                .service
                .pending_host_approvals
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let queue = approvals
                .manual_prompts
                .entry(self.key.host.clone())
                .or_insert_with(|| Arc::new(Semaphore::new(/*permits*/ 1)));
            if let Ok(permit) = Arc::clone(queue).try_acquire_owned() {
                self.prompt_permit = Some(permit);
                None
            } else {
                Some((
                    Arc::clone(queue),
                    session.hold_queued_network_approval(turn, timing_call_id),
                ))
            }
        };
        // Keep the queue's elicitation and timing guards through any handoff to the visible prompt.
        if let Some((queue, _hold)) = &queued {
            tracing::debug!(
                name: "codex.network_approval.queued",
                execution_id = self.key.execution_id.as_deref(),
                "waiting for the current endpoint approval"
            );
            let Ok(permit) = Arc::clone(queue).acquire_owned().await else {
                // The prompt owner closes the queue when it commits a session grant.
                return ApprovalResolution::user(ReviewDecision::Approved);
            };
            self.prompt_permit = Some(permit);
        }
        match self.service.session_host_decision(&self.key.host).await {
            Some(NetworkDecision::Allow) => ApprovalResolution::user(ReviewDecision::Approved),
            Some(NetworkDecision::Deny { .. }) => {
                ApprovalResolution::user(ReviewDecision::denied(policy_denial))
            }
            None => prompt.await,
        }
    }

    fn set_decision_on_drop(&mut self, decision: PendingApprovalDecision) {
        self.decision_on_drop = decision;
    }

    fn complete(mut self, decision: PendingApprovalDecision) {
        self.cancel_execution_if_denied(decision);
        self.publish_and_remove(decision);
        self.completed = true;
    }

    fn cancel_execution_if_denied(&self, decision: PendingApprovalDecision) {
        if matches!(decision, PendingApprovalDecision::Deny)
            && let Some(execution_cancellation) = &self.execution_cancellation
        {
            execution_cancellation.cancel();
        }
    }

    fn publish_and_remove(&mut self, decision: PendingApprovalDecision) {
        // Remove this generation before waking its waiters so a concurrent retry
        // cannot attach to an already-completed approval.
        let mut approvals = self
            .service
            .pending_host_approvals
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(queue) = approvals.manual_prompts.get(&self.key.host) {
            let permit = self.prompt_permit.take();
            if permit.is_some() && decision == PendingApprovalDecision::AllowForSession {
                queue.close();
            }
            // Returning the permit lets one waiter take over the prompt.
            drop(permit);
            // Each queued or active execution holds a reference in addition to this map.
            if queue.is_closed() || Arc::strong_count(queue) == 1 {
                approvals.manual_prompts.remove(&self.key.host);
            }
        }
        if approvals
            .executions
            .get(&self.key)
            .is_some_and(|current| Arc::ptr_eq(current, &self.pending))
        {
            approvals.executions.remove(&self.key);
        }
        drop(approvals);
        self.pending.set_decision(decision);
    }
}

impl Drop for PendingHostApprovalOwner<'_> {
    fn drop(&mut self) {
        if !self.completed {
            if self
                .cancellation
                .as_ref()
                .and_then(NetworkRequestCancellation::reason)
                == Some(NetworkRequestCancellationReason::ProcessFinished)
            {
                // Normal process cleanup is not a new review failure. Any earlier
                // denial is already recorded in the call outcome.
                self.publish_and_remove(self.decision_on_drop);
                return;
            }
            if matches!(self.decision_on_drop, PendingApprovalDecision::Deny)
                && let Some(registration_id) = self.key.execution_id.as_deref()
                && let Some(elapsed) = self
                    .disconnect
                    .as_ref()
                    .and_then(NetworkRequestDisconnect::elapsed)
            {
                let elapsed_ms = elapsed.as_millis();
                self.service.record_call_outcome_if_absent(registration_id, format!(
                    "Network request disconnected after {elapsed_ms} ms, before approval could complete"
                ));
            }
            self.cancel_execution_if_denied(self.decision_on_drop);
            self.publish_and_remove(self.decision_on_drop);
        }
    }
}

impl Default for NetworkApprovalService {
    fn default() -> Self {
        Self {
            shared_ingress_registered: Arc::default(),
            calls: Arc::default(),
            pending_host_approvals: SyncMutex::default(),
            session_policy_commit_lock: Mutex::new(()),
            session_approved_hosts: Mutex::new(HashSet::new()),
            session_denied_hosts: Mutex::new(HashSet::new()),
        }
    }
}

impl NetworkApprovalService {
    /// Replace the target session's approval cache with the source session's
    /// currently approved hosts.
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "the approval snapshot must not interleave with a session policy commit"
    )]
    pub(crate) async fn sync_session_approved_hosts_to(&self, other: &Self) {
        let _commit_guard = self.session_policy_commit_lock.lock().await;
        let approved_hosts = self.session_approved_hosts.lock().await.clone();
        let mut other_approved_hosts = other.session_approved_hosts.lock().await;
        other_approved_hosts.clear();
        other_approved_hosts.extend(approved_hosts.iter().cloned());
    }

    fn register_call(&self, call: ActiveNetworkApprovalCall) -> NetworkApprovalRegistration {
        let registration = NetworkApprovalRegistration {
            registration_id: call.registration_id.clone(),
            calls: Arc::downgrade(&self.calls),
            finish_outcome: SyncOnceLock::new(),
        };
        let mut calls = self
            .calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        calls
            .active_calls
            .insert(call.registration_id.clone(), Arc::new(call));
        registration
    }

    async fn resolve_single_active_call(&self) -> Option<Arc<ActiveNetworkApprovalCall>> {
        let calls = self
            .calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Shared proxy requests can still arrive without an execution ID. Only pick an owner when
        // there is exactly one candidate; with concurrent calls, canceling one would be a guess.
        if calls.active_calls.len() == 1 {
            return calls.active_calls.values().next().cloned();
        }

        None
    }

    async fn resolve_active_call_by_execution_id(
        &self,
        execution_id: &str,
    ) -> Option<Arc<ActiveNetworkApprovalCall>> {
        self.calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active_calls
            .get(execution_id)
            .cloned()
    }

    async fn resolve_active_call_attribution(&self) -> ActiveNetworkApprovalAttribution {
        let calls = self
            .calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match calls.active_calls.len() {
            0 => ActiveNetworkApprovalAttribution::None,
            1 => calls.active_calls.values().next().cloned().map_or(
                ActiveNetworkApprovalAttribution::None,
                ActiveNetworkApprovalAttribution::Single,
            ),
            _ => ActiveNetworkApprovalAttribution::Ambiguous,
        }
    }

    async fn resolve_request_attribution(
        &self,
        request: &NetworkPolicyRequest,
    ) -> Option<NetworkRequestAttribution> {
        if let Some(execution_id) = request.execution_id.as_deref() {
            let call = self
                .resolve_active_call_by_execution_id(execution_id)
                .await?;
            let environment_id = request
                .environment_id
                .clone()
                .unwrap_or_else(|| call.environment_id.clone());
            return (call.environment_id == environment_id).then_some(NetworkRequestAttribution {
                reviewed_action_root_turn_id: call.root_turn_id.clone(),
                owner_call: Some(call),
                environment_id: Some(environment_id),
            });
        }

        if let Some(environment_id) = request.environment_id.clone() {
            let owner_call = match self.resolve_active_call_attribution().await {
                ActiveNetworkApprovalAttribution::Single(call) => {
                    (call.environment_id == environment_id).then_some(call)
                }
                ActiveNetworkApprovalAttribution::None
                | ActiveNetworkApprovalAttribution::Ambiguous => None,
            };
            return Some(NetworkRequestAttribution {
                owner_call,
                environment_id: Some(environment_id),
                reviewed_action_root_turn_id: None,
            });
        }

        match self.resolve_active_call_attribution().await {
            ActiveNetworkApprovalAttribution::None => Some(NetworkRequestAttribution {
                owner_call: None,
                environment_id: None,
                reviewed_action_root_turn_id: None,
            }),
            ActiveNetworkApprovalAttribution::Single(call) => {
                let environment_id = call.environment_id.clone();
                Some(NetworkRequestAttribution {
                    owner_call: Some(call),
                    environment_id: Some(environment_id),
                    reviewed_action_root_turn_id: None,
                })
            }
            ActiveNetworkApprovalAttribution::Ambiguous => None,
        }
    }

    fn get_or_create_pending_approval(
        &self,
        key: PendingHostApprovalKey,
    ) -> (Arc<PendingHostApproval>, bool) {
        let mut pending = self
            .pending_host_approvals
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = pending.executions.get(&key).cloned() {
            return (existing, false);
        }

        let created = Arc::new(PendingHostApproval::new());
        pending.executions.insert(key, Arc::clone(&created));
        (created, true)
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "read both host caches under the session policy commit lock"
    )]
    async fn session_host_decision(&self, key: &HostApprovalKey) -> Option<NetworkDecision> {
        let _commit_guard = self.session_policy_commit_lock.lock().await;
        if self.session_denied_hosts.lock().await.contains(key) {
            return Some(NetworkDecision::deny(REASON_NOT_ALLOWED));
        }
        self.session_approved_hosts
            .lock()
            .await
            .contains(key)
            .then_some(NetworkDecision::Allow)
    }

    #[cfg(test)]
    async fn take_call_outcome(&self, registration_id: &str) -> Option<String> {
        let mut calls = self
            .calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        calls.call_outcomes.remove(registration_id)
    }

    fn record_call_outcome(&self, registration_id: &str, outcome: String) {
        if let Some(cancellation_token) = self.store_call_outcome(registration_id, outcome) {
            cancellation_token.cancel();
        }
    }

    fn store_call_outcome(
        &self,
        registration_id: &str,
        outcome: String,
    ) -> Option<CancellationToken> {
        let mut calls = self
            .calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let call = calls.active_calls.get(registration_id)?.clone();
        // Explicit network-review outcomes replace generic blocked-request fallbacks.
        calls
            .call_outcomes
            .insert(registration_id.to_string(), outcome);

        Some(call.cancellation_token.clone())
    }

    fn record_call_outcome_if_absent(&self, registration_id: &str, outcome: String) {
        let mut calls = self
            .calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(call) = calls.active_calls.get(registration_id).cloned() else {
            return;
        };
        // Cancelling an execution can disconnect its other pending requests.
        // Those fallbacks must not replace the reason it was cancelled.
        calls
            .call_outcomes
            .entry(registration_id.to_string())
            .or_insert(outcome);

        drop(calls);
        call.cancellation_token.cancel();
    }

    pub(crate) async fn record_blocked_request(&self, blocked: BlockedRequest) {
        let Some(message) = denied_network_policy_message(&blocked) else {
            return;
        };

        let owner_call = if let Some(execution_id) = blocked.execution_id.as_deref() {
            self.resolve_active_call_by_execution_id(execution_id).await
        } else {
            self.resolve_single_active_call().await
        };
        let Some(owner_call) = owner_call else {
            return;
        };

        self.record_call_outcome_if_absent(&owner_call.registration_id, message);
    }

    fn format_network_target(protocol: &str, host: &str, port: u16) -> String {
        format!("{protocol}://{host}:{port}")
    }

    fn approval_id_for_key(key: &HostApprovalKey) -> String {
        format!(
            "network#{}#{}#{}#{}",
            key.environment_id, key.protocol, key.host, key.port
        )
    }

    pub(crate) async fn handle_inline_policy_request(
        &self,
        session: Arc<Session>,
        request: NetworkPolicyRequest,
    ) -> NetworkDecision {
        let protocol = match request.protocol {
            NetworkProtocol::Http => NetworkApprovalProtocol::Http,
            NetworkProtocol::HttpsConnect => NetworkApprovalProtocol::Https,
            NetworkProtocol::Socks5Tcp => NetworkApprovalProtocol::Socks5Tcp,
            NetworkProtocol::Socks5Udp => NetworkApprovalProtocol::Socks5Udp,
        };
        let Some(NetworkRequestAttribution {
            owner_call,
            environment_id: active_environment_id,
            reviewed_action_root_turn_id,
        }) = self.resolve_request_attribution(&request).await
        else {
            return NetworkDecision::deny(REASON_NOT_ALLOWED);
        };
        if owner_call
            .as_ref()
            .is_some_and(|call| call.cancellation_token.is_cancelled())
        {
            return NetworkDecision::deny(REASON_NOT_ALLOWED);
        }
        let active_turn = session.active_turn_context_and_strict_auto_review().await;
        let Some(environment_id) = active_environment_id.or_else(|| {
            active_turn
                .as_ref()
                .and_then(|(_, _, environments, _)| environments.resolve_env(/*target*/ None).ok())
                .map(|environment| environment.selection.environment_id.clone())
        }) else {
            return NetworkDecision::deny(REASON_NOT_ALLOWED);
        };
        let key = HostApprovalKey::from_request(&request, protocol, environment_id.clone());

        if let Some(decision) = self.session_host_decision(&key).await {
            return decision;
        }

        let target = Self::format_network_target(key.protocol, request.host.as_str(), key.port);
        let policy_denial_message =
            format!("Network access to \"{target}\" was blocked by policy.");
        let prompt_reason = format!("Network access to {} requires approval", request.host);

        let Some((turn_context, settings, active_environments, strict_auto_review)) = active_turn
        else {
            if let Some(owner_call) = owner_call.as_ref() {
                self.record_call_outcome(&owner_call.registration_id, policy_denial_message);
            }
            return NetworkDecision::deny(REASON_NOT_ALLOWED);
        };
        let pending_key = PendingHostApprovalKey {
            host: key.clone(),
            turn_id: owner_call
                .as_ref()
                .map_or_else(|| turn_context.sub_id.clone(), |call| call.turn_id.clone()),
            execution_id: owner_call
                .as_ref()
                .map(|owner_call| owner_call.registration_id.clone()),
        };
        let (pending, is_owner) = self.get_or_create_pending_approval(pending_key.clone());
        if !is_owner {
            return pending.wait_for_decision().await.to_network_decision();
        }
        let mut pending_owner = PendingHostApprovalOwner::new(
            self,
            pending_key,
            Arc::clone(&pending),
            owner_call
                .as_ref()
                .map(|call| call.cancellation_token.clone()),
        );
        pending_owner.disconnect = request.disconnect.clone();
        pending_owner.cancellation = request.cancellation.clone();

        // Review under current settings, but an owned process keeps the environments it started in.
        let review_environments = owner_call
            .as_ref()
            .map_or(&active_environments, |call| &call.environments);
        let permission_profile = owner_call
            .as_ref()
            .map(|call| &call.permission_profile)
            .or_else(|| {
                review_environments
                    .turn_environments()
                    .find(|environment| environment.selection.environment_id == environment_id)
                    .map(TurnEnvironment::permission_profile)
            });
        if !permission_profile.is_some_and(permission_profile_allows_network_approval_flow) {
            if let Some(owner_call) = owner_call.as_ref() {
                self.record_call_outcome(&owner_call.registration_id, policy_denial_message);
            }
            pending_owner.complete(PendingApprovalDecision::Deny);
            return NetworkDecision::deny(REASON_NOT_ALLOWED);
        }
        let review_context = GuardianReviewContext::from_resolved_settings(
            Arc::clone(&turn_context),
            &settings,
            review_environments,
            reviewed_action_root_turn_id,
        );
        if !allows_network_approval_flow(review_context.approval_policy) {
            if let Some(owner_call) = owner_call.as_ref() {
                self.record_call_outcome(&owner_call.registration_id, policy_denial_message);
            }
            pending_owner.complete(PendingApprovalDecision::Deny);
            return NetworkDecision::deny(REASON_NOT_ALLOWED);
        }

        let network_approval_context = NetworkApprovalContext {
            host: request.host.clone(),
            protocol,
        };
        let guardian_approval_id = Self::approval_id_for_key(&key);
        let hook_run_id_suffix = owner_call.as_ref().map_or_else(
            || guardian_approval_id.clone(),
            |call| format!("{guardian_approval_id}#{}", call.registration_id),
        );
        let prompt_command = vec!["network-access".to_string(), target.clone()];
        let command = owner_call
            .as_ref()
            .map_or_else(|| prompt_command.join(" "), |call| call.command.clone());
        let cwd = if let Some(cwd) = owner_call
            .as_ref()
            .and_then(|owner_call| owner_call.trigger.cwd.to_abs_path().ok())
        {
            cwd
        } else {
            review_environments
                .turn_environments()
                .find(|environment| environment.selection.environment_id == environment_id)
                .and_then(|environment| environment.cwd().to_abs_path().ok())
                .unwrap_or_else(|| {
                    #[allow(deprecated)]
                    turn_context.cwd.clone()
                })
        };
        let approval_call_id = format!("{guardian_approval_id}#{}", Uuid::new_v4());
        let telemetry_call_id = owner_call.as_ref().map_or_else(
            || Uuid::new_v4().to_string(),
            |call| call.trigger.call_id.clone(),
        );
        let telemetry_tool_name = owner_call.as_ref().map_or_else(
            || ToolName::plain("network_access"),
            |call| call.tool_name.clone(),
        );
        let action = ApprovalAction::NetworkAccess {
            id: guardian_approval_id,
            turn_id: turn_context.sub_id.clone(),
            environment_id,
            target,
            host: request.host.clone(),
            protocol,
            port: key.port,
            trigger: owner_call.as_ref().map(|call| call.trigger.clone()),
            hook_command: command,
            hook_run_id: hook_run_id_suffix,
            command: prompt_command,
            cwd,
        };
        let approval_context = ApprovalContext {
            exec_requirement: None,
            review_context,
            cancellation_token: None,
            call_id: approval_call_id,
            tool_name: telemetry_tool_name.clone(),
            strict_auto_review,
            approval_reason: Some(prompt_reason),
            retry_reason: Some(policy_denial_message.clone()),
            network_approval_context: Some(network_approval_context.clone()),
        };
        let user_prompt = pending_owner.review_user_prompt(
            &session,
            &turn_context,
            owner_call
                .as_ref()
                .map(|call| call.trigger.call_id.as_str()),
            &policy_denial_message,
            session.request_user_approval(
                &action,
                &approval_context,
                /*command_approval*/ None,
            ),
        );
        let approval =
            session.request_approval_with_user_prompt(&action, &approval_context, user_prompt);
        let approval_result = if let Some(owner_call) = &owner_call {
            // A ready review result takes precedence over concurrent cancellation.
            let Some(result) = owner_call
                .cancellation_token
                .run_until_cancelled(approval)
                .await
            else {
                pending_owner.complete(PendingApprovalDecision::Deny);
                return NetworkDecision::deny(REASON_NOT_ALLOWED);
            };
            result
        } else {
            approval.await
        };
        let approval_decision = match approval_result.result {
            Ok(decision) => decision,
            Err(ToolError::Rejected(rejection)) => {
                if let Some(owner_call) = owner_call.as_ref() {
                    self.record_call_outcome(&owner_call.registration_id, rejection);
                }
                turn_context.session_telemetry.tool_decision(
                    &telemetry_tool_name,
                    &telemetry_call_id,
                    &ReviewDecision::denied("network approval was rejected"),
                    /*source*/ None,
                );
                pending_owner.complete(PendingApprovalDecision::Deny);
                return NetworkDecision::deny(REASON_NOT_ALLOWED);
            }
            Err(ToolError::Codex(err)) => {
                let telemetry_decision = if matches!(
                    err.details(),
                    codex_protocol::error::CodexErrorDetails::TurnAborted
                ) {
                    ReviewDecision::Abort
                } else {
                    ReviewDecision::denied("network approval failed")
                };
                if let Some(owner_call) = owner_call.as_ref() {
                    let rejection = if matches!(
                        err.details(),
                        codex_protocol::error::CodexErrorDetails::TurnAborted
                    ) {
                        "rejected by user".to_string()
                    } else {
                        format!("Error while requesting approval: {err}")
                    };
                    self.record_call_outcome(&owner_call.registration_id, rejection);
                }
                turn_context.session_telemetry.tool_decision(
                    &telemetry_tool_name,
                    &telemetry_call_id,
                    &telemetry_decision,
                    /*source*/ None,
                );
                pending_owner.complete(PendingApprovalDecision::Deny);
                return NetworkDecision::deny(REASON_NOT_ALLOWED);
            }
        };

        if matches!(
            &approval_decision,
            ReviewDecision::NetworkPolicyAmendment { network_policy_amendment }
                if network_policy_amendment.action == NetworkPolicyRuleAction::Deny
        ) && let Some(owner_call) = owner_call.as_ref()
        {
            // Preserve the denial before waiting for the policy commit. Defer
            // cancellation until after saving so it cannot interrupt persistence.
            let _ = self
                .store_call_outcome(&owner_call.registration_id, "rejected by user".to_string());
        }

        let _session_policy_commit_guard = if matches!(
            &approval_decision,
            ReviewDecision::Approved
                | ReviewDecision::ApprovedExecpolicyAmendment { .. }
                | ReviewDecision::ApprovedForSession
                | ReviewDecision::NetworkPolicyAmendment { .. }
        ) {
            Some(self.session_policy_commit_lock.lock().await)
        } else {
            None
        };
        let mut telemetry_decision = approval_decision.clone();
        let mut network_policy_amendment_applied = false;
        let resolved = match approval_decision {
            ReviewDecision::Approved | ReviewDecision::ApprovedExecpolicyAmendment { .. } => {
                if self.session_denied_hosts.lock().await.contains(&key) {
                    if let Some(owner_call) = owner_call.as_ref() {
                        self.record_call_outcome(
                            &owner_call.registration_id,
                            policy_denial_message.clone(),
                        );
                    }
                    PendingApprovalDecision::Deny
                } else {
                    PendingApprovalDecision::AllowOnce
                }
            }
            ReviewDecision::ApprovedForSession => {
                if self.session_denied_hosts.lock().await.contains(&key) {
                    if let Some(owner_call) = owner_call.as_ref() {
                        self.record_call_outcome(
                            &owner_call.registration_id,
                            policy_denial_message.clone(),
                        );
                    }
                    PendingApprovalDecision::Deny
                } else {
                    self.session_approved_hosts.lock().await.insert(key.clone());
                    PendingApprovalDecision::AllowForSession
                }
            }
            ReviewDecision::NetworkPolicyAmendment {
                network_policy_amendment,
            } => match network_policy_amendment.action {
                NetworkPolicyRuleAction::Allow => {
                    match session
                        .persist_network_policy_amendment(
                            &network_policy_amendment,
                            &network_approval_context,
                            || {
                                pending_owner
                                    .set_decision_on_drop(PendingApprovalDecision::AllowForSession);
                            },
                        )
                        .await
                    {
                        Ok(()) => {
                            network_policy_amendment_applied = true;
                            session
                                .record_network_policy_amendment_message(
                                    &turn_context.sub_id,
                                    &network_policy_amendment,
                                )
                                .await;
                        }
                        Err(err) => {
                            let message =
                                format!("Failed to apply network policy amendment: {err}");
                            warn!("{message}");
                            session
                                .send_event_raw(Event {
                                    id: turn_context.sub_id.clone(),
                                    msg: EventMsg::Warning(WarningEvent { message }),
                                })
                                .await;
                        }
                    }
                    if pending_owner.decision_on_drop == PendingApprovalDecision::AllowForSession {
                        {
                            let mut denied_hosts = self.session_denied_hosts.lock().await;
                            denied_hosts.remove(&key);
                        }
                        self.session_approved_hosts.lock().await.insert(key.clone());
                        PendingApprovalDecision::AllowForSession
                    } else {
                        if let Some(owner_call) = owner_call.as_ref() {
                            self.record_call_outcome(
                                &owner_call.registration_id,
                                policy_denial_message.clone(),
                            );
                        }
                        PendingApprovalDecision::Deny
                    }
                }
                NetworkPolicyRuleAction::Deny => {
                    match session
                        .persist_network_policy_amendment(
                            &network_policy_amendment,
                            &network_approval_context,
                            || {
                                pending_owner.set_decision_on_drop(PendingApprovalDecision::Deny);
                            },
                        )
                        .await
                    {
                        Ok(()) => {
                            network_policy_amendment_applied = true;
                            session
                                .record_network_policy_amendment_message(
                                    &turn_context.sub_id,
                                    &network_policy_amendment,
                                )
                                .await;
                        }
                        Err(err) => {
                            let message =
                                format!("Failed to apply network policy amendment: {err}");
                            warn!("{message}");
                            session
                                .send_event_raw(Event {
                                    id: turn_context.sub_id.clone(),
                                    msg: EventMsg::Warning(WarningEvent { message }),
                                })
                                .await;
                        }
                    }
                    if let Some(owner_call) = owner_call.as_ref() {
                        self.record_call_outcome(
                            &owner_call.registration_id,
                            "rejected by user".to_string(),
                        );
                    }
                    {
                        let mut approved_hosts = self.session_approved_hosts.lock().await;
                        approved_hosts.remove(&key);
                    }
                    self.session_denied_hosts.lock().await.insert(key.clone());
                    PendingApprovalDecision::Deny
                }
            },
            ReviewDecision::ApprovedMcpPolicyAmendment
            | ReviewDecision::Denied { .. }
            | ReviewDecision::TimedOut
            | ReviewDecision::Abort => {
                error!("centralized network approval returned an invalid decision");
                if let Some(owner_call) = owner_call.as_ref() {
                    self.record_call_outcome(
                        &owner_call.registration_id,
                        "Error while requesting approval".to_string(),
                    );
                }
                PendingApprovalDecision::Deny
            }
        };
        pending_owner.set_decision_on_drop(resolved);

        let decision_was_network_policy_amendment = matches!(
            &telemetry_decision,
            ReviewDecision::NetworkPolicyAmendment { .. }
        );
        if decision_was_network_policy_amendment && !network_policy_amendment_applied {
            telemetry_decision = match resolved {
                PendingApprovalDecision::AllowOnce => ReviewDecision::Approved,
                PendingApprovalDecision::AllowForSession => ReviewDecision::ApprovedForSession,
                PendingApprovalDecision::Deny => {
                    ReviewDecision::denied("network approval was not applied")
                }
            };
        } else if matches!(resolved, PendingApprovalDecision::Deny)
            && !decision_was_network_policy_amendment
        {
            telemetry_decision = ReviewDecision::denied("network approval was not applied");
        }
        turn_context.session_telemetry.tool_decision(
            &telemetry_tool_name,
            &telemetry_call_id,
            &telemetry_decision,
            /*source*/ None,
        );
        pending_owner.complete(resolved);

        resolved.to_network_decision()
    }
}

pub(crate) fn build_blocked_request_observer(
    network_approval: Arc<NetworkApprovalService>,
) -> Arc<dyn BlockedRequestObserver> {
    network_approval
        .shared_ingress_registered
        .store(true, Ordering::Release);
    Arc::new(move |blocked: BlockedRequest| {
        let network_approval = Arc::clone(&network_approval);
        async move {
            record_network_sandbox_violation(&blocked);
            network_approval.record_blocked_request(blocked).await;
        }
    })
}

pub(crate) fn build_network_policy_decider(
    network_approval: Arc<NetworkApprovalService>,
    network_policy_decider_session: Arc<RwLock<std::sync::Weak<Session>>>,
) -> Arc<dyn NetworkPolicyDecider> {
    Arc::new(move |request: NetworkPolicyRequest| {
        let network_approval = Arc::clone(&network_approval);
        let network_policy_decider_session = Arc::clone(&network_policy_decider_session);
        async move {
            let Some(session) = network_policy_decider_session.read().await.upgrade() else {
                return NetworkDecision::ask("not_allowed");
            };
            network_approval
                .handle_inline_policy_request(session, request)
                .await
        }
    })
}

pub(crate) async fn begin_network_approval(
    session: &Arc<Session>,
    turn: &TurnContext,
    environments: &TurnEnvironmentSnapshot,
    managed_network_active: bool,
    spec: Option<NetworkApprovalSpec>,
) -> Result<Option<ActiveNetworkApproval>, ToolError> {
    let NetworkApprovalSpec {
        network,
        trigger,
        tool_name,
        command,
        environment_id,
        permission_profile,
        network_policy,
    } = match spec {
        Some(spec) => spec,
        None => return Ok(None),
    };
    if !managed_network_active {
        return Ok(None);
    }

    let fallback_policy_decider = network_policy.as_ref().map(|_| {
        build_network_policy_decider(
            Arc::clone(&session.services.network_approval),
            Arc::new(RwLock::new(Arc::downgrade(session))),
        )
    });
    let registration_id = Uuid::new_v4().to_string();
    let environment = environments
        .turn_environments()
        .find(|environment| environment.selection.environment_id == environment_id);
    let executor_owns_proxy = network_policy.is_some()
        && turn.config.permissions.network.is_none()
        && environment.is_some_and(|environment| environment.environment().is_remote());
    let Some(proxy) = execution_network_proxy(
        session,
        turn,
        environment,
        network,
        &environment_id,
        &permission_profile,
        network_policy.as_ref(),
        &registration_id,
        fallback_policy_decider,
    )
    .await?
    else {
        return Ok(None);
    };
    let cancellation_token = CancellationToken::new();
    let registration = session
        .services
        .network_approval
        .register_call(ActiveNetworkApprovalCall {
            registration_id: registration_id.clone(),
            turn_id: turn.sub_id.clone(),
            root_turn_id: turn.turn_metadata_state.root_turn_id(),
            trigger,
            tool_name,
            command,
            environment_id,
            permission_profile,
            environments: environments.clone(),
            cancellation_token: cancellation_token.clone(),
        });

    Ok(Some(ActiveNetworkApproval {
        registration,
        cancellation_token,
        execution_proxy: NetworkApprovalProxy {
            proxy,
            shared_ingress_for_remote: executor_owns_proxy
                .then(|| Arc::clone(&session.services.network_approval.shared_ingress_registered)),
        },
    }))
}

/// Resolve the issuing environment's network policy under controller requirements and
/// return a proxy with unique execution attribution. Does not register an approval flow.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn execution_network_proxy(
    session: &Session,
    turn: &TurnContext,
    environment: Option<&TurnEnvironment>,
    network: Option<NetworkProxy>,
    environment_id: &str,
    permission_profile: &PermissionProfile,
    network_policy: Option<&EnvironmentNetworkPolicy>,
    registration_id: &str,
    fallback_policy_decider: Option<Arc<dyn NetworkPolicyDecider>>,
) -> Result<Option<NetworkProxy>, ToolError> {
    let controller = turn.config.permissions.network.as_ref();
    let owner_spec = network_policy
        .map(|policy| {
            // Resolve owner policy once, where the command's actual enforcing proxy is built.
            NetworkProxySpec::for_environment(
                controller,
                policy,
                permission_profile,
                session.services.exec_policy.current().as_ref(),
                environment.map_or(
                    codex_network_proxy::LocalBindingPolicy::DefaultFalse,
                    |environment| {
                        crate::windows_sandbox::local_binding_policy_for_sandbox(
                            environment.config().windows_sandbox_type,
                            environment.executor_platform_os.as_deref(),
                        )
                    },
                ),
            )
        })
        .transpose()
        .map_err(|error| {
            ToolError::Rejected(format!(
                "failed to resolve environment network policy: {error}"
            ))
        })?;
    let network = if let Some(owner_spec) = owner_spec.as_ref() {
        if controller.is_some() {
            network
                .or_else(|| {
                    session
                        .services
                        .network_proxy
                        .load_full()
                        .map(|controller| controller.proxy())
                })
                .ok_or_else(|| {
                    ToolError::Rejected(
                        "environment network policy requires its configured controller proxy"
                            .to_string(),
                    )
                })?
        } else {
            // This carrier never listens: the executor starts the real per-command proxy.
            let executor_os = Platform::from_platform_os(
                environment.and_then(|environment| environment.executor_platform_os.as_deref()),
            );
            let state = owner_spec
                .build_state_with_audit_metadata(
                    session.services.network_proxy_audit_metadata.clone(),
                    executor_os,
                    codex_network_proxy::LocalBindingPolicy::DefaultFalse,
                )
                .map_err(|error| {
                    ToolError::Rejected(format!(
                        "failed to build environment network policy: {error}"
                    ))
                })?;
            NetworkProxy::builder()
                .state(Arc::new(state))
                .managed_by_codex(/*managed_by_codex*/ false)
                .build()
                .await
                .map_err(|error| {
                    ToolError::Rejected(format!(
                        "failed to build execution-scoped network proxy: {error}"
                    ))
                })?
        }
    } else if let Some(network) = network {
        network
    } else {
        return Ok(None);
    };
    let environment_policy = owner_spec.map(|spec| spec.environment_policy());
    let attribution_token = Uuid::new_v4().to_string();
    let execution_proxy = network
        .for_execution(
            environment_id,
            registration_id,
            attribution_token,
            environment_policy,
            fallback_policy_decider,
        )
        .map_err(|err| {
            ToolError::Codex(CodexErr::Io(io::Error::other(format!(
                "failed to create execution-scoped network proxy: {err}"
            ))))
        })?;
    Ok(Some(execution_proxy))
}

/// Resolve a proxy launch against the executor's capabilities, failing closed if required.
pub(crate) async fn remote_network_proxy_launch(
    environment: &TurnEnvironment,
    network: &NetworkProxy,
    turn: &TurnContext,
) -> Result<(RemoteNetworkProxyLaunchConfig, RemoteCredentialMasking), ToolError> {
    let network_proxy = environment
        .environment()
        .info()
        .await
        .map_err(|err| {
            ToolError::Codex(CodexErr::Io(io::Error::other(format!(
                "failed to query exec-server capabilities: {err}"
            ))))
        })?
        .capabilities
        .network_proxy();
    let credential_masking = if turn.config.features.enabled(Feature::CredentialMasking) {
        network_proxy.credential_masking
    } else {
        RemoteCredentialMasking::Disabled
    };
    let launch = network
        .remote_launch_config(
            crate::windows_sandbox::local_binding_policy_for_sandbox(
                environment.config().windows_sandbox_type,
                environment.executor_platform_os.as_deref(),
            ),
            credential_masking,
        )
        .await
        .map_err(|err| ToolError::Codex(CodexErr::Io(io::Error::other(err))))?;
    if launch.proxy.enabled && !network_proxy.launch {
        return Err(ToolError::Rejected(
            "selected exec-server does not support executor-local network proxy launches"
                .to_string(),
        ));
    }
    Ok((launch, credential_masking))
}

pub(crate) fn finish_deferred_network_approval(
    deferred: Option<DeferredNetworkApproval>,
) -> Result<(), ToolError> {
    let Some(deferred) = deferred else {
        return Ok(());
    };
    deferred.finish()
}

#[cfg(test)]
#[path = "network_approval_tests.rs"]
mod tests;
