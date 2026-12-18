//! Ordered environment bindings for one turn. Refreshing startup never
//! substitutes an executor from the live registry.

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

use codex_environment_id::EnvironmentIdPair;
use codex_environment_id::RegisteredEnvironmentId;
use codex_exec_server::Environment;
use codex_protocol::capabilities::EnvironmentCapabilityRoots;
use codex_protocol::capabilities::SelectedCapabilityRoot;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::items::MessageFileEnvironment;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::EnvironmentConfigState;
use codex_protocol::protocol::TurnEnvironmentRequest;
use codex_protocol::protocol::TurnEnvironmentSelection;
use codex_skills_extension::EnvironmentSkillRequirements;
use codex_state::SessionModelIdMapping;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::LegacyAppPathString;
use codex_utils_path_uri::PathUri;
use futures::FutureExt;

use super::ResolveEnvError;
use super::TurnEnvironmentState;
use crate::environment_selection::StartingTurnEnvironment;
use crate::session::turn_context::TurnEnvironment;

/// Existing environment bindings captured for a turn. Internal child threads can
/// retain these bindings without resolving a different set of environments.
#[derive(Clone, Debug, Default)]
pub struct TurnEnvironmentSnapshot {
    // Keep every selected environment, including failures, in its original order.
    pub(crate) environments: Vec<TurnEnvironmentState>,
}

/// A lossy native path could resolve a relative link in a different directory.
fn message_file_path(path: &PathUri) -> Option<LegacyAppPathString> {
    let native = LegacyAppPathString::from(path.clone());
    (native.to_inferred_path_uri().as_ref() == Some(path)).then_some(native)
}

impl TurnEnvironmentSnapshot {
    pub(crate) fn registered_ids(&self) -> impl Iterator<Item = RegisteredEnvironmentId> + '_ {
        self.environments
            .iter()
            .map(|state| RegisteredEnvironmentId::new(&state.selection().environment_id))
    }

    /// Resolve aliases in captured selection order, including starting and failed executors.
    pub async fn environment_ids(
        &self,
        mapping: &SessionModelIdMapping,
    ) -> CodexResult<Vec<EnvironmentIdPair>> {
        let mut ids = Vec::with_capacity(self.environments.len());
        for registered in self.registered_ids() {
            let id = mapping.get_or_assign(registered).await.map_err(|error| {
                CodexErr::Fatal(format!("failed to assign environment ID: {error:#}"))
            })?;
            ids.push(id);
        }
        Ok(ids)
    }

    /// Keeps the original root order for child threads and saved history.
    pub(crate) fn selected_capability_roots(&self) -> Vec<SelectedCapabilityRoot> {
        EnvironmentCapabilityRoots::collect(
            self.environments
                .iter()
                .map(|environment| &environment.selection().selected_capability_roots),
        )
    }

    pub(crate) fn has_full_access(
        &self,
        approval_policy: AskForApproval,
        thread_profile: &PermissionProfile,
    ) -> bool {
        codex_protocol::protocol::has_full_access(
            approval_policy,
            thread_profile,
            self.refresh_readiness()
                .environments
                .iter()
                .map(|environment| match environment {
                    TurnEnvironmentState::Ready(environment) => &environment.selection.config,
                    TurnEnvironmentState::Starting(_) | TurnEnvironmentState::Failed { .. } => {
                        &EnvironmentConfigState::Pending
                    }
                }),
        )
    }

    /// Promotes completed startup work without adopting newer thread selections.
    pub(crate) fn refresh_readiness(&self) -> Self {
        let environments = self
            .environments
            .iter()
            .map(|environment| match environment {
                TurnEnvironmentState::Ready(environment) => {
                    TurnEnvironmentState::Ready(environment.clone())
                }
                TurnEnvironmentState::Starting(environment) => {
                    TurnEnvironmentState::from_resolution(
                        environment.clone(),
                        environment.resolution.clone().now_or_never(),
                    )
                }
                TurnEnvironmentState::Failed { .. } => environment.clone(),
            })
            .collect();
        Self { environments }
    }

    pub(crate) fn turn_environments(&self) -> impl Iterator<Item = &TurnEnvironment> {
        self.environments.iter().filter_map(|environment| {
            let TurnEnvironmentState::Ready(environment) = environment else {
                return None;
            };
            Some(environment)
        })
    }

    pub(crate) fn starting(&self) -> impl Iterator<Item = &StartingTurnEnvironment> {
        self.environments.iter().filter_map(|environment| {
            let TurnEnvironmentState::Starting(environment) = environment else {
                return None;
            };
            Some(environment)
        })
    }

    pub(crate) fn ready_environment_handles(&self) -> HashMap<String, Arc<Environment>> {
        self.turn_environments()
            .map(|environment| {
                (
                    environment.selection.environment_id.clone(),
                    Arc::clone(environment.environment()),
                )
            })
            .collect()
    }

    /// Unavailable selections reserve their IDs so discovery cannot substitute a registry handle.
    pub(crate) fn captured_environments(&self) -> HashMap<String, Option<Arc<Environment>>> {
        self.environments
            .iter()
            .map(|state| {
                let handle = match state {
                    TurnEnvironmentState::Ready(env) => Some(env.environment().clone()),
                    TurnEnvironmentState::Starting(_) | TurnEnvironmentState::Failed { .. } => None,
                };
                (state.selection().environment_id.clone(), handle)
            })
            .collect()
    }

    /// Index captured states once so a child can consume them in its own selection order.
    pub(in crate::environment_selection) fn into_states_by_id(
        self,
    ) -> HashMap<String, TurnEnvironmentState> {
        self.environments
            .into_iter()
            .map(|env| (env.selection().environment_id.clone(), env))
            .collect()
    }

    /// Select by identity before checking readiness. Never consult the live registry here.
    pub(crate) fn resolve_env(
        &self,
        target: Option<&str>,
    ) -> Result<&TurnEnvironment, ResolveEnvError> {
        let state = match (target, self.environments.as_slice()) {
            (Some(id), selections) => selections
                .iter()
                .find(|state| state.selection().environment_id == id)
                .ok_or_else(|| ResolveEnvError::NotSelected(id.to_owned()))?,
            (None, []) => return Err(ResolveEnvError::NoSelection),
            (None, [only]) => only,
            (None, _) => return Err(ResolveEnvError::TargetRequired),
        };
        match state {
            TurnEnvironmentState::Ready(environment) => Ok(environment),
            TurnEnvironmentState::Starting(_) | TurnEnvironmentState::Failed { .. } => Err(
                ResolveEnvError::Unavailable(state.selection().environment_id.clone()),
            ),
        }
    }

    /// Resolve file links against the environment that produced this message.
    /// The live selection may already have changed by the time the item completes.
    pub(crate) fn message_file_environment(&self) -> Option<MessageFileEnvironment> {
        let environment = self.resolve_env(/*target*/ None).ok()?;
        if !environment.environment().is_remote() {
            return None;
        }
        let cwd = message_file_path(environment.cwd())?;
        let workspace_roots = match environment.workspace_roots() {
            [] => vec![cwd.clone()],
            roots => roots.iter().filter_map(message_file_path).collect(),
        };
        if workspace_roots.is_empty() {
            return None;
        }
        Some(MessageFileEnvironment {
            environment_id: environment.selection.environment_id.clone(),
            cwd: Some(cwd),
            workspace_roots,
        })
    }

    pub(crate) fn default_workspace_root_uris(&self) -> &[PathUri] {
        match self.environments.as_slice() {
            [only] => &only.selection().workspace_roots,
            _ => &[],
        }
    }

    pub(crate) fn permission_profile_or_else(
        &self,
        fallback: impl FnOnce() -> PermissionProfile,
    ) -> PermissionProfile {
        self.resolve_env(/*target*/ None).map_or_else(
            |_| fallback(),
            TurnEnvironment::permission_profile_with_workspace_roots,
        )
    }

    pub(crate) fn local(&self) -> Option<&TurnEnvironment> {
        self.turn_environments()
            .find(|environment| !environment.environment().is_remote())
    }

    pub(crate) fn local_environment_cwd(&self) -> Option<AbsolutePathBuf> {
        self.local_selection()
            .and_then(|selection| selection.cwd.to_abs_path().ok())
    }

    /// The local workspace remains host-owned while its executor is still starting.
    pub(crate) fn local_selection(&self) -> Option<&TurnEnvironmentSelection> {
        self.environments
            .iter()
            .find_map(|environment| match environment {
                TurnEnvironmentState::Ready(environment)
                    if !environment.environment().is_remote() =>
                {
                    Some(&environment.selection)
                }
                TurnEnvironmentState::Ready(_) => None,
                TurnEnvironmentState::Starting(environment)
                    if environment.selection.environment_id
                        == codex_exec_server::LOCAL_ENVIRONMENT_ID =>
                {
                    Some(&environment.selection)
                }
                TurnEnvironmentState::Starting(_) | TurnEnvironmentState::Failed { .. } => None,
            })
    }

    #[cfg(test)]
    pub(crate) fn default_environment(&self) -> Option<Arc<codex_exec_server::Environment>> {
        self.resolve_env(/*target*/ None)
            .ok()
            .map(|environment| Arc::clone(environment.environment()))
    }

    pub(crate) fn to_selections(&self) -> Vec<TurnEnvironmentSelection> {
        // TODO(anp): Keep unavailable selections so a delegated turn can't gain a default.
        self.turn_environments()
            .map(TurnEnvironment::selection)
            .collect()
    }

    /// Captures requirements from the selected registration even when connection setup fails.
    pub(crate) fn required_skills(&self) -> impl Iterator<Item = EnvironmentSkillRequirements<'_>> {
        self.environments.iter().filter_map(|environment| {
            let (selection, required) = match environment {
                TurnEnvironmentState::Ready(environment) => (
                    &environment.selection,
                    environment.environment().required_skills(),
                ),
                TurnEnvironmentState::Starting(environment) => (
                    &environment.selection,
                    environment.attachment.environment.required_skills(),
                ),
                TurnEnvironmentState::Failed {
                    selection,
                    required_skills,
                    ..
                } => (selection, required_skills.as_slice()),
            };
            if required.is_empty() {
                None
            } else {
                Some(EnvironmentSkillRequirements {
                    environment_id: &selection.environment_id,
                    skill_names: required,
                })
            }
        })
    }

    /// Select from the captured bindings, never the global executor registry.
    pub(crate) fn select_for_child(&self, ids: &[String]) -> Result<Self, String> {
        let mut seen = HashSet::new();
        let ready = self.refresh_readiness();
        let mut environments = Vec::with_capacity(ids.len());
        for id in ids {
            if !seen.insert(id) {
                return Err(format!("duplicate environment id `{id}`"));
            }
            let environment = ready.resolve_env(Some(id)).map_err(|err| err.to_string())?;
            environments.push(TurnEnvironmentState::Ready(environment.clone()));
        }
        Ok(Self { environments })
    }

    /// Requests for native children retain ready and starting attachments from their spawning step.
    pub(crate) fn inheritable_requests(&self) -> Vec<TurnEnvironmentRequest> {
        self.environments
            .iter()
            .filter_map(|environment| match environment {
                TurnEnvironmentState::Ready(environment) => Some(environment.selection()),
                TurnEnvironmentState::Starting(environment) => Some(
                    environment
                        .config_origin
                        .into_input_selection(environment.selection.clone()),
                ),
                TurnEnvironmentState::Failed { .. } => None,
            })
            .map(TurnEnvironmentSelection::into_request)
            .collect()
    }

    /// Returns every captured selection, including those still starting or unable to connect.
    pub(crate) fn all_selections(&self) -> Vec<TurnEnvironmentSelection> {
        self.environments
            .iter()
            .map(|environment| match environment {
                TurnEnvironmentState::Ready(environment) => environment.selection(),
                TurnEnvironmentState::Starting(environment) => environment
                    .config_origin
                    .into_input_selection(environment.selection.clone()),
                TurnEnvironmentState::Failed { selection, .. } => selection.clone(),
            })
            .collect()
    }

    pub(crate) fn single_local_environment(&self) -> Option<&TurnEnvironment> {
        self.resolve_env(/*target*/ None)
            .ok()
            .filter(|env| !env.environment().is_remote())
    }

    pub(crate) fn single_local_environment_cwd(&self) -> Option<AbsolutePathBuf> {
        // TODO(anp): Migrate local-environment consumers to PathUri so this compatibility
        // conversion can be removed.
        self.single_local_environment()?.cwd().to_abs_path().ok()
    }
}
