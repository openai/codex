use super::*;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn detect_preserves_other_items_when_memory_discovery_fails() {
    let (_root, external_agent_home, codex_home) = fixture_paths();
    let instructions = external_agent_home.join(EXTERNAL_AGENT_CONFIG_MD);
    let target = codex_home.join("AGENTS.md");
    fs::create_dir_all(&external_agent_home).expect("create external agent home");
    fs::write(&instructions, "project instructions").expect("write instructions");

    // Make read_dir fail even when the test runner can bypass file permissions.
    let resources =
        memory_import::resources_root(&codex_home.join(MemoryVersion::V2.directory_name()));
    fs::create_dir_all(resources.parent().expect("extension directory")).expect("create extension");
    fs::write(resources, "not a directory").expect("block memory discovery");

    let items = service_for_paths(external_agent_home, codex_home)
        .detect(ExternalAgentConfigDetectOptions {
            include_home: true,
            include_memory: true,
            cwds: None,
        })
        .await
        .expect("detect other items");

    assert_eq!(
        items,
        vec![ExternalAgentConfigMigrationItem {
            item_type: ExternalAgentConfigMigrationItemType::AgentsMd,
            description: format!("Migrate {} to {}", instructions.display(), target.display()),
            cwd: None,
            details: None,
        }]
    );
}

#[tokio::test]
async fn detect_does_not_offer_memory_for_an_unsupported_source() {
    let root = TempDir::new().expect("create tempdir");
    let external_agent_home = root.path().join(".cursor");
    let codex_home = root.path().join(".codex");
    let project_root = external_agent_home.join("projects/project-a");
    let project_memory = project_root.join("memory");
    let project_cwd = root.path().join("project-a-cwd");
    fs::create_dir_all(&project_memory).expect("create project memory");
    fs::create_dir_all(&project_cwd).expect("create project cwd");
    fs::write(project_memory.join("MEMORY.md"), "project memory").expect("write project memory");
    fs::write(
        project_root.join("session.jsonl"),
        serde_json::json!({
            "type": "user",
            "cwd": project_cwd,
            "timestamp": "2026-07-13T00:00:00Z",
            "message": { "content": "remember this" },
        })
        .to_string(),
    )
    .expect("write project session");
    let mut service = service_for_paths(external_agent_home, codex_home);
    service.source = ExternalAgentSource::Cur;

    let items = service
        .detect(ExternalAgentConfigDetectOptions {
            include_home: true,
            include_memory: true,
            cwds: None,
        })
        .await
        .expect("detect");

    assert_eq!(items, Vec::<ExternalAgentConfigMigrationItem>::new());
}
