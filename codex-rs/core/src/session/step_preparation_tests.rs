//! Checks preparation timing offsets and correlation across independent captures.
#![cfg(test)]

use super::make_session_and_context;
use crate::session::DeferredPreparation;
use crate::session::PendingPreparation;
use crate::session::PreparationId;
use crate::session::StepPreparationTiming;
use pretty_assertions::assert_eq;
use std::sync::Arc;
use std::time::Instant;
use tokio_util::sync::CancellationToken;

#[test]
fn step_preparation_timing_separates_parallel_work_and_resume() {
    let started = Instant::now();
    let at = |us| started + std::time::Duration::from_micros(us);
    for (instructions, tools) in [(9000, 3000), (3000, 9000), (3000, 3000)] {
        let expected = [instructions, tools, 9100, 9600];
        let timing = StepPreparationTiming {
            started,
            instructions: at(instructions),
            tools: at(tools),
            joined: at(9100),
        };
        assert_eq!(timing.offsets(at(9600)), expected);
        let candidate = DeferredPreparation {
            id: uuid::Uuid::nil(),
            timing,
            available: at(9200),
        };
        // After a 1 s model wait, retention still takes 400 us on both paths.
        assert_eq!(
            candidate.summary(at(1_009_200), at(1_009_600)),
            (1_000_000, expected)
        );
    }
}

pub(super) fn capture_preparation_logs()
-> std::io::Result<(tempfile::NamedTempFile, tracing::subscriber::DefaultGuard)> {
    let capture = tempfile::NamedTempFile::new()?;
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_span_events(tracing_subscriber::fmt::format::FmtSpan::NEW)
        .with_ansi(false)
        .with_writer(Arc::new(capture.reopen()?))
        .finish();
    Ok((capture, tracing::subscriber::set_default(subscriber)))
}

#[tokio::test]
async fn step_preparation_ids_distinguish_reused_turn_ids() -> anyhow::Result<()> {
    let (session, mut turn) = make_session_and_context().await;
    let session = Arc::new(session);
    turn.sub_id = "auto-compact-0".to_owned();
    let turn = Arc::new(turn);
    let (capture, _guard) = capture_preparation_logs()?;
    let cancel = CancellationToken::new();
    let first = session
        .capture_step_context(Arc::clone(&turn), &cancel)
        .await?;
    // A synchronous subscriber finishes before the caller can select the candidate.
    let speculative = {
        let (tx, writes) = std::sync::mpsc::channel();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || {
                let _ = tx.send(Instant::now());
                std::io::sink()
            })
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        let candidate = session
            .capture_speculative_step_context(Arc::clone(&turn), &cancel)
            .await?;
        let last_write = writes.try_iter().last().expect("candidate timing");
        assert!(
            candidate
                .extension_data
                .get::<PendingPreparation>()
                .unwrap()
                .get()
                .unwrap()
                .available
                >= last_write
        );
        candidate
    };
    let second = session.capture_step_context(turn, &cancel).await?;
    let (next, _) = session
        .new_turn_with_sub_id(
            "auto-compact-0".into(),
            Default::default(),
            Default::default(),
        )
        .await?;
    let reset = session.capture_step_context(next, &cancel).await?;
    // A resumed thread can reuse an internal turn ID outside a task-owned turn span.
    let ids = [&first, &speculative, &second, &reset]
        .map(|step| step.extension_data.get::<PreparationId>().unwrap().0);
    assert_eq!(std::collections::HashSet::from(ids).len(), 4);
    session.set_last_known_step_context(&speculative).await;
    for step in [&reset, &first] {
        session
            .build_world_state_for_step(step, /*new_window*/ true)
            .await?;
    }
    let logs = std::fs::read_to_string(capture.path())?;
    // A standalone capture and a selected candidate can both lack an active turn.
    for id in [ids[0], ids[1]] {
        let summary = logs
            .lines()
            .find(|line| {
                line.contains("step_preparation_us")
                    && line.contains(&format!("preparation_id={id}"))
            })
            .unwrap();
        assert!(summary.contains("retained=false"));
        assert_timing_fields(summary, "resumed_us");
    }
    for id in [ids[0], ids[3]] {
        for event in [
            "step_context.capture",
            "step_preparation_us",
            "world_state.build",
        ] {
            assert!(
                logs.lines().any(|line| {
                    line.contains(event)
                        && line.contains(&format!("thread_id={}", session.thread_id))
                        && line.contains("turn_id=auto-compact-0")
                        && line.contains(&format!("preparation_id={id}"))
                }),
                "missing {event} IDs for {id}"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn step_preparation_for_token_budget_reset_is_visible_without_retention() -> anyhow::Result<()>
{
    let (session, mut turn) = make_session_and_context().await;
    let session = Arc::new(session);
    turn.sub_id = "reset".to_owned();
    let (capture, _guard) = capture_preparation_logs()?;
    let step = session
        .capture_speculative_step_context(Arc::new(turn), &CancellationToken::new())
        .await?;
    let id = step.extension_data.get::<PreparationId>().unwrap().0;
    let world = session
        .build_world_state_for_step(&step, /*new_window*/ true)
        .await?;
    crate::compact_token_budget::run_inline_auto_compact_task(session, step, Arc::new(world))
        .await?;
    let logs = std::fs::read_to_string(capture.path())?;
    let key = format!("preparation_id={id}");
    for event in ["candidate_preparation_us", "world_state.build"] {
        assert!(
            logs.lines()
                .any(|line| line.contains(event) && line.contains(&key)),
            "missing {event}"
        );
    }
    assert!(!logs.contains("step_preparation_us"));
    let candidate = logs
        .lines()
        .find(|line| line.contains("candidate_preparation_us"))
        .unwrap();
    assert_timing_fields(candidate, "prepared_us");
    Ok(())
}

fn assert_timing_fields(line: &str, end: &str) {
    let [instructions, tools, joined, finished] = ["instructions_us", "tools_us", "joined_us", end]
        .map(|field| {
            let key = format!("{field}=");
            line.split_whitespace()
                .find_map(|word| word.strip_prefix(&key))
                .unwrap_or_else(|| panic!("missing {field}"))
                .parse::<u64>()
                .unwrap()
        });
    assert!(instructions.max(tools) <= joined && joined <= finished);
}
