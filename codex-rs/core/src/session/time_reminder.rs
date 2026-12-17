use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;

use chrono::DateTime;
use chrono::Utc;
use codex_context_fragments::message_from_parts;
use codex_features::CurrentTimeReminderDeliveryMode;
use codex_features::Feature;
use codex_prompts::ResolvedModelMessages;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::PersistentCostBudget;
use codex_protocol::openai_models::PersistentTurnBudget;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::TokenUsage;

use super::session::Session;
use super::step_context::StepContext;
use super::step_settings::ResolvedStepSettings;
use super::turn_context::TurnContext;
use crate::agent::host::AgentRuntimeServices;
use crate::config::Config;
use crate::config::CurrentTimeReminderConfig;
use crate::context::ContextualUserFragment;
use crate::context::CurrentTimeUnavailable;
use crate::context_manager::is_user_turn_boundary;

pub(super) fn apply_persistent_defaults(config: &mut Config) {
    if config.current_time_reminder.is_some()
        || config
            .config_layer_stack
            .effective_config()
            .get("features")
            .and_then(|features| features.get("current_time_reminder"))
            .is_some()
    {
        return;
    }

    // Apply defaults only to this turn; explicit settings and managed policy win.
    if config.features.enable(Feature::CurrentTimeReminder).is_ok()
        && config.features.enabled(Feature::CurrentTimeReminder)
    {
        config.current_time_reminder = Some(CurrentTimeReminderConfig {
            sleep_tool: true,
            ..CurrentTimeReminderConfig::default()
        });
    }
}

#[derive(Default)]
pub(crate) struct CurrentTimeReminderState {
    last_delivery_time: Option<DateTime<Utc>>,
    last_window_id: Option<String>,
    last_clock_failure: Option<(String, codex_protocol::ContextWindowId)>,
    pending_user_or_tool_output_boundary: bool,
}

impl CurrentTimeReminderState {
    pub(super) fn note_recorded_items(&mut self, items: &[ResponseItem]) {
        if items.iter().any(|item| {
            is_user_turn_boundary(item)
                || matches!(
                    item,
                    ResponseItem::FunctionCallOutput { .. }
                        | ResponseItem::CustomToolCallOutput { .. }
                        | ResponseItem::ToolSearchOutput { .. }
                )
        }) {
            self.pending_user_or_tool_output_boundary = true;
        }
    }

    fn take_reminder_due(
        &mut self,
        window_id: &str,
        current_time: DateTime<Utc>,
        interval_seconds: u64,
        delivery_mode: CurrentTimeReminderDeliveryMode,
    ) -> bool {
        let is_new_window = self.last_window_id.as_deref() != Some(window_id);
        // Consume the boundary for this inference even if the interval suppresses delivery.
        let follows_user_or_tool_output =
            std::mem::take(&mut self.pending_user_or_tool_output_boundary);
        if delivery_mode == CurrentTimeReminderDeliveryMode::AfterUserOrToolOutput
            && !is_new_window
            && !follows_user_or_tool_output
        {
            return false;
        }

        let reminder_is_due = is_new_window
            || interval_seconds == 0
            || self.last_delivery_time.is_none_or(|last_delivery_time| {
                current_time
                    .signed_duration_since(last_delivery_time)
                    .num_seconds()
                    >= i64::try_from(interval_seconds).unwrap_or(i64::MAX)
            });

        if reminder_is_due {
            self.last_delivery_time = Some(current_time);
            self.last_window_id = Some(window_id.to_string());
        }

        reminder_is_due
    }
}

struct ExternalClockStart(anyhow::Result<DateTime<Utc>>);

// Only the model-visible budget moves. Elapsed time and runtime limits keep the real turn start.
struct PersistentRenewal(DateTime<Utc>);

pub(super) fn persistent_cost_budget(
    settings: &ResolvedStepSettings,
) -> Option<&PersistentCostBudget> {
    let budget = settings
        .model_info
        .model_messages
        .as_ref()?
        .persistent_cost_budget
        .as_ref()?;
    (settings.effective_reasoning_effort() == Some(ReasoningEffort::Persistent)).then_some(budget)
}

// Keep this default on the turn, outside the config inherited by children.
pub(super) struct DefaultCostCadence;

// Each agent gets its own opening prompt, even though they share one balance.
struct SeenCostPrompt;

pub(crate) struct TurnCost {
    root_turn_id: String,
    budget: PersistentCostBudget,
    default_cadence: bool,
    spending: Mutex<CostSpending>,
}

#[derive(Default)]
struct CostSpending {
    start: Option<DateTime<Utc>>,
    prefill: i64,
    decode: i64,
}

impl TurnCost {
    fn for_step(step: &StepContext) -> Option<Arc<Self>> {
        let account = step.turn.extension_data.get::<Self>()?;
        // Workers use the root's prices even when their own model has no budget.
        if !step.turn.root_capabilities_restricted
            && persistent_cost_budget(&step.settings).is_none()
        {
            return None;
        }
        Some(account)
    }

    fn remaining(&self, now: DateTime<Utc>) -> Option<f64> {
        let spending = self.spending.lock().unwrap_or_else(PoisonError::into_inner);
        let seconds = (now - spending.start?).num_milliseconds().max(0) as f64 / 1000.0;
        let spent = seconds * self.budget.cost_per_second.as_f64()?
            + spending.prefill as f64 * self.budget.cost_per_prefill_token.as_f64()?
            + spending.decode as f64 * self.budget.cost_per_decode_token.as_f64()?;
        Some((self.budget.initial_budget.as_f64()? - spent).max(0.0))
    }
}

pub(super) fn record_cost_usage(
    turn: &TurnContext,
    sampling_settings: Option<&ResolvedStepSettings>,
    usage: &TokenUsage,
) {
    let Some(cost) = turn.extension_data.get::<TurnCost>() else {
        return;
    };
    // Compaction has no sampling settings and never consumes the opening exemption.
    let opening = sampling_settings.is_some()
        && turn
            .extension_data
            .insert_if(SeenCostPrompt, |seen| seen.is_none());
    let mut spending = cost.spending.lock().unwrap_or_else(PoisonError::into_inner);
    if !opening {
        spending.prefill += usage.non_cached_input();
    }
    spending.decode += usage.output_tokens.max(0);
}

fn uses_external_clock(turn: &TurnContext) -> bool {
    turn.config
        .current_time_reminder
        .is_some_and(|config| config.clock_source == codex_features::CurrentTimeSource::External)
}

impl Session {
    fn can_share_turn_cost(&self, turn: &TurnContext) -> bool {
        turn.multi_agent_version == MultiAgentVersion::V2
            && !turn.config.multi_agent_v2.disable_native_tools
            && matches!(self.agent_runtime, AgentRuntimeServices::Controller)
    }

    pub(crate) fn capture_persistent_clock_start(&self, turn: &TurnContext) {
        if turn.root_capabilities_restricted {
            // Keep the worker's balance even if the root starts another turn during startup hooks.
            if self.can_share_turn_cost(turn)
                && turn.session_source.parent_thread_id().is_some()
                && let Some(account) = self.services.local_agent_runtime.turn_cost.load_full()
                && account.root_turn_id == turn.root_turn_id()
            {
                turn.extension_data.insert_arc(account);
            }
            return;
        }

        // Capture before hooks, even if Persistent is selected later by a steer.
        let cost = persistent_cost_budget(&turn.initial_settings)
            .filter(|_| turn.config.rollout_budget.is_none());
        if let Some(budget) = cost {
            turn.extension_data.insert(TurnCost {
                root_turn_id: turn.root_turn_id(),
                budget: budget.clone(),
                default_cadence: turn.extension_data.get::<DefaultCostCadence>().is_some(),
                spending: Mutex::default(),
            });
        }
        let has_budget = cost.is_some()
            || ResolvedModelMessages::from_model(turn.model_info())
                .persistent_turn_budget()
                .is_some();
        if uses_external_clock(turn) && has_budget {
            turn.extension_data.insert(ExternalClockStart(
                self.services.time_provider.current_time(self.thread_id),
            ));
        }
    }

    /// Only a registered root can replace the balance shared with native V2 workers.
    pub(crate) fn publish_root_turn_cost(&self, turn: &TurnContext) {
        if !turn.root_capabilities_restricted {
            let account = turn
                .extension_data
                .get::<TurnCost>()
                .filter(|_| self.can_share_turn_cost(turn));
            self.services.local_agent_runtime.turn_cost.store(account);
        }
    }

    async fn persistent_budget_start(
        &self,
        turn: &TurnContext,
        refresh_interval: Option<u32>,
    ) -> CodexResult<Option<DateTime<Utc>>> {
        if refresh_interval.is_some()
            && let Some(renewal) = turn.extension_data.get::<PersistentRenewal>()
        {
            return Ok(Some(renewal.0));
        }
        let start = if uses_external_clock(turn) {
            // An external turn that started under a model without a budget has no anchor.
            let Some(anchor) = turn.extension_data.get::<ExternalClockStart>() else {
                return Ok(None);
            };
            match &anchor.0 {
                Ok(start) => *start,
                Err(error) => {
                    self.report_clock_error(turn, "persistent_turn_start", error)
                        .await?;
                    turn.extension_data.remove::<ExternalClockStart>();
                    return Ok(None);
                }
            }
        } else {
            // Client history injection can prepare context before the first turn.
            let Some(start) = turn.turn_timing_state.started_at_unix_secs().await else {
                return Ok(None);
            };
            DateTime::from_timestamp_secs(start)
                .ok_or_else(|| CodexErr::Fatal("turn start is out of range".into()))?
        };
        Ok(Some(start))
    }

    pub(super) async fn persistent_deadline(
        &self,
        turn: &TurnContext,
        budget: &PersistentTurnBudget,
    ) -> CodexResult<Option<String>> {
        let Some(start) = self
            .persistent_budget_start(turn, budget.effective_refresh_interval_seconds())
            .await?
        else {
            return Ok(None);
        };
        let deadline = start
            .checked_add_signed(chrono::TimeDelta::seconds(i64::from(budget.budget_seconds)))
            .ok_or_else(|| CodexErr::Fatal("persistent deadline is out of range".into()))?;
        Ok(Some(
            crate::context::CurrentTimeReminder::new(deadline).formatted_time(),
        ))
    }

    /// The request builder and Guardian's input-size estimate use the same message.
    /// A shared rollout budget takes precedence over the advisory turn balance.
    pub(crate) fn current_time_reminder_message(
        &self,
        current_time: DateTime<Utc>,
        step: &StepContext,
    ) -> CodexResult<ResponseItem> {
        let (role, time) = crate::context::CurrentTimeReminder::new(current_time)
            .render_fragment()
            .into_parts();
        let mut parts = vec![time];
        let remaining =
            TurnCost::for_step(step).and_then(|account| account.remaining(current_time));
        if let Some(remaining_units) = remaining {
            let (_, balance) = crate::context::CostBudgetReminder { remaining_units }
                .render_fragment()
                .into_parts();
            parts.push(balance);
        }
        Ok(message_from_parts(role, parts))
    }

    pub(super) async fn read_clock_for_context(
        &self,
        turn_context: &TurnContext,
        clock_read: &'static str,
    ) -> CodexResult<Option<DateTime<Utc>>> {
        let error = match self.services.time_provider.current_time(self.thread_id) {
            Ok(time) => {
                let mut state = self.state.lock().await;
                state.current_time_reminder.last_clock_failure = None;
                return Ok(Some(time));
            }
            Err(error) => error,
        };
        self.report_clock_error(turn_context, clock_read, &error)
            .await
    }

    async fn report_clock_error(
        &self,
        turn_context: &TurnContext,
        clock_read: &'static str,
        error: &anyhow::Error,
    ) -> CodexResult<Option<DateTime<Utc>>> {
        if !turn_context
            .config
            .features
            .enabled(Feature::NonfatalClockReadErrors)
        {
            return Err(CodexErr::Fatal(format!(
                "failed to read current time: {error:#}"
            )));
        }
        tracing::error!(
            clock_read,
            thread_id = %self.thread_id,
            turn_id = %turn_context.sub_id,
            "failed to read current time; the clock provider may be stalled"
        );
        {
            let mut state = self.state.lock().await;
            let failure = (
                turn_context.sub_id.clone(),
                state.auto_compact_window_ids().window_id.clone(),
            );
            // A compacted window may no longer contain the earlier notice.
            if state.current_time_reminder.last_clock_failure.as_ref() == Some(&failure) {
                return Ok(None);
            }
            state.current_time_reminder.last_clock_failure = Some(failure);
        }
        let response_item = ContextualUserFragment::into(CurrentTimeUnavailable);
        self.record_conversation_items(
            turn_context,
            turn_context.model_info(),
            std::slice::from_ref(&response_item),
        )
        .await;
        Ok(None)
    }
}

pub(super) async fn maybe_record_current_time_reminder(
    sess: &Session,
    step: &StepContext,
    window_id: &str,
) -> CodexResult<()> {
    let turn_context = &step.turn;
    let reminder = turn_context.config.current_time_reminder.filter(|_| {
        turn_context
            .config
            .features
            .enabled(Feature::CurrentTimeReminder)
    });
    let account = TurnCost::for_step(step);
    let root_cost = account
        .as_ref()
        .filter(|_| !turn_context.root_capabilities_restricted);
    let renewal = step
        .persistent_turn_budget()
        .and_then(PersistentTurnBudget::effective_refresh_interval_seconds)
        .or_else(|| {
            root_cost?
                .budget
                .refresh_interval_seconds
                .filter(|seconds| *seconds > 0)
        });
    if reminder.is_none() && renewal.is_none() {
        return Ok(());
    }

    let Some(current_time) = sess
        .read_clock_for_context(turn_context, "reminder")
        .await?
    else {
        return Ok(());
    };

    // Use the same clock reading even when the ordinary reminder is suppressed. After a
    // long sleep, issue one fresh budget from now instead of replaying missed intervals.
    if (renewal.is_some() || root_cost.is_some())
        && let Some(start) = sess.persistent_budget_start(turn_context, renewal).await?
    {
        let renew = renewal.is_some_and(|seconds| {
            current_time.signed_duration_since(start).num_seconds() >= i64::from(seconds)
        });
        if renew {
            turn_context
                .extension_data
                .insert(PersistentRenewal(current_time));
        }
        // Only the root advances the shared window. Workers keep their own prompt exemption.
        if let Some(account) = root_cost {
            let mut spending = account
                .spending
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if renew {
                *spending = CostSpending::default();
            }
            spending.start = Some(if renew { current_time } else { start });
        }
    }
    let Some(config) = reminder else {
        return Ok(());
    };
    let config = if account.is_some_and(|account| account.default_cadence) {
        CurrentTimeReminderConfig {
            reminder_interval_seconds: 0,
            delivery_mode: CurrentTimeReminderDeliveryMode::AfterUserOrToolOutput,
            ..config
        }
    } else {
        config
    };
    let reminder_is_due = {
        let mut state = sess.state.lock().await;
        state.current_time_reminder.take_reminder_due(
            window_id,
            current_time,
            config.reminder_interval_seconds,
            config.delivery_mode,
        )
    };
    if !reminder_is_due {
        return Ok(());
    }

    let response_item = sess.current_time_reminder_message(current_time, step)?;
    sess.record_conversation_items(
        turn_context,
        turn_context.model_info(),
        std::slice::from_ref(&response_item),
    )
    .await;

    Ok(())
}
