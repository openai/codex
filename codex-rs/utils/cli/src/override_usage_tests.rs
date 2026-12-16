#![cfg(test)]

use super::OverrideUsage;
use crate::CliConfigOverrides;
use pretty_assertions::assert_eq;

#[test]
fn launch_counts_redact_dynamic_names_and_deduplicate_keys() {
    let usage = OverrideUsage::capture(&CliConfigOverrides {
        raw_overrides: vec![
            "model=private-model".into(),
            "model=another-model".into(),
            "mcp_servers.private-server.env.SECRET=private-value".into(),
        ],
    })
    .unwrap();
    let mut keys = Vec::new();
    let mut launches = 0;
    usage.record(
        /*analytics_enabled*/ None,
        "resume",
        "auto_start",
        |_, tags| {
            assert!(tags.contains(&("sole_daemon_exclusion", "auto_start")));
            if let Some((_, key)) = tags.iter().find(|(name, _)| *name == "key") {
                keys.push(key.to_string());
            } else {
                launches += 1;
            }
        },
    );
    assert_eq!(launches, 1);
    assert_eq!(keys, ["mcp_servers._.env._", "model"]);
    assert_eq!(usage.explicit_entries(), 3);
    usage.record(Some(false), "resume", "auto_start", |_, _| {
        panic!("analytics opt-out must suppress all override metrics");
    });
}

#[test]
fn aliases_count_as_one_canonical_field() {
    let key = "agents.max_concurrent_threads_per_session";
    let usage = OverrideUsage::capture(&CliConfigOverrides {
        raw_overrides: vec!["agents={max_threads=4}".into(), format!("{key}=4")],
    })
    .unwrap();
    assert_eq!(usage.explicit_entries(), 2);
    assert_eq!(usage.keys, super::BTreeSet::from([key.to_string()]));
}

#[test]
fn tui_migration_hint_groups_only_explicit_migrating_keys() {
    let mut overrides = CliConfigOverrides {
        raw_overrides: vec!["personality=pragmatic".into()],
    };
    assert_eq!(
        OverrideUsage::capture(&overrides)
            .unwrap()
            .tui_migration_hint(),
        None
    );
    overrides.raw_overrides.extend([
        "agents={enabled=true}".into(),
        "log_dir=private-path".into(),
        "memories={use_memories=true,generate_memories=false}".into(),
        "memories.use_memories=false".into(),
    ]);
    let usage = OverrideUsage::capture(&overrides).unwrap();
    assert_eq!(
        usage.tui_migration_hint().as_deref(),
        Some(
            "-c/--config is deprecated for agents.enabled, memories.use_memories, log_dir. Save defaults in config.toml. Use an absolute path for log_dir. Relative paths start in the folder containing config.toml."
        )
    );
}

#[test]
fn tui_model_hint_recommends_model_flag_for_new_conversations() {
    let usage = OverrideUsage::capture(&CliConfigOverrides {
        raw_overrides: vec!["model=private-model".into(), "model=another-model".into()],
    })
    .unwrap();
    assert_eq!(
        usage.tui_migration_hint().as_deref(),
        Some("-c/--config is deprecated for model. Use --model <MODEL> for new conversations.")
    );
}
