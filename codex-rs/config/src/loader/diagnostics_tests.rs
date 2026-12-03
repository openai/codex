#![cfg(test)]

//! Source locations, errors and warnings reported while loading configuration.

use super::load_config_layers_state;
use super::project_trust_key;
use crate::CONFIG_TOML_FILE;
use crate::ConfigError;
use crate::ConfigLayerSource;
use crate::ConfigLoadError;
use crate::LoaderOverrides;
use crate::config_error_from_ignored_toml_fields;
use crate::config_error_from_toml;
use crate::config_toml::ConfigToml;
use crate::diagnostics::first_layer_config_error_from_entries;
use crate::loader::test_support::TestFileSystem;
use crate::loader::test_support::load_layers;
use crate::state::ConfigLayerEntry;
use codex_utils_absolute_path::AbsolutePathBuf;
use pretty_assertions::assert_eq;
use tempfile::tempdir;
use toml::Value as TomlValue;

fn config_error_from_io(err: &std::io::Error) -> &ConfigError {
    err.get_ref()
        .and_then(|err| err.downcast_ref::<ConfigLoadError>())
        .map(ConfigLoadError::config_error)
        .expect("expected ConfigLoadError")
}

#[tokio::test]
async fn returns_config_error_for_invalid_user_config_toml() {
    let tmp = tempdir().expect("tempdir");
    let contents = r#"model = "gpt-4"
invalid = ["#;
    let config_path = tmp.path().join(CONFIG_TOML_FILE);
    std::fs::write(&config_path, contents).expect("write config");

    let cwd = AbsolutePathBuf::try_from(tmp.path()).expect("cwd");
    let err = load_layers(
        tmp.path(),
        cwd,
        LoaderOverrides::without_managed_config_for_tests(),
    )
    .await
    .expect_err("expected error");

    let config_error = config_error_from_io(&err);
    let expected_toml_error = toml::from_str::<TomlValue>(contents).expect_err("parse error");
    let expected_config_error = config_error_from_toml(&config_path, contents, expected_toml_error);
    assert_eq!(config_error, &expected_config_error);
}

#[tokio::test]
async fn returns_config_error_for_invalid_managed_config_toml() {
    let tmp = tempdir().expect("tempdir");
    let managed_path = tmp.path().join("managed_config.toml");
    let contents = r#"model = "gpt-4"
invalid = ["#;
    std::fs::write(&managed_path, contents).expect("write managed config");

    let overrides = LoaderOverrides::with_managed_config_path_for_tests(managed_path.clone());

    let cwd = AbsolutePathBuf::try_from(tmp.path()).expect("cwd");
    let err = load_layers(tmp.path(), cwd, overrides)
        .await
        .expect_err("expected error");

    let config_error = config_error_from_io(&err);
    let expected_toml_error = toml::from_str::<TomlValue>(contents).expect_err("parse error");
    let expected_config_error =
        config_error_from_toml(&managed_path, contents, expected_toml_error);
    assert_eq!(config_error, &expected_config_error);
}

#[test]
fn strict_config_points_to_unknown_nested_key() {
    let tmp = tempdir().expect("tempdir");
    let contents = r#"[mcp_servers.local]
command = "echo"
unknown_key = true"#;
    let config_path = tmp.path().join(CONFIG_TOML_FILE);
    std::fs::write(&config_path, contents).expect("write config");

    let error = config_error_from_ignored_toml_fields::<ConfigToml>(&config_path, contents)
        .expect("unknown field error");

    assert_eq!(
        error.message,
        "unknown configuration field `mcp_servers.local.unknown_key`"
    );
    assert_eq!(error.range.start.line, 3);
    assert_eq!(error.range.start.column, 1);
}

#[test]
fn schema_error_points_to_feature_value() {
    let tmp = tempdir().expect("tempdir");
    let contents = r#"[features]
collaboration_modes = "true""#;
    let config_path = tmp.path().join(CONFIG_TOML_FILE);
    std::fs::write(&config_path, contents).expect("write config");

    let _guard = codex_utils_absolute_path::AbsolutePathBufGuard::new(tmp.path());
    let error = crate::config_error_from_typed_toml(&config_path, contents).expect("schema error");

    let value_line = contents.lines().nth(1).expect("value line");
    let value_column = value_line.find("\"true\"").expect("value") + 1;
    assert_eq!(error.range.start.line, 2);
    assert_eq!(error.range.start.column, value_column);
}

#[tokio::test]
async fn project_diagnostic_uses_the_current_file_and_ignores_its_provider() -> anyhow::Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join(CONFIG_TOML_FILE);
    let layer = ConfigLayerEntry::new(
        ConfigLayerSource::Project {
            dot_codex_folder: AbsolutePathBuf::from_absolute_path(dir.path())?,
        },
        TomlValue::Table(Default::default()),
    );
    std::fs::write(
        &path,
        "ignored_setting = true\n[tui]\nstatus_line_provider = 42\nvim_mode_default = 43\n",
    )?;
    let error = first_layer_config_error_from_entries(&[layer])
        .await
        .expect("invalid vim setting");
    assert_eq!((error.path, error.range.start.line), (path, 4));
    assert!(error.message.contains("43"), "{}", error.message);
    Ok(())
}

#[tokio::test]
async fn multi_agent_warns_for_explicit_user_and_project_settings() -> std::io::Result<()> {
    let home = tempdir()?;
    let workspace = tempdir()?;
    let cwd = AbsolutePathBuf::try_from(workspace.path())?;
    let trust_key = TomlValue::String(project_trust_key(workspace.path()));
    let project_config_dir = workspace.path().join(".codex");
    std::fs::create_dir(&project_config_dir)?;
    let session_flags = [(
        "features.multi_agent".to_string(),
        TomlValue::Boolean(false),
    )];
    for (user, project, flags, warn) in [
        ("", "", session_flags.as_slice(), false),
        ("[features]\nmulti_agent = false", "", &[], true),
        (
            "",
            "[features]\nmulti_agent = true",
            session_flags.as_slice(),
            true,
        ),
    ] {
        std::fs::write(
            home.path().join(CONFIG_TOML_FILE),
            format!("[projects.{trust_key}]\ntrust_level = 'trusted'\n{user}"),
        )?;
        std::fs::write(project_config_dir.join(CONFIG_TOML_FILE), project)?;
        let stack = load_config_layers_state(
            &TestFileSystem,
            home.path(),
            Some(cwd.clone()),
            flags,
            LoaderOverrides::without_managed_config_for_tests(),
            &crate::NoopThreadConfigLoader,
        )
        .await?;
        let warned = stack
            .startup_warnings()
            .unwrap_or_default()
            .iter()
            .any(|warning| {
                warning.contains(
                    "`[features].multi_agent` is deprecated. It still controls the V1 fallback.",
                )
            });
        assert_eq!(
            (
                stack.effective_config()["features"]["multi_agent"].as_bool(),
                warned
            ),
            (Some(false), warn),
            "user={user:?}, project={project:?}"
        );
    }
    Ok(())
}
