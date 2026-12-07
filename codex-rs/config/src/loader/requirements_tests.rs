#![cfg(test)]

//! Loading requirements, resolving paths and applying managed constraints.

use super::LegacyManagedConfigToml;
use super::legacy_requirements_to_toml_value;
use super::load_config_layers_state;
use super::load_guardian_policy_snapshot;
use crate::CONFIG_TOML_FILE;
use crate::ConfigLayerSource;
use crate::ConfigRequirements;
use crate::ConfigRequirementsToml;
use crate::ConfigRequirementsWithSources;
use crate::FilesystemDenyReadPattern;
use crate::RequirementSource;
use crate::compose_requirements;
use crate::loader::load_requirements_toml;
use crate::loader::test_support::TestFileSystem;
use crate::state::ConfigLayerEntry;
use crate::state::ConfigLayerStack;
use crate::state::ConfigLoadOptions;
use crate::state::LoaderOverrides;
use codex_protocol::config_types::ApprovalsReviewer;
use codex_protocol::config_types::SandboxMode;
use codex_protocol::config_types::WebSearchMode;
use codex_protocol::protocol::AskForApproval;
use codex_utils_absolute_path::AbsolutePathBuf;
use pretty_assertions::assert_eq;
use std::collections::BTreeMap;
use std::io;
use tempfile::tempdir;
use toml::Value as TomlValue;

async fn load_single_requirements_toml(
    requirements_file: &AbsolutePathBuf,
) -> anyhow::Result<ConfigRequirementsWithSources> {
    let layer = load_requirements_toml(&TestFileSystem, requirements_file)
        .await?
        .expect("requirements.toml should load");
    Ok(compose_requirements(vec![layer])?.expect("requirements should be present"))
}

#[tokio::test(flavor = "current_thread")]
async fn load_requirements_toml_produces_expected_constraints() -> anyhow::Result<()> {
    let tmp = tempdir()?;
    let requirements_file = tmp.path().join("requirements.toml");
    tokio::fs::write(
        &requirements_file,
        r#"
allowed_approval_policies = ["never", "on-request"]
allowed_web_search_modes = ["cached"]
enforce_residency = "us"

[features]
personality = true
"#,
    )
    .await?;

    let config_requirements_toml =
        load_single_requirements_toml(&AbsolutePathBuf::try_from(requirements_file)?).await?;

    assert_eq!(
        config_requirements_toml
            .allowed_approval_policies
            .as_deref()
            .cloned(),
        Some(vec![AskForApproval::Never, AskForApproval::OnRequest])
    );
    assert_eq!(
        config_requirements_toml
            .allowed_web_search_modes
            .as_deref()
            .cloned(),
        Some(vec![crate::WebSearchModeRequirement::Cached])
    );
    assert_eq!(
        config_requirements_toml
            .feature_requirements
            .as_ref()
            .map(|requirements| requirements.value.clone()),
        Some(crate::FeatureRequirementsToml {
            entries: BTreeMap::from([("personality".to_string(), true)]),
            ..Default::default()
        })
    );
    let config_requirements: ConfigRequirements = config_requirements_toml.try_into()?;
    assert_eq!(
        config_requirements.approval_policy.value(),
        AskForApproval::Never
    );
    config_requirements
        .approval_policy
        .can_set(&AskForApproval::Never)?;
    config_requirements
        .approval_policy
        .can_set(&AskForApproval::OnRequest)?;
    assert_eq!(
        config_requirements.web_search_mode.value(),
        WebSearchMode::Cached
    );
    config_requirements
        .web_search_mode
        .can_set(&WebSearchMode::Cached)?;
    config_requirements
        .web_search_mode
        .can_set(&WebSearchMode::Disabled)?;
    assert!(
        config_requirements
            .web_search_mode
            .can_set(&WebSearchMode::Live)
            .is_err()
    );
    assert_eq!(
        config_requirements.enforce_residency.value(),
        Some(crate::ResidencyRequirement::Us)
    );
    assert_eq!(
        config_requirements
            .feature_requirements
            .as_ref()
            .map(|requirements| requirements.value.clone()),
        Some(crate::FeatureRequirementsToml {
            entries: BTreeMap::from([("personality".to_string(), true)]),
            ..Default::default()
        })
    );
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn load_requirements_toml_resolves_deny_read_against_parent() -> anyhow::Result<()> {
    let tmp = tempdir()?;
    let requirements_dir = tmp.path().join("managed");
    tokio::fs::create_dir_all(&requirements_dir).await?;
    let requirements_file = requirements_dir.join("requirements.toml");
    tokio::fs::write(
        &requirements_file,
        r#"
[permissions.filesystem]
deny_read = ["./sensitive", "../shared/secret.txt"]
"#,
    )
    .await?;

    let requirements_file = AbsolutePathBuf::try_from(requirements_file)?;
    let config_requirements_toml = load_single_requirements_toml(&requirements_file).await?;

    let permissions = config_requirements_toml
        .permissions
        .expect("permissions requirements should load");
    let filesystem = permissions
        .value
        .filesystem
        .expect("filesystem requirements should load");
    let deny_read = filesystem.deny_read.expect("deny_read paths should load");

    assert_eq!(
        deny_read,
        vec![
            FilesystemDenyReadPattern::from(AbsolutePathBuf::try_from(
                requirements_dir.join("sensitive")
            )?,),
            FilesystemDenyReadPattern::from(AbsolutePathBuf::try_from(
                tmp.path().join("shared").join("secret.txt"),
            )?),
        ]
    );
    assert_eq!(
        permissions.source,
        RequirementSource::SystemRequirementsToml {
            file: requirements_file,
        }
    );

    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn load_requirements_toml_resolves_deny_read_glob_against_parent() -> anyhow::Result<()> {
    let tmp = tempdir()?;
    let requirements_dir = tmp.path().join("managed");
    tokio::fs::create_dir_all(&requirements_dir).await?;
    let requirements_file = requirements_dir.join("requirements.toml");
    tokio::fs::write(
        &requirements_file,
        r#"
[permissions.filesystem]
deny_read = ["./sensitive/**/*.txt"]
"#,
    )
    .await?;

    let requirements_file = AbsolutePathBuf::try_from(requirements_file)?;
    let config_requirements_toml = load_single_requirements_toml(&requirements_file).await?;

    let permissions = config_requirements_toml
        .permissions
        .expect("permissions requirements should load");
    let filesystem = permissions
        .value
        .filesystem
        .expect("filesystem requirements should load");
    let deny_read = filesystem
        .deny_read
        .expect("deny_read patterns should load");

    assert_eq!(
        deny_read,
        vec![
            FilesystemDenyReadPattern::from_input(&format!(
                "{}/sensitive/**/*.txt",
                requirements_dir.display()
            ))
            .expect("normalize glob pattern")
        ]
    );
    assert_eq!(
        permissions.source,
        RequirementSource::SystemRequirementsToml {
            file: requirements_file,
        }
    );

    Ok(())
}

#[tokio::test]
async fn managed_browser_import_denial_survives_user_and_session_config() {
    let tmp = tempdir().expect("tempdir");
    let allow = "[in_app_browser]\nallow_external_browser_settings_import = true";
    let deny = "[in_app_browser]\nallow_external_browser_settings_import = false";
    let requirements_path = tmp.path().join("requirements.toml");
    std::fs::write(&requirements_path, allow).expect("write system requirements");
    std::fs::write(tmp.path().join(CONFIG_TOML_FILE), allow).expect("write user config");
    let mut loader_overrides = LoaderOverrides::without_managed_config_for_tests();
    loader_overrides.system_requirements_path = Some(requirements_path);

    let stack = load_config_layers_state(
        &TestFileSystem,
        tmp.path(),
        /*cwd*/ None,
        &[(
            "in_app_browser.allow_external_browser_settings_import".to_string(),
            TomlValue::Boolean(true),
        )],
        ConfigLoadOptions {
            loader_overrides,
            strict_config: false,
            cloud_config_bundle:
                crate::test_support::CloudConfigBundleFixture::enterprise_requirement(deny)
                    .add_enterprise_requirement("[in_app_browser]")
                    .into_loader(),
        },
        &crate::NoopThreadConfigLoader,
    )
    .await
    .expect("load managed browser import requirement");

    assert_eq!(
        stack.requirements_toml(),
        &toml::from_str::<ConfigRequirementsToml>(deny).expect("expected requirement"),
    );
}

#[tokio::test]
async fn ignoring_login_requirements_preserves_local_auth_backend_requirements() {
    let tmp = tempdir().expect("tempdir");
    let requirements_path = tmp.path().join("requirements.toml");
    std::fs::write(
        &requirements_path,
        r#"allowed_login_methods = ["chatgpt"]
allowed_chatgpt_workspaces = ["managed-workspace"]
cli_auth_credentials_store = "keyring"
chatgpt_base_url = "https://managed.example/backend-api/"
"#,
    )
    .expect("write local authentication requirements");

    let mut overrides = LoaderOverrides::without_managed_config_for_tests();
    overrides.system_requirements_path = Some(requirements_path);
    overrides.ignore_login_requirements = true;

    let stack = load_config_layers_state(
        &TestFileSystem,
        tmp.path(),
        /*cwd*/ None,
        &[],
        overrides,
        &crate::NoopThreadConfigLoader,
    )
    .await
    .expect("load configuration with remote login exemptions");

    let requirements = stack.requirements();
    assert_eq!(requirements.allowed_login_methods, None);
    assert_eq!(requirements.allowed_chatgpt_workspaces, None);
    assert_eq!(
        requirements
            .cli_auth_credentials_store
            .as_ref()
            .map(|required| required.value),
        Some(crate::types::AuthCredentialsStoreMode::Keyring)
    );
    assert_eq!(
        requirements
            .chatgpt_base_url
            .as_ref()
            .map(|required| required.value.as_str()),
        Some("https://managed.example/backend-api/")
    );
}

#[tokio::test]
async fn guardian_refresh_validates_fallback_after_merging_retained_layers() {
    let home = tempdir().unwrap();
    let pin = AbsolutePathBuf::from_absolute_path(home.path().join("models.json")).unwrap();
    let mut stack = ConfigLayerStack::new(
        vec![
            ConfigLayerEntry::new(
                ConfigLayerSource::EnterpriseManaged {
                    id: "workspace".into(),
                    name: "Workspace".into(),
                },
                toml::from_str("[auto_review]\npolicy = 'old policy'").unwrap(),
            ),
            ConfigLayerEntry::new(
                ConfigLayerSource::SessionFlags,
                toml::from_str("model = 'session-model'").unwrap(),
            ),
        ],
        ConfigRequirements {
            model_catalog_json: Some(crate::Sourced::new(pin.clone(), RequirementSource::Unknown)),
            allow_login_shell: Some(crate::Sourced::new(
                /*value*/ false,
                RequirementSource::Unknown,
            )),
            ..Default::default()
        },
        ConfigRequirementsToml {
            model_catalog_json: Some(pin),
            allow_login_shell: Some(false),
            ..Default::default()
        },
    )
    .unwrap();
    let path = home.path().join("managed.toml");
    std::fs::write(&path, "sandbox_mode = 'invalid'").unwrap();
    let overrides = LoaderOverrides::with_managed_config_path_for_tests(path);
    let load = |cloud_config_bundle, revision| {
        load_guardian_policy_snapshot(
            &TestFileSystem,
            home.path(),
            &overrides,
            cloud_config_bundle,
            revision,
        )
    };
    let bundle =
        crate::test_support::CloudConfigBundleFixture::enterprise_config("model = 'irrelevant'")
            .add_enterprise_config("auto_review = 1")
            .add_enterprise_config("auto_review.policy = 'lower priority'")
            .add_enterprise_requirement("model_catalog_json = 'models.json'")
            .add_enterprise_requirement("allowed_approvals_reviewers = ['auto_review']")
            .into_loader();
    let snapshot = load(&bundle, /*revision*/ 1).await.unwrap();
    let before = stack.effective_config();
    let mut retained = stack.clone();
    stack.apply_guardian_policy(&snapshot);
    assert!(stack.loaded_model_catalog_is_pinned());
    retained.retain_guardian_policy_from(&stack);
    assert_eq!(retained, stack);
    assert!(
        stack
            .requirements()
            .approvals_reviewer
            .can_set(&codex_protocol::config_types::ApprovalsReviewer::User)
            .is_err()
    );
    assert_eq!(stack.effective_config(), before);
    assert_eq!(
        stack.requirements().allow_login_shell,
        Some(crate::Sourced::new(
            /*value*/ false,
            RequirementSource::Unknown
        ))
    );
    assert!(stack.guardian_config().is_err());

    let local = stack
        .clone()
        .with_session_config(toml::from_str("auto_review.policy = 'local'").unwrap())
        .unwrap();
    assert_eq!(
        local.guardian_config().unwrap(),
        crate::config_toml::AutoReviewToml {
            policy: Some("local".to_owned()),
            ..Default::default()
        }
    );
    // Removing the workspace bundle must not revive its old managed fallback.
    let removed = load(
        &crate::CloudConfigBundleLoader::default(),
        snapshot.revision + 1,
    )
    .await
    .unwrap();
    stack.apply_guardian_policy(&removed);
    assert!(!stack.loaded_model_catalog_is_pinned());
    retained.retain_guardian_policy_from(&stack);
    assert!(!retained.loaded_model_catalog_is_pinned());
    assert_eq!(
        stack.guardian_config().unwrap(),
        crate::config_toml::AutoReviewToml::default()
    );
}

#[test]
fn legacy_managed_config_backfill_includes_read_only_sandbox_mode() -> io::Result<()> {
    let legacy = LegacyManagedConfigToml {
        approval_policy: None,
        approvals_reviewer: None,
        sandbox_mode: Some(SandboxMode::WorkspaceWrite),
    };

    assert_eq!(
        legacy_requirements_to_toml_value(legacy)?,
        TomlValue::Table(toml::map::Map::from_iter([(
            "allowed_sandbox_modes".to_string(),
            TomlValue::Array(vec![
                TomlValue::String("read-only".to_string()),
                TomlValue::String("workspace-write".to_string()),
            ]),
        )]))
    );
    Ok(())
}

#[test]
fn legacy_managed_config_backfill_allows_user_when_guardian_is_required() -> io::Result<()> {
    let legacy = LegacyManagedConfigToml {
        approval_policy: None,
        approvals_reviewer: Some(ApprovalsReviewer::AutoReview),
        sandbox_mode: None,
    };

    assert_eq!(
        legacy_requirements_to_toml_value(legacy)?,
        TomlValue::Table(toml::map::Map::from_iter([(
            "allowed_approvals_reviewers".to_string(),
            TomlValue::Array(vec![
                TomlValue::String("auto_review".to_string()),
                TomlValue::String("user".to_string()),
            ]),
        )]))
    );
    Ok(())
}

#[test]
fn legacy_managed_config_backfill_preserves_user_only_approvals_reviewer() -> io::Result<()> {
    let legacy = LegacyManagedConfigToml {
        approval_policy: None,
        approvals_reviewer: Some(ApprovalsReviewer::User),
        sandbox_mode: None,
    };

    assert_eq!(
        legacy_requirements_to_toml_value(legacy)?,
        TomlValue::Table(toml::map::Map::from_iter([(
            "allowed_approvals_reviewers".to_string(),
            TomlValue::Array(vec![TomlValue::String("user".to_string())]),
        )]))
    );
    Ok(())
}
