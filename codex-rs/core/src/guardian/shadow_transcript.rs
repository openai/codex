//! Prepares local evidence before newly delivered Guardian mail is recorded.
//! A retry keeps the same capture and leaves the mailbox in its original order.

use super::input_budget::PreparedReviewContext;
use super::input_budget::existing_review_tokens;
use super::prompt::CollectedGuardianPrompt;
use super::request_budget::INPUT_TOKEN_MARGIN;
use super::review_session::compose_prompt;
use super::review_session::has_full_transcript;
use crate::guardian_review::ShadowTranscriptSource;
use crate::guardian_review::review_input_tokens;
use crate::session::InputQueueEntry;
use crate::session::TurnInput;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use codex_guardian_context::HistoryTruncation;
use codex_guardian_context::RequestBudget;
use codex_guardian_context::SectionError;
use codex_guardian_context::TranscriptMode;
use codex_guardian_context::effective_input_token_limit;
use codex_guardian_reviewer::GuardianReviewState;
use codex_guardian_reviewer::GuardianTranscriptSource;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::protocol::InterAgentCommunication;
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;

/// Agent history captured when an action was proposed.
pub struct ShadowTranscript {
    pub(super) capture: CollectedGuardianPrompt,
    pub(super) state: Arc<Mutex<GuardianReviewState>>,
}

impl ShadowTranscript {
    /// Confirmed assistant delivery can advance the revision without adding a transcript entry.
    /// Use mailbox order only when both the transcript position and evidence revision tie.
    pub fn latest_for_mail<'a>(
        mail: &[&InterAgentCommunication],
        review_author: &str,
        pending: impl Iterator<Item = (&'a str, &'a Arc<Self>)>,
    ) -> Option<Arc<Self>> {
        let delivered: HashMap<_, _> = mail
            .iter()
            .filter(|message| message.author.as_str() == review_author)
            .filter_map(|message| message.id.as_deref())
            .zip(0usize..)
            .collect();
        if delivered.is_empty() {
            return None;
        }
        pending
            .filter_map(|(id, transcript)| Some((transcript, *delivered.get(id)?)))
            .max_by_key(|(transcript, order)| {
                (
                    transcript.position(),
                    transcript.capture.review_context_revision,
                    *order,
                )
            })
            .map(|(transcript, _)| Arc::clone(transcript))
    }

    /// Overlapping requests advance through the same agent's history.
    pub(super) fn position(&self) -> (u64, usize) {
        (
            self.capture.history_version,
            self.capture.sections.transcript_entries().len(),
        )
    }
}

pub(crate) enum GuardianInput<'a> {
    Dedicated(&'a mut Vec<TurnInput>),
    Mail {
        transcript: Arc<ShadowTranscript>,
        mail_tokens: usize,
    },
}

impl GuardianInput<'_> {
    pub(crate) fn mail(session: &Session, inputs: &[InputQueueEntry]) -> Option<Self> {
        let source = session
            .services
            .thread_extension_data
            .get::<Arc<dyn ShadowTranscriptSource>>()?;
        let mail: Vec<_> = inputs
            .iter()
            .filter_map(|entry| match &entry.input {
                TurnInput::InterAgentCommunication(mail) => Some(&**mail),
                _ => None,
            })
            .collect();
        let transcript = source.transcript(&mail)?;
        let mail_tokens = mail
            .iter()
            .map(|m| review_input_tokens(&m.to_model_input_item()))
            .fold(0, usize::saturating_add);
        Some(Self::Mail {
            transcript,
            mail_tokens,
        })
    }

    pub(crate) async fn finalize(
        &mut self,
        session: &Session,
        step: &StepContext,
        truncation: HistoryTruncation,
    ) -> CodexResult<()> {
        let (transcript, mail_tokens) = match self {
            Self::Dedicated(input) => {
                return super::input_budget::finalize(session, step, input, truncation).await;
            }
            Self::Mail {
                transcript,
                mail_tokens,
            } => (transcript, *mail_tokens),
        };
        let window = session.clone_history().await;
        let reviewer_version = window.history_version();
        let reviewer_has_full_transcript = has_full_transcript(&window);
        let (mode, previous_source) = {
            let mut state = transcript.state.lock().await;
            (
                state.transcript_mode(reviewer_has_full_transcript),
                state.transcript_source,
            )
        };
        let revision = transcript.capture.review_context_revision;
        let model = &step.settings.model_info;
        let config = &step.turn.config;
        let skip_update = if let TranscriptMode::Delta { cursor } = mode
            && let Some(GuardianTranscriptSource::ShadowMail {
                review_context_revision,
            }) = previous_source
        {
            let current = (transcript.position(), revision);
            let previous = (
                (cursor.parent_history_version, cursor.transcript_entry_count),
                review_context_revision,
            );
            // The root excerpt can change even when the worker's transcript hasn't advanced.
            current < previous
                || (current == previous && !transcript.capture.sections.has_root_conversation())
        } else {
            false
        };
        let prompt = if skip_update {
            None
        } else {
            let local = compose_prompt(
                config,
                session,
                model,
                &window,
                Cow::Borrowed(&transcript.capture),
                mode,
            )
            .await
            .map_err(|error| CodexErr::InvalidRequest(error.to_string()))?;
            Some(local)
        };
        let history = window
            .for_prompt_annotated(
                &model.input_modalities,
                session.services.image_store.as_ref(),
            )
            .await;
        let update = if let Some(local) = prompt {
            let prepared = PreparedReviewContext::prepare(
                local.context,
                config.guardian_sync_elastic_budget.as_ref(),
                &history,
            )
            .map_err(|error| CodexErr::InvalidRequest(error.to_string()))?;
            Some((prepared, local.transcript_cursor))
        } else {
            None
        };
        let existing =
            existing_review_tokens(session, step, history, /*pending_call*/ None).await?;
        let maximum = effective_input_token_limit(model, config.model_context_window)
            .saturating_sub(INPUT_TOKEN_MARGIN);
        let with_mail = existing.saturating_add(mail_tokens);
        if with_mail > maximum {
            return Err(CodexErr::ContextWindowExceeded);
        }
        let Some((prepared, cursor)) = update else {
            return Ok(());
        };
        // Fit history first. On the final attempt, leave room for the unmodified mail.
        let budget = RequestBudget {
            max_input_tokens: maximum,
            existing_context_tokens: if truncation == HistoryTruncation::Allow {
                with_mail
            } else {
                existing
            },
        };
        let context = match prepared.enforce_budget(budget, truncation) {
            Ok(context) => context,
            Err(SectionError::EvidenceLimitExceeded { .. })
                if truncation == HistoryTruncation::Allow =>
            {
                return Ok(());
            }
            Err(SectionError::EvidenceLimitExceeded { .. }) => {
                return Err(CodexErr::ContextWindowExceeded);
            }
            Err(error) => return Err(CodexErr::InvalidRequest(error.to_string())),
        };
        if with_mail.saturating_add(context.estimated_tokens()) > maximum {
            return Err(CodexErr::ContextWindowExceeded);
        }
        session
            .record_annotated_conversation_items(
                &step.turn,
                model,
                context.into_annotated_messages(),
            )
            .await;
        transcript.state.lock().await.record_transcript(
            cursor,
            reviewer_version,
            Some(GuardianTranscriptSource::ShadowMail {
                review_context_revision: revision,
            }),
            /*completed*/ false,
        );
        Ok(())
    }
}
