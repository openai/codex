//! Assembles prepared compaction prefixes under the session-state lock.
//! Validation, suffix retention, and window advancement stay atomic with installation.

use super::CompactionPrefix;
use super::PreparedInitialContext;
use super::step_context::StepContext;
use super::turn_context::TurnContext;
use crate::compact;
use crate::compact::CompactedHistoryMetadata;
use crate::context::ContextualUserFragment;
use crate::context::DeveloperInstructions;
use crate::context::world_state::TopLevelToolsState;
use crate::context::world_state::WorldStateSnapshot;
use crate::state::SessionState;
use codex_history::ResponseItemEnvelope;
use codex_login::AuthOwner;
use codex_prompts::ResolvedModelMessages;
use codex_protocol::items::TurnItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::ModelInfo;

pub(crate) struct PrefixCompactionInstallation<'a> {
    pub(crate) prefix: CompactionPrefix,
    pub(crate) step: &'a StepContext,
    pub(crate) initial_context: PreparedInitialContext,
    pub(crate) window_prefix_ids: Vec<&'static str>,
    pub(crate) reset_world_state_sections: Vec<&'static str>,
    pub(crate) model_info: &'a ModelInfo,
    pub(crate) compaction_response_id: String,
    pub(crate) reviewer_compaction_hash: Option<String>,
    pub(crate) turn_context: &'a TurnContext,
    pub(crate) started_item: Option<&'a TurnItem>,
}

pub(super) struct CompactedHistoryReplacement<'a> {
    pub(super) items: Vec<ResponseItemEnvelope>,
    pub(super) world_state_baseline: WorldStateSnapshot,
    pub(super) metadata: CompactedHistoryMetadata,
    pub(super) started_item: Option<(&'a TurnContext, &'a TurnItem)>,
}

impl<'a> PrefixCompactionInstallation<'a> {
    /// The caller holds session state through assembly and history replacement.
    pub(super) fn assemble_replacement(
        self,
        state: &mut SessionState,
        mut items: Vec<ResponseItemEnvelope>,
        mut world_state_baseline: WorldStateSnapshot,
        auth_owner: Option<AuthOwner>,
    ) -> Option<CompactedHistoryReplacement<'a>> {
        // Validate immediately before slicing and replacing the captured prefix.
        if state.history.history_version() != self.prefix.generation
            || state.history.annotated_items().len() < self.prefix.len
            || auth_owner != self.prefix.auth_owner
        {
            return None;
        }
        let previous = state.history.world_state_baseline();
        // A retained suffix may use short paths assigned by the old prefix. If the
        // rebuilt prefix changed their meaning we cannot safely splice the two.
        if self.window_prefix_ids.iter().any(|id| {
            world_state_baseline.section(id) != previous.and_then(|baseline| baseline.section(id))
        }) {
            return None;
        }
        if let Some(previous) = previous {
            world_state_baseline = previous.clone();
        }
        let (window_number, window_ids) = state.advance_auto_compact_window();
        let (prefix_context, context) = self.initial_context.render(self.step, window_ids.clone());
        let initial_context = context
            .into_iter()
            .map(ResponseItemEnvelope::new)
            .collect::<Vec<_>>();
        let suffix = &state.history.annotated_items()[self.prefix.len..];
        if suffix.iter().any(|envelope| {
            crate::compact_retained_tool_outputs::is_retained_tool_output(envelope)
                || compact::is_real_user_or_agent_message(&envelope.item)
        }) {
            items.extend(initial_context);
        } else {
            items = compact::insert_initial_context_before_last_real_user_or_summary(
                items,
                initial_context,
            );
        }
        items.splice(
            0..0,
            prefix_context.into_iter().map(ResponseItemEnvelope::new),
        );
        let mut retained = suffix
            .iter()
            .filter(|entry| !matches!(entry.item, ResponseItem::Reasoning { .. }))
            .peekable();
        // Frame only the newer conversation, leaving rebuilt context outside the pair.
        let framing = ResolvedModelMessages::from_model(self.model_info)
            .async_compaction_framing()
            .filter(|_| retained.peek().is_some());
        let instruction = |text: &str| {
            let item = ContextualUserFragment::into(DeveloperInstructions::new(text));
            ResponseItemEnvelope::new(item)
        };
        if let Some((before, _)) = framing {
            items.push(instruction(before));
        }
        items.extend(retained.cloned());
        if let Some((_, after)) = framing {
            items.push(instruction(after));
        }
        // Volatile sections must refresh in the new window even if their
        // previous messages and comparison state survived in the suffix.
        for section_id in self.reset_world_state_sections {
            world_state_baseline.remove_section(section_id);
        }
        TopLevelToolsState::prune_withdrawals(
            &mut world_state_baseline,
            items.iter().map(|entry| &entry.item),
        );
        // Prefix replacement already retains all edits in the live suffix.
        let input_goal_ids = Default::default();
        Some(CompactedHistoryReplacement {
            items,
            world_state_baseline,
            metadata: CompactedHistoryMetadata {
                input_goal_ids,
                message: String::new(),
                window_number,
                window_ids,
                compaction_response_id: Some(self.compaction_response_id),
                compaction_model_hash: self.model_info.comp_hash.clone(),
                reviewer_compaction_hash: self.reviewer_compaction_hash,
            },
            started_item: self.started_item.map(|item| (self.turn_context, item)),
        })
    }
}
