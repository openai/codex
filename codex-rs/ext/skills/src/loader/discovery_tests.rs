use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use codex_exec_server::ExecutorFileSystem;
use codex_exec_server::FileSystemEnvironmentAccessor;
use codex_exec_server::LOCAL_FS;
use codex_utils_path_uri::PathUri;
use pretty_assertions::assert_eq;
use tempfile::TempDir;

use crate::loader::io_test_support::ManifestMetadataBehavior;
use crate::loader::io_test_support::RecordingFileSystem;

use super::SkillDiscovery;
use super::SkillDiscoveryLayout;
use super::discover_skills;

fn write_skill(root: &Path, directory: &str) {
    let path = root.join(directory).join("SKILL.md");
    fs::create_dir_all(path.parent().expect("skill parent")).expect("create skill directory");
    fs::write(path, "---\nname: demo\ndescription: Demo skill\n---\n")
        .expect("write skill frontmatter");
}

fn canonical_uri(path: &Path) -> PathUri {
    PathUri::from_host_native_path(fs::canonicalize(path).expect("canonical path"))
        .expect("absolute path URI")
}

async fn discover(root: &Path) -> SkillDiscovery {
    discover_skills(
        &FileSystemEnvironmentAccessor::unrestricted(&LOCAL_FS),
        &canonical_uri(root),
        SkillDiscoveryLayout::Host,
    )
    .await
}

#[tokio::test(start_paused = true)]
async fn stalled_walk_reports_a_warning_for_the_root() {
    let temp = TempDir::new().expect("root temp dir");
    let root = canonical_uri(temp.path());
    let mut recording =
        RecordingFileSystem::new(LOCAL_FS.as_ref(), ManifestMetadataBehavior::Immediate);
    recording.blocked_walk_root = Some(root.clone());
    let fs: Arc<dyn ExecutorFileSystem> = Arc::new(recording);
    let access = FileSystemEnvironmentAccessor::unrestricted(&fs);

    let start = tokio::time::Instant::now();
    let discovery = tokio::time::timeout(
        Duration::from_secs(/*secs*/ 61),
        discover_skills(&access, &root, SkillDiscoveryLayout::Host),
    )
    .await
    .expect("stalled walk should time out");

    assert_eq!(start.elapsed(), Duration::from_secs(/*secs*/ 60));
    assert!(discovery.skills.is_empty());
    let timeout = std::io::Error::from(std::io::ErrorKind::TimedOut);
    assert_eq!(
        discovery.warnings,
        vec![format!("failed to walk skills root {root}: {timeout}")]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn discovers_hidden_directory_through_visible_symlink() {
    let root = TempDir::new().expect("root temp dir");
    write_skill(root.path(), ".hidden/search");
    std::os::unix::fs::symlink(root.path().join(".hidden"), root.path().join("visible"))
        .expect("create visible skill directory symlink");

    let discovery = discover(root.path()).await;

    assert_eq!(discovery.warnings, Vec::<String>::new());
    assert_eq!(
        discovery
            .skills
            .into_iter()
            .map(|skill| skill.path)
            .collect::<Vec<_>>(),
        vec![
            canonical_uri(root.path())
                .join("visible/search/SKILL.md")
                .expect("visible skill URI"),
        ]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn ignores_symlinked_skill_files_and_directory_cycles() {
    let root = TempDir::new().expect("root temp dir");
    let external = TempDir::new().expect("external temp dir");
    write_skill(external.path(), "external");
    write_skill(root.path(), "cycle/demo");
    fs::create_dir_all(root.path().join("linked-file")).expect("create linked skill directory");
    std::os::unix::fs::symlink(
        external.path().join("external/SKILL.md"),
        root.path().join("linked-file/SKILL.md"),
    )
    .expect("create skill file symlink");
    std::os::unix::fs::symlink(root.path().join("cycle"), root.path().join("cycle/loop"))
        .expect("create directory symlink cycle");

    let discovery = tokio::time::timeout(
        std::time::Duration::from_secs(/*secs*/ 5),
        discover(root.path()),
    )
    .await
    .expect("directory symlink cycles must not prevent discovery from completing");

    assert_eq!(
        discovery
            .skills
            .into_iter()
            .map(|skill| skill.path)
            .collect::<Vec<_>>(),
        vec![
            canonical_uri(root.path())
                .join("cycle/demo/SKILL.md")
                .expect("valid skill URI"),
        ]
    );
}

#[tokio::test]
async fn respects_maximum_skill_scan_depth() {
    let root = TempDir::new().expect("root temp dir");
    let within_depth = "d0/d1/d2/d3/d4/d5";
    let beyond_depth = "d0/d1/d2/d3/d4/d5/d6";
    write_skill(root.path(), within_depth);
    write_skill(root.path(), beyond_depth);

    let discovery = discover(root.path()).await;

    assert_eq!(
        discovery
            .skills
            .into_iter()
            .map(|skill| skill.path)
            .collect::<Vec<_>>(),
        vec![
            canonical_uri(root.path())
                .join(&format!("{within_depth}/SKILL.md"))
                .expect("reachable skill URI"),
        ]
    );
}
