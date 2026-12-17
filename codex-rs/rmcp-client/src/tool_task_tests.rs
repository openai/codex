//! Poll pacing and task deadlines on the accepting transport.

use super::*;
use crate::request_error_code;
use crate::rmcp_client::ElicitationPauseState;
use pretty_assertions::assert_eq;
use rmcp::model::ClientConfig;
use rmcp::service::serve_directly;
use tokio::io::AsyncReadExt;

#[test]
fn polling_backs_off_until_the_server_supplies_an_interval() {
    let mut schedule = PollSchedule::default();
    let mut task = Task::default();
    let seconds: Vec<_> = (0..7)
        .map(|_| schedule.next_delay(&task, Duration::ZERO).as_secs())
        .collect();
    assert_eq!(seconds, [1, 2, 4, 8, 16, 30, 30]);
    let millis = [Some(17), None, Some(0), None, Some(120_000), None].map(|hint| {
        task.poll_interval_ms = hint;
        schedule.next_delay(&task, Duration::ZERO).as_millis()
    });
    assert_eq!(millis, [17, 17, 100, 100, 120_000, 120_000]);
}

#[test]
fn fallback_polls_before_expiry_and_tracks_revised_ttl_from_creation() {
    let mut schedule = PollSchedule::default();
    let task = Task::default().with_ttl_ms(400);
    let first = schedule.next_delay(&task, Duration::ZERO);
    // The result is available at 100 ms and disappears at 400 ms.
    assert!((100..400).contains(&first.as_millis()));
    let near_expiry = Duration::from_millis(/*millis*/ 350);
    assert_eq!(schedule.next_delay(&task, near_expiry).as_millis(), 25);
    let expired = Duration::from_millis(/*millis*/ 400);
    assert_eq!(schedule.next_delay(&task, expired).as_secs(), 4);

    let mut schedule = PollSchedule::default();
    let task = Task::default().with_ttl_ms(10_000);
    let first = schedule.next_delay(&task, Duration::ZERO);
    let task = task.with_ttl_ms(1_400);
    assert_eq!(schedule.next_delay(&task, first).as_millis(), 200);
    let task = task.with_poll_interval_ms(750);
    assert_eq!(schedule.next_delay(&task, first).as_millis(), 750);
}

#[tokio::test(start_paused = true)]
async fn task_waits_end_on_transport_eof_or_a_blocked_rpc() -> anyhow::Result<()> {
    for eof in [true, false] {
        let inputs = ElicitationClientService::new(
            ClientConfig::default(),
            Box::new(|_, _| panic!("unexpected elicitation")),
            ElicitationPauseState::new(),
        );
        let (client, mut server) = tokio::io::duplex(/*max_buf_size*/ 1);
        let task = Box::new(PendingTask {
            service: Arc::new(serve_directly(
                inputs.clone(),
                client,
                /*peer_info*/ None,
            )),
            inputs,
            meta: None,
            caps: RequestMetaObject::new(),
            task: Task::default().with_poll_interval_ms(if eof { 600_000 } else { 1 }),
            oauth: None,
            cancellation: TaskCancellation::register(|| async {}),
        });
        let shutdown = CancellationToken::new();
        let result = task.finish(
            Some(Duration::from_secs(/*secs*/ 1)),
            &shutdown,
            /*on_progress*/ None,
        );
        tokio::pin!(result);
        let expected = if eof {
            assert!(futures::poll!(&mut result).is_pending());
            drop(server);
            "transport_closed"
        } else {
            // Leave the rest of the request and any cancellation write blocked.
            tokio::select! {
                early = &mut result => panic!("poll finished before the write: {early:?}"),
                byte = server.read_u8() => { byte?; }
            }
            "request_timeout"
        };
        let error = tokio::time::timeout(Duration::from_secs(/*secs*/ 2), result)
            .await?
            .unwrap_err();
        assert_eq!(request_error_code(&error), Some(expected));
    }
    Ok(())
}
