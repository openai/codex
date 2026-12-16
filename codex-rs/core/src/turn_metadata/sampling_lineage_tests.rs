#![cfg(test)]

use super::*;
use pretty_assertions::assert_eq;

fn message(sequence: u64) -> ResponseItemEnvelope {
    let mut item = ResponseItemEnvelope::new(ResponseItem::AgentMessage {
        id: None,
        author: "/root/worker".into(),
        recipient: "/root".into(),
        content: Vec::new(),
        internal_chat_message_metadata_passthrough: None,
    });
    item.metadata.get_or_insert_default().history_sequence = Some(sequence);
    item
}

#[test]
fn rejects_wrong_lengths_and_non_hex_payloads() {
    assert!(!supported_response_id(&format!("resp_{}", "a".repeat(124))));
    assert!(!supported_response_id(&format!(
        "resp_sk-{}",
        "a".repeat(29)
    )));
}

#[test]
fn many_reports_keep_all_sources_newest_first() {
    let mut pending = PendingReports::default();
    let input: Vec<_> = (1..=156).map(message).collect();
    for i in 0..156 {
        pending.record(i + 1, Some(&format!("resp_{:032x}", i.min(139))));
    }
    assert_eq!(
        pending.prepare(&Source::First, &input).0,
        Some((0..140).rev().map(|i| format!("resp_{i:032x}")).collect())
    );
}

#[test]
fn compaction_retires_dropped_mail_and_preserves_surviving_overflow() {
    let mut pending = PendingReports::default();
    const REPORT: &str = "resp_11111111111111111111111111111111";
    let overflow = MAX_PENDING_MESSAGES as u64 + 1;
    for sequence in 1..=overflow + 1 {
        pending.record(sequence, Some(REPORT));
    }
    let input = [message(/*sequence*/ 1), message(overflow)];
    pending.retain(&input);
    assert_eq!(
        pending.prepare(&Source::First, &input[..1]).0,
        Some(vec![REPORT.into()])
    );
    let (ids, matched) = pending.prepare(&Source::First, &input);
    assert_eq!(ids, None);
    pending.retire(&matched);
    assert!(pending.0.is_empty());
    assert_eq!(pending.prepare(&Source::First, &input).0, Some(Vec::new()));
}

#[test]
fn restored_mail_is_unknown_even_after_partial_output() {
    let mut history = [message(/*sequence*/ 1), message(/*sequence*/ 2)];
    history[1]
        .metadata
        .get_or_insert_default()
        .sampled_through_sequence = Some(1);
    let mut pending = Arc::<PendingReports>::default();
    pending.record_unknown(&history, Some("/root"));
    for prompt in [&history[..1], &history[..]] {
        let (ids, matched) = pending.prepare(&Source::First, prompt);
        assert_eq!(ids, None);
        Arc::make_mut(&mut pending).retire(&matched);
    }
    assert_eq!(
        pending.prepare(&Source::First, &history).0,
        Some(Vec::new())
    );
}

#[test]
fn abandonment_and_rebuilt_prompts_keep_only_unconsumed_reports() {
    const A: &str = "resp_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const C: &str = "resp_cccccccccccccccccccccccccccccccc";
    const X: &str = "resp_11111111111111111111111111111111";
    const Y: &str = "resp_22222222222222222222222222222222";
    let lineage = SamplingLineage::default();
    let mut pending = PendingReports::default();
    let items = [message(/*sequence*/ 1), message(/*sequence*/ 2)];
    pending.record(/*sequence*/ 1, Some(X));
    pending.record(/*sequence*/ 2, Some(Y));

    let first = lineage.begin_step();
    assert_eq!(pending.prepare(&first, &[]).0, Some(vec![]));
    let next = lineage.begin_step();
    assert_eq!(pending.prepare(&next, &[]).0, None);
    assert_eq!(pending.prepare(&next, &items[..1]).0, Some(vec![X.into()]));
    lineage.accept(SampleResult::Completed(A.into(), vec![]));

    // Abandon B. C retries with Y instead of X. Only Y is consumed.
    let b = lineage.begin_step();
    assert_eq!(
        pending.prepare(&b, &items[..1]).0,
        Some(vec![A.into(), X.into()])
    );
    assert_eq!(lineage.completed_response_id(), None);
    let c = lineage.begin_step();
    assert_eq!(
        pending.prepare(&c, &items[..1]).0,
        Some(vec![A.into(), X.into()])
    );
    let (ids, matched) = pending.prepare(&c, &items[1..]);
    assert_eq!(ids, Some(vec![A.into(), Y.into()]));
    pending.retire(&matched);
    lineage.accept(SampleResult::Completed(C.into(), matched));
    assert_eq!(lineage.completed_response_id().as_deref(), Some(C));
    assert_eq!(
        pending.prepare(&lineage.begin_step(), &items).0,
        Some(vec![C.into(), X.into()])
    );
}
