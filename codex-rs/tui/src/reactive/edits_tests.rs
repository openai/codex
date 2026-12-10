#![cfg(test)]

use super::Edits;
use super::Saved;
use crate::tui::FrameRequester;
use pretty_assertions::assert_eq;
use tokio::sync::mpsc;
use tokio::sync::oneshot;

fn receipts() -> (impl Fn(Saved) + Clone, mpsc::UnboundedReceiver<Saved>) {
    let (tx, rx) = mpsc::unbounded_channel();
    (move |saved| tx.send(saved).unwrap(), rx)
}

#[tokio::test]
async fn superseded_errors_stay_hidden_and_the_latest_error_restores_confirmed_state() {
    let (frames, redraws) = FrameRequester::test_channel();
    let mut edits = Edits::new(Some("original"), frames, /*previous*/ None);
    let (notify, mut rx) = receipts();
    let (release, blocked) = oneshot::channel();

    edits.set(
        "first",
        |_| async {
            blocked.await.unwrap();
            Err("superseded".into())
        },
        notify.clone(),
    );
    edits.set("latest", |_| async { Err("offline".into()) }, notify);
    edits.observe(Some("from another client"));
    assert_eq!(edits.value(), Some(&"latest"));
    assert_eq!(redraws.len(), 2);
    release.send(()).unwrap();
    assert_eq!(edits.finish(rx.recv().await.unwrap()), None);
    assert_eq!(edits.value(), Some(&"latest"));
    assert_eq!(
        edits.finish(rx.recv().await.unwrap()),
        Some(Err(("latest", "offline".into())))
    );
    assert_eq!(edits.value(), Some(&"from another client"));
    assert_eq!(redraws.len(), 3);
}

#[tokio::test]
async fn title_rollback_respects_server_updates_and_delayed_echoes() {
    let success = Some(Ok(()));
    let failure = Some(Err("offline"));
    // Updates on either side of the first write's receipt, with an optional second write.
    for (second, before, after, expected) in [
        (None, &["first", "newer"][..], &[][..], "newer"),
        (failure, &["first", "newer"], &[], "newer"),
        (failure, &["automatic"], &["first"], "first"),
        (success, &["first"], &[], "latest"),
        (success, &["external"], &[], "latest"),
        (success, &[], &["first"], "latest"),
        (success, &[], &["newer", "first"], "newer"),
    ] {
        let frames = FrameRequester::test_dummy();
        let mut edits = Edits::new(Some("original"), frames, /*previous*/ None);
        let (notify, mut rx) = receipts();
        edits.set("first", |_| async { Ok(()) }, notify.clone());
        if let Some(result) = second {
            let write = async move { result.map_err(str::to_owned) };
            edits.set("latest", |_| write, notify);
        }
        for &name in before {
            edits.observe(Some(name));
        }
        let first = edits.finish(rx.recv().await.unwrap());
        assert_eq!(first, second.is_none().then_some(Ok(())));
        if let Some(result) = second {
            let receipt = rx.recv().await.unwrap();
            for &name in after {
                edits.observe(Some(name));
            }
            assert_eq!(edits.value(), Some(&"latest"));
            let result = result.map_err(|error| ("latest", error.to_owned()));
            assert_eq!(edits.finish(receipt), Some(result));
        }
        assert_eq!(edits.value(), Some(&expected));
    }
}
