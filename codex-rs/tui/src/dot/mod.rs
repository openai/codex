//! Desktop Dot conversations are account-scoped messaging rooms, independent of Codex threads.
pub(crate) mod cell;
pub(crate) mod irc;
pub(crate) mod live;
pub(crate) mod reactions;
mod replies;
pub(crate) use replies::ComposerQuote;
pub(crate) mod session;
mod session_chip;
pub(crate) mod transport;
pub(crate) mod typing;

#[cfg(test)]
#[path = "dot_tests.rs"]
mod tests;

use transport::Client;
use transport::Profile;
use transport::Snapshot;
use uuid::Uuid;

/// Only a selection in the dock can dismiss it when the room finishes loading.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum OpenOrigin {
    CommandCenter(Uuid),
    Conversation,
    SideConversation(codex_protocol::ThreadId),
}

/// Bound to the originating widget so leaving or cancelling it aborts the room fetch.
pub(crate) struct Opening {
    pub generation: Uuid,
    pub target: Option<String>,
    pub source: Option<codex_protocol::ThreadId>,
    pub displayed: Option<String>,
    pub display_name: Option<String>,
    pub origin: OpenOrigin,
    pub started_at: std::time::Instant,
    pub _task: tokio_util::task::AbortOnDropHandle<()>,
}

pub(crate) struct LoadedRoom {
    pub client: Client,
    pub profile: Profile,
    pub initial: Option<(Snapshot, live::Subscription)>,
}

/// The original request carried by a restored composer draft.
pub(crate) struct RetryDraft {
    pub reply_id: Option<String>,
    pub request: Uuid,
    pub text: String,
    pub local_images: Vec<crate::bottom_pane::LocalImageAttachment>,
    pub uploads: Vec<transport::UploadedImage>,
    /// Only an untouched restoration may be cleared by a delayed confirmation.
    /// Parking retains the request identity even if editing invalidates this revision.
    pub composer_revision: Option<u64>,
}

/// Events never include room contents or credentials in diagnostics.
pub(crate) enum Event {
    React(Uuid, String, Option<String>),
    ReactionFinished(String, Uuid, anyhow::Result<transport::ReactionDelivery>),
    Replies(Uuid, anyhow::Result<transport::Page>),
    Open(Option<String>, OpenOrigin),
    OptOut(Uuid),
    Discover,
    Discovered(Uuid, Option<Box<(Client, transport::catalog::Catalog)>>),
    LatestMessage(Uuid, i64),
    Links(Uuid, Uuid, Vec<session::Link>),
    Automations(Uuid, Uuid, transport::automation::Lookup),
    IdentityChanged(Uuid),
    RestoreCodingView(codex_protocol::ThreadId),
    Older(Uuid, anyhow::Result<transport::Page>),
    Live(Uuid, live::Batch),
    Retry(Uuid),
    TypingExpired(Uuid, tokio::time::Instant),
    PageUpdated(Uuid, anyhow::Result<transport::Page>),
    ReadFinished(Uuid, chrono::DateTime<chrono::Utc>, bool),
    Loaded(Uuid, anyhow::Result<Option<Box<LoadedRoom>>>),
    PresentHistory(Uuid, Option<Snapshot>),
    Refreshed(Uuid, anyhow::Result<Snapshot>),
    Send {
        room: String,
        draft: Box<crate::chatwidget::UserMessage>,
        reply_to: Option<transport::ReplyTo>,
        retry: Option<RetryDraft>,
    },
    FilePreview(Uuid, String, Option<transport::ReceivedFile>),
    UploadPreview {
        generation: Uuid,
        attempt: Uuid,
        index: usize,
        uploaded: tokio::sync::oneshot::Receiver<String>,
        pixels: transport::Preview,
    },
    ImageUploadProgress {
        generation: Uuid,
        attempt: Uuid,
        request: Uuid,
        images: Vec<transport::UploadedImage>,
        completed: usize,
        saved: tokio::sync::oneshot::Sender<()>,
    },
    Sent {
        generation: Uuid,
        request: Uuid,
        result: anyhow::Result<Box<transport::Message>>,
    },
}

pub(crate) enum MessageAction {
    React { id: String, from_composer: bool },
    Reply(String),
    Exchange(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReplyFocus {
    Messages,
    Composer,
}

impl std::fmt::Debug for Event {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Discover => "DotDiscover",
            Self::Discovered(..) => "DotDiscovered",
            Self::LatestMessage(..) => "DotLatestMessage",
            Self::React(..) | Self::ReactionFinished(..) => "DotReaction",
            Self::Replies(..) => "DotReplies",
            Self::Older(..) => "DotHistory",
            Self::Live(..) => "DotLive",
            Self::TypingExpired(..) => "DotTypingExpired",
            Self::Retry(..) => "DotRetry",
            Self::PageUpdated(..) => "DotPageUpdated",
            Self::ReadFinished(..) => "DotReadFinished",
            Self::IdentityChanged(..) => "DotIdentityChanged",
            Self::RestoreCodingView(..) => "DotRestoreView",
            Self::Links(..) => "DotSessionLink",
            Self::Automations(..) => "DotAutomations",
            Self::Open(..) => "DotOpen",
            Self::OptOut(..) => "DotOptOut",
            Self::Loaded(..) => "DotLoaded",
            Self::PresentHistory(..) => "DotPresentHistory",
            Self::Refreshed(..) => "DotRefreshed",
            Self::Send { .. } => "DotSend",
            Self::FilePreview(..) => "DotFilePreview",
            Self::UploadPreview { .. } => "DotUploadPreview",
            Self::ImageUploadProgress { .. } => "DotImageUploadProgress",
            Self::Sent { .. } => "DotSent",
        })
    }
}
