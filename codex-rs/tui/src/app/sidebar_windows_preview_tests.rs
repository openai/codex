#![cfg(test)]
//! Exercise local text reads through the embedded server and the sidebar renderer.

use super::*;
use crate::app_server_session::fs::PreviewUnavailable;
use crate::app_server_session::fs::windows_preview::PreviewError;
use crate::app_server_session::fs::windows_preview::WindowsPreview;
use crate::legacy_core::config::ConfigBuilder;
use crate::markdown_render::sidebar_file_link;
use crate::sidebar_file::Action;
use crate::sidebar_file::LocalFile;
use crate::sidebar_file::transcript_action;
use cap_fs_ext::MetadataExt;
use pretty_assertions::assert_eq;
use pretty_assertions::assert_ne;

#[tokio::test]
async fn windows_text_preview_uses_the_workspace_and_existing_reader() -> Result<()> {
    let home = tempfile::tempdir()?;
    let root = tempfile::tempdir()?;
    let cwd = dunce::canonicalize(root.path())?.join("work");
    std::fs::create_dir(&cwd)?;
    let config = ConfigBuilder::default()
        .loader_overrides(codex_config::LoaderOverrides::without_managed_config_for_tests())
        .codex_home(home.path().into())
        .fallback_cwd(Some(cwd.clone()))
        .build()
        .await?;
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&config)).await?;
    let thread = Box::pin(server.start_thread(&config))
        .await?
        .session
        .thread_id;
    server.disable_local_desktop = true;
    let fs = server.file_system();
    let (_tab, changes) = tokio::sync::watch::channel(());
    let preview = WindowsPreview::new(changes);
    for name in ["report.html", "report.HTM"] {
        let source = format!("{}<p>Résumé</p>", "<!-- row -->\n".repeat(11));
        std::fs::write(cwd.join(name), &source)?;
        let plain = sidebar_file_link(name).expect("HTML link");
        let link = sidebar_file_link(&format!("{name}#L12")).expect("HTML source link");
        assert_eq!(
            transcript_action(&plain, /*image_preview*/ false),
            Some(Action::OpenBrowser)
        );
        assert_eq!(transcript_action(&link, /*image_preview*/ false), None);
        let original = AppServerPath::from_app_server(link.path);
        let uri = fs.resolve_thread_file(thread, &original).await?;
        let file = LocalFile::inspect(&uri).await.expect("local HTML");
        assert_eq!(
            file.actions()
                .map(|(_, _, action)| action)
                .collect::<Vec<_>>(),
            vec![Action::Reveal]
        );
        let bytes = preview
            .read(&server, thread, &original, &uri, Some(file))
            .await?;
        let mut doc = Document::new(
            DocumentSource::File {
                thread,
                original_path: original,
                cloud_root: None,
            },
            uri.clone(),
            server.backend_id(),
            PreviewTarget::File(link.location),
            State::Loading(Instant::now(), /*position*/ None),
            DocumentAccess::User,
        );
        doc.loaded(decode_document(bytes, &uri, link.location).await);
        let State::Ready {
            cells,
            target: Some(DocumentTarget::Source(target)),
            ..
        } = &doc.state
        else {
            panic!("expected HTML source at line 12");
        };
        let text = cells[0].copy_source().expect("HTML source");
        assert_eq!(
            (target.first_line, &text[target.offset..]),
            (12, "<p>Résumé</p>")
        );
    }

    let name = "résumé notes.txt";
    let path = cwd.join(name);
    std::fs::write(&path, "First line\r\nSecond line")?;
    let original = AppServerPath::from_app_server(name);
    let uri = fs.resolve_thread_file(thread, &original).await?;
    let file = LocalFile::inspect(&uri).await.expect("local text");
    let mut doc = Document::new(
        DocumentSource::File {
            thread,
            original_path: original.clone(),
            cloud_root: None,
        },
        uri.clone(),
        server.backend_id(),
        crate::markdown_render::PreviewTarget::Unknown,
        State::Loading(Instant::now(), /*position*/ None),
        DocumentAccess::User,
    );
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    let busy = server
        .folder_reads
        .clone()
        .try_acquire_many_owned(server.folder_reads.available_permits() as u32)?;
    let sender = AppEventSender::new(tx);
    let subscribe = |doc: &mut Document| {
        doc.subscribe(uuid::Uuid::new_v4(), thread, &server, sender.clone());
    };
    let mut next = async || {
        let Some(AppEvent::SidebarDocumentLoaded {
            local_file, result, ..
        }) = tokio::time::timeout(std::time::Duration::from_secs(10), events.recv()).await?
        else {
            panic!("expected a preview update")
        };
        assert_eq!(local_file, None);
        result
    };
    subscribe(&mut doc);
    doc.loaded(next().await);
    let State::Ready { cells, .. } = &doc.state else {
        panic!("expected text preview");
    };
    let lines = cells[0].display_lines(/*width*/ 40);
    insta::assert_snapshot!(ratatui::text::Text::from(lines).to_string(), @"
    First line
    Second line
    ");
    // A file picked from a listing must wait for the parent check and then recover
    // without a tab switch or a file edit.
    let meta = LocalFile::pin_directory(&cwd).unwrap().0.dir_metadata()?;
    doc.row_parent = Some(Arc::new((meta.dev(), meta.ino())));
    doc.target = PreviewTarget::File(None);
    subscribe(&mut doc);
    let error = next().await.unwrap_err();
    assert!(matches!(
        error.downcast_ref::<PreviewUnavailable>(),
        Some(PreviewUnavailable::Busy)
    ));
    drop(busy);
    assert!(matches!(next().await?, DocumentContent::Text(_)));
    drop(doc);

    for name in ["docs/", "reports,2026"] {
        let folder = cwd.join(name.trim_end_matches('/'));
        std::fs::create_dir(&folder)?;
        std::fs::write(folder.join("notes.txt"), "notes")?;
        let link = sidebar_file_link(name).expect("folder link");
        let mut doc = Document::new(
            DocumentSource::File {
                thread,
                original_path: AppServerPath::from_app_server(name),
                cloud_root: None,
            },
            PathUri::from_host_native_path(&folder)?,
            server.backend_id(),
            link.target(),
            State::Loading(Instant::now(), /*position*/ None),
            DocumentAccess::User,
        );
        subscribe(&mut doc);
        let DocumentContent::Directory(identity, entries) = next().await? else {
            panic!("expected folder")
        };
        assert_eq!(entries, vec![(true, "notes.txt".to_owned())]);
        let inspected = LocalFile::folder(identity);
        let canceled = std::cell::Cell::new(false);
        let result = inspected.perform(Action::Reveal, &doc.path, || {
            canceled.set(true);
            true
        });
        assert!(result.is_err());
        // Only the unambiguous name reaches the final Explorer handoff.
        assert_eq!(canceled.get(), name == "docs/");
    }

    std::fs::write(&path, "Edited")?;
    let edited = LocalFile::inspect(&uri).await;
    assert_ne!(edited, Some(file));
    assert!(
        preview
            .read(&server, thread, &original, &uri, Some(file))
            .await
            .is_err()
    );
    assert_eq!(
        preview
            .read(&server, thread, &original, &uri, edited)
            .await?,
        b"Edited"
    );
    // Even on a case-insensitive runner, a different spelling must not be
    // accepted as a workspace prefix. It could name a sibling on NTFS.
    let sibling = PathUri::from_host_native_path(cwd.with_file_name("WORK").join(name))?;
    let absolute = AppServerPath::from_app_server(sibling.inferred_native_path_string());
    let error = preview
        .read(&server, thread, &absolute, &sibling, edited)
        .await
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<PreviewError>(),
        Some(PreviewError::OutsideWorkspace)
    ));
    assert_eq!(
        fs.verified_file(thread, &original, &sibling, edited).await,
        None
    );

    let outside = home.path().join("other.txt");
    std::fs::write(&outside, "outside")?;
    let other = PathUri::from_host_native_path(&outside)?;
    let absolute = AppServerPath::from_app_server(other.inferred_native_path_string());
    let file = LocalFile::inspect(&other).await;
    assert!(
        preview
            .read(&server, thread, &absolute, &other, file)
            .await
            .is_err()
    );
    // The file is still available for Explorer even when its bytes exceed the limit.
    std::fs::File::create(&path)?.set_len(9 << 20)?;
    let large = LocalFile::inspect(&uri).await.expect("can reveal");
    let error = preview
        .read(&server, thread, &original, &uri, Some(large))
        .await
        .unwrap_err();
    insta::assert_snapshot!(open_error::lines(&uri, &error, /*width*/ 48)[0].to_string(), @"File exceeds the 8 MiB preview limit");
    server.shutdown().await?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn windows_preview_recovers_when_an_editor_releases_its_write_handle() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("notes.txt");
    std::fs::write(&path, "before")?;
    let uri = PathUri::from_host_native_path(&path)?;
    let original = LocalFile::inspect(&uri).await.expect("before");
    let (refresh, mut changes) = tokio::sync::watch::channel(());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let preview = WindowsPreview::new(changes.clone());
    let load = || async {
        let current = LocalFile::inspect(&uri).await;
        (current, Ok(DocumentContent::Text(String::new())))
    };
    let observe = watch::poll_windows_file(&uri, &mut changes, &preview, load, |file, _| {
        tx.send(file).unwrap()
    });
    let edit = async {
        assert_eq!(rx.recv().await, Some(Some(original)));
        let mut editor = std::fs::File::create(&path)?;
        assert_eq!(rx.recv().await, Some(None));
        std::io::Write::write_all(&mut editor, b"after")?;
        drop(editor);
        let edited = rx.recv().await.expect("refresh").expect("readable again");
        assert_ne!(edited, original);
        drop(refresh);
        Ok::<_, std::io::Error>(())
    };
    let ((), edited) = tokio::join!(observe, edit);
    edited?;
    Ok(())
}

#[tokio::test]
async fn windows_tabs_preserve_the_spelling_of_each_file() -> Result<()> {
    let mut app = Box::pin(crate::app::test_support::make_test_app()).await;
    crate::app::test_support::enable_side_retention(&mut app)?;
    let thread = ThreadId::new();
    crate::app::owned_transcript::tests::attach_thread(&mut app, thread);
    let server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let dir = tempfile::tempdir()?;
    let mut open = |name: &str| {
        let path = PathUri::from_host_native_path(dir.path().join(name)).unwrap();
        app.open_document_tab(
            &server,
            thread,
            AppServerPath::from_app_server(name),
            path.into(),
            crate::markdown_render::PreviewTarget::Unknown,
            DocumentOrigin::User { focus: true },
        )
        .expect("file tab")
    };
    let lower = open("notes.txt");
    let upper = open("NOTES.txt");
    assert_ne!(lower, upper);
    assert_eq!(open("notes.txt"), lower);
    assert_eq!(open("NOTES.txt"), upper);
    server.shutdown().await?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn windows_load_deadline_covers_verification_and_retry_ignores_unchanged_metadata()
-> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("notes.txt");
    std::fs::write(&path, "unchanged")?;
    let uri = PathUri::from_host_native_path(path)?;
    let file = LocalFile::inspect(&uri).await.expect("text");
    let (tab, mut changes) = tokio::sync::watch::channel(());
    let preview = WindowsPreview::new(changes.clone());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let attempts = std::cell::Cell::new(0);
    let load = || async {
        let attempt = attempts.get();
        attempts.set(attempt + 1);
        let content = match attempt {
            0 => {
                // Simulate a completed read followed by a verification that never replies.
                std::future::pending::<()>().await;
                unreachable!()
            }
            1 => Err(PreviewError::Temporary.into()),
            _ => Ok(DocumentContent::Text("unchanged".into())),
        };
        (Some(file), content)
    };
    let observe = watch::poll_windows_file(&uri, &mut changes, &preview, load, |file, result| {
        tx.send((file, result)).unwrap()
    });
    let start = tokio::time::Instant::now();
    let check = async {
        let (desktop, result) = rx.recv().await.unwrap();
        assert_eq!(start.elapsed(), std::time::Duration::from_secs(5));
        assert_eq!(desktop, None);
        let error = result.unwrap_err();
        insta::assert_snapshot!(open_error::lines(&uri, &error, /*width*/ 48)[0].to_string(), @"Preview timed out");
        let (desktop, result) = rx.recv().await.unwrap();
        assert_eq!(desktop, Some(file));
        let error = result.unwrap_err();
        insta::assert_snapshot!(open_error::lines(&uri, &error, /*width*/ 48)[0].to_string(), @"Preview temporarily unavailable");
        let (_, result) = rx.recv().await.unwrap();
        assert!(matches!(result, Ok(DocumentContent::Text(text)) if text == "unchanged"));
        drop(tab);
    };
    tokio::join!(observe, check);
    assert_eq!(attempts.get(), 3);
    watch::poll_windows_file(&uri, &mut changes, &preview, load, |_, _| {
        panic!("closed tab published")
    })
    .await;
    assert_eq!(attempts.get(), 3);
    Ok(())
}
