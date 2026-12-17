//! Cloud prompt labels and policy-checked lookups by listed name or package.

use super::*;
use codex_config::SkillCatalogLayout::Descriptions;
use codex_config::SkillCatalogLayout::DescriptionsAndNames;
use codex_config::SkillCatalogLayout::Legacy;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn pathless_catalogs_read_cloud_and_executor_skills_by_the_advertised_name() -> TestResult {
    for layout in [Legacy, DescriptionsAndNames, Descriptions] {
        for discovery_v2 in [false, true] {
            let mut cloud = cloud_skill("review")
                .with_remote_plugin_id(/*remote_plugin_id*/ None)
                .with_alias_root("skill://Plugin_123");
            cloud.name = "code-review".into();
            let mut executor = installed_skill("workspace", "lint")?
                .with_remote_plugin_id(/*remote_plugin_id*/ None)
                .with_plugin_id(/*plugin_id*/ None);
            executor.name = "lint".into();
            let plugin = cloud_skill("work");
            let mut harness = MergeHarness::new(
                provider(vec![executor.clone()]),
                provider(vec![cloud.clone(), plugin.clone()]),
                TestConfig {
                    catalog_layout: Some(layout),
                    omit_descriptions: true,
                    catalog_deltas_enabled: discovery_v2,
                    ..default_config()
                },
            )
            .await?;
            if !discovery_v2 {
                harness.snapshots = None;
            }
            harness.turn_store.insert(selected_plugins(&[None], &[]));
            harness.step_store.insert(host_skills_read()?);
            let tools = harness.tools(&harness.step_store).await;
            let control = harness.render().await?;
            assert!(
                control.contains("skill://Plugin_123") && control.contains("skill://workspace"),
                "{control}"
            );
            // Core sets this marker only after skills.read survives tool filtering.
            harness
                .step_store
                .insert(codex_skills_extension::PathlessHostSkills);
            let body = harness.render().await?;
            let mut rows = body
                .lines()
                .filter(|line| line.starts_with("- "))
                .collect::<Vec<_>>();
            rows.sort_unstable();
            let plugin_row = match layout {
                Legacy => "- deploy:work",
                DescriptionsAndNames => "- deploy (plugin, 1 skill) | work",
                Descriptions => "- deploy (plugin, 1 skill)",
            };
            assert_eq!(rows, ["- code-review", plugin_row, "- lint"], "{body}");
            if layout.is_grouped() {
                // Only the two standalone package locators should change.
                let expected = control
                    .replace(" [cloud skill://Plugin_123/review]", "")
                    .replace(" [executor skill://workspace/lint]", "");
                assert_eq!(body, expected);
            }
            assert!(
                !body.contains("skill://") && !body.contains("### Skill roots"),
                "{body}"
            );
            for entry in [&cloud, &executor, &plugin] {
                let result = call_tool(&tools, "read", json!({"package":entry.name})).await?;
                assert_eq!(result["resource"], entry.main_prompt.as_str());
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn pathless_catalogs_keep_packages_for_names_that_resolve_to_another_skill() -> TestResult {
    let mut cloud = cloud_skill("review")
        .with_remote_plugin_id(/*remote_plugin_id*/ None)
        .with_alias_root("skill://Plugin_123");
    let mut executor = installed_skill("workspace", "lint")?
        .with_remote_plugin_id(/*remote_plugin_id*/ None)
        .with_plugin_id(/*plugin_id*/ None);
    cloud.name = executor.id.0.clone();
    executor.name = "c0/review".into();
    for layout in [Legacy, DescriptionsAndNames, Descriptions] {
        let harness = MergeHarness::new(
            provider(vec![executor.clone()]),
            provider(vec![cloud.clone()]),
            TestConfig {
                catalog_layout: Some(layout),
                omit_descriptions: true,
                ..default_config()
            },
        )
        .await?;
        let tools = harness.tools(&harness.step_store).await;
        harness
            .step_store
            .insert(codex_skills_extension::PathlessHostSkills);
        let body = harness.render().await?;
        for (entry, other) in [(&cloud, &executor), (&executor, &cloud)] {
            let kind = &entry.authority.kind;
            let package = &entry.id.0;
            let row = if layout.is_grouped() {
                format!("- {} [{kind} {package}]", entry.name)
            } else {
                format!("- {}: ({kind} package: {package})", entry.name)
            };
            assert!(body.lines().any(|line| line == row), "{body}");
            let by_name = call_tool(&tools, "read", json!({"package": entry.name})).await?;
            assert_eq!(by_name["resource"], other.main_prompt.as_str());
            let by_id = call_tool(&tools, "read", json!({"package": package})).await?;
            assert_eq!(by_id["resource"], entry.main_prompt.as_str());
        }
    }
    Ok(())
}

#[tokio::test]
async fn pathless_collisions_use_existing_discovery_and_source_selection() -> TestResult {
    let mut cloud = cloud_skill("first").with_remote_plugin_id(/*remote_plugin_id*/ None);
    let mut executor = installed_skill("workspace", "second")?
        .with_remote_plugin_id(/*remote_plugin_id*/ None)
        .with_plugin_id(/*plugin_id*/ None);
    cloud.name = "search".into();
    executor.name = cloud.name.clone();
    for layout in [Legacy, DescriptionsAndNames, Descriptions] {
        let harness = MergeHarness::new(
            provider(vec![executor.clone()]),
            provider(vec![cloud.clone()]),
            TestConfig {
                catalog_layout: Some(layout),
                omit_descriptions: true,
                ..default_config()
            },
        )
        .await?;
        harness.step_store.insert(host_skills_read()?);
        let tools = harness.tools(&harness.step_store).await;
        harness
            .step_store
            .insert(codex_skills_extension::PathlessHostSkills);
        let body = harness.render().await?;
        let mut rows = body
            .lines()
            .filter(|line| line.starts_with("- search"))
            .collect::<Vec<_>>();
        rows.sort_unstable();
        let expected = if layout == Legacy {
            ["- search", "- search"]
        } else {
            ["- search [cloud]", "- search [executor]"]
        };
        assert_eq!(rows, expected, "{body}");
        assert!(!body.contains("skill://"), "{body}");
        let Err(FunctionCallError::RespondToModel(message)) =
            call_tool(&tools, "read", json!({"package":"search"})).await
        else {
            panic!("ambiguous names must not silently select an installation");
        };
        for (entry, kind, source) in [
            (&cloud, "cloud", json!({"kind": "cloud"})),
            (
                &executor,
                "executor",
                json!({"kind": "executor", "environment_id":"env-1"}),
            ),
        ] {
            assert!(message.contains(&entry.id.0), "{message}");
            let list = call_tool(&tools, "list", json!({"authority":{"kind":kind}})).await?;
            let package = &list["skills"][0]["package"];
            let output = call_tool(&tools, "read", json!({"package":package})).await?;
            assert_eq!(output["resource"], entry.main_prompt.as_str());
            assert_eq!(
                call_tool(&tools, "read", json!({"package":"search", "source":source})).await?,
                output
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn pathless_cloud_labels_must_be_readable_with_the_active_tool() -> TestResult {
    for discovery_v2 in [false, true] {
        let mut cloud = cloud_skill("work");
        cloud.name = "app-0123456789abcdef0123456789abcdef:work".into();
        let mut harness = MergeHarness::new(
            provider(vec![]),
            provider(vec![cloud.clone()]),
            default_config(),
        )
        .await?;
        if !discovery_v2 {
            harness.snapshots = None;
        }
        let mut selection = selected_plugins(&[None], &[]);
        selection
            .hosted_plugin_display_names
            .insert("Plugin_123".into(), "Team Tools".into());
        harness.turn_store.insert(selection);
        harness.step_store.insert(host_skills_read()?);
        let tools = harness.tools(&harness.step_store).await;
        harness
            .step_store
            .insert(codex_skills_extension::PathlessHostSkills);
        let body = harness.render().await?;
        let name = if discovery_v2 {
            "team-tools:work"
        } else {
            &cloud.name
        };
        assert!(
            body.contains(&format!("- {name}: Cloud work description")),
            "{body}"
        );
        assert!(!body.contains("skill://"), "{body}");
        let result = call_tool(&tools, "read", json!({"package": name})).await?;
        assert_eq!(result["resource"], cloud.main_prompt.as_str());
    }
    Ok(())
}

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
            // Without host reads, the friendly cloud label is display-only.
            for package in [disabled_package.as_str(), "c0/disabled", "team-tools:work"] {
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
    let mut manual = cloud_skill("manual");
    manual.name = "dev-0123456789abcdef0123456789abcdef:manual".into();
    let mut hidden = installed_skill("local", "manual")?
        .with_remote_plugin_id(/*remote_plugin_id*/ None)
        .with_plugin_id(/*plugin_id*/ None)
        .hidden_from_prompt();
    hidden.name = "dev-tools:manual".into();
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
        provider(vec![hidden.clone()]),
        provider(vec![
            generated.clone(),
            authored.clone(),
            manual.clone(),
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
    let tools = harness.tools(&harness.step_store).await;
    let result = call_tool(&tools, "read", json!({"package": hidden.name})).await?;
    assert_eq!(result["resource"], hidden.main_prompt.as_str());
    assert!(!rendered.contains(&hidden.name), "{rendered}");
    assert!(rendered.contains(&format!("- {}: Cloud manual description", manual.name)));
    let result = call_tool(&tools, "read", json!({"package": manual.name})).await?;
    assert_eq!(result["resource"], manual.main_prompt.as_str());
    assert!(rendered.contains(&format!("- {}: Cloud work description", generated.name)));
    assert!(rendered.contains("- dev-tools:work: Cloud authored description"));
    assert!(rendered.contains(&format!(
        "- {}: Cloud long description",
        long_generated.name
    )));
    assert!(rendered.contains(&missing_title.name));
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
async fn hidden_skills_can_be_read_by_name_without_being_listed() -> TestResult {
    let cloud = cloud_skill("hidden").hidden_from_prompt();
    let executor = installed_skill("local", "manual")?
        .with_remote_plugin_id(/*remote_plugin_id*/ None)
        .with_plugin_id(/*plugin_id*/ None)
        .hidden_from_prompt();
    for discovery_v2 in [false, true] {
        let mut harness = MergeHarness::new(
            provider(vec![executor.clone()]),
            provider(vec![cloud.clone()]),
            default_config(),
        )
        .await?;
        if !discovery_v2 {
            harness.snapshots = None;
        }
        harness.turn_store.insert(selected_plugins(&[None], &[]));
        let tools = harness.tools(&harness.step_store).await;
        for (kind, skill) in [("cloud", &cloud), ("executor", &executor)] {
            let listed = call_tool(&tools, "list", json!({"authority":{"kind":kind}})).await?;
            assert_eq!(listed["skills"], json!([]));
            let args = json!({"package":skill.name});
            let read = call_tool(&tools, "read", args.clone()).await?;
            assert_eq!(read["resource"], skill.main_prompt.as_str());
            if discovery_v2 {
                assert_eq!(
                    call_tool(&tools, "installations", args).await,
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
async fn ambiguous_skill_names_require_a_package_locator() -> TestResult {
    let prefix = format!("x:{}", "🦀".repeat(63));
    let mut first = cloud_skill("work");
    first.name = format!("{prefix}🦀");
    let mut second = cloud_skill("another");
    second.name = first.name.clone();
    let mut shorter = cloud_skill("shorter");
    shorter.name = prefix.clone();
    let disabled = cloud_skill("disabled").disabled();
    let harness = MergeHarness::new(
        provider(vec![]),
        provider(vec![first.clone(), second, shorter, disabled]),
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
        assert_eq!(
            call_tool(&tools, tool, json!({"package": "deploy:disabled"})).await,
            Err(FunctionCallError::RespondToModel(
                "skill package is not available".to_string()
            )),
        );
        call_tool(&tools, tool, json!({"package": first.id.0})).await?;
    }
    Ok(())
}

#[tokio::test]
async fn relative_reads_follow_the_selected_installation_without_rendering() -> TestResult {
    let cloud = cloud_skill("work").with_alias_root("skill://Plugin_123");
    let installed = installed_skill("local", "work")?;
    let harness = MergeHarness::new(
        provider(vec![installed.clone()]),
        provider(vec![cloud.clone()]),
        default_config(),
    )
    .await?;
    harness
        .turn_store
        .insert(selected_plugins(&[None, Some("env-1:local")], &[]));
    harness.step_store.insert(host_skills_read()?);
    let tools = harness.tools(&harness.step_store).await;
    let read = |args| call_tool(&tools, "read", args);
    for (package, source, entry) in [
        ("deploy:work", Value::Null, &cloud),
        ("c0/work", Value::Null, &cloud),
        (
            "deploy:work",
            json!({"kind":"executor","environment_id":"env-1"}),
            &installed,
        ),
        (installed.id.0.as_str(), Value::Null, &installed),
    ] {
        let expected = format!("{}/references/guide.md", entry.id.0);
        for resource in ["references/guide.md", expected.as_str()] {
            let output =
                read(json!({"package": package, "source": source, "resource": resource})).await?;
            assert_eq!(output["resource"], expected);
            assert_eq!(output["installations"].as_array().unwrap().len(), 2);
            assert!(output.get("skill_root").is_none());
        }
    }
    let full_id = format!("{}/references/faq#cli.md", installed.id.0);
    let output = read(json!({"package": installed.id.0, "resource": full_id})).await?;
    assert_eq!(output["resource"], full_id);
    for resource in [
        "skill://other/work/example.md",
        "../example",
        "skill://Plugin_123/work/../example",
    ] {
        assert!(matches!(
            read(json!({"package": "deploy:work", "resource": resource})).await,
            Err(FunctionCallError::RespondToModel(_))
        ));
    }
    Ok(())
}

#[tokio::test]
async fn unrelated_same_name_packages_offer_their_existing_locators() -> TestResult {
    let cloud = cloud_skill("work");
    let local =
        installed_skill("local", "work")?.with_remote_plugin_id(/*remote_plugin_id*/ None);
    let directory = tempfile::tempdir()?;
    let path = dunce::canonicalize(directory.path())?.join("SKILL.md");
    std::fs::write(&path, "Host work")?;
    let mut host = SkillLoadOutcome::default();
    host.skills.push(SkillMetadata {
        name: cloud.name.clone(),
        description: "Host work".into(),
        short_description: None,
        interface: None,
        dependencies: None,
        policy: None,
        path_to_skills_md: PathUri::from_host_native_path(path)?,
        scope: SkillScope::User,
        plugin_id: None,
        remote_plugin_id: None,
    });
    let mut selection = selected_plugins(&[None], &[]);
    selection.plugins.push(SelectedPluginIdentity {
        selected_root_id: Some("env-1:local".to_string()),
        plugin_id: PluginIdentity::Local {
            plugin_id: "local".to_string(),
        },
    });
    let harness = MergeHarness::new(
        provider(vec![local.clone()]),
        provider(vec![cloud.clone()]),
        default_config(),
    )
    .await?;
    harness.turn_store.insert(selection);
    harness
        .step_store
        .insert(HostSkillsSnapshot::new(Arc::new(host)));
    harness.step_store.insert(host_skills_read()?);
    let tools = harness.tools(&harness.step_store).await;
    let read = |package: &str| call_tool(&tools, "read", json!({"package": package}));
    let Err(FunctionCallError::RespondToModel(message)) = read("deploy:work").await else {
        panic!("expected an ambiguous name");
    };
    let host = message
        .split_whitespace()
        .find(|name| name.starts_with("deploy:work@"))
        .ok_or("missing host choice")?;
    assert_eq!(read(host).await?["contents"], "Host work");
    for (entry, source) in [
        (cloud, json!({"kind": "cloud"})),
        (
            local,
            json!({"kind": "executor", "environment_id": "env-1"}),
        ),
    ] {
        assert!(message.contains(&entry.id.0), "{message}");
        let output = read(&entry.id.0).await?;
        assert_eq!(output["resource"], entry.main_prompt.as_str());
        assert_eq!(
            call_tool(
                &tools,
                "read",
                json!({"package": "deploy:work", "source": source})
            )
            .await?,
            output
        );
    }
    Ok(())
}

#[tokio::test]
async fn list_filters_visible_plugin_skills_before_pagination() -> TestResult {
    let mut standalone =
        cloud_skill("standalone").with_remote_plugin_id(/*remote_plugin_id*/ None);
    standalone.name = "notion:standalone".into();
    let mut unrelated = cloud_skill("unrelated").with_remote_plugin_id(Some("Plugin_other".into()));
    unrelated.name = "other:unrelated".into();
    let mut hidden = cloud_skill("hidden")
        .with_remote_plugin_id(Some("Plugin_other".into()))
        .hidden_from_prompt();
    hidden.name = "notion:hidden".into();
    let mut disabled = cloud_skill("disabled").disabled();
    disabled.name = "notion:disabled".into();
    let mut denied = cloud_skill("denied").with_remote_plugin_id(Some("Plugin_denied".into()));
    denied.name = "notion:denied".into();
    let mut entries = vec![standalone, unrelated, hidden, disabled, denied];
    entries.extend((0..21).map(|i| {
        let mut skill = cloud_skill(&format!("work-{i:02}"));
        skill.name = format!("app-0123456789abcdef0123456789abcdef:work-{i:02}");
        skill
    }));

    let mut executor =
        installed_skill("local", "executor")?.with_remote_plugin_id(/*remote_plugin_id*/ None);
    executor.name = "notion:executor".into();
    let harness = MergeHarness::new(
        provider(vec![executor]),
        provider(entries),
        default_config(),
    )
    .await?;
    let mut selection = selected_plugins(&[None], &["Plugin_denied"]);
    selection.plugins.extend(
        ["Plugin_other", "Plugin_denied"].map(|id| SelectedPluginIdentity {
            selected_root_id: None,
            plugin_id: PluginIdentity::Remote {
                remote_plugin_id: id.into(),
            },
        }),
    );
    selection.plugins.push(SelectedPluginIdentity {
        selected_root_id: Some("env-1:local".into()),
        plugin_id: PluginIdentity::Local {
            plugin_id: "local".into(),
        },
    });
    selection
        .hosted_plugin_display_names
        .insert("Plugin_123".into(), "Notion".into());
    harness.turn_store.insert(selection);
    let tools = harness.tools(&harness.step_store).await;

    let unfiltered = call_tool(&tools, "list", json!({"authority": {"kind": "cloud"}})).await?;
    let unfiltered_skills = unfiltered["skills"].as_array().unwrap();
    assert_eq!(unfiltered_skills.len(), 20);
    assert_eq!(unfiltered_skills[0]["name"], "notion:standalone");
    assert_eq!(unfiltered_skills[1]["name"], "other:unrelated");

    let mut args = json!({"authority": {"kind": "cloud"}, "plugin": "notion"});
    let first = call_tool(&tools, "list", args.clone()).await?;
    args["cursor"] = first["next_cursor"].clone();
    assert!(args["cursor"].is_string());
    let second = call_tool(&tools, "list", args).await?;
    assert_eq!(first["skills"].as_array().unwrap().len(), 20);
    assert_eq!(second["next_cursor"], Value::Null);
    let names = first["skills"]
        .as_array()
        .unwrap()
        .iter()
        .chain(second["skills"].as_array().unwrap())
        .map(|skill| skill["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        names,
        (0..21)
            .map(|i| format!("app-0123456789abcdef0123456789abcdef:work-{i:02}"))
            .collect::<Vec<_>>()
    );
    assert!(
        call_tool(
            &tools,
            "list",
            json!({"authority": {"kind": "cloud"}, "cursor": first["next_cursor"]}),
        )
        .await
        .is_err()
    );
    let executor = call_tool(
        &tools,
        "list",
        json!({"authority": {"kind": "executor"}, "plugin": "notion"}),
    )
    .await?;
    assert_eq!(executor["skills"].as_array().unwrap().len(), 1);
    assert_eq!(executor["skills"][0]["name"], "notion:executor");
    Ok(())
}

#[tokio::test]
async fn list_handles_ambiguous_and_unknown_plugin_names() -> TestResult {
    let mut first = cloud_skill("first");
    first.name = "app-0123456789abcdef0123456789abcdef:first".into();
    let mut second = cloud_skill("second").with_remote_plugin_id(Some("Plugin_456".into()));
    second.name = "dev-fedcba9876543210fedcba9876543210:second".into();
    let mut third = cloud_skill("a-alias").with_remote_plugin_id(Some("Plugin_789".into()));
    third.name = "other:third".into();
    // Cloud sorts by package ID. Put the alias and a sibling before the prefix match.
    let mut sibling = cloud_skill("b-sibling");
    sibling.name = "other:sibling".into();
    let harness = MergeHarness::new(
        provider(vec![]),
        provider(vec![third, sibling, first, second]),
        default_config(),
    )
    .await?;
    let mut selection = selected_plugins(&[None], &[]);
    selection.plugins.extend(
        ["Plugin_456", "Plugin_789"].map(|id| SelectedPluginIdentity {
            selected_root_id: None,
            plugin_id: PluginIdentity::Remote {
                remote_plugin_id: id.into(),
            },
        }),
    );
    selection.hosted_plugin_display_names = HashMap::from([
        ("Plugin_123".into(), "Team Tools".into()),
        ("Plugin_456".into(), "Team-Tools".into()),
        (
            "Plugin_789".into(),
            "app-0123456789abcdef0123456789abcdef".into(),
        ),
    ]);
    harness.turn_store.insert(selection);
    let tools = harness.tools(&harness.step_store).await;

    assert_eq!(
        call_tool(
            &tools,
            "list",
            json!({"authority": {"kind": "cloud"}, "plugin": "team-tools"}),
        )
        .await,
        Err(FunctionCallError::RespondToModel(
            "skills.list plugin name is ambiguous".to_string()
        ))
    );
    // An exact prefix takes precedence over another plugin's display-name alias.
    let unique = call_tool(
        &tools,
        "list",
        json!({"authority": {"kind": "cloud"}, "plugin": "app-0123456789abcdef0123456789abcdef"}),
    )
    .await?;
    assert_eq!(
        unique["skills"]
            .as_array()
            .unwrap()
            .iter()
            .map(|skill| skill["name"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec![
            "other:sibling",
            "app-0123456789abcdef0123456789abcdef:first"
        ]
    );
    assert_eq!(
        call_tool(
            &tools,
            "list",
            json!({"authority": {"kind": "cloud"}, "plugin": "unknown"}),
        )
        .await?,
        json!({"skills": [], "warnings": [], "next_cursor": null})
    );
    Ok(())
}
