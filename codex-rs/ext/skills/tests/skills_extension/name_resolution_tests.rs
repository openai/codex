//! Cloud prompt labels and policy-checked lookups by listed name or package.

use super::*;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn skill_names_preserve_package_and_alias_precedence_in_both_versions() -> TestResult {
    for discovery_v2 in [false, true] {
        let mut cloud = cloud_skill("work").with_alias_root("skill://Plugin_123");
        cloud.name = "app-0123456789abcdef0123456789abcdef:work".into();
        let mut hidden = cloud_skill("hidden").hidden_from_prompt();
        hidden.name = cloud.name.clone();
        let mut disabled = cloud_skill("disabled").disabled();
        disabled.name = cloud.name.clone();
        let disabled_package = disabled.id.0.clone();
        let mut entries = vec![cloud.clone(), hidden, disabled];
        for (id, name) in [
            ("package-shadow", cloud.id.0.as_str()),
            ("alias-shadow", "c0/work"),
            ("disabled-package-shadow", disabled_package.as_str()),
            ("disabled-alias-shadow", "c0/disabled"),
        ] {
            let mut shadow = cloud_skill(id);
            shadow.name = name.to_string();
            entries.push(shadow);
        }
        let mut harness =
            MergeHarness::new(provider(vec![]), provider(entries), default_config()).await?;
        if !discovery_v2 {
            harness.snapshots = None;
        }
        let mut selection = selected_plugins(&[None], &[]);
        selection
            .hosted_plugin_display_names
            .insert("Plugin_123".into(), "Team Tools".into());
        harness.turn_store.insert(selection);
        let tools = harness.tools(&harness.step_store).await;
        let rendered = harness.render().await?;
        assert!(rendered.contains("- team-tools:work: Cloud work description"));
        assert!(!rendered.contains(&cloud.name));
        let listed = call_tool(&tools, "list", json!({"authority": {"kind": "cloud"}})).await?;
        assert!(
            listed["skills"]
                .as_array()
                .unwrap()
                .iter()
                .any(|skill| skill["name"] == cloud.name)
        );
        for tool in if discovery_v2 {
            vec!["read", "installations"]
        } else {
            vec!["read"]
        } {
            let expected = call_tool(&tools, tool, json!({"package": cloud.id.0})).await?;
            for package in [cloud.name.as_str(), "c0/work"] {
                assert_eq!(
                    call_tool(&tools, tool, json!({"package": package})).await?,
                    expected,
                    "{tool}: {package} (discovery_v2={discovery_v2})",
                );
            }
            if tool == "read" {
                assert_eq!(expected["resource"], cloud.main_prompt.as_str());
            }
            for package in [disabled_package.as_str(), "c0/disabled"] {
                assert_eq!(
                    call_tool(&tools, tool, json!({"package": package})).await,
                    Err(FunctionCallError::RespondToModel(
                        "skill package is not available".to_string()
                    )),
                );
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn cloud_prompt_preserves_names_when_a_readable_prefix_would_be_ambiguous() -> TestResult {
    let mut generated = cloud_skill("work");
    generated.name = "dev-0123456789abcdef0123456789abcdef:work".into();
    let mut authored =
        cloud_skill("authored").with_remote_plugin_id(/*remote_plugin_id*/ None);
    authored.name = "dev-tools:work".into();
    // The final character doesn't fit in the 256-byte name returned by skills.list.
    let suffix = "🦀".repeat(61);
    let mut long_generated = cloud_skill("long");
    long_generated.name = format!("dev-0123456789abcdef0123456789abcdef:{suffix}");
    let mut long_authored =
        cloud_skill("listed").with_remote_plugin_id(/*remote_plugin_id*/ None);
    long_authored.name = format!("dev-tools:{suffix}🦀");
    let mut missing_title = cloud_skill("missing").with_remote_plugin_id(Some("Plugin_456".into()));
    missing_title.name = "app-fedcba9876543210fedcba9876543210:missing".into();
    let harness = MergeHarness::new(
        provider(vec![]),
        provider(vec![
            generated.clone(),
            authored.clone(),
            long_generated.clone(),
            long_authored.clone(),
            missing_title.clone(),
        ]),
        default_config(),
    )
    .await?;
    let mut selection = selected_plugins(&[None], &[]);
    selection
        .hosted_plugin_display_names
        .insert("Plugin_123".into(), "Dev Tools".into());
    selection.plugins.push(SelectedPluginIdentity {
        selected_root_id: None,
        plugin_id: PluginIdentity::Remote {
            remote_plugin_id: "Plugin_456".into(),
        },
    });
    harness.turn_store.insert(selection);
    let rendered = harness.render().await?;
    assert!(rendered.contains(&format!("- {}: Cloud work description", generated.name)));
    assert!(rendered.contains("- dev-tools:work: Cloud authored description"));
    assert!(rendered.contains(&format!(
        "- {}: Cloud long description",
        long_generated.name
    )));
    assert!(rendered.contains(&missing_title.name));
    let tools = harness.tools(&harness.step_store).await;
    let result = call_tool(&tools, "read", json!({"package": "dev-tools:work"})).await?;
    assert_eq!(result["resource"], authored.main_prompt.as_str());
    for tool in ["read", "installations"] {
        assert_eq!(
            call_tool(
                &tools,
                tool,
                json!({"package": format!("dev-tools:{suffix}")})
            )
            .await?,
            call_tool(&tools, tool, json!({"package": long_authored.id.0})).await?,
        );
    }
    Ok(())
}

#[tokio::test]
async fn executor_name_collision_changes_the_cloud_label_but_preserves_the_allocation() -> TestResult
{
    let mut cloud = cloud_skill("work");
    cloud.name = "dev-0123456789abcdef0123456789abcdef:work".into();
    let executor =
        installed_skill("local", "work")?.with_remote_plugin_id(/*remote_plugin_id*/ None);
    let harness = MergeHarness::new(
        provider(vec![executor]),
        provider(vec![cloud.clone()]),
        TestConfig {
            catalog_deltas_enabled: true,
            ..default_config()
        },
    )
    .await?;
    let mut selection = selected_plugins(&[None], &[]);
    selection
        .hosted_plugin_display_names
        .insert("Plugin_123".into(), "Deploy".into());
    let mut previous = serde_json::Map::new();
    let thread_id = codex_protocol::ThreadId::new();
    for (step, roots, label) in [
        ("connected", harness.roots.as_slice(), cloud.name.as_str()),
        ("disconnected", &[][..], "deploy:work"),
    ] {
        let step_store = ExtensionData::new(step);
        step_store.insert(selection.clone());
        let sections = prepared_world_state(
            &harness.registry,
            roots,
            WorldStateContributionInput {
                previous_world_state: Some(&previous),
                step_store: &step_store,
                model_info: &catalog_model_info(),
                thread_id,
                turn_id: harness.turn_store.level_id(),
                environments: &[],
                extension_metrics: None,
                session_store: &harness.session_store,
                thread_store: &harness.thread_store,
                turn_store: &harness.turn_store,
            },
        )
        .await;
        let cloud_section = world_state_section(&sections, "cloud_skills");
        let prior = previous.get("cloud_skills").map_or(
            PreviousWorldStateSection::Absent,
            PreviousWorldStateSection::Known,
        );
        let (snapshot, update) = cloud_section.render_diff(prior);
        let body = update
            .expect("cloud label update")
            .body()
            .clone()
            .expect_text();
        assert!(
            body.contains(&format!("- {label}: Cloud work description")),
            "{body}"
        );
        let snapshot = snapshot.expect("cloud snapshot");
        if let Some(old) = previous.get("cloud_skills") {
            assert_eq!(snapshot["allocation"], old["allocation"]);
        }
        previous.insert("cloud_skills".into(), snapshot);
    }
    Ok(())
}

#[tokio::test]
async fn listed_skill_names_preserve_merged_locations_and_source_filters() -> TestResult {
    let mut cloud = cloud_skill("work");
    let mut executor = installed_skill("first", "work")?;
    // A valid qualified name can exceed the byte limit in skills.list.
    let skill = "🦀".repeat(64);
    cloud.name = format!("dev-0123456789abcdef0123456789abcdef:{skill}");
    executor.name.clone_from(&cloud.name);
    let harness = MergeHarness::new(
        provider(vec![executor]),
        provider(vec![cloud.clone()]),
        default_config(),
    )
    .await?;
    let mut selection = selected_plugins(&[None, Some("env-1:first")], &[]);
    selection
        .hosted_plugin_display_names
        .insert("Plugin_123".into(), "Demo".into());
    harness.turn_store.insert(selection);
    let tools = harness.tools(&harness.step_store).await;
    let rendered = harness.render().await?;
    assert!(rendered.contains(&format!("demo:{skill}")));
    assert!(!rendered.contains("Installed first description"));
    let listed = call_tool(&tools, "list", json!({"authority": {"kind": "cloud"}})).await?;
    let listed_name = listed["skills"][0]["name"]
        .as_str()
        .expect("listed skill name");
    for tool in ["read", "installations"] {
        for source in [
            Value::Null,
            json!({"kind": "cloud"}),
            json!({"kind": "executor", "environment_id": "env-1"}),
        ] {
            let expected = call_tool(
                &tools,
                tool,
                json!({"package": cloud.id.0, "source": source}),
            )
            .await?;
            assert_eq!(
                call_tool(
                    &tools,
                    tool,
                    json!({"package": listed_name, "source": source})
                )
                .await?,
                expected,
                "{tool}: {listed_name} ({source})",
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn ambiguous_skill_names_require_a_package_locator() -> TestResult {
    let prefix = format!("x:{}", "🦀".repeat(63));
    let mut first = cloud_skill("work");
    first.name = format!("{prefix}🦀");
    let mut second = cloud_skill("another");
    second.name = first.name.clone();
    let mut shorter = cloud_skill("shorter");
    shorter.name = prefix.clone();
    let hidden = cloud_skill("hidden").hidden_from_prompt();
    let disabled = cloud_skill("disabled").disabled();
    let harness = MergeHarness::new(
        provider(vec![]),
        provider(vec![first.clone(), second, shorter, hidden, disabled]),
        default_config(),
    )
    .await?;
    harness.turn_store.insert(selected_plugins(&[None], &[]));
    let tools = harness.tools(&harness.step_store).await;
    for tool in ["read", "installations"] {
        for name in [&first.name, &prefix] {
            assert_eq!(
                call_tool(&tools, tool, json!({"package": name})).await,
                Err(FunctionCallError::RespondToModel(
                    "skill name is ambiguous; use skills.list and pass the package for the intended skill".to_string(),
                )),
            );
        }
        for package in ["deploy:hidden", "deploy:disabled"] {
            assert_eq!(
                call_tool(&tools, tool, json!({"package": package})).await,
                Err(FunctionCallError::RespondToModel(
                    "skill package is not available".to_string()
                )),
            );
        }
        call_tool(&tools, tool, json!({"package": first.id.0})).await?;
    }
    Ok(())
}
