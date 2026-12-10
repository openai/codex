//! Decode one response timing envelope with independently validated complete and pre-visible scopes.
//! Complete-response attribution rejects ambiguous intervals; pre-visible coverage is producer-owned.

use codex_protocol::protocol::EngineTiming;
use serde_json::Value;
use std::time::Duration;

/// Optional measurements for the identified response. Neither scope requires the other.
#[derive(Clone, Debug, PartialEq)]
pub struct ResponseEngineTiming {
    pub response_id: String,
    pub completed: Option<ResponseEngineDurations>,
    pub pre_visible: Option<EngineTiming>,
}

/// Engine measurements for one complete non-shadow call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResponseEngineDurations {
    pub ttft: Duration,
    pub generation: Duration,
}

/// Correlates each timing scope independently with a response completion.
#[derive(Default)]
pub(crate) struct ResponseEngineTimingTracker {
    response_count: usize,
    completed_count: usize,
    completed: Option<(String, ResponseEngineDurations)>,
    pre_visible_count: usize,
    pre_visible: Option<(String, EngineTiming)>,
}

impl ResponseEngineTimingTracker {
    pub(crate) fn record_response(&mut self) {
        self.response_count += 1;
    }

    pub(crate) fn record_timing(&mut self, timing: ResponseEngineTiming) {
        if let Some(completed) = timing.completed {
            self.completed_count += 1;
            self.completed = Some((timing.response_id.clone(), completed));
        }
        if let Some(pre_visible) = timing.pre_visible {
            self.pre_visible_count += 1;
            self.pre_visible = Some((timing.response_id, pre_visible));
        }
    }

    pub(crate) fn take_for_response(&mut self, response_id: &str) -> Option<ResponseEngineTiming> {
        let completed = self.completed.take().filter(|(id, _)| {
            self.response_count == 1 && self.completed_count == 1 && id == response_id
        });
        let pre_visible = self
            .pre_visible
            .take()
            .filter(|(id, _)| self.pre_visible_count == 1 && id == response_id);
        if completed.is_none() && pre_visible.is_none() {
            return None;
        }
        Some(ResponseEngineTiming {
            response_id: response_id.to_owned(),
            completed: completed.map(|(_, timing)| timing),
            pre_visible: pre_visible.map(|(_, timing)| timing),
        })
    }
}

pub(crate) fn parse(value: &Value) -> Option<ResponseEngineTiming> {
    let response_id = value.get("response_id")?.as_str()?;
    if response_id.is_empty() {
        return None;
    }
    let completed = value.get("critical_path").and_then(parse_completed);
    let pre_visible = value
        .get("pre_visible_inference")
        .and_then(parse_pre_visible);
    if completed.is_none() && pre_visible.is_none() {
        return None;
    }
    Some(ResponseEngineTiming {
        response_id: response_id.to_owned(),
        completed,
        pre_visible,
    })
}

fn parse_completed(path: &Value) -> Option<ResponseEngineDurations> {
    if path.get("scope")?.as_str()? != "response" || path.get("num_engine_calls")?.as_u64()? != 1 {
        return None;
    }
    let total_ms = path.get("engine_iapi_total_ms")?.as_f64()?;
    let generation_ms = path.get("sampling_and_stream_total_ms")?.as_f64()?;
    if !total_ms.is_finite() || !(0.0..=total_ms).contains(&generation_ms) {
        return None;
    }
    let total = Duration::try_from_secs_f64(total_ms / 1000.0).ok()?;
    let generation = Duration::try_from_secs_f64(generation_ms / 1000.0).ok()?;
    Some(ResponseEngineDurations {
        ttft: total.checked_sub(generation)?,
        generation,
    })
}

fn parse_pre_visible(value: &Value) -> Option<EngineTiming> {
    let timing: EngineTiming = serde_json::from_value(value.clone()).ok()?;
    if timing.version != 1 {
        return None;
    }
    if timing.complete
        && (timing.num_engine_calls == 0
            || !timing
                .engine_service_ttft_ms
                .is_some_and(|ms| ms.is_finite() && ms >= 0.0)
            || !timing
                .engine_service_sampling_ms
                .is_some_and(|ms| ms.is_finite() && ms >= 0.0))
    {
        return None;
    }
    Some(timing)
}

#[cfg(test)]
#[path = "engine_timing_tests.rs"]
mod tests;
