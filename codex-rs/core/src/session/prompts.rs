//! A live prompt has one host callback. Replies follow the thread submission
//! queue so Stop and answers are admitted in order. Model call IDs and turn IDs
//! describe the request but cannot identify a particular wait.

mod pending;

use super::PendingUserInput;
use super::Session;
use super::Submission;
use super::SubmissionOp;
use crate::CodexThread;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::request_user_input::RequestUserInputEvent;
use codex_protocol::request_user_input::RequestUserInputResponse;
use pending::Pending;
use std::sync::Arc;
use std::sync::Weak;
use tokio_util::sync::CancellationToken;
use tokio_util::sync::DropGuard;
use uuid::Uuid;

#[derive(Clone, Default)]
pub(crate) struct Prompts {
    pub(super) questions: Arc<Pending<PendingUserInput>>,
}

impl Prompts {
    pub(crate) fn clear(&self) {
        self.questions.clear();
    }
}

impl CodexThread {
    /// Bind once, while the original question is still pending.
    pub async fn question_reply(
        self: &Arc<Self>,
        request: &RequestUserInputEvent,
    ) -> Option<ReplyTo<RequestUserInputResponse>> {
        let id = request.reply_id?;
        let active = self.session.active_turn.lock().await;
        let closed = active.as_ref()?.prompts.questions.bind(id)?;
        Some(ReplyTo {
            thread: Arc::downgrade(self),
            id,
            answer: Answer::Question,
            abandon: closed.clone().drop_guard(),
            closed,
        })
    }
}

/// One reply to a live prompt. Dropping an unused handle releases the waiting
/// tool. Keeping a handle does not keep the thread alive.
pub struct ReplyTo<T> {
    thread: Weak<CodexThread>,
    id: Uuid,
    answer: fn(Uuid, T) -> Answer,
    closed: CancellationToken,
    abandon: DropGuard,
}

impl<T> ReplyTo<T> {
    /// Resolves when the request is no longer pending, including withdrawal.
    pub fn closed(&self) -> impl Future<Output = ()> + Send + 'static + use<T> {
        self.closed.clone().cancelled_owned()
    }

    /// Queue an answer. Core checks that the request is still live at dispatch.
    pub async fn send(self, response: T) -> CodexResult<()> {
        let answer = (self.answer)(self.id, response);
        let thread = self.thread.upgrade().ok_or(CodexErr::InternalAgentDied)?;
        thread
            .io
            .submit_with_id(Box::new(Submission {
                id: super::new_submission_id(),
                op: SubmissionOp::Answer(Box::new(QueuedAnswer {
                    answer,
                    _abandon: self.abandon,
                })),
                turn_extension_init: None,
                trace: None,
                parent_turn_id: None,
                root_turn_id: None,
                residency_guard: None,
                message_delivery: None,
            }))
            .await
    }
}

enum Answer {
    Question(Uuid, RequestUserInputResponse),
}

pub(crate) struct QueuedAnswer {
    answer: Answer,
    // A discarded submission must release the tool just like a lost callback.
    _abandon: DropGuard,
}

impl QueuedAnswer {
    pub(super) fn kind(&self) -> &'static str {
        match self.answer {
            Answer::Question(..) => "user_input_answer",
        }
    }

    pub(super) async fn dispatch(self, session: &Arc<Session>) {
        match self.answer {
            Answer::Question(id, response) => session.answer_question(id, response).await,
        }
    }
}
