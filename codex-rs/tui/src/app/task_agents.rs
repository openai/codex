//! An agent tree belongs to the task that opened it, including when only the
//! subscription survives. Focusing a different editor does not move the tree.

use super::App;
use super::agent_navigation::AgentNavigationState;
use super::backend_threads::ParkedSubscription;
use crate::backend_id::ThreadKey;
use std::collections::HashMap;

#[derive(Default)]
pub(super) struct TaskAgents {
    pub(super) roots: HashMap<ThreadKey, AgentNavigationState>,
    /// Provisional ownership received before the first session is attached.
    pub(super) pending: AgentNavigationState,
}

impl TaskAgents {
    pub(super) fn get(&self, root: Option<ThreadKey>) -> &AgentNavigationState {
        root.and_then(|key| self.roots.get(&key))
            .unwrap_or(&self.pending)
    }

    /// A child can be open as its own task and belong to a parked ancestor.
    pub(super) fn parked_trees<'a>(
        &'a mut self,
        key: ThreadKey,
        stores: &'a HashMap<ThreadKey, ParkedSubscription>,
    ) -> impl Iterator<Item = (ThreadKey, &'a mut AgentNavigationState)> {
        self.roots.iter_mut().filter_map(move |(&root, tree)| {
            (root.backend_id == key.backend_id
                && stores.contains_key(&root)
                && (root == key || tree.get(&key.thread_id).is_some()))
            .then_some((root, tree))
        })
    }
}

impl App {
    pub(super) fn agents(&self) -> &AgentNavigationState {
        self.threads.agents.get(self.task_root)
    }

    pub(super) fn agents_mut(&mut self) -> &mut AgentNavigationState {
        match self.task_root {
            Some(root) => self.threads.agents.roots.entry(root).or_default(),
            None => &mut self.threads.agents.pending,
        }
    }
}
