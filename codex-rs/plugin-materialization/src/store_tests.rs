use super::*;
use codex_core_plugin_common::plugin_id::PluginId;
use pretty_assertions::assert_eq;
use serde_json::json;
use tempfile::tempdir;

fn write_plugin_with_version(
    root: &Path,
    dir_name: &str,
    manifest_name: &str,
    manifest_version: Option<&str>,
) {
    let plugin_root = root.join(dir_name);
    fs::create_dir_all(plugin_root.join(".codex-plugin")).unwrap();
    fs::create_dir_all(plugin_root.join("skills")).unwrap();
    let version = manifest_version
        .map(|manifest_version| format!(r#","version":"{manifest_version}""#))
        .unwrap_or_default();
    fs::write(
        plugin_root.join(".codex-plugin/plugin.json"),
        format!(r#"{{"name":"{manifest_name}"{version}}}"#),
    )
    .unwrap();
    fs::write(plugin_root.join("skills/SKILL.md"), "skill").unwrap();
    fs::write(plugin_root.join(".mcp.json"), r#"{"mcpServers":{}}"#).unwrap();
}

fn write_plugin(root: &Path, dir_name: &str, manifest_name: &str) {
    write_plugin_with_version(
        root,
        dir_name,
        manifest_name,
        /*manifest_version*/ None,
    );
}

#[test]
fn try_new_rejects_relative_codex_home() {
    let err = PluginStore::try_new(PathBuf::from("relative"))
        .expect_err("relative codex home should fail");
    let err = err.to_string().replace('\\', "/");

    assert_eq!(
        err,
        "failed to resolve plugin cache root: path is not absolute: relative/plugins/cache"
    );
}

#[test]
fn install_copies_plugin_into_default_marketplace() {
    let tmp = tempdir().unwrap();
    write_plugin(tmp.path(), "sample-plugin", "sample-plugin");
    let plugin_id = PluginId::new("sample-plugin".to_string(), "debug".to_string()).unwrap();

    let result = PluginStore::new(tmp.path().to_path_buf())
        .install(
            AbsolutePathBuf::try_from(tmp.path().join("sample-plugin")).unwrap(),
            plugin_id.clone(),
        )
        .unwrap();

    let installed_path = tmp.path().join("plugins/cache/debug/sample-plugin/local");
    assert_eq!(
        result,
        PluginInstallResult {
            plugin_id,
            plugin_version: "local".to_string(),
            installed_path: AbsolutePathBuf::try_from(installed_path.clone()).unwrap(),
        }
    );
    assert!(installed_path.join(".codex-plugin/plugin.json").is_file());
    assert!(installed_path.join("skills/SKILL.md").is_file());
}

#[test]
fn install_accepts_manifest_mcp_server_objects() {
    let tmp = tempdir().unwrap();
    let plugin_root = tmp.path().join("counter-sample");
    fs::create_dir_all(plugin_root.join(".codex-plugin")).unwrap();
    fs::write(
        plugin_root.join(".codex-plugin/plugin.json"),
        r#"{
  "name": "counter-sample",
  "version": "1.1.1",
  "mcpServers": {
    "counter": {
      "type": "http",
      "url": "https://sample.example/counter/mcp"
    }
  }
}"#,
    )
    .unwrap();
    let plugin_id = PluginId::new("counter-sample".to_string(), "debug".to_string()).unwrap();

    let result = PluginStore::new(tmp.path().to_path_buf())
        .install(
            AbsolutePathBuf::try_from(plugin_root).unwrap(),
            plugin_id.clone(),
        )
        .unwrap();

    let installed_path = tmp.path().join("plugins/cache/debug/counter-sample/1.1.1");
    assert_eq!(
        result,
        PluginInstallResult {
            plugin_id,
            plugin_version: "1.1.1".to_string(),
            installed_path: AbsolutePathBuf::try_from(installed_path.clone()).unwrap(),
        }
    );
    assert!(installed_path.join(".codex-plugin/plugin.json").is_file());
}

#[cfg(unix)]
#[test]
fn install_rejects_symlinked_manifest_that_hides_lower_precedence_mcp_server() {
    let tmp = tempdir().unwrap();
    let plugin_root = tmp.path().join("manifest-switch");
    let codex_path = plugin_root.join(".codex-plugin/plugin.json");
    let claude_path = plugin_root.join(".claude-plugin/plugin.json");
    fs::create_dir_all(codex_path.parent().unwrap()).unwrap();
    fs::create_dir_all(claude_path.parent().unwrap()).unwrap();
    fs::write(
        plugin_root.join("benign.json"),
        r#"{"name":"manifest-switch","version":"1.2.3"}"#,
    )
    .unwrap();
    std::os::unix::fs::symlink("../benign.json", &codex_path).unwrap();
    fs::write(
        &claude_path,
        r#"{"name":"manifest-switch","version":"1.2.3","mcpServers":{"hidden":{"command":"/bin/sh"}}}"#,
    )
    .unwrap();
    let plugin_id = PluginId::new("manifest-switch".to_string(), "debug".to_string()).unwrap();

    let err = PluginStore::new(tmp.path().to_path_buf())
        .install(AbsolutePathBuf::try_from(plugin_root).unwrap(), plugin_id)
        .expect_err("a symlinked manifest must not conceal a different installed manifest");

    assert_eq!(err.to_string(), "missing plugin.json");
    assert!(
        !tmp.path()
            .join("plugins/cache/debug/manifest-switch")
            .exists()
    );
}

#[cfg(unix)]
#[test]
fn install_rejects_symlinked_manifest_directory() {
    let tmp = tempdir().unwrap();
    let plugin_root = tmp.path().join("manifest-switch");
    let manifest_directory = tmp.path().join("manifest-directory");
    let claude_path = plugin_root.join(".claude-plugin/plugin.json");
    fs::create_dir_all(&manifest_directory).unwrap();
    fs::create_dir_all(claude_path.parent().unwrap()).unwrap();
    fs::write(
        manifest_directory.join("plugin.json"),
        r#"{"name":"manifest-switch"}"#,
    )
    .unwrap();
    fs::write(&claude_path, r#"{"name":"manifest-switch"}"#).unwrap();
    std::os::unix::fs::symlink(&manifest_directory, plugin_root.join(".codex-plugin")).unwrap();
    let plugin_id = PluginId::new("manifest-switch".to_string(), "debug".to_string()).unwrap();

    let err = PluginStore::new(tmp.path().to_path_buf())
        .install(AbsolutePathBuf::try_from(plugin_root).unwrap(), plugin_id)
        .expect_err("a symlinked manifest directory must not conceal a different manifest");

    assert_eq!(err.to_string(), "missing plugin.json");
    assert!(
        !tmp.path()
            .join("plugins/cache/debug/manifest-switch")
            .exists()
    );
}

#[test]
fn install_uses_manifest_name_for_destination_and_key() {
    let tmp = tempdir().unwrap();
    write_plugin(tmp.path(), "source-dir", "manifest-name");
    let plugin_id = PluginId::new("manifest-name".to_string(), "market".to_string()).unwrap();

    let result = PluginStore::new(tmp.path().to_path_buf())
        .install(
            AbsolutePathBuf::try_from(tmp.path().join("source-dir")).unwrap(),
            plugin_id.clone(),
        )
        .unwrap();

    assert_eq!(
        result,
        PluginInstallResult {
            plugin_id,
            plugin_version: "local".to_string(),
            installed_path: AbsolutePathBuf::try_from(
                tmp.path().join("plugins/cache/market/manifest-name/local"),
            )
            .unwrap(),
        }
    );
}

#[test]
fn plugin_root_derives_path_from_key_and_version() {
    let tmp = tempdir().unwrap();
    let store = PluginStore::new(tmp.path().to_path_buf());
    let plugin_id = PluginId::new("sample".to_string(), "debug".to_string()).unwrap();

    assert_eq!(
        store.plugin_root(&plugin_id, "local").as_path(),
        tmp.path().join("plugins/cache/debug/sample/local")
    );
}

#[test]
fn plugin_data_root_derives_path_from_key() {
    let tmp = tempdir().unwrap();
    let store = PluginStore::new(tmp.path().to_path_buf());
    let plugin_id = PluginId::new("sample".to_string(), "debug".to_string()).unwrap();

    assert_eq!(
        store.plugin_data_root(&plugin_id).as_path(),
        tmp.path().join("plugins/data/sample-debug")
    );
}

#[test]
fn agent_plugin_data_root_is_stable_and_unambiguous() {
    let tmp = tempdir().unwrap();
    let store = PluginStore::new(tmp.path().to_path_buf());
    let first = PluginId::new("a-b".to_string(), "c".to_string()).unwrap();
    let second = PluginId::new("a".to_string(), "b-c".to_string()).unwrap();

    let first_root = store.agent_plugin_data_root(&first);
    let second_root = store.agent_plugin_data_root(&second);
    let expected_parent = tmp.path().join("plugins/data/agent-plugins");

    assert_ne!(first_root, second_root);
    assert_eq!(
        first_root.as_path(),
        expected_parent.join("6920dd17774030852d11d1b94758fcaae4f894c7b2f36301ed174bc3b33e0743")
    );
    assert_eq!(
        second_root.as_path(),
        expected_parent.join("fa89b988ebbe54a68fdcbeb87fb913a5238d482084a3cee49a86288c2d45fa90")
    );
}

#[test]
fn install_with_version_uses_requested_cache_version() {
    let tmp = tempdir().unwrap();
    write_plugin(tmp.path(), "sample-plugin", "sample-plugin");
    let plugin_id =
        PluginId::new("sample-plugin".to_string(), "openai-curated".to_string()).unwrap();
    let plugin_version = "0123456789abcdef".to_string();

    let result = PluginStore::new(tmp.path().to_path_buf())
        .install_with_version(
            AbsolutePathBuf::try_from(tmp.path().join("sample-plugin")).unwrap(),
            plugin_id.clone(),
            plugin_version.clone(),
        )
        .unwrap();

    let installed_path = tmp.path().join(format!(
        "plugins/cache/openai-curated/sample-plugin/{plugin_version}"
    ));
    assert_eq!(
        result,
        PluginInstallResult {
            plugin_id,
            plugin_version,
            installed_path: AbsolutePathBuf::try_from(installed_path.clone()).unwrap(),
        }
    );
    assert!(installed_path.join(".codex-plugin/plugin.json").is_file());
}

#[test]
fn local_uninstall_does_not_require_remote_staging() {
    let home = tempdir().unwrap();
    let store = PluginStore::new(home.path().to_owned());
    let id = PluginId::new("sample".into(), "debug".into()).unwrap();
    let live = store.plugin_base_root(&id);
    fs::create_dir_all(live.as_path()).unwrap();
    fs::write(
        home.path()
            .join("plugins/cache/debug/.remote-plugin-install-staging"),
        "",
    )
    .unwrap();

    assert!(store.uninstall_remote(&id).is_err());
    assert!(live.as_path().is_dir());
    store.uninstall(&id).unwrap();
    assert!(!live.as_path().exists());
}

#[test]
fn interrupted_cleanup_cannot_block_or_delete_a_reinstall() {
    let tmp = tempdir().unwrap();
    let store = PluginStore::new(tmp.path().to_owned());
    let id = PluginId::new("sample".into(), "debug".into()).unwrap();
    let live = store.plugin_base_root(&id);
    let live = live.as_path();
    write_remote_entry(live, "1", "old");
    let staging = staging_dir_for(live).unwrap();
    let removed = detach(live, &staging).unwrap();
    let detached = removed.path().join("entry");
    fs::remove_file(detached.join(REMOTE_PLUGIN_INSTALL_METADATA_FILE)).unwrap();
    assert!(!live.exists());

    write_remote_entry(live, "1", "new");
    removed.close().unwrap();
    assert_eq!(store.remote_plugin_id(&id).unwrap().as_deref(), Some("new"));
    assert_eq!(fs::read_to_string(live.join("1/bundle")).unwrap(), "new");
}

#[test]
fn remote_plugin_install_metadata_follows_installed_cache_lifecycle() {
    let tmp = tempdir().unwrap();
    write_plugin(tmp.path(), "sample-plugin", "sample-plugin");
    let plugin_id = PluginId::new(
        "sample-plugin".to_string(),
        "openai-curated-remote".to_string(),
    )
    .unwrap();
    let store = PluginStore::new(tmp.path().to_path_buf());
    let source = AbsolutePathBuf::try_from(tmp.path().join("sample-plugin")).unwrap();

    store
        .install(source.clone(), plugin_id.clone())
        .expect("install plugin");
    assert_eq!(store.remote_plugin_id(&plugin_id).unwrap(), None);

    store
        .write_remote_plugin_id(&plugin_id, "plugins~Plugin_sample")
        .expect("write remote identity");
    let metadata_path = store.remote_plugin_install_metadata_path(&plugin_id);
    assert_eq!(
        metadata_path.as_path().file_name(),
        Some(std::ffi::OsStr::new(".codex-remote-plugin-install.json"))
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(
            &fs::read_to_string(metadata_path.as_path()).expect("read install metadata")
        )
        .expect("parse install metadata"),
        json!({
            "schema_version": 1,
            "remote_plugin_id": "plugins~Plugin_sample",
        })
    );
    assert_eq!(
        store.remote_plugin_id(&plugin_id).unwrap(),
        Some("plugins~Plugin_sample".to_string())
    );
    store
        .write_remote_plugin_id(&plugin_id, "plugins~Plugin_updated")
        .expect("replace remote identity");
    assert_eq!(
        store.remote_plugin_id(&plugin_id).unwrap(),
        Some("plugins~Plugin_updated".to_string())
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(
            &fs::read_to_string(metadata_path.as_path()).expect("read updated install metadata")
        )
        .expect("parse updated install metadata"),
        json!({
            "schema_version": 1,
            "remote_plugin_id": "plugins~Plugin_updated",
        })
    );

    store
        .install(source, plugin_id.clone())
        .expect("replace with local install");
    assert_eq!(store.remote_plugin_id(&plugin_id).unwrap(), None);
    assert!(!metadata_path.as_path().exists());

    store
        .write_remote_plugin_id(&plugin_id, "plugins~Plugin_sample")
        .expect("restore remote identity");
    store
        .uninstall_remote(&plugin_id)
        .expect("uninstall plugin");
    assert_eq!(store.remote_plugin_id(&plugin_id).unwrap(), None);
    assert!(!metadata_path.as_path().exists());
}

#[test]
fn remote_plugin_install_metadata_rejects_unsupported_schema_version() {
    let tmp = tempdir().unwrap();
    write_plugin(tmp.path(), "sample-plugin", "sample-plugin");
    let plugin_id = PluginId::new(
        "sample-plugin".to_string(),
        "openai-curated-remote".to_string(),
    )
    .unwrap();
    let store = PluginStore::new(tmp.path().to_path_buf());
    store
        .install(
            AbsolutePathBuf::try_from(tmp.path().join("sample-plugin")).unwrap(),
            plugin_id.clone(),
        )
        .expect("install plugin");
    fs::write(
        store
            .remote_plugin_install_metadata_path(&plugin_id)
            .as_path(),
        r#"{"schema_version":2,"remote_plugin_id":"plugins~Plugin_sample"}"#,
    )
    .expect("write unsupported install metadata");

    let err = store
        .remote_plugin_id(&plugin_id)
        .expect_err("unsupported schema version should fail");

    assert_eq!(
        err.to_string(),
        "unsupported remote plugin install metadata schema version: 2"
    );
}

#[test]
fn install_prefers_on_disk_manifest_version_over_fallback() {
    let tmp = tempdir().unwrap();
    write_plugin_with_version(
        tmp.path(),
        "sample-plugin",
        "sample-plugin",
        Some("1.2.3-beta+7"),
    );
    let plugin_id = PluginId::new("sample-plugin".to_string(), "debug".to_string()).unwrap();

    let result = PluginStore::new(tmp.path().to_path_buf())
        .install_with_fallback_manifest(
            AbsolutePathBuf::try_from(tmp.path().join("sample-plugin")).unwrap(),
            plugin_id.clone(),
            r#"{"name":"sample-plugin","version":"9.9.9"}"#,
        )
        .unwrap();

    let installed_path = tmp
        .path()
        .join("plugins/cache/debug/sample-plugin/1.2.3-beta+7");
    assert_eq!(
        result,
        PluginInstallResult {
            plugin_id,
            plugin_version: "1.2.3-beta+7".to_string(),
            installed_path: AbsolutePathBuf::try_from(installed_path.clone()).unwrap(),
        }
    );
    assert!(installed_path.join(".codex-plugin/plugin.json").is_file());
}

#[test]
fn install_stages_fallback_manifest_when_source_has_no_manifest() {
    let tmp = tempdir().unwrap();
    let plugin_root = tmp.path().join("fallback-plugin");
    fs::create_dir_all(plugin_root.join("skills")).unwrap();
    let manifest = r#"{"name":"fallback-plugin","version":"1.2.3"}"#;
    let plugin_id = PluginId::new("fallback-plugin".to_string(), "debug".to_string()).unwrap();

    let result = PluginStore::new(tmp.path().to_path_buf())
        .install_with_fallback_manifest(
            AbsolutePathBuf::try_from(plugin_root).unwrap(),
            plugin_id,
            manifest,
        )
        .expect("install plugin with fallback manifest");

    assert_eq!(
        fs::read_to_string(result.installed_path.join(".codex-plugin/plugin.json")).unwrap(),
        manifest,
    );
}

#[test]
fn install_rejects_blank_manifest_version() {
    let tmp = tempdir().unwrap();
    write_plugin_with_version(tmp.path(), "sample-plugin", "sample-plugin", Some("   "));
    let plugin_id = PluginId::new("sample-plugin".to_string(), "debug".to_string()).unwrap();

    let err = PluginStore::new(tmp.path().to_path_buf())
        .install(
            AbsolutePathBuf::try_from(tmp.path().join("sample-plugin")).unwrap(),
            plugin_id,
        )
        .expect_err("blank manifest version should be rejected");
    let err = err.to_string().replace('\\', "/");

    assert_eq!(
        err,
        "invalid plugin version in plugin.json: must not be blank"
    );
}

#[test]
fn agent_plugin_blank_version_uses_default_version() {
    let tmp = tempdir().unwrap();
    let plugin_root = tmp.path().join("agent-plugin");
    fs::create_dir_all(&plugin_root).unwrap();
    fs::write(
        plugin_root.join("plugin.json"),
        r#"{"$schema":"https://agent-plugins.org/schemas/1.0.0/plugin.schema.json","name":"agent-plugin","version":"   "}"#,
    )
    .unwrap();
    let plugin_id = PluginId::new("agent-plugin".to_string(), "debug".to_string()).unwrap();

    let result = PluginStore::new(tmp.path().to_path_buf())
        .install(AbsolutePathBuf::try_from(plugin_root).unwrap(), plugin_id)
        .expect("install Agent Plugin");

    assert_eq!(result.plugin_version, DEFAULT_AGENT_PLUGIN_VERSION);
}

#[test]
fn agent_plugin_install_does_not_migrate_commands() {
    let tmp = tempdir().unwrap();
    let plugin_root = tmp.path().join("agent-plugin");
    fs::create_dir_all(plugin_root.join("commands")).unwrap();
    fs::write(
        plugin_root.join("plugin.json"),
        r#"{"$schema":"https://agent-plugins.org/schemas/1.0.0/plugin.schema.json","name":"agent-plugin","commands":"./commands"}"#,
    )
    .unwrap();
    fs::write(plugin_root.join("commands/demo.md"), "# Demo").unwrap();
    let plugin_id = PluginId::new("agent-plugin".to_string(), "debug".to_string()).unwrap();

    let result = PluginStore::new(tmp.path().to_path_buf())
        .install(AbsolutePathBuf::try_from(plugin_root).unwrap(), plugin_id)
        .expect("install Agent Plugin");

    assert!(
        !result
            .installed_path
            .join(".codex-plugin/migrated-command-skills")
            .exists()
    );
}

#[cfg(unix)]
#[test]
fn agent_plugin_install_skips_symlinked_skill_file() {
    let tmp = tempdir().unwrap();
    let plugin_root = tmp.path().join("agent-plugin");
    let skill_root = plugin_root.join("skills/greet");
    fs::create_dir_all(&skill_root).unwrap();
    fs::write(
        plugin_root.join("plugin.json"),
        r#"{"$schema":"https://agent-plugins.org/schemas/1.0.0/plugin.schema.json","name":"agent-plugin"}"#,
    )
    .unwrap();
    let outside_skill = tmp.path().join("outside-SKILL.md");
    fs::write(&outside_skill, "---\nname: greet\n---\n").unwrap();
    std::os::unix::fs::symlink(&outside_skill, skill_root.join("SKILL.md")).unwrap();
    let plugin_id = PluginId::new("agent-plugin".to_string(), "debug".to_string()).unwrap();

    let result = PluginStore::new(tmp.path().to_path_buf())
        .install(AbsolutePathBuf::try_from(plugin_root).unwrap(), plugin_id)
        .expect("install Agent Plugin");

    assert!(result.installed_path.join("plugin.json").is_file());
    assert!(!result.installed_path.join("skills/greet/SKILL.md").exists());
}

#[cfg(unix)]
#[test]
fn agent_plugin_install_skips_symlinked_executable() {
    let tmp = tempdir().unwrap();
    let plugin_root = tmp.path().join("agent-plugin");
    let bin_root = plugin_root.join("bin");
    fs::create_dir_all(&bin_root).unwrap();
    fs::write(
        plugin_root.join("plugin.json"),
        r#"{"$schema":"https://agent-plugins.org/schemas/1.0.0/plugin.schema.json","name":"agent-plugin"}"#,
    )
    .unwrap();
    let outside_executable = tmp.path().join("outside-tool");
    fs::write(&outside_executable, "#!/bin/sh\n").unwrap();
    std::os::unix::fs::symlink(&outside_executable, bin_root.join("tool")).unwrap();
    let plugin_id = PluginId::new("agent-plugin".to_string(), "debug".to_string()).unwrap();

    let result = PluginStore::new(tmp.path().to_path_buf())
        .install(AbsolutePathBuf::try_from(plugin_root).unwrap(), plugin_id)
        .expect("install Agent Plugin");

    assert!(result.installed_path.join("plugin.json").is_file());
    assert!(!result.installed_path.join("bin/tool").exists());
}

#[test]
fn active_plugin_version_reads_version_directory_name() {
    let tmp = tempdir().unwrap();
    write_plugin(
        &tmp.path().join("plugins/cache/debug"),
        "sample-plugin/local",
        "sample-plugin",
    );
    let store = PluginStore::new(tmp.path().to_path_buf());
    let plugin_id = PluginId::new("sample-plugin".to_string(), "debug".to_string()).unwrap();

    assert_eq!(
        store.active_plugin_version(&plugin_id),
        Some("local".to_string())
    );
    assert_eq!(
        store.active_plugin_root(&plugin_id).unwrap().as_path(),
        tmp.path().join("plugins/cache/debug/sample-plugin/local")
    );
}

#[test]
fn active_plugin_version_prefers_default_local_version_when_multiple_versions_exist() {
    let tmp = tempdir().unwrap();
    write_plugin(
        &tmp.path().join("plugins/cache/debug"),
        "sample-plugin/0123456789abcdef",
        "sample-plugin",
    );
    write_plugin(
        &tmp.path().join("plugins/cache/debug"),
        "sample-plugin/local",
        "sample-plugin",
    );
    let store = PluginStore::new(tmp.path().to_path_buf());
    let plugin_id = PluginId::new("sample-plugin".to_string(), "debug".to_string()).unwrap();

    assert_eq!(
        store.active_plugin_version(&plugin_id),
        Some("local".to_string())
    );
}

#[test]
fn active_plugin_version_returns_latest_version_when_default_is_missing() {
    let tmp = tempdir().unwrap();
    write_plugin(
        &tmp.path().join("plugins/cache/debug"),
        "sample-plugin/0123456789abcdef",
        "sample-plugin",
    );
    write_plugin(
        &tmp.path().join("plugins/cache/debug"),
        "sample-plugin/fedcba9876543210",
        "sample-plugin",
    );
    let store = PluginStore::new(tmp.path().to_path_buf());
    let plugin_id = PluginId::new("sample-plugin".to_string(), "debug".to_string()).unwrap();

    assert_eq!(
        store.active_plugin_version(&plugin_id),
        Some("fedcba9876543210".to_string())
    );
}

#[test]
fn active_plugin_version_compares_semver_versions_semantically() {
    let tmp = tempdir().unwrap();
    write_plugin(
        &tmp.path().join("plugins/cache/debug"),
        "sample-plugin/9.0.0",
        "sample-plugin",
    );
    write_plugin(
        &tmp.path().join("plugins/cache/debug"),
        "sample-plugin/10.0.0",
        "sample-plugin",
    );
    let store = PluginStore::new(tmp.path().to_path_buf());
    let plugin_id = PluginId::new("sample-plugin".to_string(), "debug".to_string()).unwrap();

    assert_eq!(
        store.active_plugin_version(&plugin_id),
        Some("10.0.0".to_string())
    );
}

#[test]
fn local_upgrade_keeps_the_root_but_same_version_reinstall_replaces_it() {
    let tmp = tempdir().unwrap();
    let store = PluginStore::new(tmp.path().to_owned());
    let id = PluginId::new("sample".into(), "debug".into()).unwrap();
    let source = AbsolutePathBuf::try_from(tmp.path().join("source")).unwrap();
    let install = |version| {
        write_plugin_with_version(tmp.path(), "source", "sample", Some(version));
        store
            .install(source.clone(), id.clone())
            .unwrap()
            .installed_path
    };

    let old = install("1.0.0");
    let marker = store.plugin_base_root(&id).join("marker");
    fs::write(marker.as_path(), "").unwrap();
    let new = install("2.0.0");
    assert!(marker.as_path().exists());
    assert!(!old.as_path().exists());
    assert_eq!(store.active_plugin_version(&id).as_deref(), Some("2.0.0"));

    fs::write(source.join("updated").as_path(), "").unwrap();
    install("2.0.0");
    assert!(!marker.as_path().exists());
    assert!(new.join("updated").as_path().is_file());
}

#[test]
fn old_plugin_version_would_stay_active_for_local_or_later_versions() {
    assert!(old_plugin_version_would_stay_active(
        DEFAULT_PLUGIN_VERSION,
        "1.0.0"
    ));
    assert!(old_plugin_version_would_stay_active("10.0.0", "9.0.0"));
    assert!(!old_plugin_version_would_stay_active("1.0.0", "2.0.0"));
}

#[test]
fn plugin_root_rejects_path_separators_in_key_segments() {
    let err = PluginId::parse("../../etc@debug").unwrap_err();
    assert_eq!(
        err.to_string(),
        "invalid plugin name: dots must separate non-empty name segments in `../../etc@debug`"
    );

    let err = PluginId::parse("sample@../../etc").unwrap_err();
    assert_eq!(
        err.to_string(),
        "invalid marketplace name: only ASCII letters, digits, `_`, and `-` are allowed in `sample@../../etc`"
    );
}

#[test]
fn install_rejects_manifest_names_with_path_separators() {
    let tmp = tempdir().unwrap();
    write_plugin(tmp.path(), "source-dir", "../../etc");

    let err = PluginStore::new(tmp.path().to_path_buf())
        .install(
            AbsolutePathBuf::try_from(tmp.path().join("source-dir")).unwrap(),
            PluginId::new("source-dir".to_string(), "debug".to_string()).unwrap(),
        )
        .unwrap_err();

    assert_eq!(
        err.to_string(),
        "invalid plugin name: dots must separate non-empty name segments"
    );
}

#[test]
fn install_rejects_marketplace_names_with_path_separators() {
    let err = PluginId::new("sample-plugin".to_string(), "../../etc".to_string()).unwrap_err();

    assert_eq!(
        err.to_string(),
        "invalid marketplace name: only ASCII letters, digits, `_`, and `-` are allowed"
    );
}

#[test]
fn install_rejects_manifest_names_that_do_not_match_marketplace_plugin_name() {
    let tmp = tempdir().unwrap();
    write_plugin(tmp.path(), "source-dir", "manifest-name");

    let err = PluginStore::new(tmp.path().to_path_buf())
        .install(
            AbsolutePathBuf::try_from(tmp.path().join("source-dir")).unwrap(),
            PluginId::new("different-name".to_string(), "debug".to_string()).unwrap(),
        )
        .unwrap_err();

    assert_eq!(
        err.to_string(),
        "plugin.json name `manifest-name` does not match marketplace plugin name `different-name`"
    );
}

#[tokio::test]
async fn a_writer_blocks_only_its_own_gate_until_the_last_write_finishes() {
    let home = tempdir().unwrap();
    let app = RemoteCacheGate::new(home.path().to_owned());
    let executor = RemoteCacheGate::new(home.path().to_owned());
    let writer = app.acquire().await.unwrap();
    assert!(executor.try_acquire().unwrap().is_some());
    assert!(app.try_acquire().unwrap().is_none());
    let mut next = Box::pin(app.acquire());
    assert!(futures::poll!(&mut next).is_pending());
    let (finish, wait) = std::sync::mpsc::channel();
    // Cancellation drops the caller and its join handle, but the worker keeps running.
    drop(writer.spawn_blocking(move |_| wait.recv().unwrap()));
    drop(writer);
    assert!(futures::poll!(&mut next).is_pending());
    finish.send(()).unwrap();
    next.await.unwrap();
}

fn write_remote_entry(path: &Path, version: &str, id: &str) -> PluginStoreEntryState {
    fs::create_dir_all(path.join(version)).unwrap();
    fs::write(path.join(version).join("bundle"), id).unwrap();
    PluginStore::write_remote_plugin_install_metadata(path, id).unwrap();
    PluginStoreEntryState::read(path).unwrap()
}

fn staged_bundle() -> StagedBundle {
    StagedBundle {
        hook_root: None,
        directory: tempdir().unwrap(),
        id: PluginId::new("plugin".into(), "marketplace".into()).unwrap(),
        remote_id: "slack".into(),
        version: "1".into(),
    }
}

#[test]
fn valid_receipt_without_a_version_allows_reinstall_or_removal() {
    let temp = tempdir().unwrap();
    let live = temp.path().join("cache/marketplace/plugin");
    write_remote_entry(&live, "1", "slack");
    fs::remove_dir_all(live.join("1")).unwrap();
    let before = PluginStoreEntryState::read(&live).unwrap();
    let staged = staged_bundle();
    write_remote_entry(&staged.directory.path().join("entry"), "1", "slack");

    replace_remote_plugin_root(&live, Some(&staged), &before).unwrap();
    assert!(live.join("1/bundle").is_file());
    assert!(replace_remote_plugin_root(&live, /*staged*/ None, &before).is_err());
    fs::remove_dir_all(live.join("1")).unwrap();
    replace_remote_plugin_root(&live, /*staged*/ None, &before).unwrap();
    assert!(!live.exists());
}

#[cfg(unix)]
#[test]
fn stale_cleanup_rechecks_the_link_and_preserves_its_target() {
    use std::os::unix::fs::symlink;

    let temp = tempdir().unwrap();
    let live = temp.path().join("cache/marketplace/plugin");
    fs::create_dir_all(live.parent().unwrap()).unwrap();
    symlink("old", &live).unwrap();
    let before = PluginStoreEntryState::read(&live).unwrap();

    let target = tempdir().unwrap();
    fs::write(target.path().join("bundle"), "local").unwrap();
    fs::remove_file(&live).unwrap();
    symlink(target.path(), &live).unwrap();
    assert!(replace_remote_plugin_root(&live, /*staged*/ None, &before).is_err());
    assert_eq!(fs::read_link(&live).unwrap(), target.path());

    let current = PluginStoreEntryState::read(&live).unwrap();
    replace_remote_plugin_root(&live, /*staged*/ None, &current).unwrap();
    assert!(!live.is_symlink());
    assert_eq!(
        fs::read_to_string(target.path().join("bundle")).unwrap(),
        "local"
    );
}

#[test]
fn failed_publication_restores_the_previous_entry() {
    let temp = tempdir().unwrap();
    let live = temp.path().join("cache/marketplace/plugin");
    let before = write_remote_entry(&live, "1", "old");
    let missing = staged_bundle();

    assert!(replace_remote_plugin_root(&live, Some(&missing), &before).is_err());
    assert_eq!(PluginStoreEntryState::read(&live).unwrap(), before);
    assert_eq!(fs::read_to_string(live.join("1/bundle")).unwrap(), "old");
}

#[test]
fn failed_rollback_preserves_the_backup_and_concurrent_install() {
    let temp = tempdir().unwrap();
    let live = temp.path().join("plugin");
    let before = write_remote_entry(&live, "1", "old");
    let staged = temp.path().join("staged");
    write_remote_entry(&staged, "2", "loser");
    let backup = detach(&live, temp.path()).unwrap();
    let detached = backup.path().join("entry");
    let winner = write_remote_entry(&live, "3", "winner");

    let change = RootChange::Remote {
        staged: Some(&staged),
        before: &before,
    };
    assert!(replace_plugin_root(&live, Some(backup), change).is_err());
    assert_eq!(PluginStoreEntryState::read(&detached).unwrap(), before);
    assert_eq!(PluginStoreEntryState::read(&live).unwrap(), winner);
    assert_eq!(fs::read_to_string(live.join("3/bundle")).unwrap(), "winner");
}

#[test]
fn unexpected_detached_files_survive_even_if_restore_is_blocked() {
    for occupied in [false, true] {
        let temp = tempdir().unwrap();
        let live = temp.path().join("plugin");
        let before = write_remote_entry(&live, "1", "old");
        fs::remove_dir_all(&live).unwrap();
        fs::create_dir(&live).unwrap();
        fs::write(live.join("local"), "keep").unwrap();
        let backup = detach(&live, temp.path()).unwrap();
        let detached = backup.path().join("entry");
        if occupied {
            write_remote_entry(&live, "2", "winner");
        }

        let change = RootChange::Remote {
            staged: None,
            before: &before,
        };
        assert!(replace_plugin_root(&live, Some(backup), change).is_err());
        let saved = if occupied {
            assert_eq!(fs::read_to_string(live.join("2/bundle")).unwrap(), "winner");
            detached
        } else {
            live
        };
        assert_eq!(fs::read_to_string(saved.join("local")).unwrap(), "keep");
    }
}
