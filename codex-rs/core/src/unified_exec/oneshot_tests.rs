#![cfg(test)]

use super::*;
use crate::unified_exec::process_tests::Cleanup;
use crate::unified_exec::process_tests::remote_process_with_cleanup;
use codex_exec_server::WriteStatus;
use pretty_assertions::assert_eq;

#[tokio::test(start_paused = true)]
async fn dropping_a_published_one_shot_uses_normal_termination() {
    let (process, mut observed) = remote_process_with_cleanup(
        WriteStatus::Accepted,
        /*terminate_error*/ None,
        /*sandbox_type*/ None,
    )
    .await;
    let process = Arc::new(process);
    let slot = OnceLock::new();
    let completion = Completion {
        timeout: Duration::from_secs(1),
        timed_out: false,
        process: &slot,
    };
    completion.publish_process(&process);
    drop(process);

    drop(slot.into_inner().expect("one-shot should own the process"));
    assert_eq!(observed.recv().await, Some(Cleanup::Terminate));
    assert_eq!(observed.recv().await, None);
}
