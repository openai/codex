#![cfg(test)]

use super::Action;
use super::LocalFile;
use super::inspect;
use cap_fs_ext::MetadataExt;
use codex_utils_path_uri::PathUri;
use pretty_assertions::assert_eq;

#[test]
fn transcript_handoff_pins_documents_and_parents_until_canceled() -> std::io::Result<()> {
    let directory = tempfile::tempdir()?;
    let parent = directory.path().join("reports");
    let moved = directory.path().join("moved");
    std::fs::create_dir(&parent)?;
    for (name, action) in [
        ("report #1.html", Action::OpenBrowser),
        ("report #1.pdf", Action::OpenDefault),
    ] {
        let path = parent.join(name);
        std::fs::write(&path, "original")?;
        let uri = PathUri::from_host_native_path(&path)?;
        let file = inspect(&path).expect("regular file").0;
        let checked = std::cell::Cell::new(false);
        let result = file.perform(action, &uri, || {
            assert!(std::fs::rename(&parent, &moved).is_err());
            assert!(std::fs::write(&path, "changed").is_err());
            checked.set(true);
            true
        });
        assert!(checked.get());
        assert!(result.is_err());
        std::fs::write(&path, "replacement")?;
        assert!(file.pin_path(&path).is_none());
    }
    std::fs::rename(&parent, moved)
}

#[test]
fn desktop_handle_excludes_writes_and_replacement_during_dispatch() -> std::io::Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("notes.txt");
    let replacement = directory.path().join("new.txt");
    std::fs::write(&path, "first")?;
    std::fs::write(&replacement, "second")?;
    let (_, guard) = inspect(&path).expect("regular file");
    assert!(std::fs::OpenOptions::new().write(true).open(&path).is_err());
    assert!(std::fs::rename(&replacement, &path).is_err());
    drop(guard);
    std::fs::rename(&replacement, &path)
}

#[tokio::test]
async fn preview_holds_parents_and_file_until_the_server_read_finishes() -> std::io::Result<()> {
    let root = tempfile::tempdir()?;
    let parent = root.path().join("docs");
    let moved = root.path().join("moved");
    std::fs::create_dir(&parent)?;
    let path = parent.join("release notes.txt");
    let uri = PathUri::from_host_native_path(&path)?;
    std::fs::write(&path, "original")?;
    let file = inspect(&path).expect("text").0;
    let guard = file.pin_text_preview(&uri).await.expect("guarded text");
    // A second reader (fs/readFile) must still be able to open the same path.
    assert_eq!(std::fs::read_to_string(&path)?, "original");
    assert!(std::fs::rename(&parent, &moved).is_err());
    assert!(std::fs::write(&path, "changed").is_err());
    drop(guard);
    let meta = LocalFile::pin_directory(&parent)
        .unwrap()
        .0
        .dir_metadata()?;
    let folder = LocalFile::folder((meta.dev(), meta.ino()));
    let child = parent.join("dec");
    std::fs::create_dir(&child)?;
    let guard = folder.pin_path(&parent).expect("guarded folder");
    assert!(std::fs::rename(&parent, &moved).is_err());
    // The child listing can still acquire its own handles under the parent guard.
    assert!(LocalFile::pin_directory(&child).is_some());
    assert!(std::fs::rename(&parent, &moved).is_err());
    drop(guard);
    std::fs::rename(&parent, &moved)?;
    // The file ID is unchanged when a junction points back to the moved folder.
    let junction = codex_utils_process::background_command("cmd.exe")
        .current_dir(root.path())
        .args(["/D", "/C", "mklink", "/J", "docs", "moved"])
        .output()?;
    assert!(junction.status.success(), "mklink /J failed: {junction:?}");
    assert_eq!(std::fs::read_to_string(&path)?, "original");
    assert!(file.pin_text_preview(&uri).await.is_none());
    assert!(LocalFile::pin_directory(&parent).is_none());
    assert!(folder.pin_path(&parent).is_none());
    std::fs::remove_dir(&parent)?;
    std::fs::create_dir(&parent)?;
    std::fs::write(&path, "replacement")?;
    assert!(file.pin_text_preview(&uri).await.is_none());
    assert!(folder.pin_path(&parent).is_none());
    Ok(())
}

#[tokio::test]
async fn preview_rejects_oversize_and_reveal_only_files() -> std::io::Result<()> {
    let root = tempfile::tempdir()?;
    for (name, size) in [
        ("large.txt", (8 << 20) + 1),
        ("large.html", (8 << 20) + 1),
        ("script.cmd", 20),
    ] {
        let path = root.path().join(name);
        std::fs::File::create(&path)?.set_len(size)?;
        let uri = PathUri::from_host_native_path(&path)?;
        let file = inspect(&path).expect("can reveal").0;
        assert!(file.pin_text_preview(&uri).await.is_none());
    }
    Ok(())
}
