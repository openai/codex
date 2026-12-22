//! Exercises installed-package and fixed skill location prewarming on real filesystem fixtures.

use pretty_assertions::assert_eq;
use std::path::Path;

use codex_utils_path_uri::PathUri;

use super::CapabilityLocation;
use super::CapabilityLocationRequest;
use super::InstalledPlugin;
use super::prewarm_locations;
use crate::LocalFileSystem;

pub(crate) const MANIFEST: &str = r#"{"name":"demo","version":"1.10.0"}"#;

pub(crate) fn request(root: &Path) -> anyhow::Result<CapabilityLocationRequest> {
    for path in ["codex", "home", "project", "etc/codex"] {
        std::fs::create_dir_all(root.join(path))?;
    }
    Ok(CapabilityLocationRequest {
        codex_home: PathUri::from_host_native_path(root.join("codex"))?,
        user_home: Some(PathUri::from_host_native_path(root.join("home"))?),
        system_skills_root: Some(PathUri::from_host_native_path(
            root.join("etc/codex/skills"),
        )?),
    })
}

pub(crate) fn write(root: &Path, relative: &str, contents: &str) -> anyhow::Result<()> {
    let path = root.join(relative);
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("test fixture path has no parent"))?;
    std::fs::create_dir_all(parent)?;
    std::fs::write(path, contents)?;
    Ok(())
}

#[tokio::test]
async fn prewarming_resolves_global_locations_without_cwd_or_config() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let request = request(temp.path())?;
    // Prewarming must not read configuration.
    write(temp.path(), "codex/config.toml", "invalid TOML [")?;
    for root in [
        "codex/skills",
        "home/.agents/skills",
        "etc/codex/skills",
        "project/.agents/skills",
    ] {
        write(temp.path(), &format!("{root}/demo/SKILL.md"), "unparsed")?;
    }
    for version in ["1.9.0", "1.10.0"] {
        write(
            temp.path(),
            &format!("codex/plugins/cache/team/demo/{version}/.codex-plugin/plugin.json"),
            MANIFEST,
        )?;
    }
    write(
        temp.path(),
        "codex/plugins/cache/team/.remote-plugin-install-staging/.plugin-install-1/entry/2.0.0/.codex-plugin/plugin.json",
        MANIFEST,
    )?;
    #[cfg(unix)]
    std::os::unix::fs::symlink("team", temp.path().join("codex/plugins/cache/.hidden"))?;
    let metadata = "codex/plugins/cache/team/demo/.codex-remote-plugin-install.json";
    let valid_receipt = r#"{"schema_version":1,"remote_plugin_id":"plugins~demo"}"#;
    write(temp.path(), metadata, valid_receipt)?;
    let locations = prewarm_locations(&LocalFileSystem::unsandboxed(), &request).await?;
    let mut actual = locations.locations;
    actual.sort_unstable_by_key(|location| location.root.to_string());
    let mut expected = vec![CapabilityLocation {
        root: request.codex_home.join("plugins/cache/team/demo/1.10.0")?,
        standalone_root_id: None,
        plugin: Some(InstalledPlugin {
            id: "demo@team".to_string(),
            version: "1.10.0".to_string(),
            remote_plugin_id: Some("plugins~demo".to_string()),
        }),
    }];
    for (id, root) in [
        ("codex-home-skills", "codex/skills"),
        ("user-agent-skills", "home/.agents/skills"),
        ("system-skills", "etc/codex/skills"),
    ] {
        expected.push(CapabilityLocation {
            root: PathUri::from_host_native_path(temp.path().join(root))?,
            standalone_root_id: Some(id.to_string()),
            plugin: None,
        });
    }
    expected.sort_unstable_by_key(|location| location.root.to_string());
    assert_eq!(actual, expected);
    assert!(locations.warnings.is_empty());

    let oversized_receipt = format!(
        "{valid_receipt}{}",
        " ".repeat(
            codex_core_plugin_common::installed::MAX_REMOTE_INSTALL_METADATA_BYTES as usize + 1
                - valid_receipt.len()
        ),
    );
    let oversized_id =
        "x".repeat(codex_core_plugin_common::installed::MAX_REMOTE_PLUGIN_ID_BYTES + 1);
    let long_id_receipt = valid_receipt.replace("plugins~demo", &oversized_id);
    for contents in ["invalid JSON", &oversized_receipt, &long_id_receipt] {
        write(temp.path(), metadata, contents)?;
        let locations = prewarm_locations(&LocalFileSystem::unsandboxed(), &request).await?;
        assert!(locations.warnings.iter().any(|warning| {
            warning.contains("could not read remote installation metadata for demo@team")
        }));
        assert!(
            locations
                .locations
                .iter()
                .all(|location| location.plugin.is_none())
        );
    }
    #[cfg(unix)]
    {
        let receipt = temp.path().join(metadata);
        std::fs::remove_file(&receipt)?;
        write(temp.path(), "receipt", valid_receipt)?;
        std::os::unix::fs::symlink(temp.path().join("receipt"), receipt)?;
        let locations = prewarm_locations(&LocalFileSystem::unsandboxed(), &request).await?;
        assert!(
            locations
                .locations
                .iter()
                .all(|location| location.plugin.is_none())
        );
        assert_eq!(locations.warnings.len(), 1);
    }
    // Missing remote metadata is valid for locally installed plugins.
    std::fs::remove_file(temp.path().join(metadata))?;
    let locations = prewarm_locations(&LocalFileSystem::unsandboxed(), &request).await?;
    assert!(locations.warnings.is_empty());
    assert!(locations.locations.iter().any(|location| {
        location
            .plugin
            .as_ref()
            .is_some_and(|plugin| plugin.id == "demo@team" && plugin.remote_plugin_id.is_none())
    }));

    // An unreadable receipt must leave other plugins and standalone skills available.
    write(
        temp.path(),
        "codex/plugins/cache/team/blocked/1.0.0/.codex-plugin/plugin.json",
        r#"{"name":"blocked","version":"1.0.0"}"#,
    )?;
    let blocked = "codex/plugins/cache/team/blocked/.codex-remote-plugin-install.json";
    #[cfg(windows)]
    let _locked = {
        use std::os::windows::fs::OpenOptionsExt;

        write(temp.path(), blocked, valid_receipt)?;
        std::fs::File::options()
            .read(true)
            .share_mode(0)
            .open(temp.path().join(blocked))?
    };
    #[cfg(not(windows))]
    write(temp.path(), blocked, "invalid JSON")?;
    let partial = prewarm_locations(&LocalFileSystem::unsandboxed(), &request).await?;
    assert_eq!(partial.locations, locations.locations);
    assert_eq!(partial.warnings.len(), 1);
    assert!(partial.warnings[0].contains("blocked@team"));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let directory = temp.path().join("codex/plugins/cache/team");
        let permissions = std::fs::metadata(&directory)?.permissions();
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o000))?;
        let result = prewarm_locations(&LocalFileSystem::unsandboxed(), &request).await;
        std::fs::set_permissions(&directory, permissions)?;
        assert!(
            result.is_err(),
            "cache traversal failure must not retain partial locations"
        );
    }
    Ok(())
}
