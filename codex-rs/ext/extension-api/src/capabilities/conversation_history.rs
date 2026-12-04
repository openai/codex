use codex_guardian_context::AudioTranscript;
use codex_history::CompactionCheckpoint;
use codex_history::RetainedContext;

use codex_protocol::models::ResponseItem;

/// Read-only conversation-history snapshot supplied by the extension host.
///
/// Implementations should retain the host's existing snapshot storage rather than
/// copying response payloads into an extension-owned collection.
pub trait ConversationHistorySnapshot: Send + Sync {
    /// Returns the generation of the history captured by this snapshot.
    fn history_version(&self) -> u64;

    /// Host-owned revision captured with this snapshot. Advances on user messages and
    /// history resets, but stays unchanged for compaction and internal context.
    fn user_message_revision(&self) -> u64;

    /// Changes when host-confirmed assistant evidence can change how Guardian interprets input.
    /// Hosts without out-of-band assistant evidence may retain the default.
    fn guardian_review_context_revision(&self) -> u64 {
        0
    }

    /// Returns the snapshot's response items in conversation order.
    fn items(&self) -> Box<dyn Iterator<Item = &ResponseItem> + Send + '_>;

    /// Returns response items with the host metadata captured by this snapshot.
    fn items_with_metadata(
        &self,
    ) -> Box<
        dyn Iterator<Item = (&ResponseItem, Option<&codex_history::CodexHarnessMetadata>)>
            + Send
            + '_,
    > {
        Box::new(self.items().map(|item| (item, None)))
    }

    /// Returns completed file-audio transcripts captured with this history item.
    fn audio_transcripts_for<'a>(
        &'a self,
        _item: &'a ResponseItem,
        _metadata: Option<&'a codex_history::CodexHarnessMetadata>,
    ) -> Box<dyn Iterator<Item = AudioTranscript<'a>> + Send + 'a> {
        Box::new(std::iter::empty())
    }

    /// Host-owned retained facts captured atomically with the parent model window.
    /// These facts may be available while review still uses a legacy transcript.
    fn retained_context(&self) -> Option<&RetainedContext> {
        None
    }

    /// Whether review uses the parent checkpoint and model window instead of a legacy transcript.
    /// Checkpoint compatibility is independent of access to retained user evidence.
    fn uses_parent_context_for_review(&self) -> bool {
        self.retained_context().is_some()
    }

    /// Whether the host retains a bounded review transcript independently of parent compaction.
    /// Such snapshots must never seed reviewers with the parent's opaque checkpoint.
    fn uses_independent_review_history(&self) -> bool {
        false
    }

    /// Latest opaque checkpoint, including unusable items, with its recorded producer.
    /// Hosts without provenance leave the producer unknown rather than using the live model.
    fn latest_compaction(&self) -> Option<CompactionCheckpoint<'_>> {
        self.items()
            .filter_map(|item| CompactionCheckpoint::from_item(item, /*model_hash*/ None))
            .last()
    }

    /// Original review evidence retained across parent compaction, in conversation order.
    /// Hosts without separate retention provide their current history.
    fn review_items(&self) -> Box<dyn Iterator<Item = &ResponseItem> + Send + '_> {
        self.items()
    }

    /// Original source metadata stays attached to the exact unshortened history item.
    /// Legacy providers cannot establish completeness from a message ID alone.
    fn review_items_with_sources(
        &self,
    ) -> Box<dyn Iterator<Item = codex_guardian_context::SectionHistoryItem<'_>> + Send + '_> {
        Box::new(self.review_items().map(|item| (item, None, None)))
    }

    /// Changes whenever offsets into the retained review evidence become invalid.
    fn review_history_version(&self) -> u64 {
        self.history_version()
    }
}
