//! Account-bound Daybreak intent for native helpers and automatic goal turns.

pub(crate) mod turn;

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use codex_features::Feature;
use codex_login::AuthOwner;
use codex_protocol::openai_models::SavedDaybreakChoice;
use codex_thread_store::PendingDaybreakPreference;
use codex_thread_store::ThreadStoreError;

/// Enrollment is local to a fresh root or a native child admitted at spawn.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Enrollment {
    Root,
    NativeHelper,
}

/// Request that a speculative root opt out of the propagation experiment.
pub(crate) struct PreventRootEnrollment;

/// The saved choice and the account under which the choice was observed.
#[derive(Clone, Debug)]
pub(crate) struct SavedIntent {
    pub(crate) choice: Result<SavedDaybreakChoice, String>,
    pub(crate) owner: AuthOwner,
}

pub(crate) fn eligible_owner(session: &Session) -> Option<AuthOwner> {
    let manager = &session.services.auth_manager;
    let credential = manager.auth_cached().filter(|auth| {
        auth.is_chatgpt_auth()
            || (auth.is_api_key_auth() && session.enabled(Feature::ApiKeyCyberAccessPrograms))
    })?;
    manager.auth_owner_for(&credential)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SavedChoiceSource {
    Goal,
    Helper,
}

pub(crate) async fn spawning_intent(
    parent: &Session,
    turn: &TurnContext,
    spawn_owner: Option<&AuthOwner>,
) -> Option<SavedIntent> {
    let owner = spawn_owner?;
    if turn.config.model_provider_id != codex_model_provider_info::OPENAI_PROVIDER_ID
        || !codex_model_provider::provider_uses_first_party_auth_path(turn.provider.info())
    {
        return None;
    }
    // Goals and nested helpers already resolved the choice for this turn.
    if let Some(intent) = turn.extension_data.get::<SavedIntent>() {
        return Some(intent.as_ref().clone());
    }
    if parent
        .services
        .thread_extension_data
        .get::<Enrollment>()
        .as_deref()
        != Some(&Enrollment::Root)
    {
        return None;
    }
    let choice = match saved_choice(parent, SavedChoiceSource::Helper).await {
        Ok(Some(enabled)) => Ok(SavedDaybreakChoice::from(Some(enabled))),
        Ok(None) => return None,
        Err(error) => Err(error),
    };
    Some(SavedIntent {
        choice,
        owner: owner.clone(),
    })
}

pub(crate) async fn saved_choice(
    session: &Session,
    source: SavedChoiceSource,
) -> Result<Option<bool>, String> {
    let thread_id = session.thread_id();
    let read_error =
        |error| format!("Could not read the Daybreak preference for thread {thread_id}: {error}");
    let pending =
        PendingDaybreakPreference::read(session.services.thread_store.as_ref(), thread_id)
            .await
            .map_err(read_error)?;
    let Some(live) = session.live_thread() else {
        return Ok(None);
    };
    let stored = match live
        .read_thread(
            /*include_archived*/ false, /*include_history*/ false,
        )
        .await
    {
        Ok(thread) => {
            if source == SavedChoiceSource::Goal
                && pending.resolve(thread.daybreak_enabled).is_some()
                && let Some(auth) = session.services.auth_manager.auth_cached()
                && (thread
                    .creator_account_id
                    .is_some_and(|id| auth.get_account_id().as_ref() != Some(&id))
                    || thread
                        .creator_user_id
                        .is_some_and(|id| auth.get_chatgpt_user_id().as_ref() != Some(&id)))
            {
                return Err(turn::ACCOUNT_CHANGED.to_owned());
            }
            thread.daybreak_enabled
        }
        // The live handle already selects the thread for a typed not-found response.
        Err(error)
            if matches!(error, ThreadStoreError::ThreadNotFound { .. })
                || error.is_missing_for_read(thread_id) =>
        {
            None
        }
        Err(error) => return Err(read_error(error)),
    };
    Ok(pending.resolve(stored))
}
