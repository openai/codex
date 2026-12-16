//! Direct-message diagnostics and delivery ownership across queues and eviction.
//! Only history commitment consumes mail; dropping its last owner releases its attachments.

use codex_extension_api::ExtensionData;
use codex_extension_api::MessageLifecycleContributor;
use codex_extension_api::MessageLifecycleInput;
use codex_protocol::ThreadId;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::InterAgentCommunication;
use codex_tool_call_id::ToolCallId;
use serde::Deserialize;
use serde::Serialize;
use std::borrow::Cow;
use std::fmt;
use std::ops::Deref;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

pub(crate) static PENDING_MAILBOX_MESSAGES: codex_diagnostics::Gauge =
    codex_diagnostics::Gauge::new("core.mailbox.pending");

const AGENT_COMMUNICATION_TARGET: &str = "codex_otel.agent_communication";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AgentCommunicationKind {
    Spawn,
    Message,
    /// A V3 worker's ordinary message to its parent can be its only report.
    ParentMessage,
    Followup,
    Result,
    CompletionWatcher,
}

impl AgentCommunicationKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Spawn => "spawn",
            Self::Message | Self::ParentMessage => "message",
            Self::Followup => "followup",
            Self::Result | Self::CompletionWatcher => "result",
        }
    }
}

/// A delivery known to originate from a sample, even if its ID is unavailable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SamplingPredecessor(pub(crate) Option<String>);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AgentCommunicationContext {
    pub(crate) kind: AgentCommunicationKind,
    pub(crate) sender_thread_id: ThreadId,
    pub(crate) source_tool_call_id: Option<ToolCallId>,
    pub(crate) predecessor: Option<SamplingPredecessor>,
}

impl AgentCommunicationContext {
    pub(crate) fn new(kind: AgentCommunicationKind, sender_thread_id: ThreadId) -> Self {
        Self {
            kind,
            sender_thread_id,
            source_tool_call_id: None,
            predecessor: None,
        }
    }
}

pub(crate) fn send_log_content(
    communication: &InterAgentCommunication,
) -> Option<Cow<'static, str>> {
    tracing::enabled!(target: AGENT_COMMUNICATION_TARGET, tracing::Level::INFO).then(|| {
        match &communication.encrypted_content {
            Some(content) => Cow::Owned(content.clone()),
            None => Cow::Borrowed("[plaintext]"),
        }
    })
}

pub(crate) fn emit_agent_communication_send(
    communication_id: &str,
    context: &AgentCommunicationContext,
    log_content: Option<&str>,
    receiver_thread_id: ThreadId,
) {
    let Some(content) = log_content else {
        return;
    };
    tracing::info!(
        target: AGENT_COMMUNICATION_TARGET,
        {
            event.name = "codex.agent_communication",
            communication_id,
            kind = context.kind.as_str(),
            state = "send",
            sender_thread_id = %context.sender_thread_id,
            receiver_thread_id = %receiver_thread_id,
            content,
        },
        "agent communication"
    );
}

pub(crate) fn emit_agent_communication_receive(communication_id: &str) {
    tracing::info!(
        target: AGENT_COMMUNICATION_TARGET,
        {
            event.name = "codex.agent_communication",
            communication_id,
            state = "receive",
        },
        "agent communication"
    );
}

/// Pending mail with shared ownership of its captured publication state.
/// Serialization preserves the protocol shape; restored historical mail is not republished.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PendingAgentMessage {
    communication: InterAgentCommunication,
    #[serde(skip)]
    pub(crate) delivery: Option<MessageDelivery>,
    #[serde(skip)]
    pub(crate) predecessor: Option<SamplingPredecessor>,
}

impl From<InterAgentCommunication> for PendingAgentMessage {
    fn from(communication: InterAgentCommunication) -> Self {
        Self::new(communication, /*delivery*/ None)
    }
}

impl Deref for PendingAgentMessage {
    type Target = InterAgentCommunication;
    fn deref(&self) -> &Self::Target {
        &self.communication
    }
}

impl PartialEq for PendingAgentMessage {
    fn eq(&self, other: &Self) -> bool {
        self.communication == other.communication
    }
}

impl PendingAgentMessage {
    pub(crate) fn new(
        communication: InterAgentCommunication,
        mut delivery: Option<MessageDelivery>,
    ) -> Self {
        // A parent report becomes outstanding only when the recipient accepts it.
        // A rejected or cancelled submission must not block a later suspension.
        if let Some(delivery) = &delivery
            && delivery.kind == AgentCommunicationKind::ParentMessage
            && let Some(publication) = &delivery.publication
            && let Some(publication) = publication
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_mut()
            && let Some(count) = publication.report_counter.take()
        {
            publication.result_write = Some(ResultWrite::new(&count));
        }
        Self {
            communication,
            predecessor: delivery.as_mut().and_then(|d| d.predecessor.take()),
            delivery,
        }
    }

    pub(crate) fn kind(&self) -> Option<AgentCommunicationKind> {
        self.delivery.as_ref().map(|delivery| delivery.kind)
    }

    pub(crate) fn to_model_input_item(&self) -> ResponseItem {
        if matches!(
            self.kind(),
            Some(AgentCommunicationKind::Message | AgentCommunicationKind::ParentMessage)
        ) {
            self.communication.to_model_input_item_as_message()
        } else {
            self.communication.to_model_input_item()
        }
    }

    pub(crate) fn is_terminal_result(&self) -> bool {
        self.kind() == Some(AgentCommunicationKind::Result)
    }

    pub(crate) fn awaits_result_write(&self) -> bool {
        self.delivery
            .as_ref()
            .is_some_and(MessageDelivery::awaits_result_write)
    }

    /// The interrupted turn already used the wake. Keep the report for the next turn.
    pub(crate) fn into_unread_result(mut self) -> Option<Self> {
        if !self.awaits_result_write() {
            return None;
        }
        self.communication.trigger_turn = false;
        Some(self)
    }

    pub(crate) fn consumed(&self, recipient: ThreadId) -> Option<ResultWrite> {
        self.delivery.as_ref()?.consumed(recipient)
    }
}

/// Only a confirmed append releases a tracked report. Dropping this receipt
/// leaves the write outstanding, so an ambiguous handoff fails.
pub(crate) struct ResultWrite(Arc<AtomicUsize>);

impl ResultWrite {
    fn new(count: &Arc<AtomicUsize>) -> Self {
        count.fetch_add(1, Ordering::Relaxed);
        Self(Arc::clone(count))
    }

    pub(crate) fn confirm(self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

/// The publication state retained until this delivery is consumed or abandoned.
struct MessagePublication {
    input: MessageLifecycleInput,
    observers: Box<[Arc<dyn MessageLifecycleContributor>]>,
    result_write: Option<ResultWrite>,
    report_counter: Option<Arc<AtomicUsize>>,
}

/// Clones follow one logical delivery through queues and share its consumption state.
#[derive(Clone)]
pub(crate) struct MessageDelivery {
    kind: AgentCommunicationKind,
    pub(crate) source_tool_call_id: Option<ToolCallId>,
    predecessor: Option<SamplingPredecessor>,
    publication: Option<Arc<Mutex<Option<MessagePublication>>>>,
}

impl MessageDelivery {
    pub(crate) fn publish(
        context: &AgentCommunicationContext,
        observers: &[Arc<dyn MessageLifecycleContributor>],
        unconfirmed_results: Option<&Arc<AtomicUsize>>,
    ) -> Self {
        let mut delivery = Self {
            kind: context.kind,
            source_tool_call_id: context.source_tool_call_id.clone(),
            predecessor: context.predecessor.clone(),
            publication: None,
        };
        if observers.is_empty() && unconfirmed_results.is_none() {
            return delivery;
        }
        let input = MessageLifecycleInput {
            sender: context.sender_thread_id,
            data: ExtensionData::new(uuid::Uuid::now_v7().to_string()),
        };
        for observer in observers {
            observer.on_publish(&input);
        }
        let (result_write, report_counter) =
            if context.kind == AgentCommunicationKind::ParentMessage {
                (None, unconfirmed_results.cloned())
            } else {
                (unconfirmed_results.map(ResultWrite::new), None)
            };
        let publication = MessagePublication {
            input,
            observers: observers.into(),
            result_write,
            report_counter,
        };
        delivery.publication = Some(Arc::new(Mutex::new(Some(publication))));
        delivery
    }

    pub(crate) fn awaits_result_write(&self) -> bool {
        self.publication.as_ref().is_some_and(|publication| {
            publication
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_ref()
                .is_some_and(|publication| {
                    publication.result_write.is_some() || publication.report_counter.is_some()
                })
        })
    }

    /// The first consumer owns both the publication hooks and the write receipt.
    pub(crate) fn consumed(&self, recipient: ThreadId) -> Option<ResultWrite> {
        let publication = self
            .publication
            .as_ref()?
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()?;
        for observer in &publication.observers {
            observer.on_consumed(&publication.input, recipient);
        }
        publication.result_write
    }
}

impl fmt::Debug for MessageDelivery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MessageDelivery").finish_non_exhaustive()
    }
}
