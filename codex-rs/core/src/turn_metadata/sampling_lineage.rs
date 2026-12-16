//! Direct dependencies for inference replay. Only an accepted sample consumes mail.
//! The prompt's existing history sequences identify deliveries across compaction.

use codex_history::ResponseItemEnvelope;
use codex_protocol::models::ResponseItem;
use indexmap::IndexSet;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;

// Keep at most this many IDs. Excess mail retains only its sequence until
// consumed or compacted, so the list stays unknown for affected prompts.
const MAX_PENDING_MESSAGES: usize = 1024;

/// Only forward known Responses ID formats to a subsequent request.
pub(crate) fn supported_response_id(id: &str) -> bool {
    id.strip_prefix("resp_").is_some_and(|suffix| {
        matches!(suffix.len(), 32 | 48 | 50)
            && suffix
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// Each entry belongs to one retained, unread input. Unknown sources invalidate
/// the entire list for the prompt that first uses them.
#[derive(Clone, Default)]
pub(crate) struct PendingReports(HashMap<u64, Option<String>>);

fn mail(item: &ResponseItemEnvelope) -> Option<(u64, &str)> {
    let ResponseItem::AgentMessage { recipient, .. } = &item.item else {
        return None;
    };
    Some((item.metadata.as_ref()?.history_sequence?, recipient))
}

impl PendingReports {
    pub(crate) fn record(&mut self, sequence: u64, source: Option<&str>) {
        let source =
            source.filter(|id| self.0.len() < MAX_PENDING_MESSAGES && supported_response_id(id));
        self.0.insert(sequence, source.map(str::to_owned));
    }

    /// Native forks can exclude mail addressed to the original agent. Hosted
    /// agents do not necessarily expose their path to Core.
    pub(crate) fn record_unknown(
        self: &mut Arc<Self>,
        items: &[ResponseItemEnvelope],
        recipient: Option<&str>,
    ) {
        let mut messages = items
            .iter()
            .filter_map(mail)
            .filter(|(_, to)| recipient.is_none_or(|recipient| recipient == *to))
            .map(|(seq, _)| (seq, None))
            .peekable();
        if messages.peek().is_some() {
            Arc::make_mut(self).0.extend(messages);
        }
    }

    pub(crate) fn retain(&mut self, history: &[ResponseItemEnvelope]) {
        if !self.0.is_empty() {
            let mut old = std::mem::take(&mut self.0);
            self.0 = history
                .iter()
                .filter_map(mail)
                .filter_map(|(seq, _)| old.remove_entry(&seq))
                .collect();
        }
    }

    pub(crate) fn retire(&mut self, matched: &[u64]) {
        for sequence in matched {
            self.0.remove(sequence);
        }
    }

    pub(crate) fn prepare(
        &self,
        previous: &Source,
        input: &[ResponseItemEnvelope],
    ) -> (Option<Vec<String>>, Vec<u64>) {
        let matched: Vec<_> = input
            .iter()
            .rev()
            .filter_map(mail)
            .filter_map(|(seq, _)| self.0.contains_key(&seq).then_some(seq))
            .take(self.0.len())
            .collect();
        let previous = match previous {
            Source::First => None,
            Source::Abandoned if !matched.is_empty() => None,
            Source::Known(id) => Some(id),
            Source::Abandoned | Source::Unknown => return (None, matched),
        };
        if matched.is_empty() {
            return (Some(previous.into_iter().cloned().collect()), matched);
        }
        // A single unknown source invalidates the list, but acceptance still
        // consumes every matched delivery, including duplicates of one ID.
        let ids = previous
            .into_iter()
            .map(Some)
            .chain(matched.iter().map(|seq| self.0[seq].as_ref()))
            .collect::<Option<IndexSet<_>>>();
        (ids.map(|ids| ids.into_iter().cloned().collect()), matched)
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) enum Source {
    #[default]
    First,
    Abandoned,
    Unknown,
    Known(String),
}

#[derive(Debug)]
pub(crate) enum SampleResult {
    Completed(String, Vec<u64>),
    InterruptedContinuation(String),
}

#[derive(Debug, Default)]
struct TurnSamples {
    last_success: Source,
    continuation: Option<Source>,
    completed: bool,
}

#[derive(Debug, Default)]
pub(crate) struct SamplingLineage(Mutex<TurnSamples>);

impl SamplingLineage {
    fn samples(&self) -> std::sync::MutexGuard<'_, TurnSamples> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn mark_unknown(&self) {
        self.samples().last_success = Source::Unknown;
    }

    pub(crate) fn begin_step(&self) -> Source {
        let mut state = self.samples();
        state.completed = false;
        if matches!(state.last_success, Source::First) {
            state.last_success = Source::Abandoned;
            return Source::First;
        }
        state
            .continuation
            .take()
            .unwrap_or_else(|| state.last_success.clone())
    }

    pub(crate) fn accept(&self, result: SampleResult) {
        let source = |id: String| match supported_response_id(&id) {
            true => Source::Known(id),
            false => Source::Unknown,
        };
        let mut state = self.samples();
        match result {
            SampleResult::Completed(id, _) => {
                state.last_success = source(id);
                state.completed = true;
            }
            SampleResult::InterruptedContinuation(id) => state.continuation = Some(source(id)),
        }
    }

    // An abandoned step still depends on the last success but cannot claim it as its own result.
    pub(crate) fn completed_response_id(&self) -> Option<String> {
        let state = self.samples();
        match &state.last_success {
            Source::Known(id) if state.completed => Some(id.clone()),
            _ => None,
        }
    }
}

#[cfg(test)]
#[path = "sampling_lineage_tests.rs"]
mod tests;
