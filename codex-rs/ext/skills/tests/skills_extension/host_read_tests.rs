//! Exercise the rendered host names and tool dispatch against the same step snapshot.

use super::*;
use codex_skills::SETTINGS_SKILL_NAME;
use codex_skills::SkillPolicy;
use pretty_assertions::assert_eq;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Session {
    HostOnly,
    V1Cloud,
    V1Executor,
    V2,
}

#[tokio::test]
async fn enabled_host_skills_are_readable_by_name_even_when_hidden() -> TestResult {
    use Session::*;

    let directory = tempfile::tempdir()?;
    let base = dunce::canonicalize(directory.path())?;
    let mut outcome = SkillLoadOutcome::default();
    for (folder, name) in [
        ("one", "demo:plan"),
        ("two", "demo:plan"),
        ("ordinary", "write"),
        ("alias", "r0/notes"),
        ("uri", "skill://notes"),
        ("hidden", "hidden"),
        ("disabled", "disabled"),
        ("repo", "repo"),
        ("system-settings", SETTINGS_SKILL_NAME),
        ("user-settings", SETTINGS_SKILL_NAME),
    ] {
        let root = base.join(folder);
        std::fs::create_dir_all(&root)?;
        let path = root.join("SKILL.md");
        std::fs::write(&path, folder)?;
        let path = PathUri::from_host_native_path(&path)?;
        if folder == "disabled" {
            outcome.disabled_paths.insert(path.clone());
        }
        outcome.skills.push(SkillMetadata {
            name: name.to_string(),
            description: format!("Instructions for {folder}."),
            short_description: None,
            interface: None,
            dependencies: None,
            policy: matches!(folder, "hidden" | "system-settings").then_some(SkillPolicy {
                allow_implicit_invocation: Some(false),
                ..Default::default()
            }),
            path_to_skills_md: path,
            scope: match folder {
                "repo" => SkillScope::Repo,
                "system-settings" => SkillScope::System,
                _ => SkillScope::User,
            },
            plugin_id: None,
            remote_plugin_id: None,
        });
    }
    let root = base.join("ordinary");
    std::fs::create_dir_all(root.join("references"))?;
    std::fs::write(root.join("references/guide.md"), "Example guide")?;
    std::fs::write(base.join("hidden/guide.md"), "Hidden guide")?;
    std::fs::write(root.join("oversize"), vec![b'x'; 1024 * 1024 + 1])?;
    std::fs::write(root.join("binary"), [0xff])?;
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(base.join("hidden"), root.join("linked"))?;
        std::os::unix::fs::symlink(base.join("hidden/SKILL.md"), root.join("file-link"))?;
    }
    let large = "🦀".repeat(3000);
    for name in ["first", "second"] {
        std::fs::write(root.join(name), &large)?;
    }
    let snapshot = HostSkillsSnapshot::new(Arc::new(outcome));
    let mut previous = None;
    let mut list_spec = None;
    for (session, pathless) in [
        (HostOnly, false),
        (HostOnly, true),
        (V1Cloud, true),
        (V1Executor, true),
        (V2, false),
        (V2, true),
    ] {
        let config = TestConfig {
            omit_descriptions: true,
            cloud_skill_enabled: session == V1Cloud,
            catalog_deltas_enabled: session == V2,
            ..default_config()
        };
        let mut harness = MergeHarness::new(provider(vec![]), provider(vec![]), config).await?;
        if session != V1Executor {
            harness.roots.clear();
        }
        if session != V2 {
            harness.snapshots = None;
        }
        let off = ExtensionData::new("off");
        off.insert(snapshot.clone());
        let original = harness.tools(&off).await;
        let step = &harness.step_store;
        step.insert(snapshot.clone());
        step.insert(host_skills_read()?);
        if pathless {
            step.insert(codex_skills_extension::PathlessHostSkills);
        }
        // Only the system copy needs the step-specific visibility override.
        if session == HostOnly {
            step.insert(codex_skills_extension::ShowSettingsSkill);
        }
        let body = harness.render().await?;
        assert!(!body.contains("- hidden"), "{body}");
        if pathless && matches!(session, HostOnly | V2) {
            assert!(body.contains("skills.read"), "{body}");
            assert!(!body.contains("### Skill roots"), "{body}");
            assert!(!body.contains("(file:"), "{body}");
            assert!(!body.contains(base.to_string_lossy().as_ref()), "{body}");
        } else {
            assert!(body.contains("SKILL.md"), "{body}");
        }
        let tools = harness.tools(step).await;
        let read = |args| call_tool(&tools, "read", args);
        assert_eq!(original.is_empty(), session == HostOnly);
        let host = json!({"package":"write"});
        assert!(call_tool(&original, "read", host.clone()).await.is_err());
        let list_host = json!({"authority":{"kind":"host"}});
        for tool in tools
            .iter()
            .chain(&original)
            .filter(|tool| tool.tool_name().name == "list")
        {
            assert_eq!(&tool.spec(), list_spec.get_or_insert_with(|| tool.spec()));
        }
        let unavailable = |result| {
            assert!(
                matches!(result, Err(FunctionCallError::RespondToModel(message)) if message == "skill authority is not available")
            );
        };
        if session != HostOnly {
            unavailable(call_tool(&original, "list", list_host.clone()).await);
        }
        if matches!(session, V1Cloud | V1Executor) {
            let specs = |tools: &[Arc<dyn ToolExecutor>]| {
                tools.iter().map(|tool| tool.spec()).collect::<Vec<_>>()
            };
            assert_eq!(specs(&tools), specs(&original));
            assert!(read(host).await.is_err());
            unavailable(call_tool(&tools, "list", list_host).await);
            assert_eq!(
                call_tool(&tools, "list", json!({})).await?["skills"],
                json!([])
            );
            continue;
        }
        if session == HostOnly {
            for kind in ["cloud", "executor"] {
                unavailable(call_tool(&tools, "list", json!({"authority":{"kind":kind}})).await);
            }
        }
        let listed = call_tool(&tools, "list", list_host).await?;
        let entries = listed["skills"].as_array().unwrap();
        assert!(entries.iter().all(|skill| skill["name"] != "hidden"));
        assert_eq!(
            read(json!({"package":"hidden"})).await?["contents"],
            "hidden"
        );
        assert_eq!(
            read(json!({"package":"hidden", "resource":"guide.md"})).await?["contents"],
            "Hidden guide"
        );
        let settings = entries
            .iter()
            .filter(|skill| skill["name"] == SETTINGS_SKILL_NAME)
            .map(|skill| skill["package"].as_str().unwrap())
            .collect::<Vec<_>>();
        if session == HostOnly {
            assert_eq!(call_tool(&tools, "list", json!({})).await?, listed);
            assert_eq!(settings.len(), 2);
            assert_ne!(settings[0], settings[1]);
        } else {
            assert_eq!(settings, [SETTINGS_SKILL_NAME]);
            assert_eq!(
                read(json!({"package":SETTINGS_SKILL_NAME})).await?["contents"],
                "user-settings"
            );
        }
        assert_eq!(entries.len(), 6 + settings.len());
        assert!(!listed.to_string().contains(base.to_string_lossy().as_ref()));
        for skill in entries {
            let result = read(json!({"package":skill["package"]})).await;
            if skill["name"] == "repo" {
                // Listing a repo skill cannot grant its missing discovery filesystem.
                assert!(matches!(result, Err(FunctionCallError::RespondToModel(_))));
            } else {
                assert_eq!(result?["resource"], "SKILL.md");
            }
        }
        let Err(FunctionCallError::RespondToModel(message)) =
            read(json!({"package": "demo:plan"})).await
        else {
            panic!("duplicate names must report alternatives");
        };
        assert!(
            !message.contains(base.to_string_lossy().as_ref()),
            "{message}"
        );
        let spec = tools
            .iter()
            .find(|tool| tool.tool_name().name == "read")
            .unwrap()
            .spec();
        let contract = (spec, message.clone());
        if let Some(previous) = previous.replace(contract.clone()) {
            assert_eq!(contract, previous);
        }
        let names = message
            .split_whitespace()
            .filter(|word| word.starts_with("demo:plan@"))
            .collect::<Vec<_>>();
        assert_eq!(names.len(), 2);
        assert_ne!(names[0], names[1]);
        if pathless {
            let rows = body
                .lines()
                .filter_map(|line| line.strip_prefix("- "))
                .collect::<Vec<_>>();
            for (prefix, folder) in [("host:r0/notes@", "alias"), ("host:skill://notes@", "uri")] {
                let handle = rows
                    .iter()
                    .find(|row| row.starts_with(prefix))
                    .expect("read handle");
                assert_eq!(read(json!({"package": handle})).await?["contents"], folder);
            }
            for package in &settings {
                assert!(rows.contains(package), "{body}");
            }
            assert_eq!(
                rows.into_iter()
                    .filter(|row| !row.starts_with("host:") && !settings.contains(row))
                    .collect::<Vec<_>>(),
                vec!["repo", names[0], names[1], "write"]
            );
        }
        for (name, folder) in [(names[0], "one"), (names[1], "two"), ("write", "ordinary")] {
            let output = read(json!({"package": name})).await?;
            let expected = json!({
                "contents": folder,
                "resource": "SKILL.md",
                "skill_root": base.join(folder),
                "next_cursor": null,
            });
            assert_eq!(output, expected);
        }
        let bundled = |resource: &str| read(json!({"package":"write", "resource":resource}));
        let guide = bundled("references/guide.md").await?;
        assert_eq!(guide["contents"], "Example guide");
        let first = bundled("first").await?;
        let cursor = first["next_cursor"]
            .as_str()
            .ok_or("expected a second page")?;
        let resume =
            |resource: &str| read(json!({"package":"write","resource":resource,"cursor":cursor}));
        let next = resume("first").await?;
        let chunk = first["contents"].as_str().unwrap();
        let rest = next["contents"].as_str().unwrap();
        assert_eq!(format!("{chunk}{rest}"), large);
        assert!(resume("second").await.is_err());
        for resource in [
            "../hidden/SKILL.md",
            "/etc/passwd",
            r"..\hidden\SKILL.md",
            "C:/absolute",
            "skill://other/secret",
            "file-link",
            "linked/SKILL.md",
            "oversize",
            "binary",
            "a//b",
            "%2e%2e/hidden",
        ] {
            assert!(
                matches!(
                    bundled(resource).await,
                    Err(FunctionCallError::RespondToModel(_))
                ),
                "{resource}"
            );
        }
        for args in [
            json!({"package": "disabled"}),
            json!({"package": "repo"}),
            json!({"package": "r0/ordinary/SKILL.md"}),
            json!({"package": "write", "source": {"kind": "cloud"}}),
            json!({"package": "write", "resource": base.join("one/SKILL.md")}),
            json!({"package": base.join("one/SKILL.md")}),
        ] {
            assert!(matches!(
                read(args).await,
                Err(FunctionCallError::RespondToModel(_))
            ));
        }
    }
    Ok(())
}

#[tokio::test]
async fn host_list_filters_before_paging_and_returns_readable_packages() -> TestResult {
    let directory = tempfile::tempdir()?;
    let base = dunce::canonicalize(directory.path())?;
    let mut outcome = SkillLoadOutcome::default();
    let mut add = |folder: &str, name: &str, plugin: &str| -> TestResult {
        let root = base.join(folder);
        std::fs::create_dir_all(&root)?;
        let path = root.join("SKILL.md");
        std::fs::write(&path, folder)?;
        outcome.skills.push(SkillMetadata {
            name: name.to_owned(),
            description: format!("Instructions for {folder}."),
            short_description: None,
            interface: None,
            dependencies: None,
            policy: None,
            path_to_skills_md: PathUri::from_host_native_path(&path)?,
            scope: SkillScope::User,
            plugin_id: Some(format!("{plugin}@test")),
            remote_plugin_id: None,
        });
        Ok(())
    };
    add("other", "other:deploy", "other")?;
    for i in 0..21 {
        add(
            &format!("item-{i:02}"),
            &format!("deploy:item-{i:02}"),
            "deploy",
        )?;
    }
    // Qualify collisions across authorities before the plugin filter is applied.
    let harness = MergeHarness::new(
        provider(vec![]),
        provider(vec![cloud_skill("item-20")]),
        default_config(),
    )
    .await?;
    harness.turn_store.insert(selected_plugins(&[None], &[]));
    harness
        .step_store
        .insert(HostSkillsSnapshot::new(Arc::new(outcome)));
    harness.step_store.insert(host_skills_read()?);
    let tools = harness.tools(&harness.step_store).await;
    let cloud = call_tool(&tools, "list", json!({"authority":{"kind":"cloud"}})).await?;
    assert_eq!(cloud["skills"][0]["name"], "deploy:item-20");
    // These plugins share a name but have distinct identities.
    assert!(matches!(
        call_tool(&tools, "list", json!({"plugin":"deploy"})).await,
        Err(FunctionCallError::RespondToModel(message)) if message.contains("ambiguous")
    ));
    let page = call_tool(&tools, "list", json!({})).await?;
    assert_eq!(page["skills"][0], cloud["skills"][0]);
    let tail = call_tool(&tools, "list", json!({"cursor":page["next_cursor"]})).await?;
    assert_eq!(tail["next_cursor"], Value::Null);
    assert_eq!(tail["skills"].as_array().unwrap().len(), 3);
    assert!(
        call_tool(
            &tools,
            "list",
            json!({"authority":{"kind":"host"}, "cursor":page["next_cursor"]})
        )
        .await
        .is_err()
    );
    let mut args = json!({"authority":{"kind":"host"}, "plugin":"deploy"});
    let first = call_tool(&tools, "list", args.clone()).await?;
    let packages = first["skills"]
        .as_array()
        .unwrap()
        .iter()
        .map(|skill| skill["package"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        packages,
        (0..20)
            .map(|i| format!("deploy:item-{i:02}"))
            .collect::<Vec<_>>()
    );
    args["cursor"] = first["next_cursor"].clone();
    assert!(args["cursor"].is_string());
    let second = call_tool(&tools, "list", args.clone()).await?;
    let package = second["skills"][0]["package"].as_str().unwrap();
    assert!(package.starts_with("deploy:item-20@"), "{second}");
    assert_eq!(
        second,
        json!({
            "skills":[{"authority":{"kind":"host"}, "package":package, "name":"deploy:item-20",
                "description":"Instructions for item-20.", "main_resource":"SKILL.md"}],
            "warnings":[], "next_cursor":null,
        })
    );
    assert!(
        tail["skills"]
            .as_array()
            .unwrap()
            .contains(&second["skills"][0])
    );
    let read = call_tool(&tools, "read", json!({"package":package})).await?;
    assert_eq!(read["contents"], "item-20");
    args["plugin"] = json!("other");
    assert!(call_tool(&tools, "list", args).await.is_err());
    Ok(())
}
