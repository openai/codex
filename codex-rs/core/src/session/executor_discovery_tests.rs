#![cfg(test)]
//! Checks when discovery may sync plugins for the entire executor session.

use super::DiscoveryPass;
use super::ReconciliationPolicy;
use codex_exec_server::EnvironmentCapabilities;
use codex_exec_server::ExecutorPluginReconciliation::Background;
use codex_exec_server::ExecutorPluginReconciliation::Blocking;
use codex_exec_server::ExecutorPluginReconciliation::Disabled;
use codex_features::Feature;
use codex_features::Features;

#[test]
fn skills_only_discovery_skips_sync_even_when_session_sync_is_enabled() {
    let mut features = Features::default();
    features.enable(Feature::Plugins);
    features.enable(Feature::ExecutorPluginReconciliation);
    let policy = ReconciliationPolicy::from_features(&features);
    let mut capabilities = EnvironmentCapabilities::default();
    for pass in [DiscoveryPass::Prewarm, DiscoveryPass::Session] {
        assert!(policy.mode(&capabilities, pass) == Disabled);
    }

    capabilities.plugin_reconcile = true;
    assert!(policy.mode(&capabilities, DiscoveryPass::Prewarm) == Blocking);
    assert!(policy.mode(&capabilities, DiscoveryPass::Session) == Background);
    assert!(policy.mode(&capabilities, DiscoveryPass::SkillsOnly) == Disabled);

    for feature in [Feature::Plugins, Feature::ExecutorPluginReconciliation] {
        let mut limited = features.clone();
        limited.disable(feature);
        let policy = ReconciliationPolicy::from_features(&limited);
        for pass in [DiscoveryPass::Prewarm, DiscoveryPass::Session] {
            assert!(policy.mode(&capabilities, pass) == Disabled);
        }
    }
}
