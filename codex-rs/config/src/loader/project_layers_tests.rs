#![cfg(test)]

//! Project layer discovery, root markers and ordering relative to the user config.

use crate::CONFIG_TOML_FILE;
use crate::ConfigLayerEntry;
use crate::ConfigLayerSource;
use crate::LoaderOverrides;
use crate::loader::test_support::load_layers;
use crate::loader::test_support::write_project_config;
use codex_protocol::config_types::TrustLevel;
use codex_utils_absolute_path::AbsolutePathBuf;
use pretty_assertions::assert_eq;
use tempfile::tempdir;
use toml::Value as TomlValue;

#[test_case::test_case(".git", "gitdir: here", None; "default_git_marker")]
#[test_case::test_case(".hg", "hg", Some(vec![".hg".to_string()]); "configured_hg_marker")]
#[tokio::test]
async fn project_layers_prefer_closest_cwd(
    marker: &str,
    marker_contents: &str,
    project_root_markers: Option<Vec<String>>,
) -> std::io::Result<()> {
    let tmp = tempdir()?;
    let project_root = tmp.path().join("project");
    let nested = project_root.join("middle/child");
    let project_dot_codex = project_root.join(".codex");
    let nested_dot_codex = nested.join(".codex");
    tokio::fs::create_dir_all(&project_dot_codex).await?;
    tokio::fs::create_dir_all(&nested_dot_codex).await?;
    tokio::fs::write(project_root.join("middle/.codex"), "not a directory").await?;
    tokio::fs::write(project_root.join(marker), marker_contents).await?;
    tokio::fs::write(project_dot_codex.join(CONFIG_TOML_FILE), "foo = \"root\"\n").await?;
    tokio::fs::write(nested_dot_codex.join(CONFIG_TOML_FILE), "foo = \"child\"\n").await?;

    let codex_home = tmp.path().join("home");
    tokio::fs::create_dir_all(&codex_home).await?;
    write_project_config(
        &codex_home,
        &project_root,
        TrustLevel::Trusted,
        project_root_markers,
    )
    .await?;
    let cwd = AbsolutePathBuf::from_absolute_path(&nested)?;
    let layers = load_layers(
        &codex_home,
        cwd,
        LoaderOverrides::without_managed_config_for_tests(),
    )
    .await?;

    let project_layers: Vec<_> = layers
        .layers_high_to_low()
        .filter_map(|layer| match &layer.name {
            ConfigLayerSource::Project { dot_codex_folder } => Some(dot_codex_folder.as_path()),
            _ => None,
        })
        .collect();
    assert_eq!(
        project_layers,
        vec![nested_dot_codex.as_path(), project_dot_codex.as_path()]
    );
    assert_eq!(
        layers.effective_config().get("foo"),
        Some(&TomlValue::String("child".to_string()))
    );
    Ok(())
}

#[tokio::test]
async fn project_layer_is_added_when_dot_codex_exists_without_config_toml() -> std::io::Result<()> {
    let tmp = tempdir()?;
    let project_root = tmp.path().join("project");
    let nested = project_root.join("child");
    tokio::fs::create_dir_all(&nested).await?;
    tokio::fs::create_dir_all(project_root.join(".codex")).await?;
    tokio::fs::write(project_root.join(".git"), "gitdir: here").await?;

    let codex_home = tmp.path().join("home");
    tokio::fs::create_dir_all(&codex_home).await?;
    write_project_config(
        &codex_home,
        &project_root,
        TrustLevel::Trusted,
        /*project_root_markers*/ None,
    )
    .await?;
    let cwd = AbsolutePathBuf::from_absolute_path(&nested)?;
    let layers = load_layers(
        &codex_home,
        cwd,
        LoaderOverrides::without_managed_config_for_tests(),
    )
    .await?;

    let project_layers: Vec<_> = layers
        .layers_high_to_low()
        .filter(|layer| matches!(layer.name, ConfigLayerSource::Project { .. }))
        .collect();
    let expected_project_layer = ConfigLayerEntry::new(
        ConfigLayerSource::Project {
            dot_codex_folder: AbsolutePathBuf::from_absolute_path(project_root.join(".codex"))?,
        },
        TomlValue::Table(toml::map::Map::new()),
    );
    assert_eq!(vec![&expected_project_layer], project_layers);

    Ok(())
}

#[tokio::test]
async fn codex_home_is_not_loaded_as_project_layer_from_home_dir() -> std::io::Result<()> {
    let tmp = tempdir()?;
    let home_dir = tmp.path().join("home");
    let codex_home = home_dir.join(".codex");
    tokio::fs::create_dir_all(&codex_home).await?;
    tokio::fs::write(
        codex_home.join(CONFIG_TOML_FILE),
        r#"foo = "user"
"#,
    )
    .await?;

    let cwd = AbsolutePathBuf::from_absolute_path(&home_dir)?;
    let layers = load_layers(
        &codex_home,
        cwd,
        LoaderOverrides::without_managed_config_for_tests(),
    )
    .await?;

    let project_layers: Vec<_> = layers
        .all_layers_high_to_low()
        .filter(|layer| matches!(layer.name, ConfigLayerSource::Project { .. }))
        .collect();
    let expected: Vec<&ConfigLayerEntry> = Vec::new();
    assert_eq!(expected, project_layers);
    assert_eq!(
        layers.effective_config().get("foo"),
        Some(&TomlValue::String("user".to_string()))
    );

    Ok(())
}

#[tokio::test]
async fn codex_home_within_project_tree_is_not_double_loaded() -> std::io::Result<()> {
    let tmp = tempdir()?;
    let project_root = tmp.path().join("project");
    let nested = project_root.join("child");
    let project_dot_codex = project_root.join(".codex");
    let nested_dot_codex = nested.join(".codex");

    tokio::fs::create_dir_all(&nested_dot_codex).await?;
    tokio::fs::create_dir_all(project_root.join(".git")).await?;
    tokio::fs::write(project_root.join(".git/HEAD"), "ref: refs/heads/main\n").await?;
    tokio::fs::write(
        nested_dot_codex.join(CONFIG_TOML_FILE),
        r#"foo = "child"
"#,
    )
    .await?;

    tokio::fs::create_dir_all(&project_dot_codex).await?;
    write_project_config(
        &project_dot_codex,
        &project_root,
        TrustLevel::Trusted,
        /*project_root_markers*/ None,
    )
    .await?;
    let user_config_path = project_dot_codex.join(CONFIG_TOML_FILE);
    let user_config_contents = tokio::fs::read_to_string(&user_config_path).await?;
    tokio::fs::write(
        &user_config_path,
        format!(
            r#"foo = "user"
{user_config_contents}"#
        ),
    )
    .await?;

    let cwd = AbsolutePathBuf::from_absolute_path(&nested)?;
    let layers = load_layers(
        &project_dot_codex,
        cwd,
        LoaderOverrides::without_managed_config_for_tests(),
    )
    .await?;

    let project_layers: Vec<_> = layers
        .all_layers_high_to_low()
        .filter(|layer| matches!(layer.name, ConfigLayerSource::Project { .. }))
        .collect();

    let child_config: TomlValue = toml::from_str(
        r#"foo = "child"
"#,
    )
    .expect("parse child config");
    let expected_project_layer = ConfigLayerEntry::new(
        ConfigLayerSource::Project {
            dot_codex_folder: AbsolutePathBuf::from_absolute_path(&nested_dot_codex)?,
        },
        child_config,
    );
    assert_eq!(vec![&expected_project_layer], project_layers);
    assert_eq!(
        layers.effective_config().get("foo"),
        Some(&TomlValue::String("child".to_string()))
    );

    Ok(())
}
