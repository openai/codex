//! A root keeps its enrollment across settings changes, but each stretch of
//! Auto Review owns a separate board, housekeeper and set of reviewers.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::Weak;

use anyhow::Context;
use codex_core::CodexThread;
use codex_core::config::Config;
use codex_core::guardian_review::ShadowIntake;
use codex_core::guardian_review::ShadowReviewer;
use codex_extension_api::ConfigContributor;
use codex_extension_api::ExtensionData;
use codex_guardian_reviewer::routes_approval_policy_to_guardian;
use codex_protocol::AgentPath;
use codex_protocol::ThreadId;
use tokio_util::task::TaskTracker;

use super::ActorReviewer;
use super::BoardSettings;
use super::BoardStorage;
use super::Host;
use super::IntakeStart;
use super::RootWorker;
use super::Roots;
use super::TreeDelivery;

pub(super) struct Actor {
    pub(super) root: ThreadId,
    pub(super) actor: ThreadId,
    pub(super) path: AgentPath,
}

enum State {
    // Covers startup and the published worker. Both share one cancellation token.
    Running(Arc<TreeDelivery>),
    // Do not reopen a failed board until shadow enrollment is turned off and back on.
    IntakeStopped,
    Off,
    PendingStart(IntakeStart),
}

pub(super) struct Enrollment {
    state: Mutex<State>,
    intake: Arc<ShadowIntake>,
    tasks: TaskTracker,
}

impl Default for Enrollment {
    fn default() -> Self {
        Self {
            state: Mutex::new(State::PendingStart(IntakeStart::Initial(
                codex_protocol::protocol::ThreadHistoryMode::Paginated,
                codex_history::HistoryInitialization::New,
            ))),
            intake: Arc::default(),
            tasks: TaskTracker::new(),
        }
    }
}

/// Retire only the board owned by this worker, without keeping the root alive.
pub(super) struct IntakeGuard {
    pub(super) root: Weak<CodexThread>,
    pub(super) tree: Arc<TreeDelivery>,
}

impl Drop for IntakeGuard {
    fn drop(&mut self) {
        let Some(root) = self.root.upgrade() else {
            return;
        };
        let thread = root.thread_extension_data();
        let Some(enrollment) = thread.get::<Enrollment>() else {
            return;
        };
        let mut state = enrollment
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !matches!(&*state, State::Running(tree) if Arc::ptr_eq(tree, &self.tree)) {
            return;
        }
        *state = State::IntakeStopped;
        enrollment.intake.set_stopped(/*stopped*/ true);
        enrollment.retire(thread, &self.tree);
    }
}

impl Enrollment {
    pub(super) fn stop(&self, thread: &ExtensionData) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let State::Running(tree) = std::mem::replace(&mut *state, State::Off) {
            self.retire(thread, &tree);
        }
        self.intake.set_stopped(/*stopped*/ false);
    }

    fn retire(&self, thread: &ExtensionData, tree: &TreeDelivery) {
        // Serialize cancellation with publishing a reviewer or worker at startup.
        let actors = tree.actors.lock().unwrap_or_else(PoisonError::into_inner);
        tree.stop.cancel();
        let reviewers: Vec<_> = actors.iter().filter_map(Weak::upgrade).collect();
        thread.remove::<ShadowReviewer>();
        thread.remove::<ActorReviewer>();
        let worker = thread.remove::<RootWorker>();
        // The retiring worker cannot join itself. Thread shutdown drains this separate task.
        self.tasks.spawn(async move {
            for reviewer in reviewers {
                reviewer
                    .shutdown(crate::actor::Shutdown::ShadowRetirement)
                    .await;
            }
            if let Some(worker) = worker {
                worker.lifetime.tasks.close();
                worker.lifetime.tasks.wait().await;
            }
        });
    }

    pub(super) async fn drain(&self) {
        self.tasks.close();
        self.tasks.wait().await;
    }
}

impl ConfigContributor<Config> for Host {
    fn on_config_changed(
        &self,
        _session: &ExtensionData,
        thread: &ExtensionData,
        _previous: &Config,
        config: &Config,
    ) {
        let Some(enrollment) = thread.get::<Enrollment>() else {
            return;
        };
        if !self.enabled(config) {
            enrollment.stop(thread);
        } else {
            let mut state = enrollment
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if matches!(*state, State::Off) {
                *state = State::PendingStart(IntakeStart::Restart);
            }
        }
    }
}

impl Host {
    fn attach_shadow(&self, thread: &ExtensionData, identity: &Actor, tree: &Arc<TreeDelivery>) {
        let mut actors = tree.actors.lock().unwrap_or_else(PoisonError::into_inner);
        if tree.stop.is_cancelled() {
            return;
        }
        let Some(board) = tree.board.get() else {
            return;
        };
        let cancellation = tree.stop.child_token();
        let reviewer = self.reviewer(identity, tree, &board.retrieval, cancellation.clone());
        actors.retain(|actor| actor.strong_count() > 0);
        actors.push(Arc::downgrade(&reviewer));
        thread.insert_arc(Arc::clone(&reviewer));
        thread.insert(ShadowReviewer {
            reviewer: reviewer.clone(),
            cancellation,
        });
        if identity.actor == identity.root {
            reviewer.schedule_root_prewarm();
            // User-message and turn-end wakes may have arrived before startup.
            super::wake_worker(thread);
        }
    }

    pub(super) fn start_shadow_if_needed(&self, thread: &ExtensionData) {
        let Some(identity) = thread.get::<Actor>() else {
            return;
        };
        let Roots::Shadow(roots) = self.roots.as_ref() else {
            return;
        };
        let root = identity.root;
        if identity.actor != root {
            // A surviving child joins the new board on its next turn.
            if let Some(reviewer) = thread.get::<ShadowReviewer>() {
                if !reviewer.cancellation.is_cancelled() {
                    return;
                }
                thread.remove::<ShadowReviewer>();
                thread.remove::<ActorReviewer>();
            }
            let Some(enrollment) = roots
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(&root)
                .and_then(Weak::upgrade)
            else {
                return;
            };
            thread.insert_arc(Arc::clone(&enrollment.intake));
            let state = enrollment
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let State::Running(tree) = &*state {
                self.attach_shadow(thread, &identity, tree);
            }
            return;
        }
        let Some(enrollment) = thread.get::<Enrollment>() else {
            return;
        };
        let mut state = enrollment
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let State::PendingStart(start) = *state else {
            return;
        };
        let tree = Arc::new(TreeDelivery::default());
        *state = State::Running(Arc::clone(&tree));
        thread.insert_arc(Arc::clone(&enrollment.intake));
        {
            let mut roots = roots.lock().unwrap_or_else(PoisonError::into_inner);
            roots.retain(|_, enrollment| enrollment.strong_count() > 0);
            roots.insert(root, Arc::downgrade(&enrollment));
        }
        let metrics = thread.get::<crate::shadow_metrics::ShadowMetrics>();
        let host = self.clone();
        let current = Arc::clone(&enrollment);
        enrollment.tasks.spawn(async move {
            // On restart the durable tail may already include the enabling turn.
            // Missing it is preferable to delaying the turn or replaying disabled history.
            let startup = async {
                let manager = host.manager.upgrade().context("Guardian host stopped")?;
                let root_thread = manager
                    .get_thread_with_extension::<Enrollment>(root, |e| {
                        std::ptr::eq(e, current.as_ref())
                    })
                    .await?;
                // Config notifications can arrive out of order. Confirm the root
                // still uses Auto Review before opening a board or reading history.
                if matches!(start, IntakeStart::Restart) {
                    let settings = root_thread.thread_settings_snapshot().await;
                    if !routes_approval_policy_to_guardian(
                        settings.approval_policy,
                        settings.approvals_reviewer,
                    ) {
                        let mut state = current.state.lock().unwrap_or_else(PoisonError::into_inner);
                        if !tree.stop.is_cancelled() {
                            *state = State::Off;
                        }
                        return anyhow::Ok(());
                    }
                }
                let thread = root_thread.thread_extension_data();
                let settings = BoardSettings::new(root_thread.config().await.as_ref(), BoardStorage::Memory);
                host.activate(root, &tree, thread, start, &settings, Some(Arc::downgrade(&root_thread))).await?;
                host.attach_shadow(thread, &identity, &tree);
                if !tree.stop.is_cancelled() {
                    let event_name = match start {
                        IntakeStart::Initial(..) => "guardian_v3.shadow_intake_started",
                        IntakeStart::Restart => "guardian_v3.shadow_intake_restarted",
                    };
                    tracing::debug!(event.name = event_name, %root, "Guardian shadow intake started");
                }
                anyhow::Ok(())
            };
            if let Some(Err(_)) = tree.stop.run_until_cancelled(startup).await {
                let mut state = current.state.lock().unwrap_or_else(PoisonError::into_inner);
                if !tree.stop.is_cancelled() {
                    *state = State::PendingStart(start);
                    drop(state);
                    if let Some(metrics) = metrics {
                        metrics.stopped("intake");
                    }
                    tracing::warn!(%root, "Guardian shadow intake unavailable until the next turn");
                }
            }
        });
    }
}
