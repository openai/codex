use super::ContextualUserFragment;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ContentItemKind;
use codex_protocol::models::input_text;

/// The remaining cost balance shown alongside the current-time reminder.
pub(crate) struct CostBudgetReminder {
    pub(crate) remaining_units: f64,
}

impl ContextualUserFragment for CostBudgetReminder {
    fn content_kind(&self) -> ContentItemKind {
        ContentItemKind("rollout_budget.reminder".to_string())
    }

    fn role(&self) -> &'static str {
        "developer"
    }

    fn markers(&self) -> (&'static str, &'static str) {
        Self::type_markers()
    }

    fn type_markers() -> (&'static str, &'static str) {
        ("<budget_reminder>", "</budget_reminder>")
    }

    fn body(&self) -> ContentItem {
        let remaining = self.remaining_units;
        if remaining > 0.0 && remaining < 0.001 {
            return input_text("Less than 0.001 cost units remaining in budget.");
        }
        input_text(format!("{remaining:.3} cost units remaining in budget."))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RolloutBudgetContext {
    pub(crate) remaining_units: f64,
}

impl ContextualUserFragment for RolloutBudgetContext {
    fn content_kind(&self) -> ContentItemKind {
        ContentItemKind("rollout_budget.remaining_tokens".to_string())
    }

    fn role(&self) -> &'static str {
        "developer"
    }

    fn markers(&self) -> (&'static str, &'static str) {
        Self::type_markers()
    }

    fn type_markers() -> (&'static str, &'static str) {
        ("<rollout_budget>\n", "\n</rollout_budget>")
    }

    fn body(&self) -> ContentItem {
        // "Weighted tokens" is the legacy wording. Provider-reported units can be opaque.
        input_text(format!(
            "You have {} weighted tokens left in the shared session token budget.",
            self.remaining_units
        ))
    }
}
