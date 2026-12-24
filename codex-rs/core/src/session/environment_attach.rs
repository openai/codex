//! Attach a prepared environment to the active turn and the thread's inherited settings.

use super::Session;
use super::Submission;
use super::SubmissionOp;
use super::environment::validate_environment_configs;
use super::new_submission_id;
use super::thread_settings;
use crate::CodexThread;
use crate::environment_selection::TurnEnvironmentSnapshot;
use crate::environment_selection::validate_environment_ids_and_cwds;
use crate::state::ActiveTurn;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::protocol::TurnEnvironmentRequest;
use codex_protocol::protocol::TurnEnvironmentSelection;
use codex_protocol::protocol::W3cTraceContext;
use tokio::sync::oneshot;

pub(crate) struct EnvironmentAttach {
    turn_id: String,
    environment: TurnEnvironmentRequest,
    reply: oneshot::Sender<CodexResult<()>>,
}

impl CodexThread {
    /// Adds a prepared environment to the next step and to this thread's settings for later turns.
    pub async fn attach_environment(
        &self,
        turn_id: String,
        environment: TurnEnvironmentRequest,
        trace: Option<W3cTraceContext>,
    ) -> CodexResult<()> {
        let (reply, outcome) = oneshot::channel();
        self.io
            .submit_with_id(Box::new(Submission {
                id: new_submission_id(),
                op: SubmissionOp::AttachEnvironment(Box::new(EnvironmentAttach {
                    turn_id,
                    environment,
                    reply,
                })),
                trace,
                turn_extension_init: None,
                parent_turn_id: None,
                root_turn_id: None,
                residency_guard: None,
                message_delivery: None,
            }))
            .await?;
        tokio::select! {
            biased;
            result = outcome => result.unwrap_or(Err(CodexErr::InternalAgentDied)),
            () = self.io.session_loop_termination.clone() => Err(CodexErr::InternalAgentDied),
        }
    }
}

impl EnvironmentAttach {
    pub(super) async fn apply(self, session: &Session, submission_id: String) {
        let _settings_guard = thread_settings::acquire_persistence_lock(session).await;
        let result = session
            .append_environment(&self.turn_id, self.environment)
            .await;
        if result.is_ok() {
            thread_settings::emit_applied(
                session,
                submission_id,
                session.thread_settings_snapshot().await,
            )
            .await;
        }
        let _ = self.reply.send(result);
    }
}

impl Session {
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "validate and publish both lists under the active turn and session locks"
    )]
    async fn append_environment(
        &self,
        turn_id: &str,
        environment: TurnEnvironmentRequest,
    ) -> CodexResult<()> {
        let active = self.active_turn.lock().await;
        let mut state = self.state.lock().await;
        let running = active
            .as_ref()
            .and_then(ActiveTurn::running)
            .filter(|running| {
                running.turn_context.sub_id == turn_id && !running.cancellation_token.is_cancelled()
            })
            .ok_or_else(|| {
                CodexErr::InvalidRequest("environment attach turn is no longer active".into())
            })?;

        let selection =
            TurnEnvironmentSelection::new(environment, &self.services.selected_capability_roots);
        let bindings = &self.services.turn_environments;
        let append = |mut list: Vec<TurnEnvironmentSelection>,
                      existing: TurnEnvironmentSnapshot| {
            if !list.iter().any(|existing| {
                existing.environment_id == selection.environment_id && existing.cwd == selection.cwd
            }) {
                list.push(selection.clone());
                list.sort_by(|a, b| a.environment_id.cmp(&b.environment_id));
            }
            validate_environment_ids_and_cwds(
                &bindings.environment_manager(),
                // Existing offline targets were validated when selected and
                // remain bound even if deregistered. Always validate the new ID.
                list.iter()
                    .filter(|env| {
                        env.environment_id == selection.environment_id
                            || !existing.get(&env.environment_id).is_some_and(|bound| {
                                bound.inherited_offline()
                                    && bound.selection().has_same_workspace(env)
                            })
                    })
                    .map(|env| (env.environment_id.as_str(), &env.cwd)),
            )?;
            Ok::<_, CodexErr>(list)
        };
        // A turn may override its thread's defaults. Extend each list from its own selection.
        let configuration = &mut state.session_configuration;
        let active = bindings.active_bindings();
        let current = append(active.all_selections(), active)?;
        let inherited = append(
            configuration.environments.clone(),
            bindings.configured_snapshot_now(),
        )?;
        validate_environment_configs(
            &current,
            &self.features,
            running.turn_context.config.spawn_environment_ids.as_deref(),
        )
        .and_then(|()| configuration.validate(&inherited))
        .and_then(|()| {
            self.validate_active_step_settings(
                &running.turn_context,
                &running.turn_context.next_step_settings(),
                configuration,
                &current,
            )
        })
        .map_err(|error| CodexErr::InvalidRequest(error.to_string()))?;

        bindings.update_thread_selections(&current, &inherited);
        configuration.environments = inherited;
        Ok(())
    }
}
