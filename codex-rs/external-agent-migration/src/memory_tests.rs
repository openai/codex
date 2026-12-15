use super::*;
use pretty_assertions::assert_eq;
use tempfile::TempDir;

fn session_record(cwd: &Path) -> String {
    serde_json::json!({
        "type": "user",
        "cwd": cwd,
        "timestamp": "2026-07-13T00:00:00Z",
        "message": { "content": "remember this" },
    })
    .to_string()
}

fn write_old_session(project: &Path, cwd: &Path) {
    let oldest = project.join("oldest.jsonl");
    fs::write(&oldest, session_record(cwd)).expect("write old session");
    fs::File::options()
        .write(true)
        .open(&oldest)
        .expect("open old session")
        .set_modified(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000))
        .expect("backdate session");
}

#[test]
fn scope_lookup_uses_only_complete_records_in_the_session_prefix() {
    let root = TempDir::new().expect("create tempdir");
    let project = root.path().join("projects/project-a");
    fs::create_dir_all(project.join("memory")).expect("create memory directory");
    fs::write(project.join("memory/MEMORY.md"), "index").expect("write index");
    write_old_session(&project, &project);
    let session = project.join("session.jsonl");
    let record = session_record(root.path());
    let padding = " ".repeat(MAX_SCOPE_PREFIX_BYTES);
    fs::write(&session, format!("{padding}\n{record}")).expect("write late scope");
    let files = discover_external_memory_files(root.path()).expect("discover memories");
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].project_cwd, None);

    // The byte limit splits the last line in the middle of a UTF-8 character.
    let padding = " ".repeat(MAX_SCOPE_PREFIX_BYTES - record.len() - 2);
    fs::write(&session, format!("{record}\n{padding}é")).expect("write early scope");
    assert_eq!(
        project_cwd_from_sessions(&project).expect("read scope"),
        Some(fs::canonicalize(root.path()).expect("canonicalize cwd"))
    );
}

#[test]
fn scope_lookup_stops_after_the_newest_sessions() {
    let root = TempDir::new().expect("create tempdir");
    write_old_session(root.path(), root.path());
    for i in 0..MAX_SCOPE_SESSIONS_PER_PROJECT {
        fs::write(root.path().join(format!("{i}.jsonl")), "{}").expect("write recent session");
    }
    assert_eq!(
        project_cwd_from_sessions(root.path()).expect("read scope"),
        None
    );
    fs::remove_file(root.path().join("0.jsonl")).expect("remove one recent session");
    assert_eq!(
        project_cwd_from_sessions(root.path()).expect("read scope"),
        Some(fs::canonicalize(root.path()).expect("canonicalize cwd"))
    );
}

#[test]
fn discovers_arbitrary_project_markdown() {
    let root = TempDir::new().expect("create tempdir");
    let external_agent_home = root.path().join(".external-agent");
    let project_root = external_agent_home.join("projects/opaque-project-key");
    let project_memory = project_root.join("memory");
    let project_cwd = root.path().join("project");
    fs::create_dir_all(project_memory.join("topics")).expect("create memory directories");
    fs::create_dir_all(&project_cwd).expect("create project cwd");
    fs::write(
        project_root.join("session.jsonl"),
        session_record(&project_cwd),
    )
    .expect("write session");
    fs::write(project_memory.join("MEMORY.md"), "index").expect("write index");
    fs::write(project_memory.join("release-process.md"), "release notes")
        .expect("write arbitrary topic");
    fs::write(project_memory.join("topics/database.md"), "database notes")
        .expect("write nested topic");
    fs::write(project_memory.join("ignored.txt"), "not markdown").expect("write ignored file");
    let discovered =
        discover_external_memory_files(&external_agent_home).expect("discover memories");
    let project_cwd = fs::canonicalize(project_cwd).expect("canonicalize project cwd");

    assert_eq!(
        discovered
            .iter()
            .map(|memory| {
                (
                    memory.project_key.as_str(),
                    memory.project_cwd.as_deref(),
                    memory.relative_path.as_path(),
                )
            })
            .collect::<Vec<_>>(),
        vec![
            (
                "opaque-project-key",
                Some(project_cwd.as_path()),
                Path::new("MEMORY.md")
            ),
            (
                "opaque-project-key",
                Some(project_cwd.as_path()),
                Path::new("release-process.md")
            ),
            (
                "opaque-project-key",
                Some(project_cwd.as_path()),
                Path::new("topics/database.md")
            ),
        ]
    );
}

#[test]
fn leaves_project_unscoped_without_an_existing_absolute_cwd() {
    let root = TempDir::new().expect("create tempdir");
    let external_agent_home = root.path().join(".external-agent");
    let project_root = external_agent_home.join("projects/opaque-project-key");
    let project_memory = project_root.join("memory");
    fs::create_dir_all(&project_memory).expect("create memory directory");
    fs::write(
        project_root.join("session.jsonl"),
        session_record(&root.path().join("missing-project")),
    )
    .expect("write session");
    fs::write(project_memory.join("MEMORY.md"), "index").expect("write index");

    let discovered =
        discover_external_memory_files(&external_agent_home).expect("discover memories");

    assert_eq!(
        discovered,
        vec![ExternalMemoryFile {
            project_key: "opaque-project-key".to_string(),
            project_cwd: None,
            source_path: project_memory.join("MEMORY.md"),
            relative_path: PathBuf::from("MEMORY.md"),
        }]
    );
}

#[cfg(unix)]
#[test]
fn skips_symlinked_memory_directory() {
    use std::os::unix::fs::symlink;

    let root = TempDir::new().expect("create tempdir");
    let external_agent_home = root.path().join(".external-agent");
    let project_root = external_agent_home.join("projects/project");
    let outside_memory = root.path().join("outside-memory");
    fs::create_dir_all(&project_root).expect("create project");
    fs::create_dir_all(&outside_memory).expect("create outside memory");
    fs::write(outside_memory.join("secret.md"), "secret").expect("write outside memory");
    symlink(&outside_memory, project_root.join("memory")).expect("symlink memory directory");

    assert_eq!(
        discover_external_memory_files(&external_agent_home).expect("discover memories"),
        Vec::new()
    );
}
