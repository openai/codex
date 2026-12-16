//! Persist the saved choice on a native queue item and resolve it against the dispatch model.

use super::SavedIntent;
use super::eligible_owner;
use super::saved_choice;
use super::turn::DaybreakTurnAdmission;
use super::turn::SavedProgramResolution;
use super::turn::select_program;
use crate::CodexThread;
use crate::TurnInputRequest;
use crate::WithTurnExtensionData;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use codex_login::AuthOwner;
use codex_protocol::ThreadId;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result;
use codex_protocol::openai_models::SavedDaybreakChoice;
use codex_protocol::turn_input::CyberAccessProgram;
use serde::Deserialize;
use serde::Serialize;
use uuid::Uuid;

const OWNER_UNVERIFIED: &str = "Can't verify the account for this queued message's Daybreak choice. Remove the message and queue it again.";

/// A queued turn with no choice must not consult the root's later toggle at spawn.
pub(super) struct QueuedWithoutChoice;

/// Tokens without a stable user ID can only bind a preference to this live thread
/// and credential owner. Only the random key goes into the queue.
struct LiveQueueOwner {
    owner: AuthOwner,
    key: String,
}

/// Local preference only. No credentials, grant or model-specific authorization is stored.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct QueuedDaybreak {
    thread_id: ThreadId,
    owner_key: String,
    enabled: bool,
}

impl std::fmt::Debug for QueuedDaybreak {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QueuedDaybreak").finish_non_exhaustive()
    }
}

impl QueuedDaybreak {
    pub async fn capture(thread: &CodexThread) -> Result<Option<Self>> {
        let session = &thread.session;
        if !super::supported_config(session.get_config().await.as_ref())
            || !codex_model_provider::provider_uses_first_party_auth_path(&session.provider().await)
        {
            return Ok(None);
        }
        let manager = &session.services.auth_manager;
        let Some(owner) = manager
            .auth_cached()
            .filter(codex_login::CodexAuth::is_chatgpt_auth)
            .and_then(|auth| manager.auth_owner_for(&auth))
        else {
            return Ok(None);
        };
        let Some(enabled) = saved_choice(session)
            .await
            .map_err(CodexErr::InvalidRequest)?
        else {
            return Ok(None);
        };
        let owner_key = if let Some(key) = owner.chatgpt_preference_key() {
            key
        } else {
            let data = thread.thread_extension_data();
            data.insert_if(
                LiveQueueOwner {
                    owner: owner.clone(),
                    key: Uuid::new_v4().to_string(),
                },
                |current| current.is_none_or(|current| !current.owner.is_current()),
            );
            data.get::<LiveQueueOwner>()
                .filter(|live| live.owner == owner && owner.is_current())
                .ok_or_else(|| CodexErr::InvalidRequest(OWNER_UNVERIFIED.to_owned()))?
                .key
                .clone()
        };
        Ok(Some(Self {
            thread_id: session.thread_id(),
            owner_key,
            enabled,
        }))
    }

    /// Mark the item even when it has no saved choice. A later toggle must not affect it.
    pub fn attach(
        request: TurnInputRequest,
        choice: Option<Self>,
    ) -> WithTurnExtensionData<TurnInputRequest> {
        let mut data = codex_extension_api::ExtensionDataInit::new();
        data.insert(DaybreakTurnAdmission::Queue(choice));
        WithTurnExtensionData::new(request, data)
    }

    pub(super) fn apply(&self, session: &Session, turn: &mut TurnContext) {
        if turn.cyber_access_program.is_some() {
            return;
        }
        let resolution = eligible_owner(session)
            .filter(|owner| {
                session.thread_id() == self.thread_id
                    && (owner.chatgpt_preference_key().as_ref() == Some(&self.owner_key)
                        || session.services.thread_extension_data.get::<LiveQueueOwner>()
                            .is_some_and(|live| live.owner == *owner && live.key == self.owner_key))
            })
            .ok_or_else(|| OWNER_UNVERIFIED.to_owned())
            .and_then(|owner| {
                let choice = SavedDaybreakChoice::from(Some(self.enabled));
                let model = turn.model_info();
                let program = select_program(model, choice)?;
                // A queued user message can wait for a compatible model instead of
                // falling back to Standard like an automatic goal or helper.
                if self.enabled && program == Some(CyberAccessProgram::Standard) {
                    return Err(format!(
                        "Model {} does not advertise Daybreak support. Choose a compatible model or queue the message again with Daybreak off.",
                        model.slug
                    ));
                }
                turn.cyber_access_program = program;
                turn.extension_data.insert(SavedIntent {
                    choice: Ok(choice),
                    owner: owner.clone(),
                });
                Ok(owner)
            });
        turn.extension_data
            .insert(SavedProgramResolution::new(resolution, OWNER_UNVERIFIED));
    }
}
