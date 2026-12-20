//! Host-provided display output for a sampled assistant message.

use codex_protocol::items::AgentMessageFormat;
use codex_protocol::items::AgentMessageItem;
use codex_protocol::items::RenderedAgentMessage;

use crate::ExtensionFuture;

/// An extension selects this renderer in the step store before sampling.
/// Core labels streamed text with its format and saves the rendering alongside
/// the completed message without changing the text sent back to the model.
pub struct AgentMessageRenderer {
    pub render: Box<RenderAgentMessage>,
    pub format: AgentMessageFormat,
}

type RenderAgentMessage = dyn for<'a> Fn(&'a AgentMessageItem) -> ExtensionFuture<'a, Option<RenderedAgentMessage>>
    + Send
    + Sync;
