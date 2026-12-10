//! Exercise the rendered host names and tool dispatch against the same step snapshot.

use super::*;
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
async fn only_visible_host_names_read_their_own_instructions() -> TestResult {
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
            policy: (folder == "hidden").then_some(SkillPolicy {
                allow_implicit_invocation: Some(false),
                ..Default::default()
            }),
            path_to_skills_md: path,
            scope: if folder == "repo" {
                SkillScope::Repo
            } else {
                SkillScope::User
            },
            plugin_id: None,
            remote_plugin_id: None,
        });
    }
    let root = base.join("ordinary");
    std::fs::create_dir_all(root.join("references"))?;
    std::fs::write(root.join("references/guide.md"), "Example guide")?;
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
        let body = harness.render().await?;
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
        if matches!(session, V1Cloud | V1Executor) {
            let specs = |tools: &[Arc<dyn ToolExecutor>]| {
                tools.iter().map(|tool| tool.spec()).collect::<Vec<_>>()
            };
            assert_eq!(specs(&tools), specs(&original));
            assert!(read(host).await.is_err());
            continue;
        }
        assert_eq!(
            tools.iter().any(|tool| tool.tool_name().name == "list"),
            session == V2
        );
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
            assert_eq!(
                rows.into_iter()
                    .filter(|row| !row.starts_with("host:"))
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
            json!({"package": "hidden"}),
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
