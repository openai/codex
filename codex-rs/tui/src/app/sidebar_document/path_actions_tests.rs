#![cfg(test)]

use super::*;
use crate::sidebar_file::ChooserAck;
#[cfg(not(windows))]
use crate::sidebar_file::Viewer;
use pretty_assertions::assert_eq;
use tokio::sync::oneshot;

#[test]
fn empty_folder_opens_from_footer_or_shortcut_unless_the_list_owns_the_key() {
    let mut actions = PathActions::default();
    let folder = LocalFile::folder((1, 2));
    let open = FileAction::Desktop(folder, Action::Reveal);
    let mut keys = RuntimeKeymap::defaults();
    let key = KeyCode::Char('f');
    actions.set_local_file(Some(folder));
    assert_eq!(actions.desktop_key(key.into(), &keys), None);
    let mut footer = |focus| {
        actions.begin_frame(&FrameRequester::test_dummy());
        let hints = sidebar_chooser::Directory::default().hints(&keys, /*height*/ 5);
        let rows = actions.footer_lines(
            hints,
            Rect::new(0, 0, 36, 5),
            usize::from(actions.footer_limit()),
            &keys,
            available(&keys),
            focus,
        );
        assert_eq!(actions.targets[0].0, open);
        ratatui::text::Text::from(rows).to_string()
    };
    let rows = [footer(HintFocus::Active), footer(HintFocus::Inactive)].join("\n\n");
    #[cfg(target_os = "macos")]
    insta::assert_snapshot!(rows, @"
    esc close · f show in Finder
    c copy path · p show path

    show in Finder · copy path
    show path
    ");
    #[cfg(windows)]
    insta::assert_snapshot!(rows, @"
    esc close · f open in Explorer
    c copy path · p show path

    open in Explorer · copy path
    show path
    ");
    #[cfg(target_os = "linux")]
    insta::assert_snapshot!(rows, @"
    esc close · f open in file manager
    c copy path · p show path

    open in file manager · copy path
    show path
    ");
    assert_eq!(actions.desktop_key(key.into(), &keys), Some(open));
    assert_eq!(actions.desktop_key(KeyCode::Char('o').into(), &keys), None);
    let config = toml::from_str("[list]\nmove_down = 'f'").unwrap();
    keys = RuntimeKeymap::from_config(&config).unwrap();
    assert_eq!(actions.desktop_key(key.into(), &keys), None);
    assert!(keys.list.reveal_in_file_manager.is_empty());

    let config = toml::from_str("[list]\nmove_down = 'f'\nreveal_in_file_manager = 'r'").unwrap();
    keys = RuntimeKeymap::from_config(&config).unwrap();
    assert_eq!(actions.desktop_key(key.into(), &keys), None);
    assert_eq!(
        actions.desktop_key(KeyCode::Char('r').into(), &keys),
        Some(open)
    );
    actions.begin_frame(&FrameRequester::test_dummy());
    let rows = actions.footer_lines(
        Vec::new(),
        Rect::new(0, 0, 60, 5),
        /*max_rows*/ 4,
        &keys,
        available(&keys),
        HintFocus::Active,
    );
    assert!(rows[0].to_string().starts_with("r "));
    assert_eq!(actions.targets[0].0, open);
}

#[test]
fn launch_and_copy_do_not_hide_each_others_errors() {
    let frames = FrameRequester::test_dummy();
    let mut actions = PathActions::default();
    actions.copy_result(&Ok(CopyStatus::Pending(9)));
    let (tx, rx) = oneshot::channel();
    actions.desktop = DesktopRequest::Pending {
        deadline: Instant::now(),
        result: rx,
    };
    tx.send(Err("No supported app. Use Finder.")).unwrap();
    actions.begin_frame(&frames);
    actions.finish_copy(&(9, Ok(CopyStatus::Confirmed)), /*visible*/ true);
    assert_eq!(
        actions.feedback_hint().unwrap().to_string(),
        "No supported app. Use Finder."
    );

    let mut actions = PathActions::default();
    let (tx, rx) = oneshot::channel();
    actions.desktop = DesktopRequest::Pending {
        deadline: Instant::now(),
        result: rx,
    };
    actions.copy_result(&Ok(CopyStatus::Unconfirmed));
    let (confirmation, mut accepted) = oneshot::channel();
    tx.send(Ok(Some(ChooserAck {
        accepted: confirmation,
        status: Default::default(),
    })))
    .unwrap();
    assert_eq!(
        accepted.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    );
    actions.begin_frame(&frames);
    assert_eq!(accepted.try_recv(), Ok(()));
    assert_eq!(
        actions.feedback_hint().unwrap().to_string(),
        "Copy unconfirmed"
    );
}

#[test]
fn queued_chooser_acknowledgement_can_be_invalidated_before_paint() {
    let (tx, result) = oneshot::channel();
    let mut request = DesktopRequest::Pending {
        deadline: Instant::now(),
        result,
    };
    let (confirmation, mut accepted) = oneshot::channel();
    let status = std::sync::Arc::new(std::sync::OnceLock::new());
    tx.send(Ok(Some(ChooserAck {
        accepted: confirmation,
        status: status.clone(),
    })))
    .unwrap();
    status.set(Err("File changed. Reopen preview.")).unwrap();
    request.advance(Instant::now(), &FrameRequester::test_dummy());
    assert_eq!(request.error(), Some("File changed. Reopen preview."));
    assert_eq!(
        accepted.try_recv(),
        Err(oneshot::error::TryRecvError::Closed)
    );
}

#[test]
fn unconfirmed_copy_reveals_path_and_feedback_expires() {
    let mut actions = PathActions::default();
    actions.copy_result(&Ok(CopyStatus::Pending(7)));
    actions.finish_copy(&(7, Ok(CopyStatus::Unconfirmed)), /*visible*/ true);
    assert_eq!(actions.scroll, Some(0));

    let frames = FrameRequester::test_dummy();
    assert_eq!(
        actions.feedback_hint().map(|line| line.to_string()),
        Some("Copy unconfirmed".to_owned()),
    );

    let Some(CopyFeedback::Finished { expires_at, .. }) = &mut actions.feedback else {
        panic!("copy completed");
    };
    *expires_at = Instant::now();
    actions.begin_frame(&frames);
    assert_eq!(actions.feedback_hint(), None);
}

#[test]
fn dismissal_keeps_copy_feedback_without_reopening_the_path() {
    let mut actions = PathActions {
        scroll: Some(0),
        ..Default::default()
    };
    actions.copy_result(&Ok(CopyStatus::Pending(7)));
    actions.dismiss();
    actions.finish_copy(&(7, Ok(CopyStatus::Unconfirmed)), /*visible*/ true);
    assert_eq!(actions.scroll, None);
    assert!(matches!(
        actions.feedback,
        Some(CopyFeedback::Finished {
            message: "Copy unconfirmed",
            ..
        })
    ));
}

#[cfg(not(windows))]
#[tokio::test]
async fn local_media_keeps_click_targets_when_shortcuts_conflict() -> color_eyre::Result<()> {
    let video = tempfile::Builder::new().suffix(" sample.webm").tempfile()?;
    let path = PathUri::from_host_native_path(video.path())?;
    let file = LocalFile::inspect(&path).await.expect("regular file");
    let mut actions = PathActions::default();
    let mut image = file;
    image.viewer = Some(Viewer::Preview);
    actions.set_local_file(Some(image));
    let (tx, rx) = oneshot::channel();
    actions.desktop = DesktopRequest::Pending {
        deadline: Instant::now(),
        result: rx,
    };
    tx.send(Ok(None)).unwrap();
    actions.begin_frame(&FrameRequester::test_dummy());
    let narrow = actions.footer_lines(
        vec![Hint::Key("esc".into(), "close".into())],
        Rect::new(0, 0, 34, 5),
        usize::from(actions.footer_limit()),
        &RuntimeKeymap::defaults(),
        |_| true,
        HintFocus::Active,
    );
    #[cfg(target_os = "linux")]
    insta::assert_snapshot!(ratatui::text::Text::from(narrow).to_string(), @"
    esc close · o open with…
    f show in folder · c copy path
    p show path
    ");
    #[cfg(not(target_os = "linux"))]
    insta::assert_snapshot!(ratatui::text::Text::from(narrow).to_string(), @"
    esc close · Request sent
    o open in Preview
    f show in Finder · c copy path
    p show path
    ");
    assert_eq!(actions.targets.len(), 4);
    let (tx, rx) = oneshot::channel();
    actions.desktop = DesktopRequest::Pending {
        deadline: Instant::now(),
        result: rx,
    };
    tx.send(Err("File changed. Reopen preview.")).unwrap();
    actions.begin_frame(&FrameRequester::test_dummy());
    let narrow = actions.footer_lines(
        vec![
            Hint::Key("esc".into(), "close".into()),
            Hint::Key("←/→".into(), "tabs".into()),
        ],
        Rect::new(0, 0, 34, 5),
        usize::from(actions.footer_limit()),
        &RuntimeKeymap::defaults(),
        |_| true,
        HintFocus::Active,
    );
    insta::assert_snapshot!(narrow[0].to_string(), @"File changed. Reopen preview.");
    assert_eq!(actions.targets.len(), 4);
    assert_eq!(actions.targets.last().unwrap().0, FileAction::TogglePath);
    actions.feedback = None;
    actions.set_local_file(Some(file));
    let mut keys = RuntimeKeymap::defaults();
    let footer = |actions: &mut PathActions, keys: &RuntimeKeymap, focus| {
        actions.begin_frame(&FrameRequester::test_dummy());
        let base = actions
            .scroll
            .is_none()
            .then(|| Hint::Key("esc".into(), "close".into()));
        let lines = actions.footer_lines(
            base.into_iter().collect(),
            Rect::new(2, 3, 96, 4),
            usize::from(actions.footer_limit()),
            keys,
            available(keys),
            focus,
        );
        ratatui::text::Text::from(lines).to_string()
    };
    #[cfg(target_os = "linux")]
    insta::assert_snapshot!(footer(&mut actions, &keys, HintFocus::Active), @"esc close · o open with… · f show in folder · c copy path · p show path");
    #[cfg(not(target_os = "linux"))]
    insta::assert_snapshot!(footer(&mut actions, &keys, HintFocus::Active), @"esc close · o open · f show in Finder · c copy path · p show path");
    actions.scroll = Some(0);
    insta::assert_snapshot!(footer(&mut actions, &keys, HintFocus::Active), @"p/esc hide path · c copy path");
    actions.dismiss();
    let key = |ch| KeyEvent::from(KeyCode::Char(ch));
    assert_eq!(FileAction::path_key(key('c')), Some(FileAction::CopyPath));
    assert_eq!(FileAction::path_key(key('p')), Some(FileAction::TogglePath));
    let open = FileAction::Desktop(file, Action::Open);
    assert_eq!(actions.desktop_key(key('o'), &keys), Some(open));
    let mut repeat = key('o');
    repeat.kind = KeyEventKind::Repeat;
    assert_eq!(actions.desktop_key(repeat, &keys), None);
    keys.pager.find = vec![plain(KeyCode::Char('o'))];
    assert_eq!(actions.desktop_key(key('o'), &keys), None);
    #[cfg(target_os = "linux")]
    insta::assert_snapshot!(footer(&mut actions, &keys, HintFocus::Inactive), @"open with… · show in folder · copy path · show path");
    #[cfg(not(target_os = "linux"))]
    insta::assert_snapshot!(footer(&mut actions, &keys, HintFocus::Inactive), @"open · show in Finder · copy path · show path");
    let width = if cfg!(target_os = "linux") { 10 } else { 4 };
    assert_eq!(actions.targets[0], (open, Rect::new(2, 6, width, 1)));
    let (tx, rx) = oneshot::channel();
    actions.desktop = DesktopRequest::Pending {
        deadline: Instant::now(),
        result: rx,
    };
    actions.copy_result(&Ok(CopyStatus::Pending(7)));
    tx.send(Ok(None)).unwrap();
    actions.begin_frame(&FrameRequester::test_dummy());
    assert_eq!(
        actions.feedback_hint().unwrap().to_string(),
        "Copying path…"
    );
    actions.finish_copy(&(7, Ok(CopyStatus::Unconfirmed)), /*visible*/ true);
    assert_eq!(actions.scroll, Some(0));
    actions.dismiss();
    actions.feedback = None;
    let (tx, rx) = oneshot::channel();
    actions.desktop = DesktopRequest::Pending {
        deadline: Instant::now(),
        result: rx,
    };
    actions.set_local_file(/*file*/ None);
    assert!(tx.is_closed());
    insta::assert_snapshot!(footer(&mut actions, &keys, HintFocus::Active), @"esc close · c copy path · p show path");
    assert!(actions.targets.is_empty());
    Ok(())
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn failed_reveal_keeps_finder_and_path_buttons_available() -> color_eyre::Result<()> {
    let html = tempfile::Builder::new().suffix(".html").tempfile()?;
    let path = PathUri::from_host_native_path(html.path())?;
    let mut actions = PathActions::default();
    actions.set_local_file(LocalFile::inspect(&path).await);
    actions.desktop = DesktopRequest::Finished {
        outcome: Err("Could not show in Finder"),
        expires_at: Instant::now() + Duration::from_secs(4),
    };
    actions.begin_frame(&FrameRequester::test_dummy());
    let lines = actions.footer_lines(
        vec![Hint::Key("esc".into(), "close".into())],
        Rect::new(0, 0, 34, 5),
        usize::from(actions.footer_limit()),
        &RuntimeKeymap::defaults(),
        |_| true,
        HintFocus::Active,
    );
    insta::assert_snapshot!(ratatui::text::Text::from(lines).to_string(), @"
    Could not show in Finder
    f show in Finder · c copy path
    p show path
    ");
    assert_eq!(actions.targets.len(), 3);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn file_identity_and_open_eligibility_are_independent_of_text_preview()
-> color_eyre::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir()?;
    let video = dir.path().join("capture.mov");
    let uri = PathUri::from_host_native_path(&video)?;
    std::fs::write(&video, [0xff, 0])?;
    let original = LocalFile::inspect(&uri).await.expect("video");
    let failed = super::super::decode_document(vec![0xff, 0], &uri, /*location*/ None).await;
    assert!(failed.is_err());
    assert_eq!(original.for_preview(&failed).viewer, Some(Viewer::Default));
    let replacement = dir.path().join("new.mov");
    std::fs::write(&replacement, [0, 0])?;
    std::fs::rename(&replacement, &video)?;
    assert_ne!(Some(original), LocalFile::inspect(&uri).await);
    let link = dir.path().join("link.mov");
    symlink(&video, &link)?;
    assert_eq!(
        LocalFile::inspect(&PathUri::from_host_native_path(link)?).await,
        None
    );
    std::fs::set_permissions(&video, std::fs::Permissions::from_mode(0o755))?;
    assert_eq!(LocalFile::inspect(&uri).await.unwrap().viewer, None);
    for name in ["index.html", "script.command", "data.unknown", "bad.png"] {
        let path = dir.path().join(name);
        std::fs::write(&path, b"test")?;
        let file = LocalFile::inspect(&PathUri::from_host_native_path(path)?)
            .await
            .unwrap();
        assert_eq!(file.for_preview(&failed).viewer, None);
    }
    Ok(())
}

// Exercise the actual button rectangles as well as the text. The footer has
// already been reserved when the image fallback receives this area.
#[cfg(not(windows))]
#[tokio::test]
async fn image_actions_fit_the_remaining_rows() -> color_eyre::Result<()> {
    use ratatui::buffer::Buffer;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("coast.png");
    image::RgbImage::new(4, 2).save(&path)?;
    let file = LocalFile::inspect(&PathUri::from_host_native_path(path)?)
        .await
        .expect("image");
    let mut actions = PathActions::default();
    let render = |actions: &mut PathActions, width, height| {
        let area = Rect::new(2, 4, width, height);
        let mut buf = Buffer::empty(area);
        actions.begin_frame(&FrameRequester::test_dummy());
        super::super::image_actions::paint(area, &mut buf, Some(actions));
        (area.y..area.bottom())
            .map(|y| {
                let row: String = (area.x..area.right())
                    .map(|x| buf[(x, y)].symbol())
                    .collect();
                format!("|{}", row.trim_end())
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    actions.set_local_file(Some(file));
    let normal = render(&mut actions, 46, 10);
    #[cfg(target_os = "linux")]
    insta::assert_snapshot!(normal, @"
    |
    |
    |  Image preview unavailable in this terminal
    |
    |
    |                 Open with…
    |
    |               Show in folder
    |
    |
    ");
    #[cfg(not(target_os = "linux"))]
    insta::assert_snapshot!(normal, @"
    |
    |
    |  Image preview unavailable in this terminal
    |
    |
    |               Open in Preview
    |
    |               Show in Finder
    |
    |
    ");
    let targets = actions.targets.clone();
    let tall = render(&mut actions, 46, 32);
    assert!(tall.starts_with(&normal));
    assert_eq!(actions.targets, targets);
    let narrow = render(&mut actions, 34, 9);
    #[cfg(target_os = "linux")]
    insta::assert_snapshot!(narrow, @"
    |
    |
    |    Image preview unavailable
    |         in this terminal
    |
    |
    |           Open with…
    |
    |         Show in folder
    ");
    #[cfg(not(target_os = "linux"))]
    insta::assert_snapshot!(narrow, @"
    |
    |
    |    Image preview unavailable
    |         in this terminal
    |
    |
    |         Open in Preview
    |
    |         Show in Finder
    ");
    assert_eq!(
        actions.targets,
        [
            (
                FileAction::Desktop(file, Action::Open),
                Rect::new(8, 10, 21, 1)
            ),
            (
                FileAction::Desktop(file, Action::Reveal),
                Rect::new(8, 12, 21, 1)
            ),
        ]
    );
    #[cfg(target_os = "linux")]
    insta::assert_snapshot!(render(&mut actions, 34, 5), @"
    |    Image preview unavailable
    |         in this terminal
    |
    |           Open with…
    |         Show in folder
    ");
    #[cfg(not(target_os = "linux"))]
    insta::assert_snapshot!(render(&mut actions, 34, 5), @"
    |    Image preview unavailable
    |         in this terminal
    |
    |         Open in Preview
    |         Show in Finder
    ");
    let _ = render(&mut actions, 34, 4);
    assert!(actions.targets.is_empty());
    let mut reveal_only = file;
    reveal_only.viewer = None;
    actions.set_local_file(Some(reveal_only));
    let _ = render(&mut actions, 34, 9);
    assert_eq!(actions.targets.len(), 1);
    assert_eq!(
        actions.targets[0].0,
        FileAction::Desktop(reveal_only, Action::Reveal)
    );
    actions.set_local_file(/*file*/ None);
    let _ = render(&mut actions, 34, 9);
    assert!(actions.targets.is_empty());
    Ok(())
}

#[cfg(windows)]
#[tokio::test]
async fn windows_files_use_notepad_only_for_text_and_reject_replacements() -> color_eyre::Result<()>
{
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("release notes.txt");
    let uri = PathUri::from_host_native_path(&path)?;
    std::fs::write(&path, "one")?;
    let original = LocalFile::inspect(&uri).await.expect("text");
    let mut actions = PathActions::default();
    actions.set_local_file(Some(original));
    let lines = actions.footer_lines(
        Vec::new(),
        Rect::new(0, 0, 45, 3),
        usize::from(actions.footer_limit()),
        &RuntimeKeymap::defaults(),
        available(&RuntimeKeymap::defaults()),
        HintFocus::Active,
    );
    insta::assert_snapshot!(ratatui::text::Text::from(lines).to_string(), @"
    o open in Notepad · f show in Explorer
    c copy path · p show path
    ");
    let next = dir.path().join("sample.cmd");
    std::fs::write(&next, "two")?;
    let command = PathUri::from_host_native_path(&next)?;
    assert_eq!(
        LocalFile::inspect(&command).await.expect("file").viewer,
        None
    );
    std::fs::rename(next, path)?;
    assert_ne!(LocalFile::inspect(&uri).await, Some(original));
    Ok(())
}
