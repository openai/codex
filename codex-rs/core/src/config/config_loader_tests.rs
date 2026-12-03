//! Loading runtime config from files, project layers and CLI overrides, including diagnostics.

use crate::config::Config;
use crate::config::ConfigBuilder;
use crate::config::ConfigOverrides;
use crate::config::deserialize_config_toml_with_base;
use crate::config::resolve_profile_v2_config_path;
use crate::config::set_project_trust_level;
use codex_config::CONFIG_TOML_FILE;
use codex_config::ConfigError;
use codex_config::ConfigLoadError;
use codex_config::LoaderOverrides;
use codex_config::ProfileV2Name;
use codex_config::config_error_from_ignored_toml_fields;
use codex_config::config_error_from_typed_toml;
use codex_config::config_toml::ConfigToml;
use codex_config::config_toml::ProjectConfig;
use codex_config::loader::load_config_layers_state;
#[cfg(target_os = "macos")]
use codex_config::test_support::CloudConfigBundleFixture;
use codex_exec_server::LOCAL_FS;
use codex_features::Feature;
use codex_protocol::config_types::EnvironmentVariablePattern;
use codex_protocol::config_types::TrustLevel;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::AskForApproval;
use codex_utils_absolute_path::AbsolutePathBuf;
use core_test_support::PathBufExt;
use core_test_support::PathExt;
use core_test_support::TempDirExt;
use pretty_assertions::assert_eq;
use std::collections::HashMap;
use std::path::PathBuf;
use tempfile::TempDir;
use tempfile::tempdir;
use toml::Value as TomlValue;

fn config_error_from_io(err: &std::io::Error) -> &ConfigError {
    err.get_ref()
        .and_then(|err| err.downcast_ref::<ConfigLoadError>())
        .map(ConfigLoadError::config_error)
        .expect("expected ConfigLoadError")
}

#[tokio::test]
async fn cli_overrides_resolve_relative_paths_against_cwd() -> std::io::Result<()> {
    let codex_home = tempdir().expect("tempdir");
    let cwd_dir = tempdir().expect("tempdir");
    let cwd_path = cwd_dir.path().to_path_buf();

    let config = ConfigBuilder::default()
        .codex_home(codex_home.path().to_path_buf())
        .cli_overrides(vec![(
            "log_dir".to_string(),
            TomlValue::String("run-logs".to_string()),
        )])
        .harness_overrides(ConfigOverrides {
            cwd: Some(cwd_path.clone()),
            ..Default::default()
        })
        .build()
        .await?;

    let expected = AbsolutePathBuf::resolve_path_against_base("run-logs", cwd_path);
    assert_eq!(config.log_dir, expected.to_path_buf());
    Ok(())
}

#[tokio::test]
async fn returns_config_error_for_schema_error_in_user_config() {
    let tmp = tempdir().expect("tempdir");
    let contents = "model_context_window = \"not_a_number\"";
    let config_path = tmp.path().join(CONFIG_TOML_FILE);
    std::fs::write(&config_path, contents).expect("write config");

    let err = ConfigBuilder::default()
        .codex_home(tmp.path().to_path_buf())
        .fallback_cwd(Some(tmp.path().to_path_buf()))
        .build()
        .await
        .expect_err("expected error");

    let config_error = config_error_from_io(&err);
    let _guard = codex_utils_absolute_path::AbsolutePathBufGuard::new(tmp.path());
    let expected_config_error =
        codex_config::config_error_from_typed_toml(&config_path, contents).expect("schema error");
    assert_eq!(config_error, &expected_config_error);
}

#[tokio::test]
async fn strict_config_rejects_unknown_user_config_key() {
    let tmp = tempdir().expect("tempdir");
    let contents = r#"model = "gpt-5"
unknown_key = true"#;
    let config_path = tmp.path().join(CONFIG_TOML_FILE);
    std::fs::write(&config_path, contents).expect("write config");

    let err = ConfigBuilder::default()
        .codex_home(tmp.path().to_path_buf())
        .fallback_cwd(Some(tmp.path().to_path_buf()))
        .loader_overrides(LoaderOverrides::without_managed_config_for_tests())
        .strict_config(/*strict_config*/ true)
        .build()
        .await
        .expect_err("expected error");

    let config_error = config_error_from_io(&err);
    let expected_config_error =
        config_error_from_ignored_toml_fields::<ConfigToml>(&config_path, contents)
            .expect("unknown field error");
    assert_eq!(config_error, &expected_config_error);
}

#[tokio::test]
async fn non_strict_config_rejects_mixed_shell_environment_policy_before_higher_layer_merge() {
    let tmp = tempdir().expect("tempdir");
    let contents = r#"
[shell_environment_policy]
exclude = ["LEGACY_*"]

[shell_environment_policy.filters]
"CANONICAL_*" = "include"
"#;
    let config_path = tmp.path().join(CONFIG_TOML_FILE);
    std::fs::write(&config_path, contents).expect("write config");

    let err = ConfigBuilder::default()
        .codex_home(tmp.path().to_path_buf())
        .fallback_cwd(Some(tmp.path().to_path_buf()))
        .loader_overrides(LoaderOverrides::without_managed_config_for_tests())
        .cli_overrides(vec![(
            "shell_environment_policy.filters.HIGHER_*".to_string(),
            TomlValue::String("exclude".to_string()),
        )])
        .strict_config(/*strict_config*/ false)
        .build()
        .await
        .expect_err("one config layer must not mix legacy lists and filters");

    assert_eq!(
        config_error_from_io(&err),
        &config_error_from_typed_toml(&config_path, contents)
            .expect("mixed shell policy should produce a typed config error")
    );
}

#[tokio::test]
async fn shell_environment_policy_unknown_fields_follow_strict_config() {
    let tmp = tempdir().expect("tempdir");
    let contents = r#"
[shell_environment_policy]
future_field = true
"#;
    let config_path = tmp.path().join(CONFIG_TOML_FILE);
    std::fs::write(&config_path, contents).expect("write config");

    ConfigBuilder::default()
        .codex_home(tmp.path().to_path_buf())
        .fallback_cwd(Some(tmp.path().to_path_buf()))
        .loader_overrides(LoaderOverrides::without_managed_config_for_tests())
        .strict_config(/*strict_config*/ false)
        .build()
        .await
        .expect("non-strict config should ignore unknown fields");

    let err = ConfigBuilder::default()
        .codex_home(tmp.path().to_path_buf())
        .fallback_cwd(Some(tmp.path().to_path_buf()))
        .loader_overrides(LoaderOverrides::without_managed_config_for_tests())
        .strict_config(/*strict_config*/ true)
        .build()
        .await
        .expect_err("strict config should reject unknown fields");

    assert_eq!(
        config_error_from_io(&err).message,
        "unknown configuration field `shell_environment_policy.future_field`"
    );
}

#[tokio::test]
async fn non_strict_config_merges_shell_filter_case_variants_across_layers() {
    let tmp = tempdir().expect("tempdir");
    let contents = r#"
[shell_environment_policy.filters]
"SECRET_TOKEN" = "exclude"
"#;
    std::fs::write(tmp.path().join(CONFIG_TOML_FILE), contents).expect("write config");

    let config = ConfigBuilder::default()
        .codex_home(tmp.path().to_path_buf())
        .fallback_cwd(Some(tmp.path().to_path_buf()))
        .loader_overrides(LoaderOverrides::without_managed_config_for_tests())
        .cli_overrides(vec![(
            "shell_environment_policy.filters.secret_token".to_string(),
            TomlValue::String("include".to_string()),
        )])
        .strict_config(/*strict_config*/ false)
        .build()
        .await
        .expect("higher-priority case-variant filter should override the lower layer");

    assert!(
        config
            .permissions
            .shell_environment_policy
            .exclude
            .is_empty()
    );
    assert_eq!(
        config.permissions.shell_environment_policy.include_only,
        vec![EnvironmentVariablePattern::new_case_insensitive(
            "secret_token"
        )]
    );
}

#[tokio::test]
async fn non_strict_config_rejects_malformed_shell_policy_before_representation_conversion() {
    let cases = [
        (
            r#"
[shell_environment_policy]
exclude = ["SECRET_*", 17]
"#,
            vec![(
                "shell_environment_policy.filters.PATH".to_string(),
                TomlValue::String("include".to_string()),
            )],
        ),
        (
            r#"
[shell_environment_policy.filters]
"SECRET_*" = "keep"
"#,
            vec![(
                "shell_environment_policy.exclude".to_string(),
                TomlValue::Array(vec![TomlValue::String("PATH".to_string())]),
            )],
        ),
    ];

    for (contents, cli_overrides) in cases {
        let tmp = tempdir().expect("tempdir");
        std::fs::write(tmp.path().join(CONFIG_TOML_FILE), contents).expect("write config");

        ConfigBuilder::default()
            .codex_home(tmp.path().to_path_buf())
            .fallback_cwd(Some(tmp.path().to_path_buf()))
            .loader_overrides(LoaderOverrides::without_managed_config_for_tests())
            .cli_overrides(cli_overrides)
            .strict_config(/*strict_config*/ false)
            .build()
            .await
            .expect_err("malformed shell policy should be rejected before conversion");
    }
}

#[tokio::test]
async fn non_strict_config_allows_replaced_shell_policy_fields_outside_filter_representation() {
    let cases = [
        (
            r#"
[shell_environment_policy]
inherit = "invalid"
set = ["invalid"]
"#,
            vec![
                (
                    "shell_environment_policy.inherit".to_string(),
                    TomlValue::String("core".to_string()),
                ),
                (
                    "shell_environment_policy.set.PATH".to_string(),
                    TomlValue::String("/bin".to_string()),
                ),
            ],
        ),
        (
            r#"shell_environment_policy = 17"#,
            vec![(
                "shell_environment_policy.inherit".to_string(),
                TomlValue::String("core".to_string()),
            )],
        ),
    ];

    for (contents, cli_overrides) in cases {
        let tmp = tempdir().expect("tempdir");
        std::fs::write(tmp.path().join(CONFIG_TOML_FILE), contents).expect("write config");

        ConfigBuilder::default()
            .codex_home(tmp.path().to_path_buf())
            .fallback_cwd(Some(tmp.path().to_path_buf()))
            .loader_overrides(LoaderOverrides::without_managed_config_for_tests())
            .cli_overrides(cli_overrides)
            .strict_config(/*strict_config*/ false)
            .build()
            .await
            .expect("replaced shell policy fields should preserve normal overlay behavior");
    }
}

#[tokio::test]
async fn malformed_higher_shell_filter_reports_its_layer_when_lower_fields_are_replaced() {
    let tmp = tempdir().expect("tempdir");
    let managed_path = tmp.path().join("managed_config.toml");
    std::fs::write(
        tmp.path().join(CONFIG_TOML_FILE),
        r#"[shell_environment_policy]
inherit = "invalid"
set = ["invalid"]
"#,
    )
    .expect("write user config");
    std::fs::write(
        &managed_path,
        r#"[shell_environment_policy]
inherit = "core"
set = { PATH = "/bin" }

[shell_environment_policy.filters]
"SECRET_*" = "keep"
"#,
    )
    .expect("write managed config");

    let err = ConfigBuilder::default()
        .codex_home(tmp.path().to_path_buf())
        .fallback_cwd(Some(tmp.path().to_path_buf()))
        .loader_overrides(LoaderOverrides::with_managed_config_path_for_tests(
            managed_path.clone(),
        ))
        .strict_config(/*strict_config*/ false)
        .build()
        .await
        .expect_err("malformed shell filter should be rejected");

    let config_error = config_error_from_io(&err);
    assert_eq!(config_error.path, managed_path);
    assert!(config_error.message.contains("unknown variant `keep`"));
}

#[tokio::test]
async fn strict_config_rejects_unknown_cli_override_key() {
    let tmp = tempdir().expect("tempdir");

    let err = ConfigBuilder::default()
        .codex_home(tmp.path().to_path_buf())
        .fallback_cwd(Some(tmp.path().to_path_buf()))
        .loader_overrides(LoaderOverrides::without_managed_config_for_tests())
        .cli_overrides(vec![(
            "foo".to_string(),
            TomlValue::String("bar".to_string()),
        )])
        .strict_config(/*strict_config*/ true)
        .build()
        .await
        .expect_err("expected error");

    assert_eq!(
        err.to_string(),
        "unknown configuration field `foo` in -c/--config override"
    );
}

#[tokio::test]
async fn strict_config_rejects_unknown_cli_override_key_with_relative_path_override() {
    let tmp = tempdir().expect("tempdir");
    let instructions_path = tmp.path().join("instructions.md");
    std::fs::write(&instructions_path, "instructions").expect("write instructions");

    let err = ConfigBuilder::default()
        .codex_home(tmp.path().to_path_buf())
        .fallback_cwd(Some(tmp.path().to_path_buf()))
        .loader_overrides(LoaderOverrides::without_managed_config_for_tests())
        .cli_overrides(vec![
            (
                "model_instructions_file".to_string(),
                TomlValue::String("instructions.md".to_string()),
            ),
            ("foo".to_string(), TomlValue::String("bar".to_string())),
        ])
        .strict_config(/*strict_config*/ true)
        .build()
        .await
        .expect_err("expected error");

    assert_eq!(
        err.to_string(),
        "unknown configuration field `foo` in -c/--config override"
    );
}

#[tokio::test]
async fn strict_config_rejects_unknown_feature_cli_override_key() {
    let tmp = tempdir().expect("tempdir");

    let err = ConfigBuilder::default()
        .codex_home(tmp.path().to_path_buf())
        .fallback_cwd(Some(tmp.path().to_path_buf()))
        .loader_overrides(LoaderOverrides::without_managed_config_for_tests())
        .cli_overrides(vec![("features.foo".to_string(), TomlValue::Boolean(true))])
        .strict_config(/*strict_config*/ true)
        .build()
        .await
        .expect_err("expected error");

    assert_eq!(
        err.to_string(),
        "unknown configuration field `features.foo` in -c/--config override"
    );
}

#[tokio::test]
async fn strict_config_rejects_unknown_feature_user_config_key() {
    let tmp = tempdir().expect("tempdir");
    let contents = r#"[features]
foo = true"#;
    let config_path = tmp.path().join(CONFIG_TOML_FILE);
    std::fs::write(&config_path, contents).expect("write config");

    let err = ConfigBuilder::default()
        .codex_home(tmp.path().to_path_buf())
        .fallback_cwd(Some(tmp.path().to_path_buf()))
        .loader_overrides(LoaderOverrides::without_managed_config_for_tests())
        .strict_config(/*strict_config*/ true)
        .build()
        .await
        .expect_err("expected error");

    let config_error = config_error_from_io(&err);
    assert_eq!(
        config_error.message,
        "unknown configuration field `features.foo`"
    );
    assert_eq!(config_error.range.start.line, 2);
    assert_eq!(config_error.range.start.column, 1);
}

#[tokio::test]
async fn strict_config_accepts_removed_shared_compression_key_without_changing_compression() {
    for enabled in [false, true] {
        let tmp = tempdir().expect("tempdir");
        let removed = !enabled;
        std::fs::write(
            tmp.path().join(CONFIG_TOML_FILE),
            format!(
                "[features]\nlocal_thread_store_compression = {enabled}\nlocal_thread_store_shared_compression = {removed}\n"
            ),
        )
        .expect("write config");

        let config = ConfigBuilder::default()
            .codex_home(tmp.path().to_path_buf())
            .fallback_cwd(Some(tmp.path().to_path_buf()))
            .loader_overrides(LoaderOverrides::without_managed_config_for_tests())
            .strict_config(/*strict_config*/ true)
            .build()
            .await
            .expect("removed feature remains accepted");

        assert_eq!(
            config
                .features
                .enabled(Feature::LocalThreadStoreCompression),
            enabled
        );
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn managed_preferences_expand_home_directory_in_workspace_write_roots() -> anyhow::Result<()>
{
    use base64::Engine;

    let Some(home) = dirs::home_dir() else {
        return Ok(());
    };
    let tmp = tempdir()?;

    std::fs::write(
        tmp.path().join(CONFIG_TOML_FILE),
        r#"
default_permissions = ":read-only"
[sandbox_workspace_write]
network_access = true
"#,
    )?;
    let mut loader_overrides =
        LoaderOverrides::with_managed_config_path_for_tests(tmp.path().join("managed_config.toml"));
    loader_overrides.managed_preferences_base64 = Some(
        base64::prelude::BASE64_STANDARD.encode(
            r#"
sandbox_mode = "workspace-write"
[sandbox_workspace_write]
writable_roots = ["~/code"]
"#
            .as_bytes(),
        ),
    );

    let config = ConfigBuilder::default()
        .codex_home(tmp.path().to_path_buf())
        .fallback_cwd(Some(tmp.path().to_path_buf()))
        .loader_overrides(loader_overrides)
        .cloud_config_bundle(CloudConfigBundleFixture::loader_with_enterprise_config(
            "[sandbox_workspace_write]\nexclude_tmpdir_env_var = true",
        ))
        .build()
        .await?;

    let expected_root = AbsolutePathBuf::from_absolute_path(home.join("code"))?;
    assert_eq!(
        config.permissions.permission_profile(),
        &codex_protocol::models::PermissionProfile::workspace_write_with(
            &[expected_root],
            codex_protocol::permissions::NetworkSandboxPolicy::Enabled,
            /*exclude_tmpdir_env_var*/ true,
            /*exclude_slash_tmp*/ false,
        )
    );

    assert_eq!(config.permissions.active_permission_profile(), None);
    Ok(())
}

#[tokio::test]
async fn project_paths_resolve_relative_to_dot_codex_and_override_in_order() -> anyhow::Result<()> {
    let tmp = tempdir()?;
    let project_root = tmp.path().join("project");
    let nested = project_root.join("child");
    tokio::fs::create_dir_all(project_root.join(".codex")).await?;
    tokio::fs::create_dir_all(nested.join(".codex")).await?;
    tokio::fs::write(project_root.join(".git"), "gitdir: here").await?;

    let root_cfg = r#"
model_instructions_file = "root.txt"
"#;
    let nested_cfg = r#"
model_instructions_file = "child.txt"
"#;
    tokio::fs::write(project_root.join(".codex").join(CONFIG_TOML_FILE), root_cfg).await?;
    tokio::fs::write(nested.join(".codex").join(CONFIG_TOML_FILE), nested_cfg).await?;
    tokio::fs::write(
        project_root.join(".codex").join("root.txt"),
        "root instructions",
    )
    .await?;
    tokio::fs::write(
        nested.join(".codex").join("child.txt"),
        "child instructions",
    )
    .await?;

    let codex_home = tmp.path().join("home");
    tokio::fs::create_dir_all(&codex_home).await?;
    set_project_trust_level(&codex_home, &project_root, TrustLevel::Trusted)?;

    let config = ConfigBuilder::default()
        .codex_home(codex_home)
        .harness_overrides(ConfigOverrides {
            cwd: Some(nested.clone()),
            ..ConfigOverrides::default()
        })
        .build()
        .await?;

    assert_eq!(
        config.base_instructions.as_deref(),
        Some("child instructions")
    );

    Ok(())
}

#[tokio::test]
async fn cli_override_model_instructions_file_sets_base_instructions() -> std::io::Result<()> {
    let tmp = tempdir()?;
    let codex_home = tmp.path().join("home");
    tokio::fs::create_dir_all(&codex_home).await?;
    tokio::fs::write(codex_home.join(CONFIG_TOML_FILE), "").await?;

    let cwd = tmp.path().join("work");
    tokio::fs::create_dir_all(&cwd).await?;

    let instructions_path = tmp.path().join("instr.md");
    tokio::fs::write(&instructions_path, "cli override instructions").await?;

    let cli_overrides = vec![(
        "model_instructions_file".to_string(),
        TomlValue::String(instructions_path.to_string_lossy().to_string()),
    )];

    let config = ConfigBuilder::default()
        .codex_home(codex_home)
        .cli_overrides(cli_overrides)
        .harness_overrides(ConfigOverrides {
            cwd: Some(cwd),
            ..ConfigOverrides::default()
        })
        .build()
        .await?;

    assert_eq!(
        config.base_instructions.as_deref(),
        Some("cli override instructions")
    );

    Ok(())
}

#[tokio::test]
async fn inline_instructions_set_base_instructions() -> std::io::Result<()> {
    let tmp = tempdir()?;
    let codex_home = tmp.path().join("home");
    tokio::fs::create_dir_all(&codex_home).await?;
    tokio::fs::write(
        codex_home.join(CONFIG_TOML_FILE),
        r#"instructions = "snapshot instructions""#,
    )
    .await?;

    let config = ConfigBuilder::without_managed_config_for_tests()
        .codex_home(codex_home)
        .build()
        .await?;

    assert_eq!(
        config.base_instructions.as_deref(),
        Some("snapshot instructions")
    );

    Ok(())
}

#[tokio::test]
async fn load_config_normalizes_relative_cwd_override() -> std::io::Result<()> {
    let expected_cwd = AbsolutePathBuf::relative_to_current_dir("nested")?;
    let codex_home = tempdir()?;
    let config = Config::load_from_base_config_with_overrides(
        ConfigToml::default(),
        ConfigOverrides {
            cwd: Some(PathBuf::from("nested")),
            ..Default::default()
        },
        codex_home.abs(),
    )
    .await?;

    assert_eq!(config.cwd, expected_cwd);
    Ok(())
}

#[tokio::test]
async fn project_profiles_are_ignored() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    let workspace = TempDir::new()?;
    let workspace_key = workspace.path().to_string_lossy().replace('\\', "\\\\");
    std::fs::write(
        codex_home.path().join(CONFIG_TOML_FILE),
        format!(
            r#"
[projects."{workspace_key}"]
trust_level = "trusted"
"#,
        ),
    )?;
    let project_config_dir = workspace.path().join(".codex");
    std::fs::create_dir_all(&project_config_dir)?;
    std::fs::write(
        project_config_dir.join(CONFIG_TOML_FILE),
        r#"
profile = "project"

[profiles.project]
model = "gpt-project-local"
"#,
    )?;

    let config = ConfigBuilder::without_managed_config_for_tests()
        .codex_home(codex_home.path().to_path_buf())
        .harness_overrides(ConfigOverrides {
            cwd: Some(workspace.path().to_path_buf()),
            ..Default::default()
        })
        .build()
        .await?;

    assert_eq!(config.model, None);
    assert!(
        config.startup_warnings.iter().any(|warning| {
            warning.contains("profile")
                && warning.contains("profiles")
                && warning.contains(
                    "If you want these settings to apply, manually set them in your user-level config.toml."
                )
        }),
        "expected warning for ignored project-local profile keys: {:?}",
        config.startup_warnings
    );

    Ok(())
}

#[tokio::test]
async fn managed_config_wins_over_cli_overrides() -> anyhow::Result<()> {
    let codex_home = TempDir::new()?;
    let managed_path = codex_home.path().join("managed_config.toml");

    std::fs::write(
        codex_home.path().join(CONFIG_TOML_FILE),
        "model = \"base\"\n",
    )?;
    std::fs::write(&managed_path, "model = \"managed_config\"\n")?;

    let overrides = LoaderOverrides::with_managed_config_path_for_tests(managed_path);

    let cwd = codex_home.path().abs();
    let config_layer_stack = load_config_layers_state(
        LOCAL_FS.as_ref(),
        codex_home.path(),
        Some(cwd),
        &[("model".to_string(), TomlValue::String("cli".to_string()))],
        overrides,
        &codex_config::NoopThreadConfigLoader,
    )
    .await?;

    let cfg =
        deserialize_config_toml_with_base(config_layer_stack.effective_config(), codex_home.path())
            .map_err(|e| {
                tracing::error!("Failed to deserialize overridden config: {e}");
                e
            })?;

    assert_eq!(cfg.model.as_deref(), Some("managed_config"));
    Ok(())
}

#[test]
fn profile_v2_config_path_resolves_validated_names() -> anyhow::Result<()> {
    let codex_home = TempDir::new()?;
    let profile_name: ProfileV2Name = "work".parse()?;
    assert_eq!(
        resolve_profile_v2_config_path(codex_home.path(), &profile_name),
        codex_home.path().join("work.config.toml").abs()
    );
    Ok(())
}

#[tokio::test]
async fn cli_override_sets_compact_prompt() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    let overrides = ConfigOverrides {
        compact_prompt: Some("Use the compact override".to_string()),
        ..Default::default()
    };

    let config = Config::load_from_base_config_with_overrides(
        ConfigToml::default(),
        overrides,
        codex_home.abs(),
    )
    .await?;

    assert_eq!(
        config.compact_prompt.as_deref(),
        Some("Use the compact override")
    );

    Ok(())
}

#[tokio::test]
async fn loads_compact_prompt_from_file() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    let workspace = codex_home.path().join("workspace");
    std::fs::create_dir_all(&workspace)?;

    let prompt_path = workspace.join("compact_prompt.txt");
    std::fs::write(&prompt_path, "  summarize differently  ")?;

    let cfg = ConfigToml {
        experimental_compact_prompt_file: Some(prompt_path.abs()),
        ..Default::default()
    };

    let overrides = ConfigOverrides {
        cwd: Some(workspace),
        ..Default::default()
    };

    let config =
        Config::load_from_base_config_with_overrides(cfg, overrides, codex_home.abs()).await?;

    assert_eq!(
        config.compact_prompt.as_deref(),
        Some("summarize differently")
    );

    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn active_project_preserves_cwd_alias_and_repo_root_precedence() -> anyhow::Result<()> {
    let tmp = tempdir()?;
    let project_root = tmp.path().join("project");
    let alias_root = tmp.path().join("project_alias");
    std::fs::create_dir_all(&project_root)?;
    std::os::unix::fs::symlink(&project_root, &alias_root)?;

    let mut config = ConfigToml {
        projects: Some(HashMap::from([(
            alias_root.to_string_lossy().to_string(),
            ProjectConfig {
                trust_level: Some(TrustLevel::Trusted),
            },
        )])),
        ..Default::default()
    };

    assert_eq!(
        config.get_active_project(&project_root, /*repo_root*/ None),
        None
    );

    let trusted_root = ProjectConfig {
        trust_level: Some(TrustLevel::Trusted),
    };
    config.projects.as_mut().unwrap().insert(
        tmp.path().to_string_lossy().into_owned(),
        trusted_root.clone(),
    );
    assert_eq!(
        config.get_active_project(&project_root, Some(tmp.path())),
        Some(trusted_root)
    );

    let empty_cwd = ProjectConfig { trust_level: None };
    config.projects.as_mut().unwrap().insert(
        project_root.to_string_lossy().into_owned(),
        empty_cwd.clone(),
    );
    assert_eq!(
        config.get_active_project(&project_root, Some(tmp.path())),
        Some(empty_cwd)
    );

    Ok(())
}

#[tokio::test]
async fn untrusted_parent_repo_with_incomplete_child_git_keeps_unless_trusted_approval_policy()
-> anyhow::Result<()> {
    let codex_home = TempDir::new()?;
    let repo = TempDir::new()?;
    let cwd = repo.path().join("sub");
    std::fs::create_dir_all(repo.path().join(".git"))?;
    std::fs::write(repo.path().join(".git/HEAD"), "ref: refs/heads/main\n")?;
    std::fs::create_dir_all(cwd.join(".git"))?;

    let config = Config::load_from_base_config_with_overrides(
        ConfigToml {
            projects: Some(HashMap::from([(
                repo.path().to_string_lossy().to_string(),
                ProjectConfig {
                    trust_level: Some(TrustLevel::Untrusted),
                },
            )])),
            ..Default::default()
        },
        ConfigOverrides {
            cwd: Some(cwd),
            ..Default::default()
        },
        codex_home.abs(),
    )
    .await?;

    assert_eq!(
        config.permissions.approval_policy.value(),
        AskForApproval::UnlessTrusted
    );
    Ok(())
}

#[tokio::test]
async fn test_untrusted_project_gets_unless_trusted_approval_policy() -> anyhow::Result<()> {
    let codex_home = TempDir::new()?;
    let test_project_dir = TempDir::new()?;
    let test_path = test_project_dir.path();

    let config = Config::load_from_base_config_with_overrides(
        ConfigToml {
            projects: Some(HashMap::from([(
                test_path.to_string_lossy().to_string(),
                ProjectConfig {
                    trust_level: Some(TrustLevel::Untrusted),
                },
            )])),
            ..Default::default()
        },
        ConfigOverrides {
            cwd: Some(test_path.to_path_buf()),
            ..Default::default()
        },
        codex_home.abs(),
    )
    .await?;

    // Verify that untrusted projects get the internal always-prompt policy.
    assert_eq!(
        config.permissions.approval_policy.value(),
        AskForApproval::UnlessTrusted,
        "Expected UnlessTrusted approval policy for untrusted project"
    );

    assert_eq!(
        config.permissions.permission_profile(),
        &if cfg!(target_os = "windows") {
            PermissionProfile::read_only()
        } else {
            PermissionProfile::workspace_write()
        }
    );

    Ok(())
}
