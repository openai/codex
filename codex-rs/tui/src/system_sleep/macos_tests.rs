#![cfg(test)]
//! Exercise notification delivery independently of host power settings.

use super::*;
use pretty_assertions::assert_eq;
use tokio::io::AsyncWriteExt;
use tokio::net::unix::pipe::pipe;
use tokio::sync::mpsc;

#[tokio::test]
async fn power_changes_latch_only_the_first_sleep_in_the_current_call() {
    let (tx, mut events) = mpsc::unbounded_channel();
    let sender = SystemSleepSender::new(tx);
    let start = sender.begin_active_session();
    let previous = start - Duration::from_secs(/*secs*/ 1);
    let (mut writer, reader) = pipe().unwrap();
    let mut times = [None, Some(previous), Some(start), Some(start)].into_iter();
    for token in 0..times.len() {
        writer.write_u32(token as u32).await.unwrap();
    }
    drop(writer);
    listen(sender.clone(), reader, || times.next().unwrap()).await;
    assert_eq!(times.len(), 0);
    assert_eq!(sender.observed_at(), Some(start));
    assert!(matches!(events.try_recv(), Ok(AppEvent::SystemSleep)));
    assert!(events.try_recv().is_err());
}

#[test]
fn stopped_tui_can_reconcile_sleep_before_a_queued_wakeup() {
    let (tx, _events) = mpsc::unbounded_channel();
    let sender = SystemSleepSender::new(tx);
    let start = sender.begin_active_session();
    // A transport error runs first after fg. Sleep happened while we were stopped.
    assert!(observe(&mut sender.state(), || Some(start)));
    assert_eq!(sender.observed_at(), Some(start));
    // A notification from the old call cannot stop a new one.
    let next = sender.begin_active_session();
    let stale = next - Duration::from_secs(/*secs*/ 1);
    assert!(!observe(&mut sender.state(), || Some(stale)));
    assert_eq!(sender.state().first, None);
}
