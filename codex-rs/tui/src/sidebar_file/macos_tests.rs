#![cfg(test)]

use super::*;
use objc2_foundation::NSURL;
use pretty_assertions::assert_eq;

#[test]
fn transcript_viewers_include_system_safari_but_exclude_project_apps() {
    let safari = Path::new("/System/Volumes/Preboot/Cryptexes/App/System/Applications/Safari.app");
    assert!(installed_viewer(safari));
    assert!(!installed_viewer(Path::new(
        "/tmp/project/Applications/Safari.app"
    )));
}

#[tokio::test]
async fn transcript_clicks_recheck_files_before_open_or_reveal() -> color_eyre::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("report #1.html");
    let uri = PathUri::from_host_native_path(&path)?;
    std::fs::write(&path, "<title>Report</title>")?;
    let file = LocalFile::inspect_transcript(&uri, Action::OpenBrowser)
        .await
        .unwrap();
    assert_eq!(
        LocalFile::inspect_transcript(&uri, Action::OpenDefault).await,
        None
    );
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
    assert_eq!(
        LocalFile::inspect_transcript(&uri, Action::OpenBrowser).await,
        None
    );
    assert!(
        file.open_command(
            Action::OpenBrowser,
            &uri,
            /*selected_entry*/ None,
            || false
        )
        .is_err()
    );
    let alias = dir.path().join("alias.pdf");
    symlink(&path, &alias)?;
    let alias = PathUri::from_host_native_path(alias)?;
    assert_eq!(
        LocalFile::inspect_transcript(&alias, Action::OpenDefault).await,
        None
    );

    let bundle = dir.path().join("Example.app");
    std::fs::create_dir(&bundle)?;
    let bundle = PathUri::from_host_native_path(bundle)?;
    let file = LocalFile::inspect_transcript(&bundle, Action::Reveal)
        .await
        .unwrap();
    let command = file
        .open_command(
            Action::Reveal,
            &bundle,
            /*selected_entry*/ None,
            || false,
        )
        .unwrap();
    assert_eq!(command.get_args().next().unwrap(), "-R");
    Ok(())
}

#[test]
fn finder_reveals_the_listed_folder_even_after_a_child_changes() -> color_eyre::Result<()> {
    use std::os::unix::fs::MetadataExt;

    let root = tempfile::tempdir()?;
    let path = root.path().join("release #1");
    std::fs::create_dir(&path)?;
    let uri = PathUri::from_host_native_path(&path)?;
    let metadata = path.metadata()?;
    let folder = LocalFile::folder((metadata.dev(), metadata.ino()));
    std::fs::write(path.join("notes.txt"), "new")?;
    let open = |path: &PathUri| {
        folder.open_command(Action::Reveal, path, /*selected_entry*/ None, || false)
    };
    let command = open(&uri).unwrap();
    let reference = NSURL::from_file_path(&path)
        .unwrap()
        .fileReferenceURL()
        .unwrap()
        .absoluteString()
        .unwrap()
        .to_string();
    assert_eq!(
        command.get_args().collect::<Vec<_>>(),
        ["-R", "--", &reference]
    );
    let reveal = |name| folder.open_command(Action::Reveal, &uri, Some(name), || false);
    let selected = reveal("notes.txt").unwrap();
    let child = NSURL::from_file_path(&path.join("notes.txt"))
        .unwrap()
        .fileReferenceURL()
        .unwrap()
        .absoluteString()
        .unwrap()
        .to_string();
    assert_eq!(
        selected.get_args().collect::<Vec<_>>(),
        ["-R", "--", &child]
    );
    std::fs::remove_file(path.join("notes.txt"))?;
    assert!(reveal("notes.txt").is_err());
    let alias = root.path().join("current");
    std::os::unix::fs::symlink(&path, &alias)?;
    let alias = PathUri::from_host_native_path(alias)?;
    assert!(open(&alias).is_ok());
    let bundle = root.path().join("Example.APP");
    std::fs::rename(&path, &bundle)?;
    let link = root.path().join("bundle-link");
    std::os::unix::fs::symlink(&bundle, &link)?;
    for candidate in [bundle, link] {
        let uri = PathUri::from_host_native_path(candidate)?;
        let reveal = open(&uri).unwrap();
        assert_eq!(reveal.get_args().next().unwrap(), "-R");
    }
    std::fs::create_dir(&path)?;
    std::fs::write(path.join("notes.txt"), "replacement")?;
    assert!(reveal("notes.txt").is_err());
    assert!(open(&uri).is_err());
    assert!(open(&alias).is_err());
    Ok(())
}

#[tokio::test]
async fn finder_reveals_the_previewed_file_without_opening_it() -> color_eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("report #1.html");
    std::fs::write(&path, "original")?;
    let uri = PathUri::from_host_native_path(&path)?;
    let file = LocalFile::inspect(&uri).await.expect("local file");
    assert_eq!(file.viewer, None);

    let command = file
        .open_command(Action::Reveal, &uri, /*selected_entry*/ None, || false)
        .unwrap();
    let reference = NSURL::from_file_path(&path)
        .unwrap()
        .fileReferenceURL()
        .unwrap()
        .absoluteString()
        .unwrap()
        .to_string();
    assert_eq!(command.get_program(), "/usr/bin/open");
    assert_eq!(
        command.get_args().collect::<Vec<_>>(),
        ["-R", "--", &reference]
    );
    assert_eq!(
        file.open_command(Action::Reveal, &uri, /*selected_entry*/ None, || true)
            .unwrap_err(),
        "Request canceled"
    );

    std::fs::rename(&path, dir.path().join("original.html"))?;
    std::fs::write(&path, "replacement")?;
    assert_eq!(
        file.open_command(Action::Reveal, &uri, /*selected_entry*/ None, || false)
            .unwrap_err(),
        "File changed. Reopen preview."
    );
    Ok(())
}
