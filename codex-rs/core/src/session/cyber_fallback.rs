//! The submitting client owns one opportunity on one live user turn. A retry
//! changes only the next step's model. Permissions and thread defaults stay put.

use super::session::Session;
use super::step_activation::check_legacy_turn_safety;
use super::step_context::StepContext;
use super::step_settings::ResolvedStepSettings;
use super::turn_context::PredictionSource;
use super::turn_context::TurnContext;
use super::turn_context::publish_next_step_settings;
use crate::agent::helper_daybreak::saved_choice;
use crate::state::ActiveTurn;
use codex_analytics::ModelFallbackSkipReason as Skip;
use codex_login::AuthOwner;
use codex_model_provider::provider_uses_first_party_auth_path;
use codex_model_provider_info::ModelProviderInfo;
use codex_model_provider_info::OPENAI_PROVIDER_ID;
use codex_models_manager::model_info::with_config_overrides;
use codex_protocol::auth::AuthMode;
use codex_protocol::config_types::SERVICE_TIER_DEFAULT_REQUEST_VALUE;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CyberFallbackPolicy;
use codex_protocol::openai_models::CatalogModel;
use codex_protocol::openai_models::ModelOrigin;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::ThreadSource;
use codex_protocol::turn_input::CyberAccessProgram;
use codex_protocol::turn_input::CyberFallbackMode;
use codex_protocol::turn_input::CyberFallbackRequest;
use codex_protocol::turn_input::NotSubmittedReason;
use codex_protocol::turn_input::TurnInput;
use codex_protocol::turn_input::TurnInputRequest;
use codex_user_input::ResolvedUserInput;
use selection::Selection;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::OnceLock;

mod selection;

pub(crate) const RETRY_MARKER: &str = codex_api::CYBER_FALLBACK_CLIENT_METADATA_KEY;
pub(super) const POLICY: CyberFallbackPolicy = CyberFallbackPolicy::DaybreakBlueV1;
pub(crate) const TARGET_PROGRAM: CyberAccessProgram = selection::TARGET_PROGRAM;

/// Read the executing host's cached rollout. This never grants program access.
pub fn cyber_fallback_enabled() -> bool {
    crate::statsig::Gate::new("codex_cyber_refusal_auto_fallback").is_enabled()
}

/// Discovery and dispatch both require the built-in provider and normal credentials.
pub fn cyber_fallback_supported_provider(id: &str, provider: &ModelProviderInfo) -> bool {
    id == OPENAI_PROVIDER_ID
        && provider.is_openai()
        && provider.base_url.is_none()
        && provider_uses_first_party_auth_path(provider)
        && provider.supports_cyber_access_programs(id)
}

pub(super) struct Admission {
    pub request: CyberFallbackRequest,
    owner: AuthOwner,
    claimed: OnceLock<()>,
}

/// Only main sampling requests on this turn can use this route. Helpers,
/// predictions, recovered turns and steers cannot inherit it.
#[derive(Debug)]
pub(crate) struct RetryRoute {
    pub(crate) owner: AuthOwner,
    pub(crate) model: String,
}

/// Set the marker after request contributors have run. Neither a client patch
/// nor a contributor can mark an ordinary request or retarget an approved one.
pub(crate) fn mark_request(
    route: Option<&RetryRoute>,
    owner: Option<&AuthOwner>,
    model: &str,
    programs: Option<codex_api::AccessPrograms>,
    metadata: &mut Option<HashMap<String, String>>,
) -> Result<(), CodexErr> {
    if let Some(metadata) = metadata {
        metadata.remove(RETRY_MARKER);
    }
    let Some(route) = route else {
        return Ok(());
    };
    if owner != Some(&route.owner) || !route.owner.is_current() {
        return Err(CodexErr::TurnAborted);
    }
    if model != route.model || programs != Some(TARGET_PROGRAM.into()) || !cyber_fallback_enabled()
    {
        return Err(CodexErr::InvalidRequest(
            "The selected retry model or Daybreak program is no longer available.".into(),
        ));
    }
    metadata.get_or_insert_default().insert(
        RETRY_MARKER.to_string(),
        format!("{}:{model}", POLICY.as_str()),
    );
    Ok(())
}

pub(super) enum Decision<'a> {
    Preview,
    Activate { announced: &'a str },
}

impl Admission {
    pub(super) fn capture(
        session: &Session,
        input: &mut TurnInputRequest<ResolvedUserInput>,
    ) -> Option<Self> {
        let request = input.start.cyber_fallback.take()?;
        let TurnInput::UserInput { content, .. } = &input.input else {
            return None;
        };
        if content.is_empty()
            || !content.iter().all(|item| {
                matches!(item, ResolvedUserInput::Text { text, .. } if !text.trim().is_empty())
            })
            || input.start.parent_turn_id.is_some()
            || input.start.root_turn_id.is_some()
            || input.start.final_output_json_schema.is_some()
            || !cyber_fallback_enabled()
        {
            return None;
        }
        let auth = &session.services.auth_manager;
        let credential = auth
            .auth_cached()
            .filter(|auth| auth.auth_mode() == AuthMode::Chatgpt)?;
        Some(Self {
            request,
            owner: auth.auth_owner_for(&credential)?,
            claimed: OnceLock::new(),
        })
    }

    pub(super) fn claim(step: &StepContext) -> Option<Arc<Self>> {
        let admission = step.turn.extension_data.get::<Self>()?;
        if step.turn_cancellation.is_cancelled() {
            return None;
        }
        admission.claimed.set(()).ok()?;
        Some(admission)
    }

    /// A progress notification can wait on a client. Repeat the live checks
    /// after delivery, under the same locks as ordinary step activation.
    pub(super) async fn decide(
        &self,
        session: &Session,
        step: &StepContext,
        decision: Decision<'_>,
    ) -> Result<String, Skip> {
        let turn = &step.turn;
        if !cyber_fallback_enabled() {
            return Err(Skip::GateDisabled);
        }
        if turn.parent_thread_id.is_some()
            || !matches!(turn.session_source, SessionSource::VSCode)
            || step.realtime.active
            || step.hook_rewrote_input
            || turn.root_capabilities_restricted
            || !matches!(
                step.settings.service_tier.as_deref(),
                None | Some(SERVICE_TIER_DEFAULT_REQUEST_VALUE)
            )
        {
            return Err(Skip::UnsupportedTurn);
        }
        if !cyber_fallback_supported_provider(&turn.config.model_provider_id, turn.provider.info())
        {
            return Err(Skip::UnsupportedHost);
        }
        let saved = saved_choice(session)
            .await
            .map_err(|_| Skip::AccessUnknown)?;
        let input_tokens = session.get_estimated_token_count(turn).await;

        let (mut active, state) = session.lock_active_with(&session.state).await;
        let running = active
            .as_mut()
            .and_then(ActiveTurn::running_mut)
            .ok_or(Skip::AttemptUnsafe)?;
        let config = &state.session_configuration;
        if self.claimed.get().is_none()
            || !Arc::ptr_eq(turn, &running.turn_context)
            || running.cancellation_token.is_cancelled()
            || step.turn_cancellation.is_cancelled()
            || turn
                .extension_data
                .get::<Self>()
                .is_none_or(|live| !std::ptr::eq(self, live.as_ref()))
            || is_retrying(turn)
            || !matches!(config.thread_source, None | Some(ThreadSource::User))
        {
            return Err(Skip::AttemptUnsafe);
        }
        let current = &step.settings;
        if !Arc::ptr_eq(current, &turn.next_step_settings())
            || !Arc::ptr_eq(current, &turn.initial_settings)
            || current.selected_collaboration_mode().model() != current.model_info.slug
            || config.step_settings.collaboration_mode.model() != current.model_info.slug
        {
            return Err(Skip::ModelLocked);
        }
        let client = &session.services.model_client;
        if !self.owner.is_current() || client.auth_owner().as_ref() != Some(&self.owner) {
            return Err(Skip::AccessUnknown);
        }
        client
            .validate_required_cyber_access_program(Some(TARGET_PROGRAM.into()))
            .map_err(|_| Skip::IncompatibleSettings)?;
        session
            .services
            .budget_policy
            .check_start()
            .map_err(|_| Skip::BudgetExhausted)?;
        let query = Selection {
            source: &current.model_info,
            program: turn.cyber_access_program,
            saved_choice: saved.into(),
            effort: current.reasoning_effort(),
            input_tokens,
        };
        let overrides = config
            .model_info_overrides
            .models_manager_config(current.personality());
        let catalog = session
            .services
            .models_manager
            .fresh_provider_models()
            .map(|models| {
                models
                    .into_iter()
                    .map(|model| with_config_overrides(model, &overrides))
                    .collect()
            });
        let settings = query.select(catalog, |model| {
            let mut selected = current.selected().clone();
            selected.collaboration_mode.settings.model = model.slug.clone();
            let mut next = ResolvedStepSettings::new(
                Arc::new(selected),
                Arc::new(CatalogModel {
                    origin: ModelOrigin::Provider,
                    model: Arc::new(model),
                }),
                &session.features,
            );
            next.mcp_approvals_reviewer_override = current.mcp_approvals_reviewer_override;
            if next.service_tier != current.service_tier
                || next.effective_reasoning_effort() != current.effective_reasoning_effort()
            {
                return Err(Skip::IncompatibleSettings);
            }
            session
                .validate_active_step_settings(
                    turn,
                    &next,
                    config,
                    &session.services.turn_environments.selections(),
                )
                .map_err(|_| Skip::IncompatibleSettings)?;
            check_legacy_turn_safety(turn, current, &next, &config.original_config_do_not_use)
                .map_err(|_| Skip::IncompatibleSettings)?;
            Ok(next)
        })?;
        // Realtime may have started while the client was acknowledging the
        // retry or we were reading preferences. Keep the guard through publication.
        let _inactive = session
            .conversation
            .try_hold_inactive()
            .ok_or(Skip::UnsupportedTurn)?;
        let model = settings.model_info.slug.clone();
        if let Decision::Activate { announced } = decision {
            if self.request.mode != CyberFallbackMode::Auto || announced != model {
                return Err(Skip::AttemptUnsafe);
            }
            if let Some(source) = session
                .services
                .thread_extension_data
                .get::<PredictionSource>()
            {
                source.invalidate_for_model_switch(&turn.sub_id);
            }
            turn.extension_data.insert(RetryRoute {
                owner: self.owner.clone(),
                model: model.clone(),
            });
            publish_next_step_settings(running, settings);
        }
        Ok(model)
    }
}

pub(super) fn is_retrying(turn: &TurnContext) -> bool {
    turn.extension_data.get::<RetryRoute>().is_some()
}

/// Called with active_turn held. A steer either invalidates the pending
/// decision or is rejected before any part of the submission is accepted.
pub(super) fn before_steer(turn: &TurnContext) -> Result<(), NotSubmittedReason> {
    if is_retrying(turn) {
        return Err(NotSubmittedReason::NotIdle);
    }
    turn.extension_data.remove::<Admission>();
    Ok(())
}

pub(super) fn steer_error() -> CodexErr {
    CodexErr::InvalidRequest(
        "Cannot steer while retrying on another model. Stop the turn or wait for it to finish."
            .into(),
    )
}

#[cfg(test)]
#[path = "cyber_fallback_tests.rs"]
mod tests;
