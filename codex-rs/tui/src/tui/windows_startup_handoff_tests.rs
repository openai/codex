#![cfg(test)]
//! Exercise a provider selection with input owned by the Windows console reader.
use super::InputConsole;
use crate::startup_draft::StartupDraftInitialScreen;
use crate::startup_draft::StartupDraftPump;
use crate::startup_draft::StartupDraftSessionAction;
use crate::tui::TerminalHandoff;
use crate::tui::Tui;
use crate::tui::discard_pending_terminal_input;
use crate::tui::test_support::make_test_tui;
use crossterm::event::KeyCode;
use pretty_assertions::assert_eq;
use std::io;
use std::time::Duration;

async fn read_keys(tui: &mut Tui, draft: &mut StartupDraftPump, millis: u64) {
    let settle = tokio::time::sleep(Duration::from_millis(millis));
    draft.run_until(tui, settle).await.unwrap();
    draft.flush_pending_events(tui).await.unwrap();
}

pub(super) fn startup_pump(tui: &Tui) -> StartupDraftPump {
    StartupDraftPump::new(
        tui,
        StartupDraftInitialScreen::Composer,
        StartupDraftSessionAction::New,
    )
}

#[tokio::test(flavor = "current_thread")]
async fn provider_confirmation_cannot_submit_the_startup_draft() {
    let Some(console) = InputConsole::framed(
        "startup_handoff_tests::provider_confirmation_cannot_submit_the_startup_draft",
    ) else {
        return;
    };
    let mut tui = make_test_tui().unwrap();
    let mut draft = startup_pump(&tui);
    console.inject("\x1b[200~draft\x1b[201~");
    read_keys(&mut tui, &mut draft, /*millis*/ 150).await;
    assert!(!draft.take_submission_intent());
    let confirmation = draft
        .with_picker(&mut tui, || async {
            discard_pending_terminal_input()?;
            // Predecode both confirmations so the raw console flush cannot
            // mask a stale Enter in the reader's queue.
            console.inject("\r\r");
            let timeout = Duration::from_secs(/*secs*/ 1);
            assert!(crossterm::event::prepare_windows_input_handoff(timeout)?);
            loop {
                assert!(crossterm::event::poll(timeout)?);
                if let Some(key) = crossterm::event::read()?.as_key_press_event() {
                    break Ok::<_, io::Error>(key.code);
                }
            }
        })
        .await
        .unwrap();
    assert_eq!(confirmation, KeyCode::Enter);
    read_keys(&mut tui, &mut draft, /*millis*/ 150).await;
    // Editing clears pending submission, so check it before injecting a new key.
    assert!(
        !draft.take_submission_intent(),
        "picker confirmation submitted the startup draft"
    );
    console.inject("z");
    read_keys(&mut tui, &mut draft, /*millis*/ 100).await;
    assert_eq!(draft.take_draft().text, "draftz");
}

#[tokio::test(flavor = "current_thread")]
async fn picker_waits_for_a_paste_in_progress() {
    let Some(console) =
        InputConsole::framed("startup_handoff_tests::picker_waits_for_a_paste_in_progress")
    else {
        return;
    };
    let mut tui = make_test_tui().unwrap();
    let mut draft = startup_pump(&tui);
    console.inject("\x1b[200~first\n");
    // Complete the frame only after the handoff has yielded to the draft.
    let (result, ()) = tokio::join!(biased;
        draft.with_picker(&mut tui, || async { discard_pending_terminal_input() }),
        async { console.inject("last\x1b[201~x") },
    );
    result.unwrap();
    assert!(!draft.take_submission_intent());
    assert_eq!(draft.take_draft().text, "first\nlastx");
}

#[tokio::test(flavor = "current_thread")]
async fn picker_preserves_a_paste_decoded_after_the_draft_flush() {
    let Some(console) = InputConsole::framed(
        "startup_handoff_tests::picker_preserves_a_paste_decoded_after_the_draft_flush",
    ) else {
        return;
    };
    let mut tui = make_test_tui().unwrap();
    let mut draft = startup_pump(&tui);
    tui.pause_events();
    console.inject("\x1b[200~queued draft\x1b[201~");
    assert!(
        crossterm::event::prepare_windows_input_handoff(Duration::from_secs(/*secs*/ 1)).unwrap()
    );
    // The console is empty, but the event is waiting in Crossterm.
    console.assert_batch_decoded();
    assert_eq!(
        tui.pause_for_handoff(TerminalHandoff::Picker)
            .unwrap_err()
            .kind(),
        io::ErrorKind::WouldBlock
    );
    draft
        .with_picker(&mut tui, || async { discard_pending_terminal_input() })
        .await
        .unwrap();
    assert!(!draft.take_submission_intent());
    assert_eq!(draft.take_draft().text, "queued draft");
}

#[tokio::test(flavor = "current_thread")]
async fn unfinished_paste_cannot_open_the_picker() {
    let Some(console) =
        InputConsole::framed("startup_handoff_tests::unfinished_paste_cannot_open_the_picker")
    else {
        return;
    };
    let mut tui = make_test_tui().unwrap();
    let mut draft = startup_pump(&tui);
    console.inject("\x1b[200~first\n");
    tokio::time::pause();
    let (result, ()): (io::Result<()>, ()) = tokio::join!(biased;
        draft.with_picker(&mut tui, || async { panic!("picker received a partial paste") }),
        tokio::time::advance(Duration::from_secs(/*secs*/ 31)),
    );
    tokio::time::resume();
    let error = result.unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    insta::assert_snapshot!(error.to_string(), @"Timed out waiting for terminal input to finish. Restart Codex and paste after startup.");
    console.inject("last\x1b[201~");
    read_keys(&mut tui, &mut draft, /*millis*/ 100).await;
    assert_eq!(draft.take_draft().text, "first\nlast");
}

#[tokio::test(flavor = "current_thread")]
async fn picker_honors_escape_cancelling_an_earlier_submission() {
    let Some(console) = InputConsole::framed(
        "startup_handoff_tests::picker_honors_escape_cancelling_an_earlier_submission",
    ) else {
        return;
    };
    let mut tui = make_test_tui().unwrap();
    let mut draft = startup_pump(&tui);
    console.inject("\x1b[200~draft\x1b[201~\r");
    read_keys(&mut tui, &mut draft, /*millis*/ 150).await;
    assert!(draft.take_submission_intent());
    console.inject("\r");
    read_keys(&mut tui, &mut draft, /*millis*/ 50).await;

    // A standalone Escape can expire during the last input check. The
    // picker must leave the decoded cancellation with the startup draft.
    tui.pause_events();
    console.inject("\x1b");
    assert!(
        crossterm::event::prepare_windows_input_handoff(Duration::from_secs(/*secs*/ 1)).unwrap()
    );
    draft
        .with_picker(&mut tui, || async { discard_pending_terminal_input() })
        .await
        .unwrap();
    assert!(!draft.take_submission_intent());
    assert_eq!(draft.take_draft().text, "draft");
}
