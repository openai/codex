//! Buffers provisional Guardian output and resamples a terminal denial once.
//! Completions reach the shared accounting path before output replay or retry.

use std::collections::VecDeque;
use std::sync::Arc;

use codex_guardian_reviewer::ReviewResponseSelection;
use codex_protocol::models::ResponseItem;
use futures::StreamExt;

use crate::client_common::Prompt;
use crate::client_common::ResponseEvent;
use crate::client_common::SamplingEvent;
use crate::client_common::SamplingStream;
use crate::session::session::Session;
use crate::session::turn::get_last_assistant_message_from_turn;
use crate::tools::ToolRouter;

struct BufferedReview {
    retry_prompt: Option<Arc<Prompt>>,
    output: Vec<ResponseItem>,
}

#[derive(Default)]
pub(crate) struct ResponseResampling {
    selection: Option<Arc<ReviewResponseSelection>>,
    review: Option<BufferedReview>,
    pub(crate) accepted_output: VecDeque<ResponseItem>,
    pub(crate) update_usage_boundary: bool,
}

impl ResponseResampling {
    pub(crate) fn new(session: &Session, prompt: &Arc<Prompt>) -> Self {
        let selection = session
            .services
            .thread_extension_data
            .get::<ReviewResponseSelection>();
        Self {
            review: selection
                .as_ref()
                .filter(|selection| selection.reconsider_denials())
                .map(|_| BufferedReview {
                    retry_prompt: Some(Arc::clone(prompt)),
                    output: Vec::new(),
                }),
            selection,
            ..Self::default()
        }
    }

    pub(crate) async fn next(&mut self, stream: &mut SamplingStream) -> Option<SamplingEvent> {
        match self.accepted_output.pop_front() {
            Some(item) => Some(Ok(ResponseEvent::OutputItemDone(item)).into()),
            None => stream.next().await,
        }
    }

    pub(crate) fn filter(
        &mut self,
        event: ResponseEvent,
        router: &ToolRouter,
    ) -> Option<ResponseEvent> {
        let Some(review) = self.review.as_mut() else {
            return Some(event);
        };
        match event {
            ResponseEvent::OutputItemDone(item) => {
                let dispatch = !matches!(router.build_tool_call(&item), Ok(None));
                review.output.push(item);
                if dispatch {
                    // Tool calls proceed immediately, with their preceding reasoning.
                    self.accepted_output
                        .extend(std::mem::take(&mut review.output));
                    self.review = None;
                }
                return None;
            }
            ResponseEvent::OutputItemAdded(_)
            | ResponseEvent::OutputTextDelta(_)
            | ResponseEvent::ToolCallInputDelta { .. }
            | ResponseEvent::ReasoningSummaryDelta { .. }
            | ResponseEvent::ReasoningSummaryDone { .. }
            | ResponseEvent::ReasoningContentDelta { .. }
            | ResponseEvent::ReasoningSummaryPartAdded { .. } => return None,
            ResponseEvent::Created { .. }
            | ResponseEvent::Completed { .. }
            | ResponseEvent::SafetyBuffering(_)
            | ResponseEvent::ServerModel(_)
            | ResponseEvent::ModelVerifications(_)
            | ResponseEvent::TurnModerationMetadata(_)
            | ResponseEvent::GuardianAssessment(_)
            | ResponseEvent::ServerReasoningIncluded(_)
            | ResponseEvent::RateLimits(_)
            | ResponseEvent::ModelsEtag(_)
            | ResponseEvent::ModelEtag(_) => {}
        }
        Some(event)
    }

    /// Accepts buffered output or returns the original prompt to retry after accounting.
    pub(crate) fn finish_response(
        &mut self,
        end_turn: Option<bool>,
        has_usage: bool,
        request_id: Option<&str>,
        response_id: &str,
    ) -> Option<Arc<Prompt>> {
        let selection = self.selection.as_ref()?;
        let candidate = self
            .review
            .as_ref()
            .filter(|review| review.retry_prompt.is_some() && end_turn != Some(false))
            .and_then(|review| get_last_assistant_message_from_turn(review.output.iter()));
        if selection.record_completion(request_id, response_id, candidate) {
            // Keep buffering until the second verdict can be replayed after accounting.
            let review = self.review.as_mut()?;
            review.output.clear();
            return review.retry_prompt.take();
        }
        let review = self.review.take()?;
        self.update_usage_boundary = has_usage && !review.output.is_empty();
        self.accepted_output.extend(review.output);
        None
    }
}
