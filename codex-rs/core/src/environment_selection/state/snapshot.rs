//! Ordered environment bindings for one turn. Refreshing startup never
//! substitutes an executor from the live registry.

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

use codex_environment_id::EnvironmentIdPair;
use codex_environment_id::EnvironmentNames;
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

use super::EnvironmentStatusMode;
use super::Lifecycle;
use super::ResolveEnvError;
use super::TurnEnvironmentState;
use crate::environment_selection::StartingTurnEnvironment;
use crate::session::turn_context::TurnEnvironment;

/// Existing environment bindings captured for a turn. Internal child threads can
/// retain these bindings without resolving a different set of environments.
#[derive(Clone, Debug, Default)]
pub struct TurnEnvironmentSnapshot {
    pub(crate) status_mode: EnvironmentStatusMode,
    // Keep every selected environment, including failures, in its original order.
    environments: Vec<TurnEnvironmentState>,
}

/// A lossy native path could resolve a relative link in a different directory.
fn message_file_path(path: &PathUri) -> Option<LegacyAppPathString> {
    let native = LegacyAppPathString::from(path.clone());
    (native.to_inferred_path_uri().as_ref() == Some(path)).then_some(native)
}

impl TurnEnvironmentSnapshot {
    pub(in crate::environment_selection) fn from_starting(
        environments: impl IntoIterator<Item = StartingTurnEnvironment>,
    ) -> Self {
        Self {
            status_mode: EnvironmentStatusMode::Inline,
            environments: environments
                .into_iter()
                .map(TurnEnvironmentState::starting)
                .collect(),
        }
    }

    /// All registrations in captured order, including those without an executor.
    pub(crate) fn registrations(&self) -> impl ExactSizeIterator<Item = &TurnEnvironmentState> {
        self.environments.iter()
    }

    /// Preserve the captured order and bindings when restricting a resumed child.
    pub(crate) fn retain_ids(&mut self, ids: &[String]) {
        self.environments
            .retain(|env| ids.contains(&env.selection().environment_id));
    }

    pub(crate) fn registered_ids(&self) -> impl Iterator<Item = RegisteredEnvironmentId> + '_ {
        self.registrations()
            .map(|state| RegisteredEnvironmentId::new(&state.selection().environment_id))
    }

    /// Preserve the session's naming mode even for an empty selection.
    pub(crate) async fn environment_names(
        &self,
        mapping: &SessionModelIdMapping,
    ) -> CodexResult<EnvironmentNames> {
        if !mapping.short_environment_ids() {
            return Ok(EnvironmentNames::Registered);
        }
        Ok(EnvironmentNames::Assigned(
            self.environment_ids(mapping).await?.into(),
        ))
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
                .map(|environment| match &environment.lifecycle {
                    Lifecycle::Ready(environment) => &environment.selection.config,
                    Lifecycle::Starting(_) | Lifecycle::Failed { .. } => {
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
            .map(|state| match &state.lifecycle {
                Lifecycle::Starting(environment) => TurnEnvironmentState::from_resolution(
                    environment.clone(),
                    environment.resolution.clone().now_or_never(),
                ),
                Lifecycle::Ready(_) | Lifecycle::Failed { .. } => state.clone(),
            })
            .collect();
        Self {
            environments,
            status_mode: self.status_mode,
        }
    }

    pub(crate) fn turn_environments(&self) -> impl Iterator<Item = &TurnEnvironment> {
        self.registrations()
            .filter_map(TurnEnvironmentState::resolved)
    }

    pub(crate) fn starting(&self) -> impl Iterator<Item = &StartingTurnEnvironment> {
        self.environments.iter().filter_map(|environment| {
            let Lifecycle::Starting(environment) = &environment.lifecycle else {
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

    /// Keep each unavailable target on its captured handle.
    pub(crate) fn mcp_executors(&self) -> HashMap<String, Arc<Environment>> {
        let mut executors = self.ready_environment_handles();
        let startups = self
            .registrations()
            .filter_map(TurnEnvironmentState::startup);
        for startup in startups.filter(|s| s.inherited_offline) {
            executors.insert(
                startup.selection.environment_id.clone(),
                Arc::clone(&startup.attachment.environment),
            );
        }
        executors
    }

    /// Unavailable selections reserve their IDs so discovery cannot substitute a registry handle.
    pub(crate) fn captured_environments(&self) -> HashMap<String, Option<Arc<Environment>>> {
        self.environments
            .iter()
            .map(|state| {
                let handle = state.resolved().map(|env| Arc::clone(env.environment()));
                (state.selection().environment_id.clone(), handle)
            })
            .collect()
    }

    /// Select by identity before checking readiness. Never consult the live registry here.
    pub(crate) fn get(&self, id: &str) -> Option<&TurnEnvironmentState> {
        self.registrations()
            .find(|env| env.selection().environment_id == id)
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

    pub(crate) fn get_by_name(
        &self,
        names: &EnvironmentNames,
        name: &str,
    ) -> Option<&TurnEnvironmentState> {
        self.get(names.resolve(name)?)
    }

    pub(crate) fn resolve_env(
        &self,
        target: Option<&str>,
    ) -> Result<&TurnEnvironment, ResolveEnvError> {
        self.resolve_model_env(&EnvironmentNames::Registered, target)
    }

    /// Select by the name the caller saw, then check readiness on that same binding.
    pub(crate) fn resolve_model_env(
        &self,
        names: &EnvironmentNames,
        target: Option<&str>,
    ) -> Result<&TurnEnvironment, ResolveEnvError> {
        let selected = match (target, self.environments.as_slice()) {
            (Some(name), _) => self
                .get_by_name(names, name)
                .ok_or_else(|| ResolveEnvError::NotSelected(name.to_owned()))?,
            (None, []) => return Err(ResolveEnvError::NoSelection),
            (None, [only]) => only,
            (None, _) => return Err(ResolveEnvError::TargetRequired),
        };
        selected
            .for_execution(self.status_mode)
            .map_err(|err| err.for_model(names))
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
            .find_map(|environment| match &environment.lifecycle {
                Lifecycle::Ready(environment) if !environment.environment().is_remote() => {
                    Some(&environment.selection)
                }
                Lifecycle::Ready(_) => None,
                Lifecycle::Starting(environment)
                    if environment.selection.environment_id
                        == codex_exec_server::LOCAL_ENVIRONMENT_ID =>
                {
                    Some(&environment.selection)
                }
                Lifecycle::Starting(_) | Lifecycle::Failed { .. } => None,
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
            let (selection, required) = match &environment.lifecycle {
                Lifecycle::Ready(environment) => (
                    &environment.selection,
                    environment.environment().required_skills(),
                ),
                Lifecycle::Starting(_) | Lifecycle::Failed { .. } => {
                    let startup = environment.startup()?;
                    (
                        &startup.selection,
                        startup.attachment.environment.required_skills(),
                    )
                }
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
    pub(crate) fn select_for_child(
        &self,
        names: &EnvironmentNames,
        ids: &[String],
    ) -> Result<Self, String> {
        let mut seen = HashSet::new();
        let ready = self.refresh_readiness();
        let mut environments = Vec::with_capacity(ids.len());
        for id in ids {
            if !seen.insert(id) {
                return Err(format!("duplicate environment id `{id}`"));
            }
            let environment = ready
                .resolve_model_env(names, Some(id))
                .map_err(|err| err.to_string())?;
            environments.push(TurnEnvironmentState::ready(environment.clone()));
        }
        Ok(Self {
            environments,
            status_mode: self.status_mode,
        })
    }

    /// Retaining an offline remote must preserve the whole target list, so recovery cannot
    /// create a default. A local configuration failure stays failed via its input or owner reply.
    pub(crate) fn prepare_native_worker(
        &mut self,
        resume_without_eviction: bool,
    ) -> Vec<TurnEnvironmentRequest> {
        if !self.registrations().any(|s| {
            s.inherited_offline()
                || matches!(&s.lifecycle, Lifecycle::Failed { captured: Some(c), .. }
                    if c.attachment.environment.is_remote())
        }) {
            return self.inheritable_requests();
        }
        self.environments
            .iter_mut()
            .filter_map(|state| {
                if let Lifecycle::Failed { captured, .. } = &mut state.lifecycle {
                    Arc::make_mut(captured.as_mut()?).inherited_offline = true;
                }
                let mut selection = match state.resolved() {
                    Some(ready) => ready.selection(),
                    None => state.startup()?.input_selection(),
                };
                // A cold wake has only the parent's snapshot. Its last turn may have stale grants.
                if resume_without_eviction && state.inherited_offline() {
                    selection.config = state.resume_config(&selection, /*owner*/ None);
                }
                Some(selection.into_request())
            })
            .collect()
    }

    /// Hosts receiving only requests have no captured executor for a failed target.
    pub(crate) fn inheritable_requests(&self) -> Vec<TurnEnvironmentRequest> {
        self.environments
            .iter()
            .filter_map(|environment| match &environment.lifecycle {
                Lifecycle::Ready(environment) => Some(environment.selection()),
                Lifecycle::Starting(environment) => Some(
                    environment
                        .config_origin
                        .into_input_selection(environment.selection.clone()),
                ),
                Lifecycle::Failed { .. } => None,
            })
            .map(TurnEnvironmentSelection::into_request)
            .collect()
    }

    /// Returns every captured selection, including those still starting or unable to connect.
    pub(crate) fn all_selections(&self) -> Vec<TurnEnvironmentSelection> {
        self.environments
            .iter()
            .map(|environment| match &environment.lifecycle {
                Lifecycle::Ready(environment) => environment.selection(),
                Lifecycle::Starting(environment) => environment
                    .config_origin
                    .into_input_selection(environment.selection.clone()),
                Lifecycle::Failed { selection, .. } => selection.clone(),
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

#[cfg(test)]
#[path = "snapshot_tests.rs"]
mod tests;
