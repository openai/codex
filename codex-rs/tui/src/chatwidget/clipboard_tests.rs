#![cfg(test)]

use super::*;
use crate::chatwidget::tests::helpers::drain_insert_history;
use crate::chatwidget::tests::helpers::make_chatwidget_manual_with_sender;
use crate::chatwidget::tests::helpers::render_bottom_popup;
use crate::clipboard_paste::image_job::Progress;
use itertools::Itertools;
use pretty_assertions::assert_eq;

fn pending(chat: &mut ChatWidget, deadline: Instant) -> std::sync::mpsc::Sender<Progress> {
    let (job, complete) = ImageJob::new(deadline);
    chat.start_image_paste(ClipboardPasteContext::Composer, |_| Ok(job));
    complete
}

#[tokio::test]
async fn image_job_typing_submission_timeout_and_stale_completion() {
    let (mut chat, _sender, mut events, _ops) = make_chatwidget_manual_with_sender().await;
    let hint = |chat: &ChatWidget| {
        let view = render_bottom_popup(chat, /*width*/ 80);
        view.lines().last().unwrap().trim().to_owned()
    };
    chat.apply_external_edit("before ".into());
    let complete = pending(&mut chat, Instant::now() + Duration::from_secs(/*secs*/ 30));
    chat.handle_key_event(KeyCode::Char('x').into());
    chat.handle_key_event(KeyCode::Backspace.into());
    insta::assert_snapshot!(hint(&chat), @"Paste pending.");
    chat.handle_key_event(KeyCode::Enter.into());
    insta::assert_snapshot!(hint(&chat), @"Paste pending. Review the draft before sending.");
    chat.handle_paste("after".into());
    assert_eq!(chat.composer_text_with_pending(), "before after");
    let staged = tempfile::NamedTempFile::new().unwrap().into_temp_path();
    let accepted_path = staged.to_path_buf();
    complete.send(Progress::Writing(staged)).unwrap();
    complete.send(Progress::Done(Ok(()))).unwrap();
    chat.finish_image_paste(&TuiEvent::Draw, /*visible*/ true);
    assert!(!hint(&chat).contains("Paste pending"));
    assert_eq!(chat.composer_text_with_pending(), "before [Image #1]after");
    chat.handle_paste("!".into());
    assert_eq!(chat.composer_text_with_pending(), "before [Image #1]after!");

    for event in [TuiEvent::FocusLost, TuiEvent::Draw] {
        let complete = pending(&mut chat, Instant::now() + Duration::from_secs(/*secs*/ 30));
        assert_eq!(hint(&chat), "Paste pending.");
        let staged = tempfile::NamedTempFile::new().unwrap().into_temp_path();
        let discarded_path = staged.to_path_buf();
        complete.send(Progress::Writing(staged)).unwrap();
        if matches!(event, TuiEvent::Draw) {
            chat.apply_external_edit("new draft".into());
        }
        chat.finish_image_paste(&event, /*visible*/ true);
        assert!(complete.send(Progress::Done(Ok(()))).is_err());
        assert!(!hint(&chat).contains("Paste pending"));
        assert!(!discarded_path.exists());
    }

    let _complete = pending(&mut chat, Instant::now());
    chat.finish_image_paste(&TuiEvent::Draw, /*visible*/ true);
    assert!(!hint(&chat).contains("Paste pending"));
    let messages = drain_insert_history(&mut events);
    insta::assert_snapshot!(messages.iter().flatten().join("\n"), @"■ Failed to paste image: clipboard image read timed out");
    assert_eq!(chat.composer_text_with_pending(), "new draft");
    assert!(accepted_path.exists());
    chat.app_event_tx.pasted_images.clear();
    assert!(!accepted_path.exists());
}
