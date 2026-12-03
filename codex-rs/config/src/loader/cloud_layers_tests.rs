#![cfg(test)]

//! Cloud config and requirements precedence, provenance and load errors.

use crate::CONFIG_TOML_FILE;
use crate::CloudConfigBundleLoadError;
use crate::CloudConfigBundleLoader;
use crate::ConfigLayerSource;
use crate::ConfigLoadOptions;
use crate::ConfigRequirements;
use crate::ConfigRequirementsToml;
use crate::ConstraintError;
use crate::FilesystemDenyReadPattern;
use crate::LoaderOverrides;
use crate::NoopThreadConfigLoader;
use crate::RequirementSource;
use crate::RequirementsLayerEntry;
use crate::compose_requirements;
use crate::loader::load_config_layers_state;
use crate::loader::load_requirements_toml;
use crate::loader::test_support::TestFileSystem;
use crate::test_support::CloudConfigBundleFixture;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::AskForApproval;
use codex_utils_absolute_path::AbsolutePathBuf;
use pretty_assertions::assert_eq;
use tempfile::tempdir;
use toml::Value as TomlValue;

fn cloud_config_bundle_requirement_source() -> RequirementSource {
    RequirementSource::EnterpriseManaged {
        id: "req_1".to_string(),
        name: "Base requirements".to_string(),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn cloud_config_bundle_are_not_overwritten_by_system_requirements() -> anyhow::Result<()> {
    let tmp = tempdir()?;
    let requirements_file = tmp.path().join("requirements.toml");
    tokio::fs::write(
        &requirements_file,
        r#"
allowed_approval_policies = ["on-request"]
"#,
    )
    .await?;

    let system_layer = load_requirements_toml(
        &TestFileSystem,
        &AbsolutePathBuf::try_from(requirements_file)?,
    )
    .await?
    .expect("system requirements should load");
    let config_requirements_toml = compose_requirements(vec![
        system_layer,
        RequirementsLayerEntry::from_toml(
            cloud_config_bundle_requirement_source(),
            r#"allowed_approval_policies = ["never"]"#,
        ),
    ])?
    .expect("requirements should be present");

    assert_eq!(
        config_requirements_toml
            .allowed_approval_policies
            .as_ref()
            .map(|sourced| sourced.value.clone()),
        Some(vec![AskForApproval::Never])
    );
    assert_eq!(
        config_requirements_toml
            .allowed_approval_policies
            .as_ref()
            .map(|sourced| sourced.source.clone()),
        Some(cloud_config_bundle_requirement_source())
    );

    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn system_remote_sandbox_config_keeps_cloud_sandbox_modes() -> anyhow::Result<()> {
    let tmp = tempdir()?;
    let requirements_file = tmp.path().join("requirements.toml");
    tokio::fs::write(
        &requirements_file,
        r#"
[[remote_sandbox_config]]
hostname_patterns = ["*"]
allowed_sandbox_modes = ["read-only", "workspace-write"]
"#,
    )
    .await?;

    let cloud_source = cloud_config_bundle_requirement_source();
    let system_layer = load_requirements_toml(
        &TestFileSystem,
        &AbsolutePathBuf::try_from(requirements_file)?,
    )
    .await?
    .expect("system requirements should load");
    let config_requirements_toml = compose_requirements(vec![
        system_layer,
        RequirementsLayerEntry::from_toml(
            cloud_source.clone(),
            r#"allowed_sandbox_modes = ["read-only"]"#,
        ),
    ])?
    .expect("requirements should be present");
    let config_requirements: ConfigRequirements = config_requirements_toml.try_into()?;

    assert_eq!(
        config_requirements
            .permission_profile
            .can_set(&PermissionProfile::workspace_write()),
        Err(ConstraintError::InvalidValue {
            field_name: "sandbox_mode",
            candidate: "WorkspaceWrite".into(),
            allowed: "[ReadOnly]".into(),
            requirement_source: cloud_source,
        })
    );

    Ok(())
}

#[tokio::test]
async fn load_config_layers_includes_cloud_config_bundle() -> anyhow::Result<()> {
    let tmp = tempdir()?;
    let codex_home = tmp.path().join("home");
    tokio::fs::create_dir_all(&codex_home).await?;
    let cwd = AbsolutePathBuf::from_absolute_path(tmp.path())?;

    let requirements = r#"allowed_approval_policies = ["never"]"#;
    let expected: ConfigRequirementsToml = toml::from_str(requirements)?;
    let cloud_config_bundle =
        CloudConfigBundleFixture::loader_with_enterprise_requirement(requirements);

    let layers = load_config_layers_state(
        &TestFileSystem,
        &codex_home,
        Some(cwd),
        &[] as &[(String, TomlValue)],
        ConfigLoadOptions {
            loader_overrides: LoaderOverrides::without_managed_config_for_tests(),
            cloud_config_bundle,
            ..Default::default()
        },
        &NoopThreadConfigLoader,
    )
    .await?;

    assert_eq!(
        layers.requirements_toml().allowed_approval_policies,
        expected.allowed_approval_policies
    );
    assert_eq!(
        layers
            .requirements()
            .approval_policy
            .can_set(&AskForApproval::OnRequest),
        Err(ConstraintError::InvalidValue {
            field_name: "approval_policy",
            candidate: "OnRequest".into(),
            allowed: "[Never]".into(),
            requirement_source: cloud_config_bundle_requirement_source(),
        })
    );

    Ok(())
}

#[tokio::test]
async fn load_config_layers_inserts_cloud_config_between_system_and_user() -> anyhow::Result<()> {
    let tmp = tempdir()?;
    let codex_home = tmp.path().join("home");
    tokio::fs::create_dir_all(&codex_home).await?;
    tokio::fs::write(
        codex_home.join(CONFIG_TOML_FILE),
        r#"model = "user"
"#,
    )
    .await?;

    let system_config_path = tmp.path().join("system_config.toml");
    tokio::fs::write(
        &system_config_path,
        r#"model = "system"
model_provider = "system-provider"
review_model = "system-review"
"#,
    )
    .await?;

    let mut overrides = LoaderOverrides::without_managed_config_for_tests();
    overrides.system_config_path = Some(system_config_path.clone());

    let cwd = AbsolutePathBuf::from_absolute_path(tmp.path())?;
    let layers = load_config_layers_state(
        &TestFileSystem,
        &codex_home,
        Some(cwd),
        &[] as &[(String, TomlValue)],
        ConfigLoadOptions {
            loader_overrides: overrides,
            cloud_config_bundle: CloudConfigBundleFixture::loader_with_enterprise_config(
                r#"model = "cloud"
model_provider = "cloud-provider"
"#,
            ),
            ..Default::default()
        },
        &NoopThreadConfigLoader,
    )
    .await?;

    let merged = layers.effective_config();
    let table = merged.as_table().expect("merged config should be a table");
    assert_eq!(table.get("model"), Some(&TomlValue::String("user".into())));
    assert_eq!(
        table.get("model_provider"),
        Some(&TomlValue::String("cloud-provider".into()))
    );
    assert_eq!(
        table.get("review_model"),
        Some(&TomlValue::String("system-review".into()))
    );
    assert_eq!(
        layers
            .layers_low_to_high()
            .map(|layer| layer.name.clone())
            .collect::<Vec<_>>(),
        vec![
            ConfigLayerSource::PackagedDefaults {
                file: AbsolutePathBuf::from_absolute_path(std::env::current_exe()?)?,
            },
            ConfigLayerSource::System {
                file: AbsolutePathBuf::from_absolute_path(&system_config_path)?,
            },
            ConfigLayerSource::EnterpriseManaged {
                id: "cfg_1".to_string(),
                name: "Base config".to_string(),
            },
            ConfigLayerSource::User {
                file: AbsolutePathBuf::from_absolute_path(codex_home.join(CONFIG_TOML_FILE))?,
                profile: None,
            },
        ]
    );

    Ok(())
}

#[tokio::test]
async fn load_config_layers_includes_cloud_hook_requirements() -> anyhow::Result<()> {
    let tmp = tempdir()?;
    let codex_home = tmp.path().join("home");
    tokio::fs::create_dir_all(&codex_home).await?;
    let managed_dir = tmp.path().join("managed-hooks");
    tokio::fs::create_dir_all(&managed_dir).await?;
    let cwd = AbsolutePathBuf::from_absolute_path(tmp.path())?;

    let requirements = format!(
        r#"
[hooks]
managed_dir = '{}'

[[hooks.PreToolUse]]
matcher = "^Bash$"

[[hooks.PreToolUse.hooks]]
type = "command"
command = 'python3 {}/pre.py'
timeout = 10
statusMessage = "checking"
"#,
        managed_dir.display(),
        managed_dir.display()
    );
    let expected: ConfigRequirementsToml = toml::from_str(&requirements)?;
    let cloud_config_bundle =
        CloudConfigBundleFixture::loader_with_enterprise_requirement(requirements);

    let layers = load_config_layers_state(
        &TestFileSystem,
        &codex_home,
        Some(cwd),
        &[] as &[(String, TomlValue)],
        ConfigLoadOptions {
            loader_overrides: LoaderOverrides::without_managed_config_for_tests(),
            cloud_config_bundle,
            ..Default::default()
        },
        &NoopThreadConfigLoader,
    )
    .await?;

    assert_eq!(layers.requirements_toml().hooks, expected.hooks);
    assert_eq!(
        layers
            .requirements()
            .managed_hooks
            .as_ref()
            .map(|hooks| hooks.source.clone()),
        Some(Some(cloud_config_bundle_requirement_source()))
    );

    Ok(())
}

#[tokio::test]
async fn load_config_layers_resolves_relative_bundle_requirements_paths_against_codex_home()
-> anyhow::Result<()> {
    let tmp = tempdir()?;
    let codex_home = tmp.path().join("home");
    tokio::fs::create_dir_all(&codex_home).await?;
    let cwd = AbsolutePathBuf::from_absolute_path(tmp.path())?;

    let requirements = r#"
[permissions.filesystem]
deny_read = ["secrets/**"]
"#;
    let cloud_config_bundle =
        CloudConfigBundleFixture::loader_with_enterprise_requirement(requirements);

    let layers = load_config_layers_state(
        &TestFileSystem,
        &codex_home,
        Some(cwd),
        &[] as &[(String, TomlValue)],
        ConfigLoadOptions {
            loader_overrides: LoaderOverrides::without_managed_config_for_tests(),
            cloud_config_bundle,
            ..Default::default()
        },
        &NoopThreadConfigLoader,
    )
    .await?;

    let permissions = layers
        .requirements_toml()
        .permissions
        .clone()
        .expect("permissions requirements should load");
    let filesystem = permissions
        .filesystem
        .expect("filesystem requirements should load");

    assert_eq!(
        filesystem.deny_read,
        Some(vec![
            FilesystemDenyReadPattern::from_input(&format!("{}/secrets/**", codex_home.display()))
                .expect("bundle requirements path should resolve against codex_home")
        ])
    );

    Ok(())
}

#[tokio::test]
async fn strict_config_rejects_unknown_cloud_config_key() {
    let tmp = tempdir().expect("tempdir");
    let codex_home = tmp.path().join("home");
    tokio::fs::create_dir_all(&codex_home)
        .await
        .expect("create codex home");
    let cwd = AbsolutePathBuf::from_absolute_path(tmp.path()).expect("cwd");

    let err = load_config_layers_state(
        &TestFileSystem,
        &codex_home,
        Some(cwd),
        &[] as &[(String, TomlValue)],
        ConfigLoadOptions {
            loader_overrides: LoaderOverrides::without_managed_config_for_tests(),
            strict_config: true,
            cloud_config_bundle: CloudConfigBundleFixture::loader_with_enterprise_config(
                "unknown_key = true",
            ),
        },
        &NoopThreadConfigLoader,
    )
    .await
    .expect_err("strict config should reject unknown cloud config keys");

    assert!(
        err.to_string()
            .contains("unknown configuration field `unknown_key`"),
        "{err:?}"
    );
}

#[tokio::test]
async fn load_config_layers_applies_matching_remote_sandbox_config() -> anyhow::Result<()> {
    let tmp = tempdir()?;
    let codex_home = tmp.path().join("home");
    tokio::fs::create_dir_all(&codex_home).await?;
    let cwd = AbsolutePathBuf::from_absolute_path(tmp.path())?;

    let requirements = r#"
            allowed_sandbox_modes = ["read-only"]

            [[remote_sandbox_config]]
            hostname_patterns = ["*"]
            allowed_sandbox_modes = ["read-only", "workspace-write"]
        "#;
    let cloud_config_bundle =
        CloudConfigBundleFixture::loader_with_enterprise_requirement(requirements);
    let layers = load_config_layers_state(
        &TestFileSystem,
        &codex_home,
        Some(cwd),
        &[] as &[(String, TomlValue)],
        ConfigLoadOptions {
            loader_overrides: LoaderOverrides::without_managed_config_for_tests(),
            cloud_config_bundle,
            ..Default::default()
        },
        &NoopThreadConfigLoader,
    )
    .await?;

    assert_eq!(
        layers.requirements_toml().allowed_sandbox_modes,
        Some(vec![
            crate::SandboxModeRequirement::ReadOnly,
            crate::SandboxModeRequirement::WorkspaceWrite,
        ])
    );
    assert!(
        layers
            .requirements()
            .permission_profile
            .can_set(&PermissionProfile::workspace_write())
            .is_ok()
    );

    Ok(())
}

#[tokio::test]
async fn load_config_layers_fails_when_cloud_config_bundle_loader_fails() -> anyhow::Result<()> {
    let tmp = tempdir()?;
    let codex_home = tmp.path().join("home");
    tokio::fs::create_dir_all(&codex_home).await?;
    let cwd = AbsolutePathBuf::from_absolute_path(tmp.path())?;

    let err = load_config_layers_state(
        &TestFileSystem,
        &codex_home,
        Some(cwd),
        &[] as &[(String, TomlValue)],
        ConfigLoadOptions {
            cloud_config_bundle: CloudConfigBundleLoader::new(async {
                Err(CloudConfigBundleLoadError::new(
                    crate::CloudConfigBundleLoadErrorCode::RequestFailed,
                    /*status_code*/ None,
                    "cloud config bundle failed",
                ))
            }),
            ..Default::default()
        },
        &NoopThreadConfigLoader,
    )
    .await
    .expect_err("cloud config bundle failure should fail closed");

    assert_eq!(err.kind(), std::io::ErrorKind::Other);
    assert!(err.to_string().contains("cloud config bundle failed"));

    Ok(())
}
