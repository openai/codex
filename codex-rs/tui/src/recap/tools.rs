//! Deduplicate tool, subagent, and image IDs across response items and completed events.
use codex_extension_items::ExtensionItem;
use codex_extension_items::image_generation::GeneratedImageRef;
use codex_protocol::ThreadId;
use codex_protocol::items::CollabAgentTool;
use codex_protocol::items::TurnItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::ExecCommandSource;
use codex_utils_path_uri::LegacyAppPathString;
use std::collections::HashSet;

// Some older completions kept "generating" even after returning and saving the image.
// Migration preserves those fields in the extension item.
pub(super) fn image_succeeded(
    status: &str,
    image: &GeneratedImageRef,
    saved_path: Option<&LegacyAppPathString>,
) -> bool {
    status == "completed"
        || (status == "generating"
            && saved_path.is_some()
            && matches!(image, GeneratedImageRef::Inline { result } if !result.is_empty()))
}

#[derive(Default)]
pub(super) struct Tools {
    pub agents: HashSet<ThreadId>,
    pub calls: HashSet<String>,
    pub unkeyed_searches: usize,
    pub images: HashSet<String>,
}

impl Tools {
    pub fn image(&mut self, id: String, generated: bool) {
        if generated {
            self.images.insert(id);
        } else {
            self.calls.insert(id);
        }
    }

    pub fn response(&mut self, item: ResponseItem) {
        match item {
            ResponseItem::FunctionCall { call_id, .. }
            | ResponseItem::CustomToolCall { call_id, .. }
            | ResponseItem::LocalShellCall {
                call_id: Some(call_id),
                ..
            }
            | ResponseItem::ToolSearchCall {
                call_id: Some(call_id),
                ..
            } => {
                self.calls.insert(call_id);
            }
            ResponseItem::WebSearchCall { id: Some(id), .. }
            | ResponseItem::ToolSearchCall { id: Some(id), .. }
            | ResponseItem::LocalShellCall { id: Some(id), .. } => {
                self.calls.insert(id.to_string());
            }
            ResponseItem::ToolSearchCall { execution, .. } if execution == "server" => {
                self.unkeyed_searches += 1;
            }
            ResponseItem::ImageGenerationCall {
                id: Some(id),
                status,
                ..
            } => self.image(id.to_string(), status == "completed"),
            _ => {}
        }
    }

    pub fn completed(&mut self, item: TurnItem) {
        match item {
            TurnItem::ImageGeneration(img) => self.image(img.id, img.status == "completed"),
            TurnItem::Extension(ExtensionItem::ImageGeneration(img)) => self.image(
                img.id,
                img.failure.is_none()
                    && image_succeeded(&img.status, &img.image, img.saved_path.as_ref()),
            ),
            TurnItem::CollabAgentToolCall(call) => {
                if call.tool == CollabAgentTool::SpawnAgent {
                    self.agents.extend(call.receiver_thread_ids);
                }
                self.calls.insert(call.id);
            }
            TurnItem::CommandExecution(cmd) if cmd.source == ExecCommandSource::UserShell => {}
            TurnItem::CommandExecution(_)
            | TurnItem::McpToolCall(_)
            | TurnItem::FileChange(_)
            | TurnItem::WebSearch(_)
            | TurnItem::DynamicToolCall(_)
            | TurnItem::ImageView(_)
            | TurnItem::Extension(ExtensionItem::WebSearch(_)) => {
                self.calls.insert(item.id());
            }
            _ => {}
        }
    }
}
