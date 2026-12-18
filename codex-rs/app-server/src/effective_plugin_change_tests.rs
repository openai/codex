use super::*;
use codex_plugin::PluginId;
use pretty_assertions::assert_eq;

#[test]
fn only_workspace_listed_materializations_are_eligible() {
    let materialization =
        |name: &str,
         scope: RemotePluginScope,
         discoverability: Option<RemotePluginShareDiscoverability>| {
            RemotePluginMaterialization {
                plugin_id: PluginId::new(name.to_string(), "test".to_string())
                    .expect("valid plugin id"),
                scope,
                discoverability,
                authenticated_account_id: Some("account-123".to_string()),
                staged_hook_hashes: Default::default(),
            }
        };

    let mut materializations = vec![
        materialization(
            "eligible",
            RemotePluginScope::Workspace,
            Some(RemotePluginShareDiscoverability::Listed),
        ),
        materialization(
            "unlisted",
            RemotePluginScope::Workspace,
            Some(RemotePluginShareDiscoverability::Unlisted),
        ),
        materialization(
            "private",
            RemotePluginScope::Workspace,
            Some(RemotePluginShareDiscoverability::Private),
        ),
        materialization("workspace-missing", RemotePluginScope::Workspace, None),
        materialization("global", RemotePluginScope::Global, None),
        materialization("user", RemotePluginScope::User, None),
    ];
    let mut wrong_account = materialization(
        "wrong-account",
        RemotePluginScope::Workspace,
        Some(RemotePluginShareDiscoverability::Listed),
    );
    wrong_account.authenticated_account_id = Some("account-456".to_string());
    materializations.push(wrong_account);

    let plugins = workspace_listed_plugins(materializations, "account-123");

    assert_eq!(plugins.into_keys().collect::<Vec<_>>(), ["eligible@test"]);
}

#[test]
fn hook_trusted_hash_edit_targets_only_escaped_leaf() {
    assert_eq!(
        hook_trusted_hash_edit(r#"plugin."quoted"\path"#, "sha256:current"),
        ConfigEdit {
            key_path: r#"hooks.state."plugin.\"quoted\"\\path".trusted_hash"#.to_string(),
            value: serde_json::json!("sha256:current"),
            merge_strategy: MergeStrategy::Replace,
        }
    );
}

#[test]
fn changed_or_missing_hooks_prevent_trust_for_the_entire_bundle() {
    let staged = BTreeMap::from([
        ("start".into(), "sha256:original".into()),
        ("stop".into(), "sha256:unchanged".into()),
    ]);
    let mut live = staged.clone();
    live.insert("start".into(), "sha256:replacement".into());
    assert_eq!(verified_hook_edits(&staged, &live), None);
    live.remove("start");
    assert_eq!(verified_hook_edits(&staged, &live), None);
}
