#![cfg(test)]

//! Config errors retain their source file and point at the failing TOML field.

use crate::CONFIG_TOML_FILE;
use crate::ConfigError;
use crate::ConfigLoadError;
use crate::LoaderOverrides;
use crate::NoopThreadConfigLoader;
use crate::config_error_from_ignored_toml_fields;
use crate::config_error_from_toml;
use crate::config_toml::ConfigToml;
use crate::loader::load_config_layers_state;
use crate::loader::test_support::TestFileSystem;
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
    let err = load_config_layers_state(
        &TestFileSystem,
        tmp.path(),
        Some(cwd),
        &[] as &[(String, TomlValue)],
        LoaderOverrides::without_managed_config_for_tests(),
        &NoopThreadConfigLoader,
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
    let err = load_config_layers_state(
        &TestFileSystem,
        tmp.path(),
        Some(cwd),
        &[] as &[(String, TomlValue)],
        overrides,
        &NoopThreadConfigLoader,
    )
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
