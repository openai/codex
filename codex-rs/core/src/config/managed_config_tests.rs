#![cfg(test)]

//! How managed requirements constrain runtime settings, permissions and approval decisions.

use super::*;
use crate::config::config_fixture::ConfigFixture;
use crate::config::config_fixture::load_base_config_in_cwd;
use codex_config::CONFIG_TOML_FILE;
use codex_config::ConfigLayerStack;
use codex_config::ConfigPathContext;
use codex_config::LoaderOverrides;
use codex_config::RequirementSource;
use codex_config::Sourced;
use codex_config::config_toml::AutoReviewToml;
use codex_config::config_toml::ConfigToml;
use codex_config::permissions_toml::PermissionProfileToml;
use codex_config::test_support::CloudConfigBundleFixture;
use codex_config::types::ApprovalsReviewer;
use codex_config::types::OtelExporterKind;
use codex_exec_server::LOCAL_FS;
use codex_features::Feature;
use codex_model_provider::ProviderCapabilities;
use codex_models_manager::bundled_models_response;
use codex_protocol::config_types::TrustLevel;
use codex_protocol::models::BUILT_IN_PERMISSION_PROFILE_DANGER_FULL_ACCESS;
use codex_protocol::models::BUILT_IN_PERMISSION_PROFILE_WORKSPACE;
use codex_protocol::models::PermissionProfile;
use codex_protocol::permissions::FileSystemSandboxEntry;
use codex_protocol::protocol::AskForApproval;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathConvention;
use codex_utils_path_uri::PathUri;
use core_test_support::PathBufExt;
use core_test_support::TempDirExt;
use pretty_assertions::assert_eq;
use std::collections::BTreeMap;
use tempfile::TempDir;
use tempfile::tempdir;
use toml::Value as TomlValue;

fn enterprise_config_builder(
    codex_home: &TempDir,
    requirements: impl Into<String>,
) -> ConfigBuilder {
    ConfigBuilder::without_managed_config_for_tests()
        .codex_home(codex_home.path().to_path_buf())
        .cloud_config_bundle(
            CloudConfigBundleFixture::loader_with_enterprise_requirement(requirements),
        )
}

/// Load the enterprise requirements with `codex_home` as the fallback working directory.
async fn load_with_enterprise_requirement(
    codex_home: &TempDir,
    requirements: impl Into<String>,
) -> std::io::Result<Config> {
    enterprise_config_builder(codex_home, requirements)
        .fallback_cwd(Some(codex_home.path().to_path_buf()))
        .build()
        .await
}

#[tokio::test]
async fn managed_sqlite_home_preserves_configured_log_dir() -> std::io::Result<()> {
    let home = TempDir::new()?;
    let diagnostics = home.path().join("diagnostics");
    let state = home.path().join("managed-state");
    for (user_config, requirements) in [
        (
            format!("log_dir = {diagnostics:?}\n"),
            format!("sqlite_home = {state:?}"),
        ),
        (
            String::new(),
            format!("sqlite_home = {state:?}\nlog_dir = {diagnostics:?}"),
        ),
    ] {
        std::fs::write(home.path().join(CONFIG_TOML_FILE), user_config)?;
        let config = load_with_enterprise_requirement(&home, requirements).await?;
        assert_eq!(
            (
                config.sqlite.logs_db_path().parent(),
                config.log_dir.as_path(),
                config.configured_log_dir(),
            ),
            (
                Some(state.as_path()),
                diagnostics.as_path(),
                Some(diagnostics.as_path()),
            ),
        );
    }
    Ok(())
}

#[tokio::test]
async fn load_config_uses_requirements_guardian_policy_config() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    let config_layer_stack = ConfigLayerStack::new(
        Vec::new(),
        Default::default(),
        codex_config::ConfigRequirementsToml {
            guardian_policy_config: Some(
                "  Use the workspace-managed guardian policy.  ".to_string(),
            ),
            ..Default::default()
        },
    )
    .map_err(std::io::Error::other)?;

    let config = Config::load_config_with_layer_stack(
        LOCAL_FS.as_ref(),
        ConfigToml::default(),
        ConfigOverrides {
            cwd: Some(codex_home.path().to_path_buf()),
            ..Default::default()
        },
        codex_home.abs(),
        config_layer_stack,
    )
    .await?;

    assert_eq!(
        config.guardian_policy_config.as_deref(),
        Some("Use the workspace-managed guardian policy.")
    );

    Ok(())
}

#[test_case::test_case("", "longer than four bytes", "also longer than four bytes", None; "uncapped")]
#[test_case::test_case("max_instruction_tokens = 1", "éé", "abcd", None; "limit_per_prompt")]
#[test_case::test_case("max_instruction_tokens = 1", "ééx", "abcd", Some("housekeeper.routing_instructions"); "routing_over_limit")]
#[test_case::test_case("max_instruction_tokens = 1", "éé", "abcde", Some("reviewer.retrieval_instructions"); "retrieval_over_limit")]
fn guardian_v3_validates_each_custom_prompt(
    cap: &str,
    routing: &str,
    retrieval: &str,
    oversized_field: Option<&str>,
) {
    let cfg: ConfigToml = toml::from_str(&format!(
        r#"
        [features.guardianv3]
        {cap}
        [features.guardianv3.housekeeper]
        routing_instructions = "{routing}"
        [features.guardianv3.reviewer]
        retrieval_instructions = "{retrieval}"
    "#
    ))
    .unwrap();
    let result = resolve_guardian_v3_config(cfg.features.unwrap().guardianv3);
    match oversized_field {
        Some(field) => assert_eq!(
            result.unwrap_err().to_string(),
            format!(
                "features.guardianv3.{field} is 2 estimated tokens, exceeding max_instruction_tokens = 1"
            )
        ),
        None => assert!(result.unwrap().is_some()),
    }
}

#[test_case::test_case("", codex_protocol::TranscriptFormat::Line; "default_line")]
#[test_case::test_case("[guardianv2]\ntranscript_mode = 'line'", codex_protocol::TranscriptFormat::Line; "explicit_line")]
#[test_case::test_case("[guardianv2]\ntranscript_mode = 'json'", codex_protocol::TranscriptFormat::Json; "explicit_json")]
#[test_case::test_case("[guardianv2]\nasync_classifier_mode = 'snapshot'", codex_protocol::TranscriptFormat::Line; "legacy_snapshot")]
#[test_case::test_case("[guardianv2]\nasync_classifier_mode = 'conversation'", codex_protocol::TranscriptFormat::Line; "legacy_conversation")]
#[tokio::test]
async fn load_config_uses_auto_review_guardian_policy_config(
    features: &str,
    expected_mode: codex_protocol::TranscriptFormat,
) -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    let cfg = ConfigToml {
        features: Some(toml::from_str(features).unwrap()),
        auto_review: Some(AutoReviewToml {
            policy: Some("  Use the user-configured guardian policy.  ".to_string()),
            ..Default::default()
        }),
        ..Default::default()
    };

    let config = load_base_config_in_cwd(codex_home.abs(), codex_home.path(), cfg).await?;

    assert_eq!(
        (
            config.guardian_transcript_mode,
            config.guardian_policy_config.as_deref(),
        ),
        (
            expected_mode,
            Some("Use the user-configured guardian policy."),
        )
    );

    assert_eq!(
        config.startup_warnings.iter().any(|warning| warning
            .contains("`[features.guardianv2].async_classifier_mode` is deprecated and ignored.")),
        features.contains("async_classifier_mode"),
    );

    Ok(())
}

#[test_case::test_case("sync")]
#[test_case::test_case("async")]
#[tokio::test]
async fn explicit_elastic_budget_validates_sections_when_enabled(target: &str) {
    const TOOL_ENTRY_TOKENS: usize = 9_000;
    let reduced_total = format!(
        r#"[features.guardianv2.sync_elastic_sections.transcript_tools]
min_total_section_tokens = {TOOL_ENTRY_TOKENS}
max_section_entry_tokens = {TOOL_ENTRY_TOKENS}
"#
    );
    let excessive_minimum = codex_guardian_context::DEFAULT_MAX_INPUT_TOKENS + 1;
    let minimum_above_budget = format!(
        r#"[features.guardianv2.sync_elastic_sections.root_conversation_messages]
min_total_section_tokens = {excessive_minimum}
max_section_entry_tokens = 1
"#
    );
    let maximum_below_minimum = r#"[features.guardianv2.sync_elastic_sections.root_conversation_messages]
min_total_section_tokens = 1
max_section_entry_tokens = 1
max_total_section_tokens = 0
"#;
    let home = TempDir::new().unwrap();
    for (sections, invalid_when_enabled) in [
        (reduced_total.as_str(), false),
        (
            r#"[features.guardianv2.sync_elastic_sections.transcript_tools]
min_total_section_tokens = 1
max_section_entry_tokens = 0
"#,
            true,
        ),
        ("", true),
        (maximum_below_minimum, true),
        (minimum_above_budget.as_str(), true),
        (
            r#"[features.guardianv2.sync_elastic_sections.root_messages]
min_total_section_tokens = 1
max_section_entry_tokens = 1
[features.guardianv2.sync_elastic_sections.root_conversation_messages]
min_total_section_tokens = 1
max_section_entry_tokens = 1
"#,
            true,
        ),
    ] {
        // Async without a table uses the built-in limits, covered below.
        if target == "async" && sections.is_empty() {
            continue;
        }
        for enabled in [false, true] {
            let sync = target == "sync" && enabled;
            let async_scoring = target == "async" && enabled;
            let toml = format!(
                "[features.guardianv2]\nenabled = false\nsync_elastic_budgeting = {sync}\nasync_elastic_budgeting = {async_scoring}\n{sections}"
            );
            let cfg = toml::from_str(&toml).unwrap();
            let result = load_base_config_in_cwd(home.abs(), home.path(), cfg).await;
            assert_eq!(result.is_err(), enabled && invalid_when_enabled);
        }
    }
}

#[tokio::test]
async fn transcript_audio_elastic_budget_loads_for_both_reviewers() {
    use codex_guardian_context::ElasticSection;
    use codex_guardian_context::ElasticSectionLimits;

    const AUDIO_RESERVATION_TOKENS: usize = 2_000;
    const AUDIO_ENTRY_TOKENS: usize = 500;
    const AUDIO_MAXIMUM_TOKENS: usize = 4_000;
    let mut policy = core_test_support::guardian::elastic_budget_config();
    let messages = policy.sections[&ElasticSection::TranscriptMessages];
    policy.sections.insert(
        ElasticSection::TranscriptMessages,
        ElasticSectionLimits::new(
            messages.min_total_section_tokens() - AUDIO_RESERVATION_TOKENS,
            messages.max_section_entry_tokens(),
        )
        .unwrap(),
    );
    policy.sections.insert(
        ElasticSection::TranscriptAudio,
        ElasticSectionLimits::new(AUDIO_RESERVATION_TOKENS, AUDIO_ENTRY_TOKENS)
            .unwrap()
            .with_max_total_section_tokens(AUDIO_MAXIMUM_TOKENS)
            .unwrap(),
    );
    let sections = toml::Value::try_from(&policy.sections).unwrap();
    let home = TempDir::new().unwrap();
    let toml = format!(
        "[features.guardianv2]\nsync_elastic_budgeting = true\nsync_elastic_sections = {sections}"
    );
    let cfg = toml::from_str(&toml).unwrap();
    let config = load_base_config_in_cwd(home.abs(), home.path(), cfg)
        .await
        .unwrap();
    assert_eq!(
        (
            config.guardian_sync_elastic_budget,
            config.guardian_async_elastic_budget
        ),
        (Some(policy.clone()), Some(policy)),
    );
}

#[tokio::test]
async fn both_reviewers_share_the_default_elastic_budget() {
    let config = super::test_config().await;
    let budget = config.guardian_sync_elastic_budget.unwrap();
    budget.validate().unwrap();
    assert_eq!(config.guardian_async_elastic_budget, Some(budget));
}

#[test_case::test_case("", codex_guardian_context::ContextBudgeting::Elastic; "default_capture")]
#[test_case::test_case("sync_elastic_budgeting = false", codex_guardian_context::ContextBudgeting::Fixed; "fixed_capture")]
#[tokio::test]
async fn async_elastic_opt_in_uses_builtin_limits_without_changing_capture(
    sync_setting: &str,
    capture: codex_guardian_context::ContextBudgeting,
) {
    let home = TempDir::new().unwrap();
    let cfg = toml::from_str(&format!(
        "[features.guardianv2]\n{sync_setting}\nasync_elastic_budgeting = true"
    ))
    .unwrap();
    let config = load_base_config_in_cwd(home.abs(), home.path(), cfg)
        .await
        .unwrap();
    assert_eq!(config.guardian_context_budgeting(), capture);
    assert_eq!(
        config.guardian_async_elastic_budget,
        Some(codex_guardian_context::ElasticBudgetConfig::synchronous().unwrap()),
    );
}

#[tokio::test]
async fn legacy_async_elastic_sections_cannot_override_shared_limits() {
    let home = TempDir::new().unwrap();
    let legacy = core_test_support::guardian::elastic_budget_config().sections;
    let sections = toml::Value::try_from(legacy).unwrap();
    let cfg = toml::from_str(&format!(
        "[features.guardianv2]\nasync_elastic_budgeting = true\nasync_elastic_sections = {sections}"
    ))
    .unwrap();
    let config = load_base_config_in_cwd(home.abs(), home.path(), cfg)
        .await
        .unwrap();
    assert_eq!(
        config.guardian_async_elastic_budget,
        Some(codex_guardian_context::ElasticBudgetConfig::synchronous().unwrap()),
    );
    assert!(config.startup_warnings.iter().any(|warning| {
        warning.contains("async_elastic_sections")
            && warning.contains("`sync_elastic_sections`")
            && warning.contains("`sync_elastic_budgeting`")
    }));
}

#[tokio::test]
async fn requirements_guardian_policy_beats_auto_review() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    for (managed_extra, expected_extra) in [
        (
            Some("  Use the managed additional policy.  "),
            Some("Use the managed additional policy."),
        ),
        (Some("   "), None),
        (None, None),
    ] {
        let config_layer_stack = ConfigLayerStack::new(
            Vec::new(),
            Default::default(),
            codex_config::ConfigRequirementsToml {
                guardian_policy_config: Some("Use the managed guardian policy.".to_string()),
                guardian_extra_policy: managed_extra.map(str::to_owned),
                ..Default::default()
            },
        )
        .map_err(std::io::Error::other)?;
        let cfg = ConfigToml {
            auto_review: Some(AutoReviewToml {
                policy: Some("Use the user-configured guardian policy.".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };

        let config = Config::load_config_with_layer_stack(
            LOCAL_FS.as_ref(),
            cfg,
            ConfigOverrides {
                cwd: Some(codex_home.path().to_path_buf()),
                ..Default::default()
            },
            codex_home.abs(),
            config_layer_stack,
        )
        .await?;

        assert_eq!(
            (
                config.guardian_policy_config.as_deref(),
                config.guardian_extra_policy.as_deref(),
            ),
            (Some("Use the managed guardian policy."), expected_extra,)
        );
    }
    Ok(())
}

#[tokio::test]
async fn load_config_ignores_empty_auto_review_guardian_policy_config() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    let cfg = ConfigToml {
        auto_review: Some(AutoReviewToml {
            policy: Some("   ".to_string()),
            experimental_conversation_history_prompt: Some(String::new()),
            ..Default::default()
        }),
        ..Default::default()
    };

    let config = load_base_config_in_cwd(codex_home.abs(), codex_home.path(), cfg).await?;

    assert_eq!(
        (
            config.guardian_policy_config,
            config.guardian_extra_policy,
            config.guardian_conversation_history_prompt,
        ),
        (None, None, None)
    );

    Ok(())
}

#[tokio::test]
async fn load_config_ignores_empty_requirements_guardian_policy_config() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    let config_layer_stack = ConfigLayerStack::new(
        Vec::new(),
        Default::default(),
        codex_config::ConfigRequirementsToml {
            guardian_policy_config: Some("   ".to_string()),
            guardian_extra_policy: Some("   ".to_string()),
            ..Default::default()
        },
    )
    .map_err(std::io::Error::other)?;

    let config = Config::load_config_with_layer_stack(
        LOCAL_FS.as_ref(),
        ConfigToml::default(),
        ConfigOverrides {
            cwd: Some(codex_home.path().to_path_buf()),
            ..Default::default()
        },
        codex_home.abs(),
        config_layer_stack,
    )
    .await?;

    assert_eq!(
        (config.guardian_policy_config, config.guardian_extra_policy),
        (None, None)
    );

    Ok(())
}

#[tokio::test]
async fn oversized_managed_developer_instructions_are_rejected_during_config_load()
-> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    // The policy text alone fits; rendering its required context markers must not.
    let instructions = "x".repeat(codex_utils_string::approx_bytes_for_tokens(
        /*tokens*/ 10_000,
    ));

    let error = load_with_enterprise_requirement(
        &codex_home,
        format!("additional_developer_instructions = {instructions:?}"),
    )
    .await
    .expect_err("oversized managed instructions must fail during config loading");

    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    let message = error.to_string();
    assert!(
        message.starts_with(
            "`additional_developer_instructions` from enterprise-managed requirements Base requirements (req_1) exceeds the model-context limit of 10000 estimated tokens"
        ),
        "unexpected config-load error: {message}"
    );
    Ok(())
}

#[tokio::test]
async fn requirements_disallowing_default_sandbox_falls_back_to_required_default()
-> std::io::Result<()> {
    let codex_home = TempDir::new()?;

    let config = enterprise_config_builder(&codex_home, r#"allowed_sandbox_modes = ["read-only"]"#)
        .build()
        .await?;
    assert_eq!(
        config.permissions.effective_permission_profile(),
        PermissionProfile::read_only()
    );
    Ok(())
}

#[tokio::test]
async fn explicit_sandbox_mode_falls_back_when_disallowed_by_requirements() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    std::fs::write(
        codex_home.path().join(CONFIG_TOML_FILE),
        r#"sandbox_mode = "danger-full-access"
"#,
    )?;

    let config =
        load_with_enterprise_requirement(&codex_home, r#"allowed_sandbox_modes = ["read-only"]"#)
            .await?;
    assert_eq!(
        config.permissions.effective_permission_profile(),
        PermissionProfile::read_only()
    );
    Ok(())
}

#[tokio::test]
async fn windows_sandbox_mode_falls_back_when_disallowed_by_requirements() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    std::fs::write(
        codex_home.path().join(CONFIG_TOML_FILE),
        r#"[windows]
sandbox = "unelevated"
"#,
    )?;

    let config = load_with_enterprise_requirement(
        &codex_home,
        r#"[windows]
allowed_sandbox_implementations = ["elevated"]
"#,
    )
    .await?;

    assert_eq!(
        config.permissions.windows_sandbox_mode,
        Some(codex_config::types::WindowsSandboxModeToml::Elevated)
    );
    assert!(
        config.startup_warnings.iter().any(|warning| warning
            .contains("Configured value for `windows.sandbox` is disallowed by requirements")),
        "{:?}",
        config.startup_warnings
    );
    Ok(())
}

#[tokio::test]
async fn danger_full_access_with_never_is_rejected_when_requirements_force_read_only()
-> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    std::fs::write(
        codex_home.path().join(CONFIG_TOML_FILE),
        r#"approval_policy = "never"
sandbox_mode = "danger-full-access"
"#,
    )?;

    let err =
        load_with_enterprise_requirement(&codex_home, r#"allowed_sandbox_modes = ["read-only"]"#)
            .await
            .expect_err("requirements-constrained yolo should require sandbox approval");

    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    assert_eq!(
        err.to_string(),
        "`approval_policy = \"never\"` cannot be used because requirements do not allow `sandbox_mode = \"danger-full-access\"`; Codex would fall back to read-only permissions with approvals disabled. Choose an `approval_policy` based on what you need, such as `on-request`, or choose an allowed sandbox mode."
    );
    Ok(())
}

#[test_case::test_case(""; "unrestricted")]
#[test_case::test_case("':workspace_roots' = 'deny'"; "child deny")]
#[tokio::test]
async fn named_full_access_profile_with_never_is_rejected_when_requirements_force_read_only(
    restriction: &str,
) -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    std::fs::write(
        codex_home.path().join(CONFIG_TOML_FILE),
        format!(
            r#"approval_policy = "never"
default_permissions = "dev"

[permissions.dev.filesystem]
":root" = "write"
{restriction}
"#
        ),
    )?;

    let err = load_with_enterprise_requirement(
        &codex_home,
        r#"allowed_sandbox_modes = ["read-only", "workspace-write"]"#,
    )
    .await
    .expect_err("requirements-constrained full-access profile should require sandbox approval");

    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    assert_eq!(
        err.to_string(),
        "`approval_policy = \"never\"` cannot be used because requirements do not allow `sandbox_mode = \"danger-full-access\"`; Codex would fall back to read-only permissions with approvals disabled. Choose an `approval_policy` based on what you need, such as `on-request`, or choose an allowed sandbox mode."
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn root_deny_preserves_workspace_write_under_requirements() -> anyhow::Result<()> {
    let fixture = ConfigFixture::new()?;
    fixture.write_requirements(r#"allowed_sandbox_modes = ["read-only", "workspace-write"]"#)?;
    fixture.write_user_config(
        r#"
default_permissions = "dev"
[permissions.dev.filesystem]
":root" = "write"
"/" = "deny"
":workspace_roots" = "write"
"#,
    )?;
    let config = fixture.load().await?;
    let policy = config.permissions.file_system_sandbox_policy();
    let cwd = config.cwd.as_path();
    assert!(policy.can_write_local_path_with_cwd(cwd, cwd));
    Ok(())
}

#[tokio::test]
async fn read_only_fallback_preserves_drive_scope() -> anyhow::Result<()> {
    let fixture = ConfigFixture::new()?;
    fixture.write_requirements(r#"allowed_sandbox_modes = ["read-only", "workspace-write"]"#)?;
    fixture.write_user_config(r#"default_permissions = ":workspace""#)?;
    let drive = PathUri::parse("file:///C:/")?;
    let profile = |access| {
        let entry = FileSystemSandboxEntry::new(drive.clone().into(), access);
        PermissionProfile::from_runtime_permissions(
            &FileSystemSandboxPolicy::restricted(vec![entry]),
            NetworkSandboxPolicy::Restricted,
        )
    };
    let config = fixture
        .builder()
        .harness_overrides(ConfigOverrides {
            permission_profile: Some(profile(FileSystemAccessMode::Write)),
            approval_policy: Some(AskForApproval::OnRequest),
            ..Default::default()
        })
        .build()
        .await?;
    let saved = config.permissions.effective_permission_profile();
    assert_eq!(saved, profile(FileSystemAccessMode::Read));
    let resumed = fixture
        .builder()
        .harness_overrides(ConfigOverrides {
            persisted_permission_profile: Some(saved),
            ..Default::default()
        })
        .build()
        .await?;
    assert_eq!(
        resumed.permissions.effective_permission_profile(),
        profile(FileSystemAccessMode::Read)
    );
    Ok(())
}

#[tokio::test]
async fn permission_profile_override_falls_back_when_disallowed_by_requirements()
-> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    std::fs::write(
        codex_home.path().join(CONFIG_TOML_FILE),
        "[features.network_proxy]\nenabled = true\nproxy_url = 'http://127.0.0.1:43128'\n",
    )?;
    let config = enterprise_config_builder(&codex_home, r#"allowed_sandbox_modes = ["read-only"]"#)
        .fallback_cwd(Some(codex_home.path().to_path_buf()))
        .harness_overrides(ConfigOverrides {
            permission_profile: Some(PermissionProfile::Disabled),
            ..Default::default()
        })
        .build()
        .await?;

    assert_eq!(
        config.permissions.effective_permission_profile(),
        PermissionProfile::read_only()
    );
    // Prepare the proxy while the candidate permits network, before fallback.
    let expected_network = NetworkProxySpec::from_config_and_constraints(
        NetworkProxyConfig {
            enabled: true,
            proxy_url: "http://127.0.0.1:43128".to_string(),
            ..Default::default()
        },
        /*requirements*/ None,
        &PermissionProfile::read_only(),
    )?;
    assert_eq!(config.permissions.network, Some(expected_network));
    Ok(())
}

#[tokio::test]
async fn active_profile_is_cleared_when_requirements_force_fallback() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    for overrides in [
        ConfigOverrides {
            default_permissions: Some(BUILT_IN_PERMISSION_PROFILE_DANGER_FULL_ACCESS.to_string()),
            ..Default::default()
        },
        ConfigOverrides {
            persisted_permission_profile_id: Some(
                BUILT_IN_PERMISSION_PROFILE_DANGER_FULL_ACCESS.to_string(),
            ),
            ..Default::default()
        },
    ] {
        let config =
            enterprise_config_builder(&codex_home, r#"allowed_sandbox_modes = ["read-only"]"#)
                .fallback_cwd(Some(codex_home.path().to_path_buf()))
                .harness_overrides(overrides)
                .build()
                .await?;

        assert_eq!(
            config.permissions.effective_permission_profile(),
            PermissionProfile::read_only()
        );
        assert_eq!(config.permissions.active_permission_profile(), None);
        assert!(
            config
                .startup_warnings
                .iter()
                .any(|warning| warning.contains(
                    "Configured value for `permission_profile` is disallowed by requirements"
                )),
            "{:?}",
            config.startup_warnings
        );
    }
    Ok(())
}

#[tokio::test]
async fn bypass_hook_trust_adds_startup_warning() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;

    let config = ConfigBuilder::without_managed_config_for_tests()
        .codex_home(codex_home.path().to_path_buf())
        .fallback_cwd(Some(codex_home.path().to_path_buf()))
        .harness_overrides(ConfigOverrides {
            bypass_hook_trust: Some(true),
            ..Default::default()
        })
        .build()
        .await?;

    assert!(
        config.startup_warnings.iter().any(|warning| warning
            == "`--dangerously-bypass-hook-trust` is enabled. Enabled hooks may run without review for this invocation."),
        "{:?}",
        config.startup_warnings
    );
    Ok(())
}

#[tokio::test]
async fn requirements_web_search_mode_overrides_danger_full_access_default() -> std::io::Result<()>
{
    let codex_home = TempDir::new()?;
    std::fs::write(
        codex_home.path().join(CONFIG_TOML_FILE),
        r#"sandbox_mode = "danger-full-access"
"#,
    )?;

    let config =
        load_with_enterprise_requirement(&codex_home, r#"allowed_web_search_modes = ["cached"]"#)
            .await?;

    assert_eq!(config.web_search_mode.value(), WebSearchMode::Cached);
    assert_eq!(
        resolve_web_search_mode_for_turn(
            &config.web_search_mode,
            config.web_search_mode_was_explicit,
            &config.permissions.effective_permission_profile(),
            ProviderCapabilities::default(),
        ),
        WebSearchMode::Cached,
    );
    Ok(())
}

#[tokio::test]
async fn requirements_disallowing_default_approval_falls_back_to_required_default()
-> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    let workspace = TempDir::new()?;
    let workspace_key = workspace.path().to_string_lossy().replace('\\', "\\\\");
    std::fs::write(
        codex_home.path().join(CONFIG_TOML_FILE),
        format!(
            r#"
[projects."{workspace_key}"]
trust_level = "untrusted"
"#
        ),
    )?;

    let config =
        enterprise_config_builder(&codex_home, r#"allowed_approval_policies = ["on-request"]"#)
            .fallback_cwd(Some(workspace.path().to_path_buf()))
            .build()
            .await?;

    assert_eq!(
        config.permissions.approval_policy.value(),
        AskForApproval::OnRequest
    );
    Ok(())
}

#[tokio::test]
async fn explicit_untrusted_approval_policy_is_rejected() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    std::fs::write(
        codex_home.path().join(CONFIG_TOML_FILE),
        r#"approval_policy = "untrusted"
"#,
    )?;

    let error = ConfigBuilder::without_managed_config_for_tests()
        .codex_home(codex_home.path().to_path_buf())
        .fallback_cwd(Some(codex_home.path().to_path_buf()))
        .build()
        .await
        .expect_err("untrusted approval policy should be rejected");
    assert!(
        error
            .to_string()
            .contains("approval_policy = \"untrusted\" is no longer supported"),
        "unexpected error: {error}"
    );
    Ok(())
}

#[tokio::test]
async fn feature_requirements_normalize_effective_feature_values() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;

    let config = enterprise_config_builder(
        &codex_home,
        r#"
[features]
view_image = true
shell_tool = false
use_xaa = true
"#,
    )
    .build()
    .await?;

    assert!(config.features.enabled(Feature::ViewImage));
    assert!(!config.features.enabled(Feature::ShellTool));
    assert!(config.features.enabled(Feature::UseXaa));
    assert!(
        !config
            .startup_warnings
            .iter()
            .any(|warning| warning.contains("Configured value for `features`")),
        "{:?}",
        config.startup_warnings
    );

    Ok(())
}

#[tokio::test]
async fn feature_requirements_can_still_disable_unified_exec() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    std::fs::write(
        codex_home.path().join(CONFIG_TOML_FILE),
        "[features]\nuse_xaa = true\n",
    )?;

    let mut config = enterprise_config_builder(
        &codex_home,
        r#"
[features]
unified_exec = false
shell_tool = true
use_xaa = false
"#,
    )
    .build()
    .await?;

    assert!(!config.features.enabled(Feature::UnifiedExec));
    assert!(config.features.enabled(Feature::ShellTool));
    assert!(!config.features.enabled(Feature::UseXaa));
    assert!(
        !config
            .startup_warnings
            .iter()
            .any(|warning| warning.contains("Ignoring unknown `features` requirement")),
        "{:?}",
        config.startup_warnings
    );

    config
        .features
        .enable(Feature::UnifiedExec)
        .expect("managed feature mutations should normalize successfully");
    assert!(!config.features.enabled(Feature::UnifiedExec));
    assert!(config.features.enabled(Feature::ShellTool));

    Ok(())
}

#[tokio::test]
async fn feature_requirements_auto_review_disables_guardian_approval() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;

    let config = enterprise_config_builder(
        &codex_home,
        r#"
[features]
auto_review = false
"#,
    )
    .build()
    .await?;

    assert!(!config.features.enabled(Feature::GuardianApproval));

    Ok(())
}

#[tokio::test]
async fn browser_feature_requirements_are_valid() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;

    let config = enterprise_config_builder(
        &codex_home,
        r#"
[features]
in_app_browser = false
browser_annotation_api = false
browser_use = false
browser_use_full_cdp_access = false
"#,
    )
    .build()
    .await?;

    assert!(!config.features.enabled(Feature::InAppBrowser));
    assert!(!config.features.enabled(Feature::BrowserAnnotationApi));
    assert!(!config.features.enabled(Feature::BrowserUse));
    assert!(!config.features.enabled(Feature::BrowserUseFullCdpAccess));

    Ok(())
}

#[tokio::test]
async fn in_app_chat_feature_requirements_are_valid() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;

    let config = enterprise_config_builder(
        &codex_home,
        r#"
[features]
in_app_chat = false
"#,
    )
    .build()
    .await?;

    assert!(!config.features.enabled(Feature::InAppChat));

    Ok(())
}

#[tokio::test]
async fn in_app_dictation_feature_requirements_are_valid() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;

    let config = enterprise_config_builder(
        &codex_home,
        r#"
[features]
in_app_dictation = false
"#,
    )
    .build()
    .await?;

    assert!(!config.features.enabled(Feature::InAppDictation));

    Ok(())
}

#[tokio::test]
async fn in_app_local_automation_feature_requirements_are_valid() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;

    let config = enterprise_config_builder(
        &codex_home,
        r#"
[features]
in_app_local_automation = false
"#,
    )
    .build()
    .await?;

    assert!(!config.features.enabled(Feature::InAppLocalAutomation));

    Ok(())
}

#[tokio::test]
async fn explicit_feature_config_is_normalized_by_requirements() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    std::fs::write(
        codex_home.path().join(CONFIG_TOML_FILE),
        r#"
[features]
view_image = false
shell_tool = true
guardianv3.shadow_enabled = true
"#,
    )?;

    let config = load_with_enterprise_requirement(
        &codex_home,
        r#"
[features]
view_image = true
shell_tool = false
"guardianv3.shadow_enabled" = false
"#,
    )
    .await?;

    assert!(config.features.enabled(Feature::ViewImage));
    assert!(!config.features.enabled(Feature::ShellTool));
    assert!(!config.features.enabled(Feature::GuardianV3Shadow));
    assert!(
        !config
            .startup_warnings
            .iter()
            .any(|warning| warning.contains("Configured value for `features`")),
        "{:?}",
        config.startup_warnings
    );

    Ok(())
}

#[test_case::test_case(Feature::Personality; "personality")]
#[test_case::test_case(Feature::GuardianThreadContext; "guardian thread context")]
#[test_case::test_case(Feature::AnalyticsPlanHistory; "analytics plan history")]
#[test_case::test_case(Feature::Worktrees; "worktrees")]
#[test_case::test_case(Feature::DeferEnvironmentContext; "defer environment context")]
#[test_case::test_case(Feature::RealtimeConversation; "realtime conversation")]
#[test_case::test_case(Feature::ShellZshFork; "shell zsh fork")]
#[test_case::test_case(Feature::UnifiedExecZshFork; "unified exec zsh fork")]
fn retired_feature_requirements_do_not_pin_configured_values(
    feature: Feature,
) -> std::io::Result<()> {
    let key = feature.key();
    for (configured, required) in [(true, false), (false, true)] {
        let cfg: ConfigToml = toml::from_str(&format!(
            "[features]\n\"{key}\" = {configured}\nshell_tool = false\n"
        ))
        .expect("valid config");
        let requirement = Sourced::new(
            FeatureRequirementsToml {
                entries: BTreeMap::from([
                    (key.to_string(), required),
                    ("shell_tool".to_string(), false),
                ]),
                ..Default::default()
            },
            RequirementSource::EnterpriseManaged {
                id: "enterprise-id".to_string(),
                name: "enterprise".to_string(),
            },
        );
        validate_feature_requirements_for_config_toml(
            &cfg,
            &cfg,
            Some(&requirement),
            FeaturePolicy::default(),
        )?;

        let configured_features = Features::from_sources(
            FeatureConfigSource {
                features: cfg.features.as_ref(),
                ..Default::default()
            },
            FeatureConfigSource::default(),
            FeatureOverrides::default(),
        );
        let mut warnings = Vec::new();
        let features = ManagedFeatures::from_configured_with_warnings(
            configured_features,
            Some(requirement),
            &mut warnings,
        )?;
        assert_eq!(
            (
                features.enabled(feature),
                features.enabled(Feature::ShellTool),
                warnings.len(),
            ),
            (
                Features::with_defaults().enabled(feature),
                false,
                usize::from(feature != Feature::Personality),
            ),
        );
        if matches!(
            feature,
            Feature::AnalyticsPlanHistory | Feature::Worktrees | Feature::RealtimeConversation
        ) {
            assert!(
                warnings[0].contains(&format!("Ignoring removed `features` requirement `{key}`"))
            );
            assert!(warnings[0].contains("enterprise"));
            assert!(warnings[0].contains("availability no longer depends on this feature flag"));
        }
    }

    Ok(())
}

#[test_case::test_case("", ApprovalsReviewer::AutoReview; "workspace")]
#[test_case::test_case("approval_policy = 'never'", ApprovalsReviewer::User; "never")]
#[test_case::test_case("model_provider = 'ollama'", ApprovalsReviewer::User; "other_provider")]
#[test_case::test_case("openai_base_url = 'https://example.test/v1'", ApprovalsReviewer::User; "custom_endpoint")]
#[test_case::test_case("openai_base_url = 'https://api.openai.com/v1'", ApprovalsReviewer::AutoReview; "openai_endpoint")]
#[test_case::test_case("approvals_reviewer = 'user'", ApprovalsReviewer::User; "explicit_manual")]
#[test_case::test_case("[features]\nguardian_approval = false", ApprovalsReviewer::User; "disabled")]
#[tokio::test]
async fn approvals_reviewer_workspace_default(
    contents: &str,
    expected: ApprovalsReviewer,
) -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    std::fs::write(
        codex_home.path().join(CONFIG_TOML_FILE),
        format!("default_permissions = ':workspace'\n{contents}"),
    )?;
    let config = ConfigBuilder::without_managed_config_for_tests()
        .codex_home(codex_home.path().to_path_buf())
        .fallback_cwd(Some(codex_home.path().to_path_buf()))
        .build()
        .await?;

    assert_eq!(config.approvals_reviewer, expected);
    Ok(())
}

#[test_case::test_case("default_permissions = ':read-only'"; "read_only")]
#[test_case::test_case("default_permissions = ':danger-full-access'"; "full_access")]
#[test_case::test_case("approval_policy = { granular = { sandbox_approval = false, rules = false, request_permissions = true, mcp_elicitations = false } }"; "granular_request_permissions")]
#[test_case::test_case("approval_policy = { granular = { sandbox_approval = false, rules = false, request_permissions = false, mcp_elicitations = false } }"; "granular_no_requests")]
#[tokio::test]
async fn approvals_reviewer_stays_manual_outside_workspace_write(
    contents: &str,
) -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    std::fs::write(codex_home.path().join(CONFIG_TOML_FILE), contents)?;

    let config = ConfigBuilder::without_managed_config_for_tests()
        .codex_home(codex_home.path().to_path_buf())
        .fallback_cwd(Some(codex_home.path().to_path_buf()))
        .build()
        .await?;

    assert_eq!(config.approvals_reviewer, ApprovalsReviewer::User);
    Ok(())
}

#[test_case::test_case("default_permissions = ':workspace'", "allowed_approvals_reviewers = ['user']", ApprovalsReviewer::User; "require_manual")]
#[test_case::test_case("default_permissions = ':read-only'", "allowed_approvals_reviewers = ['guardian_subagent']", ApprovalsReviewer::AutoReview; "require_auto_review")]
#[test_case::test_case("default_permissions = ':workspace'\napproval_policy = 'never'", "allowed_approval_policies = ['on-request']", ApprovalsReviewer::AutoReview; "effective_approval_policy")]
#[tokio::test]
async fn approvals_reviewer_defaults_follow_requirements(
    contents: &str,
    requirements: &str,
    expected: ApprovalsReviewer,
) -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    std::fs::write(codex_home.path().join(CONFIG_TOML_FILE), contents)?;
    let config = enterprise_config_builder(&codex_home, requirements)
        .build()
        .await?;

    assert_eq!(
        (
            config.approvals_reviewer,
            config.requested_approvals_reviewer
        ),
        (expected, None)
    );
    Ok(())
}

#[tokio::test]
async fn root_approvals_reviewer_falls_back_when_disallowed_by_requirements() -> std::io::Result<()>
{
    let codex_home = TempDir::new()?;
    std::fs::write(
        codex_home.path().join(CONFIG_TOML_FILE),
        r#"approvals_reviewer = "user"
"#,
    )?;

    let config = load_with_enterprise_requirement(
        &codex_home,
        r#"allowed_approvals_reviewers = ["guardian_subagent"]"#,
    )
    .await?;

    assert_eq!(config.approvals_reviewer, ApprovalsReviewer::AutoReview);
    assert!(
        config.startup_warnings.iter().any(|warning| {
            warning
                .contains("Configured value for `approvals_reviewer` is disallowed by requirements")
        }),
        "{:?}",
        config.startup_warnings
    );
    Ok(())
}

#[tokio::test]
async fn profile_approvals_reviewer_falls_back_when_disallowed_by_requirements()
-> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    let selected_config = codex_home.path().join("default.config.toml");
    std::fs::write(
        &selected_config,
        r#"approvals_reviewer = "user"
"#,
    )?;

    let config = enterprise_config_builder(
        &codex_home,
        r#"allowed_approvals_reviewers = ["guardian_subagent"]"#,
    )
    .fallback_cwd(Some(codex_home.path().to_path_buf()))
    .loader_overrides(LoaderOverrides {
        user_config_path: Some(selected_config.abs()),
        user_config_profile: Some("default".parse().expect("profile-v2 name")),
        ..LoaderOverrides::without_managed_config_for_tests()
    })
    .build()
    .await?;

    assert_eq!(config.approvals_reviewer, ApprovalsReviewer::AutoReview);
    Ok(())
}

#[tokio::test]
async fn approvals_reviewer_preserves_valid_user_choice_when_allowed_by_requirements()
-> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    std::fs::write(
        codex_home.path().join(CONFIG_TOML_FILE),
        r#"approvals_reviewer = "guardian_subagent"
"#,
    )?;

    let config = load_with_enterprise_requirement(
        &codex_home,
        r#"allowed_approvals_reviewers = ["user", "guardian_subagent"]"#,
    )
    .await?;

    assert_eq!(config.approvals_reviewer, ApprovalsReviewer::AutoReview);
    assert!(
        config
            .startup_warnings
            .iter()
            .all(|warning| !warning.contains("approvals_reviewer")),
        "{:?}",
        config.startup_warnings
    );
    Ok(())
}

#[tokio::test]
async fn smart_approvals_alias_is_ignored() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    std::fs::write(
        codex_home.path().join(CONFIG_TOML_FILE),
        r#"[features]
smart_approvals = true
"#,
    )?;

    let config = ConfigBuilder::without_managed_config_for_tests()
        .codex_home(codex_home.path().to_path_buf())
        .fallback_cwd(Some(codex_home.path().to_path_buf()))
        .build()
        .await?;

    assert!(config.features.enabled(Feature::GuardianApproval));
    assert_eq!(config.approvals_reviewer, ApprovalsReviewer::User);

    let serialized = tokio::fs::read_to_string(codex_home.path().join(CONFIG_TOML_FILE)).await?;
    assert!(serialized.contains("smart_approvals = true"));
    assert!(!serialized.contains("guardian_approval"));
    assert!(!serialized.contains("approvals_reviewer"));

    Ok(())
}

#[tokio::test]
async fn feature_requirements_normalize_runtime_feature_mutations() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;

    let mut config = ConfigBuilder::default()
        .codex_home(codex_home.path().to_path_buf())
        .cloud_config_bundle(
            CloudConfigBundleFixture::loader_with_enterprise_requirement(
                r#"
[features]
view_image = true
shell_tool = false
"#,
            ),
        )
        .build()
        .await?;

    let mut requested = config.features.get().clone();
    requested
        .disable(Feature::ViewImage)
        .enable(Feature::ShellTool);
    assert!(config.features.can_set(&requested).is_ok());
    config
        .features
        .set(requested)
        .expect("managed feature mutations should normalize successfully");

    assert!(config.features.enabled(Feature::ViewImage));
    assert!(!config.features.enabled(Feature::ShellTool));

    Ok(())
}

#[tokio::test]
async fn feature_requirements_warn_on_collab_legacy_alias() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;

    let config = enterprise_config_builder(
        &codex_home,
        r#"
[features]
collab = true
"#,
    )
    .build()
    .await?;

    assert!(config.features.enabled(Feature::Collab));
    assert!(
        config.startup_warnings.iter().any(|warning| {
            warning.contains("Using legacy `features` requirement `collab`")
                && warning.contains("prefer canonical feature key `multi_agent`")
        }),
        "{:?}",
        config.startup_warnings
    );

    Ok(())
}

#[tokio::test]
async fn feature_requirements_warn_and_ignore_unknown_feature() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;

    let config = enterprise_config_builder(
        &codex_home,
        r#"
[features]
made_up_feature = true
"#,
    )
    .build()
    .await?;

    assert!(
        config
            .startup_warnings
            .iter()
            .any(|warning| warning
                .contains("Ignoring unknown `features` requirement `made_up_feature`")),
        "{:?}",
        config.startup_warnings
    );

    Ok(())
}

#[test_case::test_case(true; "enforce_sqlite_journal_mode")]
#[test_case::test_case(false; "preserve_sqlite_journal_mode")]
#[tokio::test]
async fn exact_requirements_apply_to_runtime_config(
    enforce_delete_on_nfs: bool,
) -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    let unused_diagnostics = codex_home.path().join("unused-diagnostics");
    std::fs::write(&unused_diagnostics, "not a directory")?;
    let catalog_path = codex_home.path().join("required-models.json");
    let mut catalog = bundled_models_response()
        .unwrap_or_else(|err| panic!("bundled models.json should parse: {err}"));
    catalog.models = catalog.models.into_iter().take(1).collect();
    std::fs::write(
        &catalog_path,
        serde_json::to_string(&catalog).expect("serialize catalog"),
    )?;
    std::fs::write(
        codex_home.path().join(CONFIG_TOML_FILE),
        format!(
            r#"
log_dir = {unused_diagnostics:?}
check_for_update_on_startup = true
allow_login_shell = true
unsafe_enforce_sqlite_journal_mode = false

[feedback]
enabled = true
"#
        ),
    )?;

    let required_sqlite_home = codex_home.path().join("required-state");
    let required_log_dir = codex_home.path().join("required-logs");
    let requirements = format!(
        r#"
sqlite_home = {:?}
unsafe_enforce_sqlite_journal_mode = {enforce_delete_on_nfs}
log_dir = {:?}
model_catalog_json = {:?}
check_for_update_on_startup = false
allow_login_shell = false

[feedback]
enabled = false
"#,
        required_sqlite_home.display(),
        required_log_dir.display(),
        catalog_path.display(),
    );
    let config = load_with_enterprise_requirement(&codex_home, requirements).await?;

    assert_eq!(
        config.sqlite,
        codex_state::SqliteConfig::new_for_testing(AbsolutePathBuf::try_from(
            required_sqlite_home.clone()
        )?)
        .enable_delete_mode_on_nfs(enforce_delete_on_nfs)
    );
    assert_eq!(config.log_dir, required_log_dir);
    assert_eq!(
        (
            config.sqlite.logs_db_path().parent(),
            config.configured_log_dir(),
        ),
        (
            Some(required_sqlite_home.as_path()),
            Some(required_log_dir.as_path())
        ),
    );
    assert_eq!(config.model_catalog, Some(catalog));
    assert!(!config.check_for_update_on_startup);
    assert!(!config.permissions.allow_login_shell);
    assert!(!config.feedback_enabled);
    assert!(config.startup_warnings.iter().any(|warning| {
        warning.contains("Configured value for `check_for_update_on_startup` is overridden")
    }));
    Ok(())
}

#[test_case::test_case(
    r#"
[otel]
tool_result = { max_bytes = 4096 }
log_user_prompt = true
environment = "user"
exporter = { otlp-http = { endpoint = "https://user.example/logs", protocol = "json", headers = { Authorization = "user-secret" } } }
trace_exporter = { otlp-grpc = { endpoint = "https://user.example:4317" } }
metrics_exporter = "statsig"
span_attributes = { "deployment.environment" = "user", machine = "laptop" }
resource_attributes = { "deployment.team.name" = "user", machine = "laptop" }
tracestate = { vendor = { tenant = "user", region = "us" }, other = { keep = "yes" } }
"#,
    r#"
[otel]
tool_result = { max_bytes = 1024 }
log_user_prompt = false
environment = "production"
exporter = { otlp-http = { endpoint = "https://managed.example/logs", protocol = "binary", headers = { Authorization = "managed-secret" } } }
trace_exporter = "none"
metrics_exporter = { otlp-grpc = { endpoint = "https://managed.example:4317" } }
span_attributes = { "deployment.environment" = "production", team = "platform" }
resource_attributes = { "deployment.team.name" = "platform", region = "us" }
tracestate = { vendor = { tenant = "managed" }, managed = { required = "yes" } }
"#,
    r#"
[otel]
tool_result = { max_bytes = 1024 }
log_user_prompt = false
environment = "production"
exporter = { otlp-http = { endpoint = "https://managed.example/logs", protocol = "binary", headers = { Authorization = "managed-secret" } } }
trace_exporter = "none"
metrics_exporter = { otlp-grpc = { endpoint = "https://managed.example:4317" } }
span_attributes = { "deployment.environment" = "production", machine = "laptop", team = "platform" }
resource_attributes = { "deployment.team.name" = "platform", machine = "laptop", region = "us" }
tracestate = { vendor = { tenant = "managed", region = "us" }, other = { keep = "yes" }, managed = { required = "yes" } }
"#,
    true; "managed_exact_values_and_unmanaged_metadata"
)]
#[test_case::test_case(
    "[otel]\nenvironment = 'user'", "[otel]\ntool_result = { max_bytes = 1024 }",
    "[otel]\nenvironment = 'user'\ntool_result = { max_bytes = 1024 }", false; "unset_user_limit"
)]
#[test_case::test_case(
    "[otel]\ntool_result = { max_bytes = 2048 }", "[otel]\ntool_result = { max_bytes = 1024 }",
    "[otel]\ntool_result = { max_bytes = 1024 }", true; "explicit_default_user_limit"
)]
#[test_case::test_case(
    "", "[otel]\ntool_result = {}", "[otel]\ntool_result = { max_bytes = 2048 }", false; "managed_default_limit"
)]
#[test_case::test_case(
    "", "[otel]\ntool_result = { max_bytes = 0 }", "[otel]\ntool_result = { max_bytes = 0 }", false; "managed_zero_limit"
)]
#[test_case::test_case(
    "[otel]\nlog_agent_responses = false\nlog_guardian_assessments = true",
    "[otel]\nlog_agent_responses = true\nlog_guardian_assessments = false",
    "[otel]\nlog_agent_responses = true\nlog_guardian_assessments = false", true; "managed_logging_flags"
)]
#[test_case::test_case(
    "[otel]\nlog_sse_deltas = true", "[otel]\nlog_sse_deltas = false",
    "[otel]\nlog_sse_deltas = false", true; "managed_sse_delta_logs"
)]
#[tokio::test]
async fn otel_requirements_resolve_config(
    user_config: &str,
    requirements: &str,
    expected_config: &str,
    expect_override_warning: bool,
) -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    std::fs::write(codex_home.path().join(CONFIG_TOML_FILE), user_config)?;
    let config = load_with_enterprise_requirement(&codex_home, requirements).await?;
    let expected: ConfigToml =
        toml::from_str(expected_config).expect("expected OTEL config should deserialize");
    let mut warnings = Vec::new();
    assert_eq!(
        config.otel,
        super::otel::resolve_config(expected.otel.unwrap_or_default(), &mut warnings)
    );
    assert_eq!(
        config
            .startup_warnings
            .iter()
            .find(|warning| warning.contains("Configured values under `otel` are overridden"))
            .map(String::as_str),
        expect_override_warning.then_some(
            "Configured values under `otel` are overridden by requirements from enterprise-managed requirements Base requirements (req_1).",
        ),
    );
    assert!(
        config
            .startup_warnings
            .iter()
            .all(|warning| !warning.contains("managed-secret"))
    );
    Ok(())
}

#[tokio::test]
async fn analytics_disabled_preserves_managed_metrics_exporter() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    std::fs::write(
        codex_home.path().join(CONFIG_TOML_FILE),
        r#"
[analytics]
enabled = false
"#,
    )?;

    let config = load_with_enterprise_requirement(
        &codex_home,
        r#"
[otel]
metrics_exporter = { otlp-http = { endpoint = "http://127.0.0.1:1/v1/metrics", protocol = "json" } }
"#,
    )
    .await?;

    assert!(matches!(
        config.otel.metrics_exporter,
        OtelExporterKind::OtlpHttp { .. }
    ));
    assert!(
        crate::otel_init::build_provider(
            &config,
            env!("CARGO_PKG_VERSION"),
            /*service_name_override*/ None,
            /*default_analytics_enabled*/ true,
        )
        .expect("managed metrics configuration should remain valid")
        .is_some(),
        "analytics.enabled=false should preserve the custom managed metrics exporter"
    );
    Ok(())
}

#[tokio::test]
async fn absent_allow_login_shell_does_not_report_an_override() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    let config = load_with_enterprise_requirement(&codex_home, "allow_login_shell = false").await?;

    assert!(!config.permissions.allow_login_shell);
    assert!(
        config
            .startup_warnings
            .iter()
            .all(|warning| !warning.contains("allow_login_shell"))
    );
    Ok(())
}

#[test]
fn sqlite_home_env_conflict_reports_an_override() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    let required = AbsolutePathBuf::try_from(codex_home.path().join("required-state"))?;
    let environment = codex_home.path().join("environment-state");
    let requirement = Sourced::new(required.clone(), RequirementSource::Unknown);
    let mut warnings = Vec::new();

    super::requirements::push_sqlite_home_env_override_warning(
        /*configured_sqlite_home*/ None,
        Some(environment.as_path()),
        Some(&requirement),
        &mut warnings,
    );
    assert_eq!(
        warnings,
        vec![format!(
            "Environment value for `$CODEX_SQLITE_HOME` is overridden by the required `sqlite_home` value {required:?} from {}.",
            RequirementSource::Unknown
        )]
    );

    warnings.clear();
    super::requirements::push_sqlite_home_env_override_warning(
        /*configured_sqlite_home*/ None,
        Some(required.as_path()),
        Some(&requirement),
        &mut warnings,
    );
    assert!(warnings.is_empty());

    super::requirements::push_sqlite_home_env_override_warning(
        Some(&required),
        Some(environment.as_path()),
        Some(&requirement),
        &mut warnings,
    );
    assert!(warnings.is_empty());

    Ok(())
}

#[tokio::test]
async fn system_requirements_control_update_features() -> anyhow::Result<()> {
    let tmp = tempdir()?;
    let codex_home = tmp.path().join("home");
    tokio::fs::create_dir_all(&codex_home).await?;
    let cwd = AbsolutePathBuf::from_absolute_path(tmp.path())?;

    tokio::fs::write(
        codex_home.join("config.toml"),
        "[features]\ndaemon_updates = false\n",
    )
    .await?;

    let default_config = ConfigBuilder::default()
        .codex_home(codex_home.clone())
        .fallback_cwd(Some(cwd.to_path_buf()))
        .loader_overrides(LoaderOverrides::without_managed_config_for_tests())
        .build()
        .await?;
    assert!(default_config.features.enabled(Feature::InAppUpdates));
    assert!(default_config.features.enabled(Feature::DaemonUpdates));

    let requirements_path = tmp.path().join("requirements.toml");
    tokio::fs::write(
        &requirements_path,
        r#"
[features]
in_app_updates = false
daemon_updates = false
"#,
    )
    .await?;
    let mut overrides = LoaderOverrides::without_managed_config_for_tests();
    overrides.system_requirements_path = Some(requirements_path);
    let managed_config = ConfigBuilder::default()
        .codex_home(codex_home)
        .fallback_cwd(Some(cwd.to_path_buf()))
        .loader_overrides(overrides)
        .build()
        .await?;

    assert!(!managed_config.features.enabled(Feature::InAppUpdates));
    assert!(!managed_config.features.enabled(Feature::DaemonUpdates));
    Ok(())
}

#[tokio::test]
async fn system_requirements_define_managed_permission_profiles() -> anyhow::Result<()> {
    let tmp = tempdir()?;
    let codex_home = tmp.path().join("home");
    tokio::fs::create_dir_all(&codex_home).await?;
    tokio::fs::write(
        codex_home.join(CONFIG_TOML_FILE),
        r#"
default_permissions = "managed-standard"

[features]
network_proxy = true
"#,
    )
    .await?;
    let requirements_path = tmp.path().join("requirements.toml");
    tokio::fs::write(
        &requirements_path,
        r#"
default_permissions = "managed-standard"

[allowed_permission_profiles]
managed-standard = true

[permissions.managed-standard]
extends = ":workspace"

[permissions.managed-standard.credentials]

[permissions.managed-standard.network]
enabled = true
proxy_url = "http://127.0.0.1:43128"
enable_socks5 = false
"#,
    )
    .await?;

    let cwd = AbsolutePathBuf::from_absolute_path(tmp.path())?;
    let mut overrides = LoaderOverrides::without_managed_config_for_tests();
    overrides.system_requirements_path = Some(requirements_path);
    let config = ConfigBuilder::default()
        .codex_home(codex_home)
        .fallback_cwd(Some(cwd.to_path_buf()))
        .loader_overrides(overrides)
        .build()
        .await?;

    assert_eq!(
        config
            .config_layer_stack
            .requirements_toml()
            .allowed_permission_profiles,
        Some(BTreeMap::from([("managed-standard".to_string(), true)]))
    );
    assert_eq!(
        config.resolve_permission_profile("managed-standard")?,
        toml::from_str::<PermissionProfileToml>(
            r#"
extends = ":workspace"

[credentials]

[filesystem]
":root" = "read"
":slash_tmp" = "write"
":tmpdir" = "write"

[filesystem.":workspace_roots"]
"." = "write"

[network]
enabled = true
proxy_url = "http://127.0.0.1:43128"
enable_socks5 = false
"#
        )?
    );
    let active_permission_profile = config
        .permissions
        .active_permission_profile()
        .expect("managed profile should be active");
    assert_eq!(active_permission_profile.id, "managed-standard");

    let network = config
        .network_proxy_spec_for_active_permission_profile(
            &active_permission_profile,
            config.permissions.permission_profile(),
        )?
        .expect("managed profile should retain its network proxy configuration");
    assert_eq!(Some(&network), config.permissions.network.as_ref());
    assert_eq!(network.proxy_host_and_port(), "127.0.0.1:43128");
    assert!(!network.socks_enabled());
    Ok(())
}

#[tokio::test]
async fn resolve_permission_profile_inherits_across_configured_and_managed_profiles()
-> anyhow::Result<()> {
    let tmp = tempdir()?;
    let codex_home = tmp.path().join("home");
    tokio::fs::create_dir_all(&codex_home).await?;
    tokio::fs::write(
        codex_home.join(CONFIG_TOML_FILE),
        r#"
default_permissions = "configured-child"

[permissions.configured-parent]
extends = ":read-only"

[permissions.configured-parent.network]
enabled = true
proxy_url = "http://127.0.0.1:43128"

[permissions.configured-child]
description = "Configured child"
extends = "managed-parent"

[permissions.configured-child.network]
enable_socks5 = false
"#,
    )
    .await?;
    let requirements_path = tmp.path().join("requirements.toml");
    tokio::fs::write(
        &requirements_path,
        r#"
[permissions.managed-parent]
extends = ":read-only"

[permissions.managed-parent.network]
enabled = true
proxy_url = "http://127.0.0.1:43129"

[permissions.managed-child]
description = "Managed child"
extends = "configured-parent"

[permissions.managed-child.network]
enable_socks5 = false
"#,
    )
    .await?;

    let mut overrides = LoaderOverrides::without_managed_config_for_tests();
    overrides.system_requirements_path = Some(requirements_path);
    let config = ConfigBuilder::default()
        .codex_home(codex_home)
        .fallback_cwd(Some(tmp.path().to_path_buf()))
        .loader_overrides(overrides)
        .build()
        .await?;

    for (profile_name, expected) in [
        (
            "configured-child",
            r#"
description = "Configured child"
extends = "managed-parent"

[filesystem]
":root" = "read"

[network]
enabled = true
proxy_url = "http://127.0.0.1:43129"
enable_socks5 = false
"#,
        ),
        (
            "managed-child",
            r#"
description = "Managed child"
extends = "configured-parent"

[filesystem]
":root" = "read"

[network]
enabled = true
proxy_url = "http://127.0.0.1:43128"
enable_socks5 = false
"#,
        ),
    ] {
        assert_eq!(
            config.resolve_permission_profile(profile_name)?,
            toml::from_str::<PermissionProfileToml>(expected)?,
            "{profile_name}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn resolve_permission_profile_rejects_duplicate_configured_and_managed_profiles()
-> anyhow::Result<()> {
    let tmp = tempdir()?;
    let codex_home = tmp.path().join("home");
    tokio::fs::create_dir_all(&codex_home).await?;
    tokio::fs::write(
        codex_home.join(CONFIG_TOML_FILE),
        "default_permissions = \":read-only\"\n",
    )
    .await?;
    let requirements_path = tmp.path().join("requirements.toml");
    tokio::fs::write(
        &requirements_path,
        r#"
[permissions.duplicate-profile]
extends = ":read-only"
"#,
    )
    .await?;

    let mut overrides = LoaderOverrides::without_managed_config_for_tests();
    overrides.system_requirements_path = Some(requirements_path);
    let mut config = ConfigBuilder::default()
        .codex_home(codex_home.clone())
        .fallback_cwd(Some(tmp.path().to_path_buf()))
        .loader_overrides(overrides)
        .build()
        .await?;
    let config_toml = AbsolutePathBuf::from_absolute_path(codex_home.join(CONFIG_TOML_FILE))?;
    config.config_layer_stack = config.config_layer_stack.with_user_config(
        &config_toml,
        toml::from_str::<TomlValue>(
            r#"
default_permissions = ":read-only"

[permissions.duplicate-profile]
extends = ":workspace"
"#,
        )?,
    )?;

    let error = config
        .resolve_permission_profile("duplicate-profile")
        .expect_err("duplicate configured and managed profiles should be rejected");
    assert_eq!(
        error.to_string(),
        "requirements.toml permissions profile `duplicate-profile` conflicts with a config-defined profile of the same name"
    );
    Ok(())
}

#[test]
fn managed_credential_settings_reserve_the_profile_name() -> anyhow::Result<()> {
    let user = toml::from_str("[build]\nextends = ':workspace'")?;
    for settings in [
        "files = [{ path = '/token', url_prefixes = ['https://api.example/'] }]",
        "mask_files = false",
    ] {
        let managed = toml::from_str(&format!("[permissions.build.credentials]\n{settings}"))?;
        let error = super::merge_managed_permission_profiles(Some(&user), &managed)
            .expect_err("a user must not supply workspace writes for the managed build profile");
        assert_eq!(
            error.to_string(),
            "requirements.toml permissions profile `build` conflicts with a config-defined profile of the same name"
        );
    }
    Ok(())
}

#[tokio::test]
async fn reserved_managed_credentials_table_cannot_select_a_user_profile() -> anyhow::Result<()> {
    let home = tempdir()?;
    tokio::fs::write(
        home.path().join(CONFIG_TOML_FILE),
        "[permissions.credentials]\nextends = ':workspace'",
    )
    .await?;

    for (selected, child) in [
        ("credentials", ""),
        ("credentials", "[permissions.credentials.credentials]"),
        ("build", "[permissions.build]\nextends = 'credentials'"),
    ] {
        let requirements = format!(
            r#"
default_permissions = "{selected}"

[allowed_permission_profiles]
{selected} = true

[permissions.credentials]
{child}
"#
        );
        let err = load_with_enterprise_requirement(&home, requirements)
            .await
            .expect_err("a managed profile must not bind to the writable user profile");
        assert!(
            err.to_string().contains("`permissions.credentials` in requirements.toml is reserved for shared credential policy; rename the managed profile"),
            "{selected}: {err}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn system_allowed_permission_profiles_select_managed_default_without_local_default()
-> anyhow::Result<()> {
    for trust_level in [Some(TrustLevel::Trusted), Some(TrustLevel::Untrusted), None] {
        let fixture = ConfigFixture::new()?;
        if let Some(trust_level) = trust_level {
            set_project_trust_level(&fixture.codex_home, fixture.cwd.path(), trust_level)?;
        }
        fixture.write_requirements(
            r#"
default_permissions = "managed-standard"

[allowed_permission_profiles]
managed-build = true
managed-standard = true

[permissions.managed-standard.filesystem]
":workspace_roots" = "read"

[permissions.managed-build]
extends = ":workspace"
"#,
        )?;

        let config = fixture.load().await?;

        assert_eq!(
            config
                .permissions
                .active_permission_profile()
                .map(|profile| profile.id),
            Some("managed-standard".to_string()),
            "trust level {trust_level:?}",
        );
        assert!(
            !config.startup_warnings.iter().any(|warning| warning
                .contains("Configured value for `permission_profile` is disallowed")),
            "{:?}",
            config.startup_warnings
        );
    }
    Ok(())
}

#[tokio::test]
async fn system_allowed_permission_profiles_require_managed_default() -> anyhow::Result<()> {
    let fixture = ConfigFixture::new()?;
    fixture.write_requirements(
        r#"
[permissions.managed-standard]
extends = ":read-only"

[allowed_permission_profiles]
managed-standard = true
"#,
    )?;

    let err = fixture
        .load()
        .await
        .expect_err("allowed_permission_profiles without default_permissions should fail");

    assert!(
        err.to_string().contains(
            "default_permissions must be set unless allowed_permission_profiles allows both"
        ),
        "{err}"
    );
    Ok(())
}

#[tokio::test]
async fn system_allowed_permission_profiles_standard_pair_defaults_to_workspace()
-> anyhow::Result<()> {
    let fixture = ConfigFixture::new()?;
    fixture.write_requirements(
        r#"
[allowed_permission_profiles]
":read-only" = true
":workspace" = true
"#,
    )?;

    let config = fixture.load().await?;

    assert_eq!(
        config
            .permissions
            .active_permission_profile()
            .map(|profile| profile.id),
        Some(BUILT_IN_PERMISSION_PROFILE_WORKSPACE.to_string())
    );
    Ok(())
}

#[tokio::test]
async fn system_managed_default_must_be_allowed() -> anyhow::Result<()> {
    let fixture = ConfigFixture::new()?;
    fixture.write_requirements(
        r#"
default_permissions = "managed-build"

[allowed_permission_profiles]
managed-standard = true

[permissions.managed-standard]
extends = ":read-only"

[permissions.managed-build]
extends = ":workspace"
"#,
    )?;

    let err = fixture
        .load()
        .await
        .expect_err("managed default outside allowed_permission_profiles should fail");

    assert!(
        err.to_string().contains(
            "default_permissions `managed-build` must be allowed by allowed_permission_profiles"
        ),
        "{err}"
    );
    Ok(())
}

#[tokio::test]
async fn system_managed_default_requires_allowed_permission_profiles() -> anyhow::Result<()> {
    let fixture = ConfigFixture::new()?;
    fixture.write_requirements(
        r#"
default_permissions = ":read-only"
"#,
    )?;

    let err = fixture
        .load()
        .await
        .expect_err("managed default without allowed_permission_profiles should fail");

    assert!(
        err.to_string()
            .contains("default_permissions requires allowed_permission_profiles"),
        "{err}"
    );
    Ok(())
}

#[test_case::test_case("default_permissions = ':danger-full-access'"; "danger_full_access")]
#[test_case::test_case("default_permissions = ':workspace'"; "workspace")]
#[tokio::test]
async fn system_allowed_permission_profiles_fall_back_from_disallowed_default(
    user_config: &str,
) -> anyhow::Result<()> {
    let fixture = ConfigFixture::new()?;
    fixture.write_user_config(user_config)?;
    fixture.write_requirements(
        r#"
default_permissions = "managed-standard"

[allowed_permission_profiles]
managed-standard = true

[permissions.managed-standard.filesystem]
":workspace_roots" = "read"
"#,
    )?;

    let config = fixture.load().await?;

    assert_eq!(
        config
            .permissions
            .active_permission_profile()
            .map(|profile| profile.id),
        Some("managed-standard".to_string())
    );
    assert!(
        config.startup_warnings.iter().any(|warning| warning
            .contains("Configured value for `permission_profile` is disallowed by requirements")),
        "{:?}",
        config.startup_warnings
    );
    Ok(())
}

#[tokio::test]
async fn permission_profile_catalog_marks_profiles_disallowed_by_requirements() -> anyhow::Result<()>
{
    let fixture = ConfigFixture::new()?;
    fixture.write_user_config(
        r#"
features.credential_masking = true
[permissions]
existing.credentials = {}
local-disabled.credentials.mask_files = false
local-empty.credentials.files = []
local-files.credentials.files = [{ path = "/token", url_prefixes = ["https://api.example/"] }]
"#,
    )?;
    fixture.write_requirements(
        r#"
allowed_sandbox_modes = ["read-only", "workspace-write"]
default_permissions = "managed-standard"

[allowed_permission_profiles]
managed-standard = true
root-write = true

[permissions.managed-standard]
extends = ":workspace"

[permissions.managed-disabled]
extends = ":workspace"

[permissions.root-write.filesystem]
":root" = "write"
":workspace_roots" = "deny"
"#,
    )?;

    let config = fixture.load().await?;

    assert_eq!(
        permission_profile_catalog(
            &config.config_layer_stack,
            &ConfigPathContext::new(
                PathConvention::native(),
                Some(PathUri::from_abs_path(&config.cwd)),
                /*user_home_dir*/ None,
            ),
        )?,
        vec![
            PermissionProfileCatalogEntry {
                id: ":read-only".to_string(),
                description: None,
                allowed: false,
            },
            PermissionProfileCatalogEntry {
                id: ":workspace".to_string(),
                description: None,
                allowed: false,
            },
            PermissionProfileCatalogEntry {
                id: ":danger-full-access".to_string(),
                description: None,
                allowed: false,
            },
            PermissionProfileCatalogEntry {
                id: "existing".to_string(),
                description: None,
                allowed: false,
            },
            PermissionProfileCatalogEntry {
                id: "managed-disabled".to_string(),
                description: None,
                allowed: false,
            },
            PermissionProfileCatalogEntry {
                id: "managed-standard".to_string(),
                description: None,
                allowed: true,
            },
            PermissionProfileCatalogEntry {
                id: "root-write".to_string(),
                description: None,
                allowed: false,
            },
        ]
    );
    Ok(())
}

#[test_case::test_case("system.toml"; "system")]
#[test_case::test_case("managed_config.toml"; "legacy_managed")]
#[test_case::test_case(".codex/config.toml"; "trusted_project")]
#[tokio::test]
async fn profile_inherits_managed_file_masking(source: &str) -> anyhow::Result<()> {
    let fixture = ConfigFixture::new()?;
    fixture
        .write_user_config("default_permissions = 'build'\nfeatures.credential_masking = true")?;
    if source == ".codex/config.toml" {
        set_project_trust_level(&fixture.codex_home, fixture.cwd.path(), TrustLevel::Trusted)?;
        std::fs::create_dir(fixture.cwd.path().join(".codex"))?;
    }
    std::fs::write(
        fixture.cwd.path().join(source),
        "permissions.build.extends = 'base'",
    )?;
    fixture.write_requirements(
        r#"
[permissions.base]
extends = ":read-only"
credentials.mask_files = true
credentials.files = [{ path = "/token", url_prefixes = ["https://api.example/"] }]
"#,
    )?;

    assert_eq!(
        fixture.load().await?.credential_file_rules()?,
        vec![CredentialFileRule {
            path: "/token".to_string(),
            extract: None,
            url_prefixes: vec!["https://api.example/".to_string()],
        }]
    );
    Ok(())
}

#[tokio::test]
async fn project_cannot_drop_managed_file_masking() -> anyhow::Result<()> {
    let fixture = ConfigFixture::new()?;
    fixture.write_user_config(
        r#"
default_permissions = "build"
features.credential_masking = true
permissions.build.extends = "base"
"#,
    )?;
    fixture.write_requirements(
        r#"
[permissions.base]
extends = ":read-only"
credentials.mask_files = true
credentials.files = [{ path = "/token", url_prefixes = ["https://api.example/"] }]
"#,
    )?;
    set_project_trust_level(&fixture.codex_home, fixture.cwd.path(), TrustLevel::Trusted)?;
    let project = fixture.cwd.path().join(".codex");
    std::fs::create_dir(&project)?;
    std::fs::write(
        project.join(CONFIG_TOML_FILE),
        "permissions.build.extends = ':read-only'",
    )?;

    let err = fixture.load().await?.credential_file_rules().unwrap_err();
    assert_eq!(
        err.to_string(),
        "project configuration cannot remove inherited credential file masking"
    );
    Ok(())
}

#[tokio::test]
async fn personal_file_masking_preserves_rule_bindings_and_ignores_project_routes()
-> anyhow::Result<()> {
    let fixture = ConfigFixture::new()?;
    let parent = r#"{ path = "/a", url_prefixes = ["https://a.example/", "https://b.example/"] }"#;
    let child = r#"{ path = "/z", extract = "key=(.+)", url_prefixes = ["https://z.example/"] }"#;
    fixture.write_user_config(&format!(
        r#"
default_permissions = "build"
features.credential_masking = true
[permissions.build]
extends = "base"
credentials.files = [{child}]
[permissions.base]
extends = ":workspace"
credentials.mask_files = true
credentials.files = [{parent}]
"#
    ))?;
    set_project_trust_level(&fixture.codex_home, fixture.cwd.path(), TrustLevel::Trusted)?;
    let project = fixture.cwd.path().join(".codex");
    std::fs::create_dir(&project)?;
    std::fs::write(
        project.join(CONFIG_TOML_FILE),
        r#"
[permissions.build]
description = "Project build"
credentials.files = [{ path = "/other", url_prefixes = ["https://other.example/"] }]
"#,
    )?;
    let config = fixture.load().await?;
    let build = config.resolve_permission_profile("build")?;
    assert_eq!(build.description.as_deref(), Some("Project build"));
    let expected = toml::from_str::<codex_config::permissions_toml::CredentialPermissionsToml>(
        &format!("files = [{parent}, {child}]"),
    )?
    .files
    .unwrap();
    assert_eq!(config.credential_file_rules()?, expected);

    fixture.write_requirements("[permissions.credentials]\nmask_files = false")?;
    assert!(fixture.load().await?.credential_file_rules()?.is_empty());
    Ok(())
}

#[tokio::test]
async fn system_requirements_preserve_allowed_configured_permission_default() -> anyhow::Result<()>
{
    let fixture = ConfigFixture::new()?;
    fixture.write_user_config("default_permissions = 'managed-build'")?;
    fixture.write_requirements(
        r#"
default_permissions = "managed-standard"

[allowed_permission_profiles]
managed-build = true
managed-standard = true

[permissions.managed-standard]
extends = ":read-only"

[permissions.managed-build]
extends = ":workspace"
"#,
    )?;

    let config = fixture.load().await?;

    assert_eq!(
        config
            .permissions
            .active_permission_profile()
            .map(|profile| profile.id),
        Some("managed-build".to_string())
    );
    Ok(())
}

#[tokio::test]
async fn system_requirements_warn_for_disallowed_explicit_permission_override() -> anyhow::Result<()>
{
    let fixture = ConfigFixture::new()?;
    fixture.write_requirements(
        r#"
default_permissions = "managed-standard"

[allowed_permission_profiles]
managed-standard = true

[permissions.managed-standard]
extends = ":workspace"
"#,
    )?;

    let config = fixture
        .builder()
        .harness_overrides(ConfigOverrides {
            default_permissions: Some("managed-build".to_string()),
            ..ConfigOverrides::default()
        })
        .build()
        .await?;

    assert_eq!(
        config
            .permissions
            .active_permission_profile()
            .map(|profile| profile.id),
        Some("managed-standard".to_string())
    );
    assert!(
        config.startup_warnings.iter().any(|warning| warning
            .contains("Configured value for `permission_profile` is disallowed by requirements")),
        "{:?}",
        config.startup_warnings
    );
    Ok(())
}

#[tokio::test]
async fn load_config_layers_can_ignore_managed_requirements() -> anyhow::Result<()> {
    let tmp = tempdir()?;
    let codex_home = tmp.path().join("home");
    tokio::fs::create_dir_all(&codex_home).await?;
    let cwd = AbsolutePathBuf::from_absolute_path(tmp.path())?;

    let managed_config_path = tmp.path().join("managed_config.toml");
    tokio::fs::write(
        &managed_config_path,
        r#"approval_policy = "never"
"#,
    )
    .await?;
    let system_requirements_path = tmp.path().join("requirements.toml");
    tokio::fs::write(
        &system_requirements_path,
        r#"allowed_sandbox_modes = ["read-only"]
"#,
    )
    .await?;

    let mut overrides = LoaderOverrides::with_managed_config_path_for_tests(managed_config_path);
    overrides.system_requirements_path = Some(system_requirements_path);
    overrides.ignore_managed_requirements = true;

    let cloud_config_bundle = CloudConfigBundleFixture::loader_with_enterprise_requirement(
        r#"allowed_approval_policies = ["never"]"#,
    );

    let mut config = ConfigBuilder::default()
        .codex_home(codex_home)
        .fallback_cwd(Some(cwd.to_path_buf()))
        .loader_overrides(overrides)
        .cloud_config_bundle(cloud_config_bundle)
        .build()
        .await?;

    assert!(
        config
            .permissions
            .approval_policy
            .can_set(&AskForApproval::OnRequest)
            .is_ok(),
        "ignoring managed requirements should leave on-request approval allowed"
    );
    config
        .permissions
        .approval_policy
        .set(AskForApproval::OnRequest)
        .expect("ignoring managed requirements should allow setting on-request approval");

    Ok(())
}

#[tokio::test]
async fn load_config_rejects_nul_in_required_deny_read_glob() -> anyhow::Result<()> {
    let codex_home = tempdir()?;
    let err = load_with_enterprise_requirement(
        &codex_home,
        r#"
[permissions.filesystem]
deny_read = ["secrets/**\u0000"]
"#,
    )
    .await
    .expect_err("an unsupported required denial must fail configuration loading");

    assert!(
        err.to_string().contains("unsupported configuration path"),
        "{err}"
    );
    Ok(())
}

mod requirements_exec_policy_tests {
    use crate::exec_policy::load_exec_policy;
    use codex_config::ConfigLayerEntry;
    use codex_config::ConfigLayerSource;
    use codex_config::ConfigLayerStack;
    use codex_config::ConfigRequirements;
    use codex_config::ConfigRequirementsToml;
    use codex_config::ConfigRequirementsWithSources;
    use codex_config::RequirementSource;
    use codex_execpolicy::Decision;
    use codex_execpolicy::Evaluation;
    use codex_execpolicy::RuleMatch;
    use codex_utils_absolute_path::AbsolutePathBuf;
    use pretty_assertions::assert_eq;
    use std::path::Path;
    use tempfile::tempdir;
    use toml::Value as TomlValue;
    use toml::from_str;

    fn panic_if_called(_: &[String]) -> Decision {
        panic!("rule should match so heuristic should not be called");
    }

    fn config_stack_for_dot_codex_folder_with_requirements(
        dot_codex_folder: &Path,
        requirements: ConfigRequirements,
    ) -> ConfigLayerStack {
        let dot_codex_folder = AbsolutePathBuf::from_absolute_path(dot_codex_folder)
            .expect("absolute dot_codex_folder");
        let layer = ConfigLayerEntry::new(
            ConfigLayerSource::Project { dot_codex_folder },
            TomlValue::Table(Default::default()),
        );
        ConfigLayerStack::new(vec![layer], requirements, ConfigRequirementsToml::default())
            .expect("ConfigLayerStack")
    }

    fn requirements_from_toml(toml_str: &str) -> ConfigRequirements {
        let config: ConfigRequirementsToml = from_str(toml_str).expect("parse requirements toml");
        let mut with_sources = ConfigRequirementsWithSources::default();
        with_sources.merge_unset_fields(RequirementSource::Unknown, config);
        ConfigRequirements::try_from(with_sources).expect("requirements")
    }

    #[tokio::test]
    async fn loads_requirements_exec_policy_without_rules_files() -> anyhow::Result<()> {
        let temp_dir = tempdir()?;
        let requirements = requirements_from_toml(
            r#"
                [rules]
                prefix_rules = [
                    { pattern = [{ token = "rm" }], decision = "forbidden" },
                ]
            "#,
        );
        let config_stack =
            config_stack_for_dot_codex_folder_with_requirements(temp_dir.path(), requirements);

        let policy = load_exec_policy(&config_stack).await?;

        assert_eq!(
            policy.check_multiple([vec!["rm".to_string()]].iter(), &panic_if_called),
            Evaluation {
                decision: Decision::Forbidden,
                matched_rules: vec![RuleMatch::PrefixRuleMatch {
                    matched_prefix: vec!["rm".to_string()],
                    decision: Decision::Forbidden,
                    resolved_program: None,
                    justification: None,
                }],
            }
        );

        Ok(())
    }

    #[tokio::test]
    async fn merges_requirements_exec_policy_with_file_rules() -> anyhow::Result<()> {
        let temp_dir = tempdir()?;
        let policy_dir = temp_dir.path().join("rules");
        std::fs::create_dir_all(&policy_dir)?;
        std::fs::write(
            policy_dir.join("deny.rules"),
            r#"prefix_rule(pattern=["rm"], decision="forbidden")"#,
        )?;

        let requirements = requirements_from_toml(
            r#"
                [rules]
                prefix_rules = [
                    { pattern = [{ token = "git" }, { token = "push" }], decision = "prompt" },
                ]
            "#,
        );
        let config_stack =
            config_stack_for_dot_codex_folder_with_requirements(temp_dir.path(), requirements);

        let policy = load_exec_policy(&config_stack).await?;

        assert_eq!(
            policy.check_multiple([vec!["rm".to_string()]].iter(), &panic_if_called),
            Evaluation {
                decision: Decision::Forbidden,
                matched_rules: vec![RuleMatch::PrefixRuleMatch {
                    matched_prefix: vec!["rm".to_string()],
                    decision: Decision::Forbidden,
                    resolved_program: None,
                    justification: None,
                }],
            }
        );
        assert_eq!(
            policy.check_multiple(
                [vec!["git".to_string(), "push".to_string()]].iter(),
                &panic_if_called
            ),
            Evaluation {
                decision: Decision::Prompt,
                matched_rules: vec![RuleMatch::PrefixRuleMatch {
                    matched_prefix: vec!["git".to_string(), "push".to_string()],
                    decision: Decision::Prompt,
                    resolved_program: None,
                    justification: None,
                }],
            }
        );

        Ok(())
    }
}
