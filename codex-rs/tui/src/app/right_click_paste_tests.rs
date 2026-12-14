use super::*;
use crate::transcript_mode::TranscriptMode;
use pretty_assertions::assert_eq;

#[test]
fn policy_preserves_explicit_modes_and_terminal_ownership() {
    use PasteOwner::Application;
    use PasteOwner::Unknown;

    const SSH_UNAVAILABLE: &str = "Unavailable over SSH; use your terminal's paste command";
    const VSCODE_UNAVAILABLE: &str = "VS Code handles pasting; use its terminal paste command";
    const WSL_AUTO_UNAVAILABLE: &str =
        "Auto cannot identify this WSL terminal; use On or your terminal's paste command";
    const INLINE_UNAVAILABLE: &str =
        "Unavailable in inline mode; use your terminal's paste command";
    let on = if cfg!(target_os = "android") {
        Err("Unavailable on Android")
    } else {
        Ok(true)
    };
    for (platform_default, ssh, wsl, owner, on_status, auto_status) in [
        (true, false, false, Application, on, Ok(true)),
        (false, false, false, Application, on, Ok(false)),
        (
            true,
            true,
            false,
            Application,
            Err(SSH_UNAVAILABLE),
            Err(SSH_UNAVAILABLE),
        ),
        (
            true,
            false,
            false,
            PasteOwner::Terminal(VSCODE_UNAVAILABLE),
            Err(VSCODE_UNAVAILABLE),
            Err(VSCODE_UNAVAILABLE),
        ),
        (true, false, true, Unknown, on, Err(WSL_AUTO_UNAVAILABLE)),
        (true, false, true, Application, on, Ok(true)),
    ] {
        let env = PasteEnvironment {
            platform_default,
            ssh,
            wsl,
            owner,
        };
        assert_eq!(
            [
                RightClickPaste::Off,
                RightClickPaste::On,
                RightClickPaste::Auto
            ]
            .map(|mode| env.status(mode, TranscriptMode::Owned)),
            [Ok(false), on_status, auto_status]
        );
    }

    let env = PasteEnvironment {
        platform_default: true,
        ssh: false,
        wsl: false,
        owner: Application,
    };
    assert_eq!(
        [RightClickPaste::Off, RightClickPaste::On]
            .map(|mode| env.status(mode, TranscriptMode::Terminal)),
        [Ok(false), Err(INLINE_UNAVAILABLE)]
    );
}

#[tokio::test]
async fn pending_primary_paste_survives_release_but_not_other_input() {
    let mut app = crate::app::test_support::make_test_app().await;
    for (kind, keep) in [
        (MouseEventKind::Up(MouseButton::Middle), true),
        (MouseEventKind::Moved, true),
        (MouseEventKind::Down(MouseButton::Middle), true),
        (MouseEventKind::Down(MouseButton::Left), false),
        (MouseEventKind::Up(MouseButton::Right), false),
        (MouseEventKind::ScrollDown, false),
    ] {
        app.pending_right_click_paste = Some(PendingPaste {
            target: (
                None,
                crate::bottom_pane::ClipboardPasteTarget::Draft(
                    String::new(),
                    crate::bottom_pane::TextArea::new().edit_target(),
                ),
            ),
            source: PasteSource::Primary,
            shortcut: None,
            image_error: None,
            request: Arc::new(()),
        });
        app.invalidate_right_click_paste(&TuiEvent::Mouse(MouseEvent {
            kind,
            column: 0,
            row: 0,
            modifiers: crossterm::event::KeyModifiers::NONE,
        }));
        assert_eq!(app.pending_right_click_paste.is_some(), keep);
    }
}

#[cfg(not(target_os = "android"))]
#[tokio::test]
async fn keyboard_guide_modifier_preserves_pending_right_click_paste() -> Result<()> {
    use crate::clipboard_copy::CopyFormat;
    use crate::clipboard_copy::CopyStatus;
    use crossterm::event::ModifierKeyCode;

    let mut app = crate::app::test_support::make_test_app().await;
    app.local_settings.transcript_mode = TranscriptMode::Owned;
    app.local_settings.tui.right_click_paste = RightClickPaste::On;
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    for key in [KeyCode::Char('?'), KeyCode::Tab] {
        app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(key.into()))
            .await?;
    }
    assert!(app.shortcut_guide_owns_input(&tui));
    assert!(app.chat_widget.shortcut_guide_is_keyboard());

    let frames = tui.frame_requester();
    assert!(matches!(
        tui.clipboard
            .copy(Arc::from("pasted draft"), CopyFormat::Markdown, frames),
        Ok(CopyStatus::Pending(_)),
    ));
    assert_eq!(
        tui.clipboard.poll().map(|(_, result)| result),
        Some(&Ok(CopyStatus::Confirmed)),
    );
    app.start_clipboard_text_paste(
        &mut tui,
        PasteSource::Clipboard,
        /*shortcut*/ None,
        /*image_error*/ None,
    );
    assert!(app.pending_right_click_paste.is_some());

    let shift = KeyEvent::new(
        KeyCode::Modifier(ModifierKeyCode::LeftShift),
        KeyModifiers::SHIFT,
    );
    app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(shift))
        .await?;
    assert!(app.pending_right_click_paste.is_some());
    assert!(app.chat_widget.composer_is_empty());
    app.handle_tui_event(&mut tui, &mut server, TuiEvent::Draw)
        .await?;
    assert!(app.pending_right_click_paste.is_none());
    assert_eq!(app.chat_widget.composer_text_with_pending(), "pasted draft");
    assert!(!app.chat_widget.shortcut_overlay_visible());
    tui.set_owned_screen(/*owned*/ false)?;
    server.shutdown().await?;
    Ok(())
}
