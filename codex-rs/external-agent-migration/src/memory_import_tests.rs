use super::*;
use pretty_assertions::assert_eq;
use tempfile::TempDir;

fn write_project_session(project_root: &Path, project_cwd: &Path) {
    fs::create_dir_all(project_cwd).expect("create project cwd");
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
}

#[tokio::test]
async fn rejects_invalid_project_keys_before_opening_a_workspace() {
    let root = TempDir::new().expect("create tempdir");
    for key in ["", ".", "..", "project/subdir", "project/", "/project"] {
        let err = import(
            root.path(),
            root.path(),
            /*state_db*/ None,
            MemoryVersion::V2,
            &[key.to_string()],
        )
        .await
        .expect_err("reject invalid project key");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "key: {key:?}");
    }
}

#[test]
fn copies_only_selected_projects_and_recopies_changed_content() {
    let root = TempDir::new().expect("create tempdir");
    let codex_home = root.path().join(".codex/memories");
    let source_home = root.path().join(".external-agent");
    let project_a_memory = source_home.join("projects/project-a/memory");
    let project_b_memory = source_home.join("projects/project-b/memory");
    fs::create_dir_all(&project_a_memory).expect("create project A memory");
    fs::create_dir_all(&project_b_memory).expect("create project B memory");
    write_project_session(
        project_a_memory.parent().expect("project A root"),
        &root.path().join("project-a-cwd"),
    );
    write_project_session(
        project_b_memory.parent().expect("project B root"),
        &root.path().join("project-b-cwd"),
    );
    let project_a_source = project_a_memory.join("MEMORY.md");
    fs::write(&project_a_source, b"project A memory").expect("write project A memory");
    let project_a_topic = project_a_memory.join("release-process.md");
    fs::write(&project_a_topic, b"project A release process").expect("write project A topic");
    fs::write(project_b_memory.join("MEMORY.md"), b"project B memory")
        .expect("write project B memory");

    let all_files = discover_external_memory_files(&source_home).expect("discover memories");
    assert_eq!(
        projects_needing_import(&codex_home, &all_files).expect("detect new memories"),
        BTreeSet::from(["project-a".to_string(), "project-b".to_string()])
    );
    let selected_memory = BTreeSet::from(["project-a"]);

    let outcome =
        copy_resources(&codex_home, &all_files, &selected_memory).expect("copy project A");
    assert_eq!(outcome.synchronized_projects, vec!["project-a"]);
    assert_eq!(outcome.failures, Vec::new());
    assert_eq!(
        fs::read(resources_root(&codex_home).join("project-a/MEMORY.md"))
            .expect("read project A memory"),
        b"project A memory".to_vec()
    );
    assert!(!resources_root(&codex_home).join("project-b").exists());
    assert_eq!(
        projects_needing_import(&codex_home, &all_files).expect("detect exact imported content"),
        BTreeSet::from(["project-b".to_string()])
    );

    fs::remove_file(&project_a_topic).expect("remove project A topic");
    let updated_files = discover_external_memory_files(&source_home).expect("rediscover memories");
    assert_eq!(
        projects_needing_import(&codex_home, &updated_files).expect("detect project file changes"),
        BTreeSet::from(["project-a".to_string(), "project-b".to_string()])
    );
    fs::write(project_a_memory.join("updated.md"), b"updated memory")
        .expect("write updated project A topic");
    let updated_files = discover_external_memory_files(&source_home).expect("rediscover memories");
    copy_resources(&codex_home, &updated_files, &selected_memory)
        .expect("replace project A resources");
    assert!(
        !resources_root(&codex_home)
            .join("project-a/release-process.md")
            .exists()
    );
    assert_eq!(
        fs::read(resources_root(&codex_home).join("project-a/updated.md"))
            .expect("read updated project A topic"),
        b"updated memory".to_vec()
    );

    fs::write(&project_a_source, b"project A changed").expect("change project A memory");
    let changed_files = discover_external_memory_files(&source_home).expect("rediscover memories");
    assert_eq!(
        projects_needing_import(&codex_home, &changed_files).expect("detect changed memory"),
        BTreeSet::from(["project-a".to_string(), "project-b".to_string()])
    );
    let outcome =
        copy_resources(&codex_home, &changed_files, &selected_memory).expect("recopy project A");
    assert_eq!(outcome.synchronized_projects, vec!["project-a"]);
    assert_eq!(outcome.failures, Vec::new());
    assert_eq!(
        fs::read(resources_root(&codex_home).join("project-a/MEMORY.md"))
            .expect("read changed project A memory"),
        b"project A changed".to_vec()
    );
}

#[test]
fn preserves_project_successes_and_reports_each_failed_selection() {
    let root = TempDir::new().expect("create tempdir");
    let codex_home = root.path().join(".codex/memories");
    let source_home = root.path().join(".external-agent");
    let project_a_memory = source_home.join("projects/project-a/memory");
    let project_b_memory = source_home.join("projects/project-b/memory");
    fs::create_dir_all(&project_a_memory).expect("create project A memory");
    fs::create_dir_all(&project_b_memory).expect("create project B memory");
    write_project_session(
        project_a_memory.parent().expect("project A root"),
        &root.path().join("project-a-cwd"),
    );
    write_project_session(
        project_b_memory.parent().expect("project B root"),
        &root.path().join("project-b-cwd"),
    );
    fs::write(project_a_memory.join("MEMORY.md"), b"project A memory")
        .expect("write project A memory");
    let project_b_source = project_b_memory.join("MEMORY.md");
    fs::write(&project_b_source, b"project B memory").expect("write project B memory");

    let memory_files = discover_external_memory_files(&source_home).expect("discover memories");
    fs::remove_file(project_b_source).expect("remove project B source after discovery");
    let selected_memory = BTreeSet::from(["project-a", "project-b"]);
    let outcome = copy_resources(&codex_home, &memory_files, &selected_memory)
        .expect("copy selected memories");

    assert_eq!(outcome.synchronized_projects, vec!["project-a"]);
    assert_eq!(
        outcome
            .failures
            .iter()
            .map(|failure| failure.project_key.as_str())
            .collect::<Vec<_>>(),
        vec!["project-b"]
    );
    assert!(
        outcome.failures[0]
            .message
            .starts_with("failed to synchronize selected memory project-b:")
    );
    assert!(
        resources_root(&codex_home)
            .join("project-a/MEMORY.md")
            .exists()
    );
    assert!(!resources_root(&codex_home).join("project-b").exists());
}

#[test]
fn removes_project_resources_when_the_source_project_disappears() {
    let root = TempDir::new().expect("create tempdir");
    let codex_home = root.path().join(".codex/memories");
    let source_home = root.path().join(".external-agent");
    let project_root = source_home.join("projects/project-a");
    let project_memory = project_root.join("memory");
    fs::create_dir_all(&project_memory).expect("create project memory");
    write_project_session(&project_root, &root.path().join("project-a-cwd"));
    fs::write(project_memory.join("MEMORY.md"), b"project A memory").expect("write project memory");
    let selected_memory = BTreeSet::from(["project-a"]);
    let memory_files = discover_external_memory_files(&source_home).expect("discover memories");
    copy_resources(&codex_home, &memory_files, &selected_memory).expect("copy project");

    fs::remove_dir_all(project_root).expect("remove source project");
    let memory_files = discover_external_memory_files(&source_home).expect("rediscover memories");

    assert_eq!(
        projects_needing_import(&codex_home, &memory_files).expect("detect removed project"),
        BTreeSet::from(["project-a".to_string()])
    );
    assert_eq!(
        copy_resources(&codex_home, &memory_files, &selected_memory)
            .expect("remove imported project"),
        MemoryImportOutcome {
            synchronized_projects: vec!["project-a".to_string()],
            failures: Vec::new(),
        }
    );
    assert!(!resources_root(&codex_home).join("project-a").exists());
}

#[test]
fn uses_scope_file_to_identify_owned_projects() {
    let root = TempDir::new().expect("create tempdir");
    let codex_home = root.path().join(".codex/memories");
    let resources_root = resources_root(&codex_home);
    fs::create_dir_all(resources_root.join("project-a")).expect("create project resources");
    fs::write(resources_root.join("project-a/scope.json"), b"{}").expect("write project scope");
    fs::create_dir(resources_root.join(".project")).expect("create hidden project resources");
    fs::write(resources_root.join(".project/scope.json"), b"{}")
        .expect("write hidden project scope");
    fs::create_dir(resources_root.join("metadata")).expect("create metadata directory");
    fs::create_dir(resources_root.join(".metadata")).expect("create hidden metadata directory");
    fs::write(resources_root.join(".DS_Store"), b"metadata").expect("write metadata file");

    assert_eq!(
        projects_needing_import(&codex_home, &[]).expect("detect removed projects"),
        BTreeSet::from([".project".to_string(), "project-a".to_string()])
    );

    // An unrelated project that cannot be decoded must not block cleanup.
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt;
        let sibling = resources_root.join(OsStr::from_bytes(b"other-\xff"));
        fs::create_dir(&sibling).expect("create unrelated project");
        fs::write(sibling.join("scope.json"), b"{}").expect("write unrelated scope");
    }
    let selected = BTreeSet::from(["project-a", "metadata", ".DS_Store"]);
    let outcome = copy_resources(&codex_home, &[], &selected).expect("clean up owned project");
    assert_eq!(outcome.synchronized_projects, vec!["project-a"]);
    assert!(!resources_root.join("project-a").exists());
    assert!(resources_root.join(".project").is_dir());
    assert!(resources_root.join("metadata").is_dir());
    assert!(resources_root.join(".DS_Store").is_file());
}

#[test]
fn project_rename_removes_the_old_target_and_imports_the_new_target() {
    let root = TempDir::new().expect("create tempdir");
    let codex_home = root.path().join(".codex/memories");
    let source_home = root.path().join(".external-agent");
    let project_a_root = source_home.join("projects/project-a");
    let project_a_memory = project_a_root.join("memory");
    fs::create_dir_all(&project_a_memory).expect("create project memory");
    write_project_session(&project_a_root, &root.path().join("project-cwd"));
    fs::write(project_a_memory.join("MEMORY.md"), b"project memory").expect("write project memory");
    let project_a_selection = BTreeSet::from(["project-a"]);
    let memory_files = discover_external_memory_files(&source_home).expect("discover memories");
    copy_resources(&codex_home, &memory_files, &project_a_selection).expect("copy project");

    // Include a stale name that sorts before both sides of the case-only rename.
    let stale = resources_root(&codex_home).join("0-stale");
    fs::create_dir(&stale).expect("create stale project");
    fs::write(stale.join("scope.json"), b"{}").expect("write stale scope");
    let intermediate = source_home.join("projects/intermediate");
    fs::rename(&project_a_root, &intermediate).expect("move source project");
    fs::rename(intermediate, source_home.join("projects/Project-a"))
        .expect("change source project case");
    let memory_files = discover_external_memory_files(&source_home).expect("rediscover memories");
    let selected_memory = BTreeSet::from(["0-stale", "Project-a", "project-a"]);

    assert_eq!(
        projects_needing_import(&codex_home, &memory_files).expect("detect renamed project"),
        selected_memory
            .iter()
            .copied()
            .map(String::from)
            .collect::<BTreeSet<_>>()
    );
    assert_eq!(
        copy_resources(&codex_home, &memory_files, &selected_memory)
            .expect("synchronize renamed project"),
        MemoryImportOutcome {
            synchronized_projects: vec![
                "0-stale".to_string(),
                "project-a".to_string(),
                "Project-a".to_string()
            ],
            failures: Vec::new(),
        }
    );
    assert_eq!(
        owned_project_keys(&codex_home).expect("check exact on-disk name"),
        BTreeSet::from(["Project-a".to_string()])
    );
    assert!(
        projects_needing_import(&codex_home, &memory_files)
            .expect("redetect")
            .is_empty()
    );
}

#[test]
fn does_not_import_a_new_project_without_a_reliable_cwd() {
    let root = TempDir::new().expect("create tempdir");
    let codex_home = root.path().join(".codex/memories");
    let source_home = root.path().join(".external-agent");
    let project_memory = source_home.join("projects/project-a/memory");
    fs::create_dir_all(&project_memory).expect("create project memory");
    fs::write(project_memory.join("MEMORY.md"), b"project memory").expect("write project memory");
    let memory_files = discover_external_memory_files(&source_home).expect("discover memories");
    let selected_memory = BTreeSet::from(["project-a"]);

    assert_eq!(
        projects_needing_import(&codex_home, &memory_files).expect("detect memories"),
        BTreeSet::new()
    );
    let outcome =
        copy_resources(&codex_home, &memory_files, &selected_memory).expect("attempt copy");
    assert_eq!(
        outcome,
        MemoryImportOutcome {
            synchronized_projects: Vec::new(),
            failures: Vec::new(),
        }
    );
    assert!(!resources_root(&codex_home).join("project-a").exists());
}

#[test]
fn missing_cwd_does_not_make_an_existing_scoped_project_look_deleted() {
    let root = TempDir::new().expect("create tempdir");
    let codex_home = root.path().join(".codex/memories");
    let source_home = root.path().join(".external-agent");
    let project_root = source_home.join("projects/project-a");
    let project_memory = project_root.join("memory");
    fs::create_dir_all(&project_memory).expect("create project memory");
    write_project_session(&project_root, &root.path().join("project-a-cwd"));
    fs::write(project_memory.join("MEMORY.md"), b"project memory").expect("write project memory");
    let selected_memory = BTreeSet::from(["project-a"]);
    let memory_files = discover_external_memory_files(&source_home).expect("discover memories");
    copy_resources(&codex_home, &memory_files, &selected_memory).expect("copy project");

    fs::remove_file(project_root.join("session.jsonl")).expect("remove project session");
    let memory_files = discover_external_memory_files(&source_home).expect("rediscover memories");

    assert_eq!(
        projects_needing_import(&codex_home, &memory_files).expect("detect memories"),
        BTreeSet::new()
    );
    assert!(resources_root(&codex_home).join("project-a").is_dir());
}

#[test]
fn removes_an_existing_unscoped_target_when_cwd_is_unavailable() {
    let root = TempDir::new().expect("create tempdir");
    let codex_home = root.path().join(".codex/memories");
    let source_home = root.path().join(".external-agent");
    let project_memory = source_home.join("projects/project-a/memory");
    fs::create_dir_all(&project_memory).expect("create project memory");
    fs::write(project_memory.join("MEMORY.md"), b"source memory").expect("write source memory");
    let target_root = resources_root(&codex_home).join("project-a");
    fs::create_dir_all(&target_root).expect("create unscoped target");
    fs::write(target_root.join("MEMORY.md"), b"imported memory").expect("write unscoped target");
    let memory_files = discover_external_memory_files(&source_home).expect("discover memories");
    let selected_memory = BTreeSet::from(["project-a"]);

    assert_eq!(
        projects_needing_import(&codex_home, &memory_files).expect("detect unscoped target"),
        BTreeSet::from(["project-a".to_string()])
    );
    assert_eq!(
        copy_resources(&codex_home, &memory_files, &selected_memory)
            .expect("remove unscoped target"),
        MemoryImportOutcome {
            synchronized_projects: vec!["project-a".to_string()],
            failures: Vec::new(),
        }
    );
    assert!(!target_root.exists());
}
