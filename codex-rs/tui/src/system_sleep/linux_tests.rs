#![cfg(test)]
//! Exercise the same cancellable subscription and acquisition futures used by logind.

use super::*;
use crate::app_event::AppEvent;
use futures::channel::mpsc;
use futures::poll;
use pretty_assertions::assert_eq;
use std::cell::Cell;
use std::fs::File;
use tokio::time::advance;

fn inhibitor() -> OwnedFd {
    std::os::fd::OwnedFd::from(File::open("/dev/null").unwrap()).into()
}

#[tokio::test(start_paused = true)]
async fn only_voice_subscribes_and_recovers_after_disconnect_and_job_control() {
    let control = &Control::default();
    let subscriptions = &Cell::new(/*value*/ 0);
    let task = monitor(control, |generation| async move {
        subscriptions.set(subscriptions.get() + 1);
        if subscriptions.get() == 2 {
            return Err(zbus::Error::InvalidReply);
        }
        acquire(control, generation, || std::future::ready(Ok(inhibitor()))).await;
        if subscriptions.get() == 1 {
            return Ok(()); // Signal stream disconnected.
        }
        std::future::pending().await
    });
    tokio::pin!(task);
    assert!(poll!(&mut task).is_pending());
    assert_eq!(subscriptions.get(), 0);
    let voice = control.start_voice();
    assert!(poll!(&mut task).is_pending());
    assert!(control.state().held.is_none());
    for count in [2, 2, 3] {
        advance(INITIAL_RETRY).await;
        assert!(poll!(&mut task).is_pending());
        assert_eq!(subscriptions.get(), count);
    }
    assert!(control.state().held.is_some());

    control.prepare_for_job_control_suspend();
    assert!(control.state().held.is_none());
    assert!(poll!(&mut task).is_pending());
    control.resume_after_job_control_suspend();
    assert!(poll!(&mut task).is_pending());
    assert!(control.state().held.is_some());
    drop(voice);
    assert!(control.state().held.is_none());
    assert!(poll!(&mut task).is_pending());
    advance(MAX_RETRY).await;
    assert!(poll!(&mut task).is_pending());
    assert_eq!(subscriptions.get(), 4);
}

#[tokio::test(start_paused = true)]
async fn denial_keeps_sleep_notifications_without_polling_until_resume() {
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    let sender = SystemSleepSender::new(tx);
    let control = &sender.linux;
    let _voice = control.start_voice();
    let generation = control.state().generation;
    let (signals, stream) = mpsc::unbounded();
    let requests = Cell::new(/*value*/ 0);
    let task = listen(&sender, generation, stream, || async {
        requests.set(requests.get() + 1);
        if requests.get() == 1 {
            let call = zbus::Message::method("/", "Inhibit")?.build(&())?;
            let reply =
                zbus::Message::method_error(&call, "org.freedesktop.DBus.Error.AccessDenied")?
                    .build(&())?;
            return Err(reply.into());
        }
        Ok(inhibitor())
    });
    tokio::pin!(task);
    assert!(poll!(&mut task).is_pending());
    advance(MAX_RETRY * 2).await;
    assert!(poll!(&mut task).is_pending());
    assert_eq!(requests.get(), 1);
    assert!(control.state().held.is_none());
    signals.unbounded_send(Ok(true)).unwrap();
    assert!(poll!(&mut task).is_pending());
    assert!(matches!(events.try_recv(), Ok(AppEvent::SystemSleep)));
    assert!(sender.observed_at().is_some());
    signals.unbounded_send(Ok(false)).unwrap();
    assert!(poll!(&mut task).is_pending());
    assert!(control.state().held.is_some());
    signals.unbounded_send(Ok(true)).unwrap();
    assert!(poll!(&mut task).is_pending());
    assert!(control.state().held.is_some());
    assert!(matches!(events.try_recv(), Ok(AppEvent::SystemSleep)));
    advance(CLEANUP_TIMEOUT).await;
    assert!(poll!(&mut task).is_pending());
    assert!(control.state().held.is_none());
    assert_eq!(requests.get(), 2);
}

#[tokio::test(start_paused = true)]
async fn sleep_holds_inhibitor_until_voice_acknowledges_cleanup() {
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    let sender = SystemSleepSender::new(tx);
    let control = &sender.linux;
    let voice = control.start_voice();
    let generation = control.state().generation;
    let (signals, stream) = mpsc::unbounded();
    let task = listen(&sender, generation, stream, || {
        std::future::ready(Ok(inhibitor()))
    });
    tokio::pin!(task);
    assert!(poll!(&mut task).is_pending());
    signals.unbounded_send(Ok(true)).unwrap();
    assert!(poll!(&mut task).is_pending());
    assert!(matches!(events.try_recv(), Ok(AppEvent::SystemSleep)));
    assert!(control.state().held.is_some());
    drop(voice);
    assert!(control.state().held.is_none());
}

#[tokio::test(start_paused = true)]
async fn sleep_cancels_stalled_acquisition_and_stale_results_cannot_replace_a_new_call() {
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    let sender = SystemSleepSender::new(tx);
    let control = &sender.linux;
    let voice = control.start_voice();
    let generation = control.state().generation;
    let (signals, stream) = mpsc::unbounded();
    let task = listen(&sender, generation, stream, std::future::pending);
    tokio::pin!(task);
    assert!(poll!(&mut task).is_pending());
    assert!(control.state().acquiring);
    signals.unbounded_send(Ok(true)).unwrap();
    assert!(poll!(&mut task).is_pending());
    assert!(matches!(events.try_recv(), Ok(AppEvent::SystemSleep)));
    assert!(!control.state().acquiring);
    let current = Cell::new(Some(voice));
    acquire(control, generation, || async {
        drop(current.take());
        current.set(Some(control.start_voice()));
        Ok(inhibitor())
    })
    .await;
    assert!(control.state().held.is_none());
}

#[tokio::test(start_paused = true)]
async fn transient_failure_and_request_timeout_retry_with_backoff() {
    let control = Control::default();
    let _voice = control.start_voice();
    let generation = control.state().generation;
    let attempts = Cell::new(/*value*/ 0);
    let task = acquire(&control, generation, || async {
        attempts.set(attempts.get() + 1);
        match attempts.get() {
            1 => Err(zbus::Error::InvalidReply),
            2 => std::future::pending().await,
            _ => Ok(inhibitor()),
        }
    });
    tokio::pin!(task);
    assert!(poll!(&mut task).is_pending());
    assert!(!control.state().acquiring);
    advance(INITIAL_RETRY).await;
    assert!(poll!(&mut task).is_pending());
    assert!(control.state().acquiring);
    advance(Duration::from_secs(/*secs*/ 3)).await;
    assert!(poll!(&mut task).is_pending());
    assert!(!control.state().acquiring);
    advance(INITIAL_RETRY * 2).await;
    assert!(poll!(&mut task).is_ready());
    assert!(control.state().held.is_some());
}
