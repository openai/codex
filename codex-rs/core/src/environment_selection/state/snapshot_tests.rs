#![cfg(test)]
//! Snapshot fixtures for tests that need to construct or adjust captured executors.

use super::*;

impl TurnEnvironmentSnapshot {
    pub(crate) fn from_ready(environments: impl IntoIterator<Item = TurnEnvironment>) -> Self {
        Self {
            status_mode: EnvironmentStatusMode::Inline,
            environments: environments
                .into_iter()
                .map(TurnEnvironmentState::ready)
                .collect(),
        }
    }

    pub(crate) fn push_ready(&mut self, environment: TurnEnvironment) {
        self.environments
            .push(TurnEnvironmentState::ready(environment));
    }

    pub(crate) fn push_failed(&mut self, selection: TurnEnvironmentSelection, error: &str) {
        self.environments.push(TurnEnvironmentState {
            lifecycle: Lifecycle::Failed {
                selection,
                required_skills: Vec::new(),
                error: error.to_owned(),
            },
        });
    }

    pub(crate) fn ready_mut(&mut self, index: usize) -> &mut TurnEnvironment {
        let Lifecycle::Ready(env) = &mut self.environments[index].lifecycle else {
            panic!("expected a ready environment at index {index}");
        };
        env
    }

    pub(crate) fn truncate(&mut self, len: usize) {
        self.environments.truncate(len);
    }

    pub(in crate::environment_selection) fn retain_inheritable(&mut self) {
        self.environments
            .retain(|env| !matches!(env.lifecycle, Lifecycle::Failed { .. }));
    }
}
