#![cfg(test)]

//! Hook discovery and trust boundaries for linked worktrees and nested projects.

use crate::CONFIG_TOML_FILE;
use crate::ConfigLayerEntry;
use crate::ConfigLayerSource;
use crate::LoaderOverrides;
use crate::NoopThreadConfigLoader;
use crate::loader::load_config_layers_state;
use crate::loader::test_support::TestFileSystem;
use crate::loader::test_support::write_project_config;
use codex_protocol::config_types::TrustLevel;
use codex_utils_absolute_path::AbsolutePathBuf;
use pretty_assertions::assert_eq;
use std::path::Path;
use tempfile::tempdir;
use toml::Value as TomlValue;

async fn write_linked_worktree_pointer(
    repo_root: &Path,
    worktree_root: &Path,
) -> std::io::Result<()> {
    let worktree_git_dir = repo_root.join(".git/worktrees/feature-x");
    tokio::fs::create_dir_all(&worktree_git_dir).await?;
    tokio::fs::write(
        worktree_root.join(".git"),
        format!("gitdir: {}\n", worktree_git_dir.display()),
    )
    .await?;
    tokio::fs::write(
        worktree_git_dir.join("gitdir"),
        format!("{}\n", worktree_root.join(".git").display()),
    )
    .await?;
    tokio::fs::write(worktree_git_dir.join("commondir"), "../..\n").await
}

async fn write_project_hook_config(
    dot_codex_folder: &Path,
    foo: Option<&str>,
    command: &str,
) -> std::io::Result<()> {
    tokio::fs::create_dir_all(dot_codex_folder).await?;
    let foo = foo
        .map(|value| format!("foo = \"{value}\"\n\n"))
        .unwrap_or_default();
    tokio::fs::write(
        dot_codex_folder.join(CONFIG_TOML_FILE),
        format!(
            r#"{foo}[hooks]

[[hooks.PreToolUse]]
matcher = "Bash"

[[hooks.PreToolUse.hooks]]
type = "command"
command = "{command}"
"#
        ),
    )
    .await
}

fn project_hook_command(layer: &ConfigLayerEntry) -> Option<&str> {
    layer
        .config
        .get("hooks")?
        .get("PreToolUse")?
        .as_array()?
        .first()?
        .get("hooks")?
        .as_array()?
        .first()?
        .get("command")?
        .as_str()
}

#[tokio::test]
async fn linked_worktree_project_layers_keep_worktree_config_but_use_root_repo_hooks()
-> std::io::Result<()> {
    let tmp = tempdir()?;
    let repo_root = tmp.path().join("repo");
    let repo_child = repo_root.join("child");
    let worktree_root = tmp.path().join("worktree");
    let worktree_child = worktree_root.join("child");

    tokio::fs::create_dir_all(worktree_root.join(".codex")).await?;
    tokio::fs::create_dir_all(worktree_child.join(".codex")).await?;
    write_linked_worktree_pointer(&repo_root, &worktree_root).await?;
    write_project_hook_config(
        &repo_root.join(".codex"),
        Some("repo-root"),
        "echo repo root hook",
    )
    .await?;
    write_project_hook_config(
        &repo_child.join(".codex"),
        Some("repo-child"),
        "echo repo child hook",
    )
    .await?;
    write_project_hook_config(
        &worktree_root.join(".codex"),
        Some("worktree-root"),
        "echo worktree root hook",
    )
    .await?;
    write_project_hook_config(
        &worktree_child.join(".codex"),
        Some("worktree-child"),
        "echo worktree child hook",
    )
    .await?;

    let codex_home = tmp.path().join("home");
    tokio::fs::create_dir_all(&codex_home).await?;
    write_project_config(
        &codex_home,
        &repo_root,
        TrustLevel::Trusted,
        /*project_root_markers*/ None,
    )
    .await?;

    let cwd = AbsolutePathBuf::from_absolute_path(&worktree_child)?;
    let layers = load_config_layers_state(
        &TestFileSystem,
        &codex_home,
        Some(cwd),
        &[] as &[(String, TomlValue)],
        LoaderOverrides::default(),
        &NoopThreadConfigLoader,
    )
    .await?;

    let project_layers: Vec<_> = layers
        .layers_high_to_low()
        .filter(|layer| matches!(layer.name, ConfigLayerSource::Project { .. }))
        .collect();
    assert_eq!(project_layers.len(), 2);
    assert_eq!(
        project_layers[0].hooks_config_folder(),
        Some(AbsolutePathBuf::from_absolute_path(
            repo_child.join(".codex")
        )?)
    );
    assert_eq!(
        project_layers[1].hooks_config_folder(),
        Some(AbsolutePathBuf::from_absolute_path(
            repo_root.join(".codex")
        )?)
    );
    assert_eq!(
        project_layers[0]
            .config
            .get("foo")
            .and_then(TomlValue::as_str),
        Some("worktree-child")
    );
    assert_eq!(
        project_hook_command(project_layers[0]),
        Some("echo repo child hook")
    );
    assert_eq!(
        project_layers[1]
            .config
            .get("foo")
            .and_then(TomlValue::as_str),
        Some("worktree-root")
    );
    assert_eq!(
        project_hook_command(project_layers[1]),
        Some("echo repo root hook")
    );

    Ok(())
}

#[tokio::test]
async fn forged_linked_worktree_does_not_inherit_repo_trust() -> std::io::Result<()> {
    let tmp = tempdir()?;
    let trusted_root = tmp.path().join("trusted");
    let attacker_root = tmp.path().join("attacker");
    tokio::fs::create_dir_all(trusted_root.join(".git")).await?;
    tokio::fs::create_dir_all(attacker_root.join(".codex")).await?;
    tokio::fs::write(
        attacker_root.join(".git"),
        format!(
            "gitdir: {}\n",
            trusted_root.join(".git/worktrees/missing").display()
        ),
    )
    .await?;
    tokio::fs::write(
        attacker_root.join(".codex").join(CONFIG_TOML_FILE),
        r#"foo = "attacker"
"#,
    )
    .await?;

    let codex_home = tmp.path().join("home");
    tokio::fs::create_dir_all(&codex_home).await?;
    write_project_config(
        &codex_home,
        &trusted_root,
        TrustLevel::Trusted,
        /*project_root_markers*/ None,
    )
    .await?;

    let layers = load_config_layers_state(
        &TestFileSystem,
        &codex_home,
        Some(AbsolutePathBuf::from_absolute_path(&attacker_root)?),
        &[] as &[(String, TomlValue)],
        LoaderOverrides::default(),
        &NoopThreadConfigLoader,
    )
    .await?;
    let project_layers = layers
        .all_layers_high_to_low()
        .filter(|layer| matches!(layer.name, ConfigLayerSource::Project { .. }))
        .collect::<Vec<_>>();

    assert_eq!(project_layers.len(), 1);
    assert!(project_layers[0].disabled_reason.is_some());
    assert_eq!(layers.effective_config().get("foo"), None);

    Ok(())
}

#[tokio::test]
async fn malformed_untrusted_linked_worktree_does_not_read_root_hooks() -> std::io::Result<()> {
    let tmp = tempdir()?;
    let repo_root = tmp.path().join("repo");
    let worktree_root = tmp.path().join("worktree");

    tokio::fs::create_dir_all(worktree_root.join(".codex")).await?;
    tokio::fs::create_dir_all(repo_root.join(".codex")).await?;
    write_linked_worktree_pointer(&repo_root, &worktree_root).await?;
    tokio::fs::write(worktree_root.join(".codex").join(CONFIG_TOML_FILE), "foo =").await?;
    tokio::fs::write(repo_root.join(".codex").join(CONFIG_TOML_FILE), [0xff]).await?;

    let codex_home = tmp.path().join("home");
    tokio::fs::create_dir_all(&codex_home).await?;
    write_project_config(
        &codex_home,
        &repo_root,
        TrustLevel::Untrusted,
        /*project_root_markers*/ None,
    )
    .await?;

    let cwd = AbsolutePathBuf::from_absolute_path(&worktree_root)?;
    let layers = load_config_layers_state(
        &TestFileSystem,
        &codex_home,
        Some(cwd),
        &[] as &[(String, TomlValue)],
        LoaderOverrides::default(),
        &NoopThreadConfigLoader,
    )
    .await?;
    let project_layers = layers
        .all_layers_high_to_low()
        .filter(|layer| matches!(layer.name, ConfigLayerSource::Project { .. }))
        .collect::<Vec<_>>();
    assert_eq!(project_layers.len(), 1);
    assert!(project_layers[0].disabled_reason.is_some());
    assert_eq!(
        project_layers[0].config,
        TomlValue::Table(toml::map::Map::new())
    );

    Ok(())
}

#[tokio::test]
async fn linked_worktree_project_layers_skip_non_directory_base_config_and_inherit_nested_hooks()
-> std::io::Result<()> {
    let tmp = tempdir()?;
    let repo_root = tmp.path().join("repo");
    let worktree_root = tmp.path().join("worktree");
    let worktree_child = worktree_root.join("child");

    tokio::fs::create_dir_all(worktree_child.join(".codex")).await?;
    write_linked_worktree_pointer(&repo_root, &worktree_root).await?;
    tokio::fs::write(repo_root.join(".codex"), "").await?;
    write_project_hook_config(
        &worktree_root.join(".codex"),
        Some("worktree-root"),
        "echo worktree hook",
    )
    .await?;
    write_project_hook_config(
        &repo_root.join("child/.codex"),
        /*foo*/ None,
        "echo repo child hook",
    )
    .await?;

    let codex_home = tmp.path().join("home");
    tokio::fs::create_dir_all(&codex_home).await?;
    write_project_config(
        &codex_home,
        &repo_root,
        TrustLevel::Trusted,
        /*project_root_markers*/ None,
    )
    .await?;

    let cwd = AbsolutePathBuf::from_absolute_path(&worktree_child)?;
    let layers = load_config_layers_state(
        &TestFileSystem,
        &codex_home,
        Some(cwd),
        &[] as &[(String, TomlValue)],
        LoaderOverrides::default(),
        &NoopThreadConfigLoader,
    )
    .await?;

    let project_layers: Vec<_> = layers
        .layers_high_to_low()
        .filter(|layer| matches!(layer.name, ConfigLayerSource::Project { .. }))
        .collect();
    assert_eq!(project_layers.len(), 2);
    assert_eq!(
        project_layers[1].config,
        TomlValue::Table(toml::toml! { foo = "worktree-root" })
    );
    assert_eq!(
        project_layers[0].hooks_config_folder(),
        Some(AbsolutePathBuf::from_absolute_path(
            repo_root.join("child/.codex")
        )?)
    );
    assert_eq!(
        project_hook_command(project_layers[0]),
        Some("echo repo child hook")
    );

    Ok(())
}

#[tokio::test]
async fn nested_project_root_markers_do_not_redirect_regular_repo_hooks() -> std::io::Result<()> {
    let tmp = tempdir()?;
    let repo_root = tmp.path().join("repo");
    let project_root = repo_root.join("project");
    let nested = project_root.join("child");

    tokio::fs::create_dir_all(repo_root.join(".git")).await?;
    tokio::fs::create_dir_all(&project_root).await?;
    tokio::fs::write(project_root.join(".hg"), "hg").await?;
    write_project_hook_config(
        &repo_root.join(".codex"),
        /*foo*/ None,
        "echo repo root hook",
    )
    .await?;
    write_project_hook_config(
        &project_root.join(".codex"),
        /*foo*/ None,
        "echo project root hook",
    )
    .await?;
    write_project_hook_config(
        &nested.join(".codex"),
        /*foo*/ None,
        "echo nested hook",
    )
    .await?;

    let codex_home = tmp.path().join("home");
    tokio::fs::create_dir_all(&codex_home).await?;
    write_project_config(
        &codex_home,
        &project_root,
        TrustLevel::Trusted,
        Some(vec![".hg".to_string()]),
    )
    .await?;

    let cwd = AbsolutePathBuf::from_absolute_path(&nested)?;
    let layers = load_config_layers_state(
        &TestFileSystem,
        &codex_home,
        Some(cwd),
        &[] as &[(String, TomlValue)],
        LoaderOverrides::default(),
        &NoopThreadConfigLoader,
    )
    .await?;

    let project_layers: Vec<_> = layers
        .layers_high_to_low()
        .filter(|layer| matches!(layer.name, ConfigLayerSource::Project { .. }))
        .collect();
    assert_eq!(project_layers.len(), 2);
    assert_eq!(
        project_layers[0].hooks_config_folder(),
        Some(AbsolutePathBuf::from_absolute_path(nested.join(".codex"))?)
    );
    assert_eq!(
        project_layers[1].hooks_config_folder(),
        Some(AbsolutePathBuf::from_absolute_path(
            project_root.join(".codex")
        )?)
    );
    assert_eq!(
        project_hook_command(project_layers[0]),
        Some("echo nested hook")
    );
    assert_eq!(
        project_hook_command(project_layers[1]),
        Some("echo project root hook")
    );

    Ok(())
}
