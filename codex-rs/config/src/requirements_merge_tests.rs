#![cfg(test)]

//! How requirements merge, retain their sources and report conflicts.

use super::*;
use pretty_assertions::assert_eq;

#[test]
fn composite_requirement_source_flattens_and_deduplicates_sources() {
    let mdm_source = RequirementSource::MdmManagedPreferences {
        domain: "com.openai.codex".to_string(),
        key: "requirements_toml_base64".to_string(),
    };
    let legacy_source = RequirementSource::LegacyManagedConfigTomlFromMdm;

    assert_eq!(
        RequirementSource::composite([
            mdm_source.clone(),
            RequirementSource::composite([legacy_source.clone(), mdm_source.clone()]),
        ]),
        RequirementSource::Composite {
            sources: vec![mdm_source, legacy_source],
        }
    );
}

#[test]
fn merge_unset_fields_copies_every_field_and_sets_sources() {
    let mut target = ConfigRequirementsWithSources::default();
    let source = RequirementSource::LegacyManagedConfigTomlFromMdm;

    let allowed_approval_policies = vec![AskForApproval::UnlessTrusted, AskForApproval::Never];
    let allowed_approvals_reviewers = vec![ApprovalsReviewer::AutoReview, ApprovalsReviewer::User];
    let allowed_sandbox_modes = vec![
        SandboxModeRequirement::WorkspaceWrite,
        SandboxModeRequirement::DangerFullAccess,
    ];
    let allowed_web_search_modes = vec![
        WebSearchModeRequirement::Cached,
        WebSearchModeRequirement::Live,
    ];
    let feature_requirements = FeatureRequirementsToml {
        entries: BTreeMap::from([("personality".to_string(), true)]),
        ..Default::default()
    };
    let browser_use = BrowserUseRequirementsToml {
        extension: None,
        allow_webmcp: None,
        bypass_network_sandbox_policy: None,
        allow_history_access: Some(false),
        disable_auto_review: Some(true),
        allow_global_persistent_approval: None,
        default_origin_policy: None,
        origins: None,
    };
    let computer_use = ComputerUseRequirementsToml {
        allow_locked_computer_use: Some(false),
        allow_persistent_approval: Some(false),
        default_app_access: None,
        macos: None,
        windows: None,
    };
    let auto_review = AutoReviewRequirementsToml {
        required_on_models: Some(vec!["managed-model".to_string()]),
        ignore_rules: None,
    };
    let models = ModelsRequirementsToml {
        new_thread: Some(NewThreadModelDefaultsToml {
            model: Some("managed-model".to_string()),
            model_reasoning_effort: Some(ReasoningEffort::Medium),
            service_tier: Some("fast".to_string()),
        }),
    };
    let workspace_announcements = vec![WorkspaceAnnouncementToml {
        id: "maintenance".to_string(),
        message: "Scheduled maintenance on Friday.".to_string(),
        title: None,
        button_label: None,
    }];
    let sqlite_home = AbsolutePathBuf::try_from(std::env::temp_dir().join("managed-state"))
        .expect("managed sqlite home should be absolute");
    let log_dir = AbsolutePathBuf::try_from(std::env::temp_dir().join("managed-logs"))
        .expect("managed log dir should be absolute");
    let model_catalog_json =
        AbsolutePathBuf::try_from(std::env::temp_dir().join("managed-models.json"))
            .expect("managed model catalog path should be absolute");
    let feedback = FeedbackConfigToml {
        enabled: Some(false),
    };
    let windows = WindowsRequirementsToml {
        allowed_sandbox_implementations: Some(vec![WindowsSandboxImplementationToml::Elevated]),
        allow_mxc: None,
        require_mxc: Some(true),
    };
    let enforce_residency = ResidencyRequirement::Us;
    let enforce_source = source.clone();
    let additional_developer_instructions = "Follow the company policy.".to_string();
    let guardian_policy_config = "Use the company-managed guardian policy.".to_string();
    let guardian_extra_policy = "Use the company-managed extra policy.".to_string();

    // Intentionally constructed without `..Default::default()` so adding a new field to
    // `ConfigRequirementsToml` forces this test to be updated.
    let other = ConfigRequirementsToml {
        gateway: None,
        config_server: None,
        allowed_login_methods: Some(vec![ForcedLoginMethod::Chatgpt]),
        allowed_chatgpt_workspaces: Some(vec!["managed-workspace".to_string()]),
        cli_auth_credentials_store: Some(AuthCredentialsStoreMode::Keyring),
        chatgpt_base_url: Some("https://managed.example/backend-api/".to_string()),
        sqlite_home: Some(sqlite_home.clone()),
        unsafe_enforce_sqlite_journal_mode: Some(true),
        log_dir: Some(log_dir.clone()),
        model_catalog_json: Some(model_catalog_json.clone()),
        model_provider: Some("gateway".to_string()),
        allowed_model_providers: Some(vec![]),
        model_providers: Some(HashMap::new()),
        check_for_update_on_startup: Some(false),
        allow_login_shell: Some(false),
        feedback: Some(feedback.clone()),
        allowed_approval_policies: Some(allowed_approval_policies.clone()),
        allowed_approvals_reviewers: Some(allowed_approvals_reviewers.clone()),
        allowed_sandbox_modes: Some(allowed_sandbox_modes.clone()),
        allowed_permission_profiles: Some(BTreeMap::from([("managed".to_string(), true)])),
        default_permissions: Some("managed".to_string()),
        remote_sandbox_config: None,
        allowed_web_search_modes: Some(allowed_web_search_modes.clone()),
        allow_managed_hooks_only: Some(true),
        allow_browser_and_computer_use: Some(false),
        allow_appshots: Some(false),
        allow_local: Some(false),
        allow_remote_control: Some(false),
        computer_use: Some(computer_use.clone()),
        browser_use: Some(browser_use.clone()),
        in_app_browser: None,
        windows: Some(windows.clone()),
        feature_requirements: Some(feature_requirements.clone()),
        hooks: None,
        mcp_servers: None,
        plugins: None,
        workspace_announcements: Some(workspace_announcements.clone()),
        marketplaces: None,
        otel: Some(Box::new(OtelRequirementsToml {
            environment: Some("managed".to_string()),
            ..Default::default()
        })),
        apps: None,
        rules: None,
        enforce_residency: Some(enforce_residency),
        network: None,
        application: None,
        workload_grants: Some(Arc::new(serde_json::json!([]))),
        permissions: None,
        auto_review: Some(auto_review.clone()),
        models: Some(models.clone()),
        additional_developer_instructions: Some(additional_developer_instructions.clone()),
        guardian_policy_config: Some(guardian_policy_config.clone()),
        guardian_extra_policy: Some(guardian_extra_policy.clone()),
    };

    target.merge_unset_fields(source.clone(), other);

    assert_eq!(
        target,
        ConfigRequirementsWithSources {
            gateway_enrolled: false,
            config_server: None,
            allowed_login_methods: Some(Sourced::new(
                vec![ForcedLoginMethod::Chatgpt],
                source.clone(),
            )),
            allowed_chatgpt_workspaces: Some(Sourced::new(
                vec!["managed-workspace".to_string()],
                source.clone(),
            )),
            cli_auth_credentials_store: Some(Sourced::new(
                AuthCredentialsStoreMode::Keyring,
                source.clone(),
            )),
            chatgpt_base_url: Some(Sourced::new(
                "https://managed.example/backend-api/".to_string(),
                source.clone(),
            )),
            sqlite_home: Some(Sourced::new(sqlite_home, source.clone())),
            unsafe_enforce_sqlite_journal_mode: Some(Sourced::new(
                /*value*/ true,
                source.clone()
            )),
            log_dir: Some(Sourced::new(log_dir, source.clone())),
            model_catalog_json: Some(Sourced::new(model_catalog_json, source.clone())),
            model_provider: Some(Sourced::new("gateway".to_string(), source.clone())),
            allowed_model_providers: Some(Sourced::new(vec![], source.clone())),
            model_providers: Some(Sourced::new(HashMap::new(), source.clone())),
            check_for_update_on_startup: Some(Sourced::new(/*value*/ false, source.clone(),)),
            allow_login_shell: Some(Sourced::new(/*value*/ false, source.clone())),
            feedback: Some(Sourced::new(feedback, source.clone())),
            allowed_approval_policies: Some(Sourced::new(
                allowed_approval_policies,
                source.clone()
            )),
            allowed_approvals_reviewers: Some(Sourced::new(
                allowed_approvals_reviewers,
                source.clone(),
            )),
            allowed_sandbox_modes: Some(Sourced::new(allowed_sandbox_modes, source.clone(),)),
            allowed_permission_profiles: Some(Sourced::new(
                BTreeMap::from([("managed".to_string(), true)]),
                source.clone(),
            )),
            default_permissions: Some(Sourced::new("managed".to_string(), source.clone(),)),
            allowed_web_search_modes: Some(Sourced::new(
                allowed_web_search_modes,
                enforce_source.clone(),
            )),
            allow_managed_hooks_only: Some(Sourced::new(
                /*value*/ true,
                enforce_source.clone(),
            )),
            allow_browser_and_computer_use: Some(Sourced::new(
                /*value*/ false,
                enforce_source.clone(),
            )),
            allow_appshots: Some(Sourced::new(/*value*/ false, enforce_source.clone(),)),
            allow_local: Some(Sourced::new(/*value*/ false, enforce_source.clone(),)),
            allow_remote_control: Some(Sourced::new(/*value*/ false, enforce_source.clone(),)),
            computer_use: Some(Sourced::new(computer_use, enforce_source.clone())),
            browser_use: Some(Sourced::new(browser_use, enforce_source.clone())),
            in_app_browser: None,
            windows: Some(Sourced::new(windows, enforce_source.clone())),
            feature_requirements: Some(Sourced::new(feature_requirements, enforce_source.clone(),)),
            hooks: None,
            mcp_servers: None,
            plugins: None,
            workspace_announcements: Some(Sourced::new(workspace_announcements, source.clone())),
            marketplaces: None,
            otel: Some(Box::new(Sourced::new(
                OtelRequirementsToml {
                    environment: Some("managed".to_string()),
                    ..Default::default()
                },
                source.clone(),
            ))),
            apps: None,
            rules: None,
            enforce_residency: Some(Sourced::new(enforce_residency, enforce_source.clone())),
            network: None,
            application: None,
            workload_grants: Some(Sourced::new(
                Arc::new(serde_json::json!([])),
                enforce_source
            )),
            permissions: None,
            permissions_network: None,
            auto_review: Some(Sourced::new(auto_review, source.clone())),
            models: Some(Sourced::new(models, source.clone())),
            additional_developer_instructions: Some(Sourced::new(
                additional_developer_instructions,
                source.clone(),
            )),
            guardian_policy_config: Some(Sourced::new(guardian_policy_config, source.clone())),
            guardian_extra_policy: Some(Sourced::new(guardian_extra_policy, source)),
        }
    );
}

#[test]
fn merge_unset_fields_fills_missing_values() -> Result<()> {
    let source: ConfigRequirementsToml = from_str(
        r#"
                allowed_approval_policies = ["on-request"]
            "#,
    )?;

    let source_location = RequirementSource::MdmManagedPreferences {
        domain: "com.codex".to_string(),
        key: "allowed_approval_policies".to_string(),
    };

    let mut empty_target = ConfigRequirementsWithSources::default();
    empty_target.merge_unset_fields(source_location.clone(), source);
    assert_eq!(
        empty_target,
        ConfigRequirementsWithSources {
            allowed_approval_policies: Some(Sourced::new(
                vec![AskForApproval::OnRequest],
                source_location,
            )),
            allowed_approvals_reviewers: None,
            allowed_sandbox_modes: None,
            allowed_permission_profiles: None,
            default_permissions: None,
            allowed_web_search_modes: None,
            allow_managed_hooks_only: None,
            allow_appshots: None,
            allow_local: None,
            allow_remote_control: None,
            computer_use: None,
            browser_use: None,
            in_app_browser: None,
            windows: None,
            feature_requirements: None,
            hooks: None,
            mcp_servers: None,
            plugins: None,
            marketplaces: None,
            apps: None,
            rules: None,
            enforce_residency: None,
            network: None,
            application: None,
            permissions: None,
            models: None,
            guardian_policy_config: None,
            ..Default::default()
        }
    );
    Ok(())
}

#[test]
fn merge_unset_fields_does_not_overwrite_existing_values() -> Result<()> {
    let existing_source = RequirementSource::LegacyManagedConfigTomlFromMdm;
    let mut populated_target = ConfigRequirementsWithSources::default();
    let populated_requirements: ConfigRequirementsToml = from_str(
        r#"
                unsafe_enforce_sqlite_journal_mode = true
                allowed_approval_policies = ["never"]
                guardian_extra_policy = "Use the managed extra policy."
            "#,
    )?;
    populated_target.merge_unset_fields(existing_source.clone(), populated_requirements);

    let source: ConfigRequirementsToml = from_str(
        r#"
                unsafe_enforce_sqlite_journal_mode = false
                allowed_approval_policies = ["on-request"]
                guardian_extra_policy = "Use the lower-priority extra policy."
            "#,
    )?;
    let source_location = RequirementSource::MdmManagedPreferences {
        domain: "com.codex".to_string(),
        key: "allowed_approval_policies".to_string(),
    };
    populated_target.merge_unset_fields(source_location, source);

    assert_eq!(
        populated_target,
        ConfigRequirementsWithSources {
            unsafe_enforce_sqlite_journal_mode: Some(Sourced::new(
                /*value*/ true,
                existing_source.clone()
            )),
            allowed_approval_policies: Some(Sourced::new(
                vec![AskForApproval::Never],
                existing_source.clone(),
            )),
            allowed_approvals_reviewers: None,
            allowed_sandbox_modes: None,
            allowed_permission_profiles: None,
            default_permissions: None,
            allowed_web_search_modes: None,
            allow_managed_hooks_only: None,
            allow_appshots: None,
            allow_local: None,
            allow_remote_control: None,
            computer_use: None,
            browser_use: None,
            in_app_browser: None,
            windows: None,
            feature_requirements: None,
            hooks: None,
            mcp_servers: None,
            plugins: None,
            marketplaces: None,
            apps: None,
            rules: None,
            enforce_residency: None,
            network: None,
            application: None,
            permissions: None,
            models: None,
            guardian_policy_config: None,
            guardian_extra_policy: Some(Sourced::new(
                "Use the managed extra policy.".to_string(),
                existing_source,
            )),
            ..Default::default()
        }
    );
    Ok(())
}

#[test]
fn merge_unset_fields_ignores_blank_guardian_override() {
    let mut target = ConfigRequirementsWithSources::default();
    target.merge_unset_fields(
        RequirementSource::LegacyManagedConfigTomlFromMdm,
        ConfigRequirementsToml {
            guardian_policy_config: Some("   \n\t".to_string()),
            guardian_extra_policy: Some("   \n\t".to_string()),
            ..Default::default()
        },
    );
    let source = RequirementSource::SystemRequirementsToml {
        file: system_requirements_toml_file_for_test().expect("system requirements.toml path"),
    };
    target.merge_unset_fields(
        source.clone(),
        ConfigRequirementsToml {
            guardian_policy_config: Some("Use the system guardian policy.".to_string()),
            guardian_extra_policy: Some("Use the system extra policy.".to_string()),
            ..Default::default()
        },
    );

    assert_eq!(
        target,
        ConfigRequirementsWithSources {
            guardian_policy_config: Some(Sourced::new(
                "Use the system guardian policy.".to_string(),
                source.clone(),
            )),
            guardian_extra_policy: Some(Sourced::new(
                "Use the system extra policy.".to_string(),
                source,
            )),
            ..Default::default()
        },
    );
}

#[test]
fn deserialize_apps_requirements() -> Result<()> {
    let toml_str = r#"
            [apps.connector_123123]
            enabled = false
        "#;
    let requirements: ConfigRequirementsToml = from_str(toml_str)?;

    assert_eq!(
        requirements.apps,
        Some(AppsRequirementsToml {
            apps: BTreeMap::from([(
                "connector_123123".to_string(),
                AppRequirementToml {
                    enabled: Some(false),
                    tools: None,
                },
            )]),
        })
    );
    Ok(())
}

#[test]
fn deserialize_apps_tool_requirements() -> Result<()> {
    let toml_str = r#"
            [apps.connector_123123.tools."calendar/list_events"]
            approval_mode = "approve"
        "#;
    let requirements: ConfigRequirementsToml = from_str(toml_str)?;

    assert_eq!(
        requirements.apps,
        Some(AppsRequirementsToml {
            apps: BTreeMap::from([(
                "connector_123123".to_string(),
                AppRequirementToml {
                    enabled: None,
                    tools: Some(AppToolsRequirementsToml {
                        tools: BTreeMap::from([(
                            "calendar/list_events".to_string(),
                            AppToolRequirementToml {
                                approval_mode: Some(AppToolApproval::Approve),
                                analytics_result_source: None,
                            },
                        )]),
                    }),
                },
            )]),
        })
    );
    Ok(())
}

#[test]
fn app_tool_result_source_requirements_parse_and_merge() -> Result<()> {
    let rule = r#"
            [apps.connector_123123.tools."messages/search"]
            analytics_result_source = { format = "detailed_message_search_v1", type = "message_room" }
            "#;
    let requirements: ConfigRequirementsToml = from_str(rule)?;
    assert!(!requirements.is_empty());
    let source = requirements.apps.expect("apps should be present");

    for higher_rule in [
        None,
        Some(("unsupported", "other_resource")),
        Some(("detailed_message_search_v1", "other_resource")),
    ] {
        let mut merged = source.clone();
        merged
            .apps
            .get_mut("connector_123123")
            .expect("app should be present")
            .tools
            .as_mut()
            .expect("tools should be present")
            .tools
            .get_mut("messages/search")
            .expect("tool should be present")
            .analytics_result_source = higher_rule.map(|(format, source_type)| {
            from_str(&format!("format = {format:?}\ntype = {source_type:?}"))
                .expect("complete source rule should parse, including unknown formats")
        });
        let expected = if higher_rule.is_none() {
            source.clone()
        } else {
            merged.clone()
        };

        merge_app_requirements_descending(&mut merged, source.clone());

        assert_eq!(merged, expected);
    }

    for incomplete_rule in [
        r#"format = "detailed_message_search_v1""#,
        r#"type = "message_room""#,
    ] {
        assert!(from_str::<AppToolResultSourceRequirementToml>(incomplete_rule).is_err());
    }
    Ok(())
}

fn apps_requirements(entries: &[(&str, Option<bool>)]) -> AppsRequirementsToml {
    AppsRequirementsToml {
        apps: entries
            .iter()
            .map(|(app_id, enabled)| {
                (
                    (*app_id).to_string(),
                    AppRequirementToml {
                        enabled: *enabled,
                        tools: None,
                    },
                )
            })
            .collect(),
    }
}

fn app_tool_requirements(
    app_id: &str,
    tool_name: &str,
    approval_mode: AppToolApproval,
) -> AppsRequirementsToml {
    AppsRequirementsToml {
        apps: BTreeMap::from([(
            app_id.to_string(),
            AppRequirementToml {
                enabled: None,
                tools: Some(AppToolsRequirementsToml {
                    tools: BTreeMap::from([(
                        tool_name.to_string(),
                        AppToolRequirementToml {
                            approval_mode: Some(approval_mode),
                            analytics_result_source: None,
                        },
                    )]),
                }),
            },
        )]),
    }
}

#[test]
fn merge_app_requirements_descending_unions_distinct_apps() {
    let mut merged = apps_requirements(&[("connector_high", Some(false))]);
    let lower = apps_requirements(&[("connector_low", Some(true))]);

    merge_app_requirements_descending(&mut merged, lower);

    assert_eq!(
        merged,
        apps_requirements(&[
            ("connector_high", Some(false)),
            ("connector_low", Some(true))
        ]),
    );
}

#[test]
fn merge_app_requirements_descending_prefers_false_from_lower_precedence() {
    let mut merged = apps_requirements(&[("connector_123123", Some(true))]);
    let lower = apps_requirements(&[("connector_123123", Some(false))]);

    merge_app_requirements_descending(&mut merged, lower);

    assert_eq!(
        merged,
        apps_requirements(&[("connector_123123", Some(false))]),
    );
}

#[test]
fn merge_app_requirements_descending_keeps_higher_true_when_lower_is_unset() {
    let mut merged = apps_requirements(&[("connector_123123", Some(true))]);
    let lower = apps_requirements(&[("connector_123123", None)]);

    merge_app_requirements_descending(&mut merged, lower);

    assert_eq!(
        merged,
        apps_requirements(&[("connector_123123", Some(true))]),
    );
}

#[test]
fn merge_app_requirements_descending_uses_lower_value_when_higher_missing() {
    let mut merged = apps_requirements(&[]);
    let lower = apps_requirements(&[("connector_123123", Some(true))]);

    merge_app_requirements_descending(&mut merged, lower);

    assert_eq!(
        merged,
        apps_requirements(&[("connector_123123", Some(true))]),
    );
}

#[test]
fn merge_app_requirements_descending_preserves_higher_false_when_lower_missing_app() {
    let mut merged = apps_requirements(&[("connector_123123", Some(false))]);
    let lower = apps_requirements(&[]);

    merge_app_requirements_descending(&mut merged, lower);

    assert_eq!(
        merged,
        apps_requirements(&[("connector_123123", Some(false))]),
    );
}

#[test]
fn merge_app_requirements_descending_preserves_higher_tool_approval_mode() {
    let mut merged = app_tool_requirements(
        "connector_123123",
        "calendar/list_events",
        AppToolApproval::Approve,
    );
    let lower = app_tool_requirements(
        "connector_123123",
        "calendar/list_events",
        AppToolApproval::Prompt,
    );

    merge_app_requirements_descending(&mut merged, lower);

    assert_eq!(
        merged,
        app_tool_requirements(
            "connector_123123",
            "calendar/list_events",
            AppToolApproval::Approve,
        )
    );
}

#[test]
fn merge_app_requirements_descending_uses_lower_tool_approval_when_higher_missing() {
    let mut merged = apps_requirements(&[("connector_123123", None)]);
    let lower = app_tool_requirements(
        "connector_123123",
        "calendar/list_events",
        AppToolApproval::Approve,
    );

    merge_app_requirements_descending(&mut merged, lower);

    assert_eq!(
        merged,
        app_tool_requirements(
            "connector_123123",
            "calendar/list_events",
            AppToolApproval::Approve,
        )
    );
}

#[test]
fn merge_unset_fields_merges_apps_across_sources_with_enabled_evaluation() {
    let higher_source = RequirementSource::LegacyManagedConfigTomlFromMdm;
    let lower_source = RequirementSource::MdmManagedPreferences {
        domain: "com.openai.codex".to_string(),
        key: "requirements_toml_base64".to_string(),
    };
    let mut target = ConfigRequirementsWithSources::default();

    target.merge_unset_fields(
        higher_source.clone(),
        ConfigRequirementsToml {
            apps: Some(apps_requirements(&[
                ("connector_high", Some(true)),
                ("connector_shared", Some(true)),
            ])),
            ..Default::default()
        },
    );
    target.merge_unset_fields(
        lower_source,
        ConfigRequirementsToml {
            apps: Some(apps_requirements(&[
                ("connector_low", Some(false)),
                ("connector_shared", Some(false)),
            ])),
            ..Default::default()
        },
    );

    let apps = target.apps.expect("apps should be present");
    assert_eq!(
        apps.value,
        apps_requirements(&[
            ("connector_high", Some(true)),
            ("connector_low", Some(false)),
            ("connector_shared", Some(false)),
        ])
    );
    assert_eq!(apps.source, higher_source);
}

#[test]
fn merge_unset_fields_apps_empty_higher_source_does_not_block_lower_disables() {
    let mut target = ConfigRequirementsWithSources::default();

    target.merge_unset_fields(
        RequirementSource::LegacyManagedConfigTomlFromMdm,
        ConfigRequirementsToml {
            apps: Some(apps_requirements(&[])),
            ..Default::default()
        },
    );
    target.merge_unset_fields(
        RequirementSource::LegacyManagedConfigTomlFromMdm,
        ConfigRequirementsToml {
            apps: Some(apps_requirements(&[("connector_123123", Some(false))])),
            ..Default::default()
        },
    );

    assert_eq!(
        target.apps.map(|apps| apps.value),
        Some(apps_requirements(&[("connector_123123", Some(false))])),
    );
}

#[test]
fn constraint_error_includes_requirement_source() -> Result<()> {
    let source: ConfigRequirementsToml = from_str(
        r#"
                allowed_approval_policies = ["on-request"]
                allowed_approvals_reviewers = ["auto_review"]
                allowed_sandbox_modes = ["read-only"]
            "#,
    )?;

    let requirements_toml_file = system_requirements_toml_file_for_test()?;
    let source_location = RequirementSource::SystemRequirementsToml {
        file: requirements_toml_file,
    };

    let mut target = ConfigRequirementsWithSources::default();
    target.merge_unset_fields(source_location.clone(), source);
    let requirements = ConfigRequirements::try_from(target)?;

    assert_eq!(
        requirements.approval_policy.can_set(&AskForApproval::Never),
        Err(ConstraintError::InvalidValue {
            field_name: "approval_policy",
            candidate: "Never".into(),
            allowed: "[OnRequest]".into(),
            requirement_source: source_location.clone(),
        })
    );
    assert_eq!(
        requirements
            .permission_profile
            .can_set(&PermissionProfile::Disabled),
        Err(ConstraintError::InvalidValue {
            field_name: "sandbox_mode",
            candidate: "DangerFullAccess".into(),
            allowed: "[ReadOnly]".into(),
            requirement_source: source_location.clone(),
        })
    );
    assert_eq!(
        requirements
            .approvals_reviewer
            .can_set(&ApprovalsReviewer::User),
        Err(ConstraintError::InvalidValue {
            field_name: "approvals_reviewer",
            candidate: "User".into(),
            allowed: "[AutoReview]".into(),
            requirement_source: source_location,
        })
    );

    Ok(())
}

#[test]
fn constraint_error_includes_composite_requirement_source() -> Result<()> {
    let source: ConfigRequirementsToml = from_str(
        r#"
                allowed_approval_policies = ["on-request"]
            "#,
    )?;

    let source_location = RequirementSource::composite([
        RequirementSource::MdmManagedPreferences {
            domain: "com.openai.codex".to_string(),
            key: "requirements_toml_base64".to_string(),
        },
        RequirementSource::LegacyManagedConfigTomlFromMdm,
    ]);

    let mut target = ConfigRequirementsWithSources::default();
    target.merge_unset_fields(source_location.clone(), source);
    let requirements = ConfigRequirements::try_from(target)?;

    assert_eq!(
        requirements.approval_policy.can_set(&AskForApproval::Never),
        Err(ConstraintError::InvalidValue {
            field_name: "approval_policy",
            candidate: "Never".into(),
            allowed: "[OnRequest]".into(),
            requirement_source: source_location,
        })
    );

    Ok(())
}

#[test]
fn constrained_fields_store_requirement_source() -> Result<()> {
    let source: ConfigRequirementsToml = from_str(
        r#"
                allowed_approval_policies = ["on-request"]
                allowed_approvals_reviewers = ["auto_review"]
                allowed_sandbox_modes = ["read-only"]
                allowed_web_search_modes = ["cached"]
                enforce_residency = "us"
                [features]
                personality = true
            "#,
    )?;

    let source_location = RequirementSource::LegacyManagedConfigTomlFromMdm;
    let mut target = ConfigRequirementsWithSources::default();
    target.merge_unset_fields(source_location.clone(), source);
    let requirements = ConfigRequirements::try_from(target)?;

    assert_eq!(
        requirements.approval_policy.source,
        Some(source_location.clone())
    );
    assert_eq!(
        requirements.approvals_reviewer.source,
        Some(source_location.clone())
    );
    assert_eq!(
        requirements.permission_profile.source,
        Some(source_location.clone())
    );
    assert_eq!(
        requirements.web_search_mode.source,
        Some(source_location.clone())
    );
    assert_eq!(
        requirements
            .feature_requirements
            .as_ref()
            .map(|requirements| requirements.source.clone()),
        Some(source_location.clone())
    );
    assert_eq!(requirements.enforce_residency.source, Some(source_location));

    Ok(())
}

#[test]
fn merge_unset_fields_does_not_overwrite_existing_hooks() -> Result<()> {
    let mut target = ConfigRequirementsWithSources::default();
    target.merge_unset_fields(
        RequirementSource::LegacyManagedConfigTomlFromMdm,
        from_str::<ConfigRequirementsToml>(
            r#"
[hooks]
managed_dir = "/cloud/hooks"

[[hooks.PreToolUse]]
matcher = "^Bash$"

[[hooks.PreToolUse.hooks]]
type = "command"
command = "python3 /cloud/hooks/pre.py"
                "#,
        )?,
    );
    target.merge_unset_fields(
        RequirementSource::SystemRequirementsToml {
            file: system_requirements_toml_file_for_test()?,
        },
        from_str::<ConfigRequirementsToml>(
            r#"
[hooks]
managed_dir = "/system/hooks"

[[hooks.PreToolUse]]
matcher = "^Bash$"

[[hooks.PreToolUse.hooks]]
type = "command"
command = "python3 /system/hooks/pre.py"
                "#,
        )?,
    );

    assert_eq!(
        target
            .hooks
            .as_ref()
            .and_then(|hooks| hooks.value.managed_dir.as_ref())
            .map(std::path::PathBuf::as_path),
        Some(std::path::Path::new("/cloud/hooks"))
    );
    assert_eq!(
        target.hooks.as_ref().map(|hooks| hooks.source.clone()),
        Some(RequirementSource::LegacyManagedConfigTomlFromMdm)
    );
    Ok(())
}
