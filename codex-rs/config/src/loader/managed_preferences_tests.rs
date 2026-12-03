#![cfg(test)]

//! Precedence and path resolution for macOS managed preferences.

use crate::CONFIG_TOML_FILE;
use crate::ConfigLayerSource;
use crate::ConfigLoadOptions;
use crate::ConstraintError;
use crate::LoaderOverrides;
use crate::NoopThreadConfigLoader;
use crate::RequirementSource;
use crate::loader::load_config_layers_state;
use crate::loader::test_support::TestFileSystem;
use crate::test_support::CloudConfigBundleFixture;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::AskForApproval;
use codex_utils_absolute_path::AbsolutePathBuf;
use pretty_assertions::assert_eq;
use tempfile::tempdir;
use toml::Value as TomlValue;

#[tokio::test]
async fn managed_preferences_take_highest_precedence() {
    use base64::Engine;

    let tmp = tempdir().expect("tempdir");
    let managed_path = tmp.path().join("managed_config.toml");

    std::fs::write(
        tmp.path().join(CONFIG_TOML_FILE),
        r#"[nested]
value = "base"
"#,
    )
    .expect("write base");
    std::fs::write(
        &managed_path,
        r#"[nested]
value = "managed_config"
flag = true
"#,
    )
    .expect("write managed config");
    let raw_managed_preferences = r#"
# managed profile
[nested]
value = "managed"
flag = false
"#;

    let mut overrides = LoaderOverrides::with_managed_config_path_for_tests(managed_path);
    overrides.managed_preferences_base64 =
        Some(base64::prelude::BASE64_STANDARD.encode(raw_managed_preferences.as_bytes()));

    let cwd = AbsolutePathBuf::try_from(tmp.path()).expect("cwd");
    let state = load_config_layers_state(
        &TestFileSystem,
        tmp.path(),
        Some(cwd),
        &[] as &[(String, TomlValue)],
        overrides,
        &NoopThreadConfigLoader,
    )
    .await
    .expect("load config");
    let loaded = state.effective_config();
    let nested = loaded
        .get("nested")
        .and_then(|v| v.as_table())
        .expect("nested table");
    assert_eq!(
        nested.get("value"),
        Some(&TomlValue::String("managed".to_string()))
    );
    assert_eq!(nested.get("flag"), Some(&TomlValue::Boolean(false)));
    let mdm_layer = state
        .layers_high_to_low()
        .find(|layer| {
            matches!(
                layer.name,
                ConfigLayerSource::LegacyManagedConfigTomlFromMdm
            )
        })
        .expect("mdm layer");
    let raw = mdm_layer.raw_toml().expect("preserved mdm toml");
    assert!(raw.contains("# managed profile"));
    assert!(raw.contains("value = \"managed\""));
}

#[tokio::test]
async fn managed_preferences_requirements_are_applied() -> anyhow::Result<()> {
    use base64::Engine;

    let tmp = tempdir()?;

    let mut loader_overrides =
        LoaderOverrides::with_managed_config_path_for_tests(tmp.path().join("managed_config.toml"));
    loader_overrides.macos_managed_config_requirements_base64 = Some(
        base64::prelude::BASE64_STANDARD.encode(
            r#"
allowed_approval_policies = ["never"]
allowed_sandbox_modes = ["read-only"]
"#
            .as_bytes(),
        ),
    );

    let state = load_config_layers_state(
        &TestFileSystem,
        tmp.path(),
        Some(AbsolutePathBuf::try_from(tmp.path())?),
        &[] as &[(String, TomlValue)],
        loader_overrides,
        &NoopThreadConfigLoader,
    )
    .await?;

    assert_eq!(
        state.requirements().approval_policy.value(),
        AskForApproval::Never
    );
    assert_eq!(
        state.requirements().permission_profile.get(),
        &PermissionProfile::read_only()
    );
    assert!(
        state
            .requirements()
            .approval_policy
            .can_set(&AskForApproval::OnRequest)
            .is_err()
    );
    assert!(
        state
            .requirements()
            .permission_profile
            .can_set(&PermissionProfile::workspace_write())
            .is_err()
    );

    Ok(())
}

#[tokio::test]
async fn managed_preferences_requirements_resolve_paths_against_codex_home() -> anyhow::Result<()> {
    use base64::Engine;

    let tmp = tempdir()?;
    let codex_home = tmp.path().join("codex-home");
    std::fs::create_dir_all(&codex_home)?;

    let mut loader_overrides =
        LoaderOverrides::with_managed_config_path_for_tests(tmp.path().join("managed_config.toml"));
    loader_overrides.macos_managed_config_requirements_base64 = Some(
        base64::prelude::BASE64_STANDARD.encode(
            r#"
sqlite_home = "state"
log_dir = "~/.codex/logs"
model_catalog_json = "models.json"
"#
            .as_bytes(),
        ),
    );

    let layers = load_config_layers_state(
        &TestFileSystem,
        &codex_home,
        Some(AbsolutePathBuf::try_from(tmp.path())?),
        &[] as &[(String, TomlValue)],
        loader_overrides,
        &NoopThreadConfigLoader,
    )
    .await?;
    let expected_log_dir = AbsolutePathBuf::resolve_path_against_base("~/.codex/logs", &codex_home);
    let requirements = layers.requirements_toml();

    assert_eq!(
        requirements.sqlite_home.as_deref(),
        Some(codex_home.join("state").as_path())
    );
    assert_eq!(
        requirements.log_dir.as_deref(),
        Some(expected_log_dir.as_path())
    );
    assert_eq!(
        requirements.model_catalog_json.as_deref(),
        Some(codex_home.join("models.json").as_path())
    );

    Ok(())
}

#[tokio::test]
async fn managed_preferences_requirements_take_precedence() -> anyhow::Result<()> {
    use base64::Engine;

    let tmp = tempdir()?;
    let managed_path = tmp.path().join("managed_config.toml");

    tokio::fs::write(
        &managed_path,
        r#"approval_policy = "on-request"
"#,
    )
    .await?;

    let mut loader_overrides = LoaderOverrides::with_managed_config_path_for_tests(managed_path);
    loader_overrides.macos_managed_config_requirements_base64 = Some(
        base64::prelude::BASE64_STANDARD.encode(
            r#"
allowed_approval_policies = ["never"]
"#
            .as_bytes(),
        ),
    );

    let state = load_config_layers_state(
        &TestFileSystem,
        tmp.path(),
        Some(AbsolutePathBuf::try_from(tmp.path())?),
        &[] as &[(String, TomlValue)],
        loader_overrides,
        &NoopThreadConfigLoader,
    )
    .await?;

    assert_eq!(
        state.requirements().approval_policy.value(),
        AskForApproval::Never
    );
    assert!(
        state
            .requirements()
            .approval_policy
            .can_set(&AskForApproval::OnRequest)
            .is_err()
    );

    Ok(())
}

#[tokio::test]
async fn mdm_requirements_take_precedence_over_cloud_config_bundle() -> anyhow::Result<()> {
    use base64::Engine;

    let tmp = tempdir()?;
    let mut loader_overrides = LoaderOverrides::without_managed_config_for_tests();
    loader_overrides.macos_managed_config_requirements_base64 = Some(
        base64::prelude::BASE64_STANDARD.encode(
            r#"
allowed_approval_policies = ["on-request"]
"#
            .as_bytes(),
        ),
    );
    let state = load_config_layers_state(
        &TestFileSystem,
        tmp.path(),
        Some(AbsolutePathBuf::try_from(tmp.path())?),
        &[] as &[(String, TomlValue)],
        ConfigLoadOptions {
            loader_overrides,
            cloud_config_bundle: CloudConfigBundleFixture::loader_with_enterprise_requirement(
                r#"allowed_approval_policies = ["never"]"#,
            ),
            ..Default::default()
        },
        &NoopThreadConfigLoader,
    )
    .await?;

    assert_eq!(
        state.requirements().approval_policy.value(),
        AskForApproval::OnRequest
    );
    assert_eq!(
        state
            .requirements()
            .approval_policy
            .can_set(&AskForApproval::Never),
        Err(ConstraintError::InvalidValue {
            field_name: "approval_policy",
            candidate: "Never".into(),
            allowed: "[OnRequest]".into(),
            requirement_source: RequirementSource::MdmManagedPreferences {
                domain: "com.openai.codex".to_string(),
                key: "requirements_toml_base64".to_string(),
            },
        })
    );

    Ok(())
}
