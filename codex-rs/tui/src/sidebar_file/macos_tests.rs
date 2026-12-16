#![cfg(test)]

use super::*;
use objc2_foundation::NSURL;
use pretty_assertions::assert_eq;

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
