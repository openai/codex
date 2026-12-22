mod answered_question;
pub use answered_question::AnsweredQuestion;
mod annotated_content;
mod fragment;
mod recap_prompt;
mod side_conversation;

pub use annotated_content::AnnotatedContent;
pub use annotated_content::UNAVAILABLE_IMAGE_TEXT;
pub use annotated_content::message_from_parts;
pub use annotated_content::replace_unavailable_message_images;
pub use annotated_content::set_annotated_content;
pub use annotated_content::to_annotated_content;
pub use annotated_content::truncate_annotated_text;
pub use fragment::AttributedFragment;
pub use fragment::ContextualUserFragment;
pub use fragment::RenderedFragment;

pub use recap_prompt::RecapPrompt;
pub use side_conversation::SIDE_BOUNDARY_TITLE;
pub use side_conversation::SideConversationPolicy;
pub use side_conversation::side_conversation_boundary;

/// Shared classification for compaction summaries produced by core and filtered by Guardian.
pub const COMPACTION_SUMMARY_KIND: &str = "compaction.summary";

/// Shared classification for text added to conversation history by a hook.
pub const HOOK_ADDITIONAL_CONTEXT_KIND: &str = "hooks.additional_context";
