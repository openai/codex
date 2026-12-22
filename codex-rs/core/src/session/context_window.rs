use super::session::Session;
use super::turn_context::TurnContext;
use crate::config::Config;
use codex_features::Feature;
use codex_protocol::ContextWindowId;
use codex_protocol::config_types::AutoCompactTokenLimitScope;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::ModelInfo;

// A worker can stop between calling new_context and taking its next step.
// Keep the request on that execution so the next turn cannot reset its own history.
struct RequestedReset(ContextWindowId);

impl Session {
    pub(crate) async fn request_new_context_window(&self, turn: &TurnContext) {
        let state = self.state.lock().await;
        let window = state.auto_compact_window_ids().window_id.clone();
        turn.extension_data.insert(RequestedReset(window));
    }

    pub(super) async fn take_new_context_window_request(&self, turn: &TurnContext) -> bool {
        let Some(request) = turn.extension_data.remove::<RequestedReset>() else {
            return false;
        };
        // Compaction may already have opened a new window.
        self.state.lock().await.auto_compact_window_ids().window_id == request.0
    }
}

#[derive(Debug)]
pub(crate) struct ContextWindowTokenStatus {
    // Full active context usage, independent of the configured auto-compact scope.
    pub(crate) active_context_tokens: i64,
    // Usage counted against `model_auto_compact_token_limit` for the current scope.
    pub(crate) auto_compact_scope_tokens: i64,
    pub(crate) auto_compact_scope_limit: Option<i64>,
    pub(crate) full_context_window_limit: Option<i64>,
    pub(crate) base_window_tokens_remaining: Option<i64>,
    pub(crate) auto_compact_window_prefill_tokens: Option<i64>,
    pub(crate) full_context_window_limit_reached: bool,
    pub(crate) token_limit_reached: bool,
    pub(crate) turn_end_compaction_threshold_reached: bool,
    pending_input_policy: PendingInputPolicy,
}

#[derive(Debug)]
enum PendingInputPolicy {
    Ignore,
    FullWindowOnly,
    FullWindowAndScope { buffered_limit: i64 },
}

impl ContextWindowTokenStatus {
    pub(crate) fn input_reaches_limit(&self, tokens: i64, already_compacted: bool) -> bool {
        let full_window_reached = self
            .full_context_window_limit
            .is_some_and(|limit| self.active_context_tokens.saturating_add(tokens) >= limit);
        match self.pending_input_policy {
            PendingInputPolicy::Ignore => false,
            PendingInputPolicy::FullWindowOnly => full_window_reached,
            PendingInputPolicy::FullWindowAndScope { buffered_limit } => {
                // A second summary cannot make the pending text itself smaller.
                let skip_scope = already_compacted
                    && self
                        .auto_compact_scope_limit
                        .is_some_and(|limit| tokens >= limit);
                full_window_reached
                    || (!skip_scope
                        && self.auto_compact_scope_tokens.saturating_add(tokens) >= buffered_limit)
            }
        }
    }
}

fn tokens_remaining(limit: Option<i64>, used: i64) -> Option<i64> {
    limit.map(|limit| limit.saturating_sub(used).max(0))
}

pub(crate) async fn context_window_token_status(
    sess: &Session,
    turn_context: &TurnContext,
) -> ContextWindowTokenStatus {
    context_window_token_status_with_config(
        sess,
        turn_context.config.as_ref(),
        turn_context.model_info().as_ref(),
    )
    .await
}

pub(crate) async fn context_window_token_status_for_model(
    sess: &Session,
    config: &Config,
    actor_turn: Option<&TurnContext>,
    model_info: &ModelInfo,
) -> ContextWindowTokenStatus {
    let Some(actor_turn) = actor_turn else {
        return context_window_token_status_with_config(sess, config, model_info).await;
    };
    let mut config = config.clone();
    config.token_budget = super::token_budget::resolve_token_budget(
        actor_turn.configured_token_budget.as_ref(),
        actor_turn.use_model_token_budget_defaults,
        model_info,
    );
    context_window_token_status_with_config(sess, &config, model_info).await
}

async fn context_window_token_status_with_config(
    sess: &Session,
    config: &Config,
    model_info: &ModelInfo,
) -> ContextWindowTokenStatus {
    let state = sess.state.lock().await;
    let active_context_tokens = state.history.total_token_usage_for_compaction(
        config.features.enabled(Feature::FileImageTokenAccounting),
    );

    // Count either the full active context or only the tokens added after the initial prefix.
    let (auto_compact_scope_tokens, auto_compact_scope_limit, auto_compact_window_prefill_tokens) =
        match config.model_auto_compact_token_limit_scope {
            AutoCompactTokenLimitScope::Total => (
                active_context_tokens,
                model_info.auto_compact_token_limit(),
                None,
            ),
            AutoCompactTokenLimitScope::BodyAfterPrefix => {
                let window = state.auto_compact_window_snapshot();
                let baseline = window.prefill_input_tokens.unwrap_or(active_context_tokens);

                let scope_limit = config
                    .model_auto_compact_token_limit
                    .or_else(|| model_info.auto_compact_token_limit());
                (
                    active_context_tokens.saturating_sub(baseline),
                    scope_limit,
                    window.prefill_input_tokens,
                )
            }
        };

    // The model's full context window is a hard cap, independent of the auto-compaction scope.
    let full_context_window_limit = model_info.resolved_context_window().map(|context_window| {
        context_window.saturating_mul(model_info.effective_context_window_percent) / 100
    });

    // Report remaining tokens against the base (unbuffered) window, capped by the full context.
    let base_window_tokens_remaining = [
        tokens_remaining(auto_compact_scope_limit, auto_compact_scope_tokens),
        tokens_remaining(full_context_window_limit, active_context_tokens),
    ]
    .into_iter()
    .flatten()
    .min();

    // Only reserve the fallback buffer when there is a fallback prompt to use it.
    let auto_compact_fallback_buffer_tokens = config
        .token_budget
        .as_ref()
        .map_or(0, crate::config::TokenBudgetConfig::fallback_buffer_tokens);
    let buffered_auto_compact_limit = auto_compact_scope_limit
        .map(|limit| limit.saturating_add(auto_compact_fallback_buffer_tokens));

    // Force compaction once the buffered window or the model's full context window is reached.
    let full_context_window_limit_reached =
        full_context_window_limit.is_some_and(|limit| active_context_tokens >= limit);
    let token_limit_reached = buffered_auto_compact_limit
        .is_some_and(|limit| auto_compact_scope_tokens >= limit)
        || full_context_window_limit_reached;
    let post_turn_percent = config.model_post_turn_compact_threshold_percent;
    let turn_end_compaction_threshold_reached = post_turn_percent > 0
        && (token_limit_reached
            || full_context_window_limit.is_some_and(|limit| {
                i128::from(active_context_tokens) * 100
                    >= i128::from(limit) * i128::from(post_turn_percent)
            }));

    // Instructions injected just before the prompt belong to this turn. Don't let
    // the prompt estimate trigger a summary before the model sees them together.
    let can_compact_for_input = !state.history.annotated_items().is_empty()
        && !state.history.items_since_last_usage().any(|item| {
            matches!(item, ResponseItem::Message { role, .. } if role == "developer")
                || matches!(
                    item,
                    ResponseItem::FunctionCallOutput { call_id: None, name: Some(name), .. }
                        if name == "proposed_plan"
                )
        });
    let input_scope_limit = buffered_auto_compact_limit;

    let pending_input_policy = match (can_compact_for_input, input_scope_limit) {
        (false, _) => PendingInputPolicy::Ignore,
        (true, None) => PendingInputPolicy::FullWindowOnly,
        (true, Some(buffered_limit)) => PendingInputPolicy::FullWindowAndScope { buffered_limit },
    };
    ContextWindowTokenStatus {
        pending_input_policy,
        active_context_tokens,
        auto_compact_scope_tokens,
        auto_compact_scope_limit,
        full_context_window_limit,
        base_window_tokens_remaining,
        auto_compact_window_prefill_tokens,
        full_context_window_limit_reached,
        token_limit_reached,
        turn_end_compaction_threshold_reached,
    }
}
