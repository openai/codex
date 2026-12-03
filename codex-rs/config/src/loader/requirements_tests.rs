#![cfg(test)]

//! Constraints and relative paths loaded from a requirements file.

use crate::ConfigRequirements;
use crate::ConfigRequirementsWithSources;
use crate::FilesystemDenyReadPattern;
use crate::RequirementSource;
use crate::compose_requirements;
use crate::loader::load_requirements_toml;
use crate::loader::test_support::TestFileSystem;
use codex_protocol::config_types::WebSearchMode;
use codex_protocol::protocol::AskForApproval;
use codex_utils_absolute_path::AbsolutePathBuf;
use pretty_assertions::assert_eq;
use std::collections::BTreeMap;
use tempfile::tempdir;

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
