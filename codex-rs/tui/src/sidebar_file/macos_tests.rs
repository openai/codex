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
        file.open_command(Action::OpenBrowser, &uri, || false)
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
        .open_command(Action::Reveal, &bundle, || false)
        .unwrap();
    assert_eq!(command.get_args().next().unwrap(), "-R");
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

    let command = file.open_command(Action::Reveal, &uri, || false).unwrap();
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
        file.open_command(Action::Reveal, &uri, || true)
            .unwrap_err(),
        "Request canceled"
    );

    std::fs::rename(&path, dir.path().join("original.html"))?;
    std::fs::write(&path, "replacement")?;
    assert_eq!(
        file.open_command(Action::Reveal, &uri, || false)
            .unwrap_err(),
        "File changed. Reopen preview."
    );
    Ok(())
}
