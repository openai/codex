#![cfg(test)]

//! Selecting user and managed config files and skipping layers or rules.

#[cfg(windows)]
use super::DEFAULT_PROGRAM_DATA_DIR_WINDOWS;
#[cfg(windows)]
use super::has_local_managed_configuration_with_system_requirements_path;
#[cfg(windows)]
use super::windows_codex_system_dir;
#[cfg(windows)]
use super::windows_program_data_dir_from_known_folder;
#[cfg(windows)]
use super::windows_system_config_toml_file;
use crate::CONFIG_TOML_FILE;
use crate::ConfigLayerSource;
use crate::ConfigLoadOptions;
use crate::LoaderOverrides;
use crate::NoopThreadConfigLoader;
use crate::loader::load_config_layers_state;
use crate::loader::test_support::TestFileSystem;
use crate::loader::test_support::load_layers;
use crate::loader::test_support::write_project_config;
use crate::test_support::CloudConfigBundleFixture;
use codex_protocol::config_types::TrustLevel;
use codex_utils_absolute_path::AbsolutePathBuf;
use pretty_assertions::assert_eq;
use std::io;
#[cfg(windows)]
use std::path::Path;
#[cfg(windows)]
use std::path::PathBuf;
use tempfile::tempdir;
use toml::Value as TomlValue;

#[tokio::test]
async fn ignore_user_config_keeps_empty_user_layer() -> std::io::Result<()> {
    let tmp = tempdir().expect("tempdir");
    std::fs::write(
        tmp.path().join(CONFIG_TOML_FILE),
        r#"model = "from-user-config"
invalid = ["#,
    )
    .expect("write config");

    let cwd = AbsolutePathBuf::try_from(tmp.path()).expect("cwd");
    let layers = load_layers(
        tmp.path(),
        cwd,
        LoaderOverrides {
            ignore_user_config: true,
            ..LoaderOverrides::without_managed_config_for_tests()
        },
    )
    .await?;

    let user_layer = layers
        .get_active_user_layer()
        .expect("expected a user layer even when CODEX_HOME/config.toml is ignored");
    assert_eq!(
        user_layer.config,
        TomlValue::Table(toml::map::Map::new()),
        "expected ignored user config to preserve only layer metadata"
    );
    assert_eq!(layers.effective_config().get("model"), None);
    Ok(())
}

#[tokio::test]
async fn ignore_project_config_skips_project_discovery() -> std::io::Result<()> {
    let tmp = tempdir().expect("tempdir");
    let codex_home = tmp.path().join("home");
    let workspace = tmp.path().join("workspace");
    tokio::fs::create_dir_all(codex_home.as_path()).await?;
    tokio::fs::create_dir_all(workspace.join(".git")).await?;
    write_project_config(
        &codex_home,
        &workspace,
        TrustLevel::Trusted,
        /*project_root_markers*/ None,
    )
    .await?;
    let project_config_dir = workspace.join(".codex");
    tokio::fs::create_dir_all(&project_config_dir).await?;
    tokio::fs::write(
        project_config_dir.join(CONFIG_TOML_FILE),
        r#"model = "from-project"
invalid = ["#,
    )
    .await?;

    let cwd = AbsolutePathBuf::from_absolute_path(&workspace)?;
    let layers = load_config_layers_state(
        &TestFileSystem,
        &codex_home,
        Some(cwd),
        &[(
            "model".to_string(),
            TomlValue::String("from-session".to_string()),
        )],
        ConfigLoadOptions {
            loader_overrides: LoaderOverrides {
                ignore_project_config: true,
                ..LoaderOverrides::without_managed_config_for_tests()
            },
            cloud_config_bundle: CloudConfigBundleFixture::loader_with_enterprise_config(
                r#"review_model = "from-cloud""#,
            ),
            ..Default::default()
        },
        &NoopThreadConfigLoader,
    )
    .await?;

    assert!(
        layers
            .layers_low_to_high()
            .all(|layer| !matches!(layer.name, ConfigLayerSource::Project { .. }))
    );
    assert_eq!(
        layers.effective_config().get("model"),
        Some(&TomlValue::String("from-session".to_string()))
    );
    assert_eq!(
        layers.effective_config().get("review_model"),
        Some(&TomlValue::String("from-cloud".to_string()))
    );
    Ok(())
}

#[tokio::test]
async fn ignore_rules_marks_config_stack_for_exec_policy_rule_skip() -> std::io::Result<()> {
    let tmp = tempdir().expect("tempdir");
    let cwd = AbsolutePathBuf::try_from(tmp.path()).expect("cwd");

    let layers = load_layers(
        tmp.path(),
        cwd,
        LoaderOverrides {
            ignore_user_and_project_exec_policy_rules: true,
            ..LoaderOverrides::without_managed_config_for_tests()
        },
    )
    .await?;

    assert!(layers.ignore_user_and_project_exec_policy_rules());
    Ok(())
}

#[cfg(windows)]
#[test]
fn windows_codex_system_dir_uses_expected_suffix() {
    let expected = windows_program_data_dir_from_known_folder()
        .unwrap_or_else(|_| PathBuf::from(DEFAULT_PROGRAM_DATA_DIR_WINDOWS))
        .join("OpenAI")
        .join("Codex");
    assert_eq!(windows_codex_system_dir(), expected);
    assert!(windows_codex_system_dir().ends_with(Path::new("OpenAI").join("Codex")));
}

#[cfg(windows)]
#[test]
fn windows_system_config_toml_file_uses_expected_suffix() {
    let expected = windows_program_data_dir_from_known_folder()
        .unwrap_or_else(|_| PathBuf::from(DEFAULT_PROGRAM_DATA_DIR_WINDOWS))
        .join("OpenAI")
        .join("Codex")
        .join("config.toml");
    assert_eq!(
        windows_system_config_toml_file()
            .expect("config.toml path")
            .as_path(),
        expected.as_path()
    );
    assert!(
        windows_system_config_toml_file()
            .expect("config.toml path")
            .as_path()
            .ends_with(Path::new("OpenAI").join("Codex").join("config.toml"))
    );
}

#[cfg(windows)]
#[tokio::test]
async fn default_windows_managed_config_is_ignored_with_warning() {
    let tmp = tempdir().expect("tempdir");
    let codex_home = tmp.path().join("codex-home");
    std::fs::create_dir_all(&codex_home).expect("create codex home");
    let managed_config_path = codex_home.join("managed_config.toml");
    std::fs::write(
        &managed_config_path,
        r#"
model = "legacy-model"
approval_policy = "never"
sandbox_mode = "danger-full-access"
"#,
    )
    .expect("write default legacy managed config");
    std::fs::write(codex_home.join(CONFIG_TOML_FILE), r#"model = "user-model""#)
        .expect("write user config");

    let mut overrides = LoaderOverrides::without_managed_config_for_tests();
    overrides.managed_config_path = None;
    overrides.system_config_path = Some(tmp.path().join("system-config.toml"));
    overrides.system_requirements_path = Some(tmp.path().join("requirements.toml"));
    let stack = load_config_layers_state(
        &TestFileSystem,
        &codex_home,
        /*cwd*/ None,
        &[],
        overrides,
        &crate::NoopThreadConfigLoader,
    )
    .await
    .expect("load config layers");

    assert_eq!(
        stack.effective_config().get("model"),
        Some(&TomlValue::String("user-model".to_string()))
    );
    assert_eq!(stack.requirements_toml().allowed_approval_policies, None);
    assert_eq!(stack.requirements_toml().allowed_sandbox_modes, None);
    assert!(stack.all_layers_low_to_high().all(|layer| !matches!(
        &layer.name,
        ConfigLayerSource::LegacyManagedConfigTomlFromFile { .. }
    )));
    let expected_warnings = vec![format!(
        "Ignoring deprecated managed config file at {}; CODEX_HOME/managed_config.toml is no longer supported on Windows. Use %ProgramData%\\OpenAI\\Codex\\requirements.toml for enforced settings or config.toml for defaults.",
        managed_config_path.display()
    )];
    assert_eq!(stack.startup_warnings(), Some(expected_warnings.as_slice()));
}

#[cfg(windows)]
#[test]
fn windows_local_managed_configuration_ignores_legacy_file_but_detects_requirements() {
    let tmp = tempdir().expect("tempdir");
    let codex_home = tmp.path().join("codex-home");
    std::fs::create_dir_all(&codex_home).expect("create codex home");
    std::fs::write(codex_home.join("managed_config.toml"), "")
        .expect("write default legacy managed config");
    let system_requirements_path = tmp.path().join("requirements.toml");

    let legacy_only = has_local_managed_configuration_with_system_requirements_path(
        &codex_home,
        &system_requirements_path,
    )
    .expect("check legacy-only managed configuration");
    std::fs::write(&system_requirements_path, "").expect("write system requirements");
    let with_system_requirements = has_local_managed_configuration_with_system_requirements_path(
        &codex_home,
        &system_requirements_path,
    )
    .expect("check system managed configuration");

    assert_eq!((legacy_only, with_system_requirements), (false, true));
}

#[tokio::test]
async fn profile_v2_rejects_matching_legacy_profile_in_base_user_config() {
    let tmp = tempdir().expect("tempdir");
    let selected_config = tmp.path().join("work.config.toml");

    std::fs::write(
        tmp.path().join(CONFIG_TOML_FILE),
        r#"
model = "gpt-main"

[profiles.work]
model = "gpt-work"
"#,
    )
    .expect("write default user config");
    std::fs::write(&selected_config, r#"model = "gpt-work-v2""#)
        .expect("write selected user config");

    let mut overrides = LoaderOverrides::without_managed_config_for_tests();
    overrides.user_config_path = Some(AbsolutePathBuf::resolve_path_against_base(
        "work.config.toml",
        tmp.path(),
    ));
    overrides.user_config_profile = Some("work".parse().expect("profile-v2 name"));

    let err = load_config_layers_state(
        &TestFileSystem,
        tmp.path(),
        /*cwd*/ None,
        &[],
        overrides,
        &crate::NoopThreadConfigLoader,
    )
    .await
    .expect_err("profile-v2 should reject a matching legacy profile in base user config");

    assert_eq!(
        err.kind(),
        io::ErrorKind::InvalidData,
        "a matching legacy profile should be a hard config error"
    );
    let message = err.to_string();
    assert!(
        message.contains("--profile `work` cannot be used"),
        "unexpected error message: {message}"
    );
    assert!(
        message.contains("config.toml"),
        "unexpected error message: {message}"
    );
    assert!(
        message.contains("[profiles.work]"),
        "unexpected error message: {message}"
    );
    assert!(
        message.contains("https://developers.openai.com/codex/config-advanced#profiles"),
        "unexpected error message: {message}"
    );
}

#[tokio::test]
async fn profile_v2_rejects_matching_legacy_profile_selector_in_base_user_config() {
    let tmp = tempdir().expect("tempdir");
    let selected_config = tmp.path().join("work.config.toml");

    std::fs::write(
        tmp.path().join(CONFIG_TOML_FILE),
        r#"
profile = "work"
model = "gpt-main"
"#,
    )
    .expect("write default user config");
    std::fs::write(&selected_config, r#"model = "gpt-work-v2""#)
        .expect("write selected user config");

    let mut overrides = LoaderOverrides::without_managed_config_for_tests();
    overrides.user_config_path = Some(AbsolutePathBuf::resolve_path_against_base(
        "work.config.toml",
        tmp.path(),
    ));
    overrides.user_config_profile = Some("work".parse().expect("profile-v2 name"));

    let err = load_config_layers_state(
        &TestFileSystem,
        tmp.path(),
        /*cwd*/ None,
        &[],
        overrides,
        &crate::NoopThreadConfigLoader,
    )
    .await
    .expect_err("profile-v2 should reject a matching legacy profile selector");

    assert_eq!(
        err.kind(),
        io::ErrorKind::InvalidData,
        "a matching legacy profile selector should be a hard config error"
    );
    let message = err.to_string();
    assert!(
        message.contains("--profile `work` cannot be used"),
        "unexpected error message: {message}"
    );
    assert!(
        message.contains("profile = \"work\""),
        "unexpected error message: {message}"
    );
    assert!(
        message.contains("work.config.toml"),
        "unexpected error message: {message}"
    );
}

#[tokio::test]
async fn profile_v2_allows_unrelated_legacy_profiles_in_base_user_config() {
    let tmp = tempdir().expect("tempdir");
    let selected_config = tmp.path().join("work.config.toml");

    std::fs::write(
        tmp.path().join(CONFIG_TOML_FILE),
        r#"
model = "gpt-main"

[profiles.dev]
model = "gpt-dev"
"#,
    )
    .expect("write default user config");
    std::fs::write(&selected_config, r#"model = "gpt-work-v2""#)
        .expect("write selected user config");

    let mut overrides = LoaderOverrides::without_managed_config_for_tests();
    overrides.user_config_path = Some(AbsolutePathBuf::resolve_path_against_base(
        "work.config.toml",
        tmp.path(),
    ));
    overrides.user_config_profile = Some("work".parse().expect("profile-v2 name"));

    load_config_layers_state(
        &TestFileSystem,
        tmp.path(),
        /*cwd*/ None,
        &[],
        overrides,
        &crate::NoopThreadConfigLoader,
    )
    .await
    .expect("profile-v2 should allow unrelated legacy profiles in base user config");
}
