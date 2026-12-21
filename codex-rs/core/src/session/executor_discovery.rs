//! Core shares discovery across turns. Only environment preparation waits for reconciliation.
//! In-flight readers may keep their inventories; invalidation applies to the next lookup.
//! Prewarming bounds discovery before readiness without publishing MCP state or failing startup.

use super::Session;
use super::TurnContext;
use super::turn_context::TurnEnvironment;
use crate::McpRefreshReason;
use crate::config::Config;
use crate::environment_selection::TurnEnvironmentSnapshot;
use codex_exec_server::DiscoverV2CapabilitiesRequest;
use codex_exec_server::EnvironmentCapabilities;
use codex_exec_server::ExecServerError;
use codex_exec_server::ExecutorCapabilityDiscoveryV2Cache;
use codex_exec_server::ExecutorCapabilityDiscoveryV2Snapshot;
use codex_exec_server::ExecutorPluginReconciliation;
use codex_exec_server::supports_capability_discovery_v2;
use codex_features::Feature;
use codex_features::Features;
use std::sync::Arc;
use std::time::Duration;

const DISCOVERY_PREWARM_TIMEOUT: Duration = Duration::from_secs(5);

/// Skips executor inventories and capability-root discovery for a thread.
/// Insert into `StartThreadOptions::thread_extension_init` before starting the thread.
pub(crate) struct SkipExecutorCapabilityDiscovery;

/// Environment attachments prewarm without access to the session config.
#[derive(Clone)]
pub(crate) struct ExecutorDiscoveryPrewarm {
    cache: Arc<ExecutorCapabilityDiscoveryV2Cache>,
    reconciliation: ReconciliationPolicy,
}

#[derive(Clone, Copy)]
enum DiscoveryPass {
    Prewarm,
    Session,
    SkillsOnly,
}

#[derive(Clone, Copy)]
struct ReconciliationPolicy {
    enabled: bool,
}

impl ReconciliationPolicy {
    fn from_features(features: &Features) -> Self {
        Self {
            enabled: features.enabled(Feature::Plugins)
                && features.enabled(Feature::ExecutorPluginReconciliation),
        }
    }

    fn mode(
        self,
        capabilities: &EnvironmentCapabilities,
        pass: DiscoveryPass,
    ) -> ExecutorPluginReconciliation {
        if !self.enabled || !capabilities.plugin_reconcile {
            return ExecutorPluginReconciliation::Disabled;
        }
        match pass {
            DiscoveryPass::Prewarm => ExecutorPluginReconciliation::Blocking,
            DiscoveryPass::Session => ExecutorPluginReconciliation::Background,
            // Temporary file grants only affect skill discovery. Plugin sync is session-wide.
            DiscoveryPass::SkillsOnly => ExecutorPluginReconciliation::Disabled,
        }
    }
}

impl ExecutorDiscoveryPrewarm {
    pub(crate) fn new(config: &Config, cache: Arc<ExecutorCapabilityDiscoveryV2Cache>) -> Self {
        Self {
            cache,
            reconciliation: ReconciliationPolicy::from_features(&config.features),
        }
    }

    pub(crate) fn ensure_capacity(&self, minimum: usize) {
        self.cache.ensure_capacity(minimum);
    }

    pub(crate) async fn prewarm(&self, selected: &TurnEnvironment) {
        let prewarm = async {
            let Ok(info) = selected.environment().info().await else {
                tracing::warn!(
                    environment_id = selected.selection.environment_id,
                    "could not read executor discovery V2 support during prewarm"
                );
                return;
            };
            if !supports_capability_discovery_v2(&info) {
                return;
            }
            // Discovery logs failures and retains them according to its existing retry policy.
            let _ = self
                .cache
                .discover_with_reconciliation(
                    &selected.selection.environment_id,
                    selected.environment(),
                    DiscoverV2CapabilitiesRequest {
                        force_reload: false,
                        cwd: selected.cwd().clone(),
                        sandbox: Some(selected.sandbox_context(/*additional_permissions*/ None)),
                    },
                    self.reconciliation
                        .mode(&info.capabilities, DiscoveryPass::Prewarm),
                )
                .await;
        };
        if tokio::time::timeout(DISCOVERY_PREWARM_TIMEOUT, prewarm)
            .await
            .is_err()
        {
            tracing::warn!(
                environment_id = selected.selection.environment_id,
                timeout_ms = DISCOVERY_PREWARM_TIMEOUT.as_millis(),
                "executor discovery V2 prewarm timed out; continuing environment startup"
            );
        }
    }
}

impl Session {
    pub(crate) fn invalidate_executor_discovery(
        &self,
        invalidate: impl FnOnce(&ExecutorCapabilityDiscoveryV2Cache),
    ) {
        if !self.skip_executor_capability_discovery
            && let Some(cache) = self
                .services
                .thread_extension_data
                .get::<ExecutorCapabilityDiscoveryV2Cache>()
        {
            invalidate(&cache);
        }
        self.mark_mcp_runtime_dirty(McpRefreshReason::ExplicitInvalidation);
    }

    /// Acquires V2 inventories and reports changes without scheduling an MCP refresh.
    #[tracing::instrument(
        name = "capability_roots.snapshot_for_step_v2",
        skip_all,
        fields(for_skills = skill_turn.is_some())
    )]
    pub(super) async fn executor_capability_discovery_for_step_v2(
        &self,
        config: &Config,
        environments: &TurnEnvironmentSnapshot,
        skill_turn: Option<&TurnContext>,
    ) -> (Option<Vec<ExecutorCapabilityDiscoveryV2Snapshot>>, bool) {
        if self.skip_executor_capability_discovery
            || !config
                .features
                .enabled(Feature::ExecutorCapabilityDiscoveryV2)
        {
            return (None, false);
        }
        let cache = self.services.thread_extension_data.get_or_init(|| {
            ExecutorCapabilityDiscoveryV2Cache::with_telemetry(
                self.services.session_telemetry.clone(),
            )
        });
        cache.ensure_capacity(
            environments
                .turn_environments()
                .filter(|selected| selected.environment().is_remote())
                .count(),
        );
        let mut snapshots = Vec::new();
        let mut skipped_incompatible_executor = false;
        let reconciliation = ReconciliationPolicy::from_features(&config.features);
        let pass = if skill_turn.is_some() {
            DiscoveryPass::SkillsOnly
        } else {
            DiscoveryPass::Session
        };
        for selected in environments.turn_environments() {
            if !selected.environment().is_remote() {
                continue;
            }
            let environment_id = &selected.selection.environment_id;
            let info = match selected.environment().info_for_discovery().await {
                Ok(info) => info,
                Err(error) => {
                    let (phase, timeout) = match error {
                        ExecServerError::EnvironmentInfoTimedOut { timeout } => {
                            ("connection_or_cache", timeout)
                        }
                        ExecServerError::RpcTimedOut { timeout, .. } => ("rpc", timeout),
                        _ => {
                            tracing::warn!(
                                environment_id,
                                "could not read executor discovery V2 support"
                            );
                            continue;
                        }
                    };
                    self.services.session_telemetry.counter(
                        "codex.executor_discovery_v2.metadata_timeout",
                        /*inc*/ 1,
                        &[("phase", phase)],
                    );
                    tracing::warn!(
                        environment_id,
                        phase,
                        timeout_ms = timeout.as_millis(),
                        "executor discovery V2 metadata lookup timed out"
                    );
                    continue;
                }
            };
            if !supports_capability_discovery_v2(&info) {
                skipped_incompatible_executor = true;
                continue;
            }
            let request = DiscoverV2CapabilitiesRequest {
                force_reload: false,
                cwd: selected.cwd().clone(),
                sandbox: Some(self.discovery_sandbox(selected, skill_turn)),
            };
            let result = cache
                .discover_with_reconciliation(
                    environment_id,
                    selected.environment(),
                    request,
                    reconciliation.mode(&info.capabilities, pass),
                )
                .await;
            snapshots.push(ExecutorCapabilityDiscoveryV2Snapshot {
                environment_id: environment_id.clone(),
                result: result.map_err(|_| "executor discovery V2 failed".to_string()),
            });
        }
        let incompatible = snapshots.is_empty() && skipped_incompatible_executor;
        if matches!(pass, DiscoveryPass::SkillsOnly) {
            // Only session discovery updates the inventory used to invalidate MCP.
            return ((!incompatible).then_some(snapshots), false);
        }
        if incompatible {
            let changed = self
                .services
                .thread_extension_data
                .remove::<Vec<ExecutorCapabilityDiscoveryV2Snapshot>>()
                .is_some();
            return (None, changed);
        }
        let previous = self
            .services
            .thread_extension_data
            .insert(snapshots.clone());
        let inventory_changed = previous.as_ref().map_or(!snapshots.is_empty(), |previous| {
            previous.len() != snapshots.len()
                || previous
                    .iter()
                    .zip(&snapshots)
                    .any(|(previous, current)| !previous.same_discovery(current))
        });
        (Some(snapshots), inventory_changed)
    }
}

#[cfg(test)]
#[path = "executor_discovery_tests.rs"]
mod tests;
