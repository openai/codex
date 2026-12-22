//! A live prompt has one host callback. Replies follow the thread submission
//! queue so Stop and answers are admitted in order. Model call IDs and turn IDs
//! describe the request but cannot identify a particular wait.

mod pending;

use super::PendingUserInput;
use super::Session;
use super::Submission;
use super::SubmissionOp;
use super::TurnContext;
use super::TurnEnvironment;
use crate::CodexThread;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::WarningEvent;
use codex_protocol::request_permissions::RequestPermissionProfile;
use codex_protocol::request_permissions::RequestPermissionsEvent;
use codex_protocol::request_permissions::RequestPermissionsResponse;
use codex_protocol::request_user_input::RequestUserInputEvent;
use codex_protocol::request_user_input::RequestUserInputResponse;
use pending::Pending;
use std::sync::Arc;
use std::sync::Weak;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tokio_util::sync::DropGuard;
use uuid::Uuid;

pub(super) struct PendingRequestPermissions {
    pub(super) cancellation: CancellationToken,
    pub(super) tx_response: oneshot::Sender<RequestPermissionsResponse>,
    pub(super) requested_permissions: RequestPermissionProfile,
    pub(super) environment: TurnEnvironment,
    /// Background cells can request permissions after a different turn becomes active.
    pub(super) turn_context: Arc<TurnContext>,
}

#[derive(Clone, Default)]
pub(crate) struct Prompts {
    pub(super) permissions: Arc<Pending<PendingRequestPermissions>>,
    pub(super) questions: Arc<Pending<PendingUserInput>>,
}

impl Prompts {
    pub(super) fn take_permissions(&self, id: Uuid) -> Option<PendingRequestPermissions> {
        // The tool may not have polled its cancellation branch yet.
        self.permissions
            .take(id)
            .filter(|request| !request.cancellation.is_cancelled())
    }

    pub(crate) fn clear(&self) {
        self.questions.clear();
        self.permissions.clear();
    }
}

impl CodexThread {
    /// Bind once, while the original permission request is still pending.
    pub async fn permissions_reply(
        self: &Arc<Self>,
        request: &RequestPermissionsEvent,
    ) -> Option<ReplyTo<RequestPermissionsResponse>> {
        let id = request.reply_id?;
        let active = self.session.active_turn.lock().await;
        let closed = active.as_ref()?.prompts.permissions.bind(id)?;
        Some(ReplyTo::new(self, id, closed, Answer::Permissions))
    }

    /// Bind once, while the original question is still pending.
    pub async fn question_reply(
        self: &Arc<Self>,
        request: &RequestUserInputEvent,
    ) -> Option<ReplyTo<RequestUserInputResponse>> {
        let id = request.reply_id?;
        let active = self.session.active_turn.lock().await;
        let closed = active.as_ref()?.prompts.questions.bind(id)?;
        Some(ReplyTo::new(self, id, closed, Answer::Question))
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
    fn new(
        thread: &Arc<CodexThread>,
        id: Uuid,
        closed: CancellationToken,
        answer: fn(Uuid, T) -> Answer,
    ) -> Self {
        Self {
            thread: Arc::downgrade(thread),
            id,
            answer,
            abandon: closed.clone().drop_guard(),
            closed,
        }
    }

    /// Resolves when the request is no longer pending, including withdrawal.
    pub fn closed(&self) -> impl Future<Output = ()> + Send + 'static + use<T> {
        self.closed.clone().cancelled_owned()
    }

    /// Queue an answer. Core checks that the request is still live at dispatch.
    pub async fn send(self, response: T) -> CodexResult<()> {
        let answer = (self.answer)(self.id, response);
        self.enqueue(answer).await
    }

    async fn enqueue(self, answer: Answer) -> CodexResult<()> {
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

impl ReplyTo<RequestPermissionsResponse> {
    /// Reject paths that could not be localized. Only a live request may
    /// report the error for its original turn and interrupt the turn serving it.
    pub async fn invalid_paths(self, message: String) -> CodexResult<()> {
        let id = self.id;
        self.enqueue(Answer::InvalidPaths(id, message)).await
    }
}

enum Answer {
    Permissions(Uuid, RequestPermissionsResponse),
    InvalidPaths(Uuid, String),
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
            Answer::Permissions(..) | Answer::InvalidPaths(..) => "request_permissions_response",
            Answer::Question(..) => "user_input_answer",
        }
    }

    pub(super) async fn dispatch(self, session: &Arc<Session>) {
        match self.answer {
            Answer::Permissions(id, response) => session.answer_permissions(id, response).await,
            Answer::InvalidPaths(id, message) => session.reject_permission_paths(id, message).await,
            Answer::Question(id, response) => session.answer_question(id, response).await,
        }
    }
}

impl Session {
    pub(super) async fn reject_permission_paths(self: &Arc<Self>, id: Uuid, message: String) {
        let (interrupt, request) = {
            let active = self.active_turn.lock().await;
            let Some(serving) = active.as_ref() else {
                return;
            };
            let Some(request) = serving.prompts.take_permissions(id) else {
                return;
            };
            // Clients treat errors as terminal. A finishing turn can still succeed.
            let interrupt = serving.running().is_some();
            let msg = if interrupt {
                EventMsg::PermissionReplyError { message }
            } else {
                EventMsg::Warning(WarningEvent { message })
            };
            // Order the requesting turn's diagnostic before any interrupt.
            let _ = self.tx_event.try_send(Event {
                id: request.turn_context.sub_id.clone(),
                msg,
            });
            if !interrupt {
                return;
            }
            (self.interrupt_turn(active), request)
        };
        interrupt.await;
        // Let the task observe cancellation before dropping its reply sender.
        drop(request);
    }
}
