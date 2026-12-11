use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::Weak;

use tokio::sync::watch;

/// Most elicitations pause both result delivery and command timeouts. A command
/// proposal holds delivery through setup and resolution. Its prompt pauses
/// one-shot runtime limits while awaiting a decision.
#[derive(Clone)]
pub(crate) struct ElicitationService {
    pub(crate) tool_results: Pause,
    pub(crate) command_timeouts: Pause,
    // Concurrent retained prompts share one delivery hold until the next user steer.
    // Only their waiters own it, so resolution or abandonment also clears the hold.
    retained: Arc<Mutex<RetainedPrompts>>,
}

#[derive(Default)]
struct RetainedPrompts {
    blocking: Weak<RetainedHold>,
    queued: Weak<QueuedSteer>,
}

/// Owned by the pending input batch until it is drained or discarded.
pub(crate) struct QueuedSteer {
    completion: Arc<OnceLock<Pause>>,
}

type RetainedHold = Mutex<PauseGuard>;

pub(crate) struct ElicitationRegistration {
    _command_timeouts: PauseGuard,
    _delivery: DeliveryHold,
}

enum DeliveryHold {
    Direct { _guard: PauseGuard },
    Retained { _guard: Arc<RetainedHold> },
}

impl ElicitationService {
    pub(crate) fn new() -> Self {
        Self {
            tool_results: Pause::new(),
            command_timeouts: Pause::new(),
            retained: Arc::default(),
        }
    }

    pub(crate) fn register(&self) -> ElicitationRegistration {
        ElicitationRegistration {
            _delivery: DeliveryHold::Direct {
                _guard: self.tool_results.register(),
            },
            _command_timeouts: self.command_timeouts.register(),
        }
    }

    pub(crate) fn register_retained(&self) -> ElicitationRegistration {
        let mut retained = self
            .retained
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let delivery = if let Some(steer) = retained.queued.upgrade() {
            DeliveryHold::Direct {
                _guard: steer.completion.get_or_init(Pause::new).register(),
            }
        } else {
            let hold = retained.blocking.upgrade().unwrap_or_else(|| {
                let hold = Arc::new(Mutex::new(self.tool_results.register()));
                retained.blocking = Arc::downgrade(&hold);
                hold
            });
            DeliveryHold::Retained { _guard: hold }
        };
        ElicitationRegistration {
            _delivery: delivery,
            _command_timeouts: self.command_timeouts.register(),
        }
    }

    /// Transfer existing prompts and cover new registrations until the queue drains.
    pub(crate) fn on_user_steer(&self, completion: &Arc<OnceLock<Pause>>) -> Arc<QueuedSteer> {
        let mut retained = self
            .retained
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let queued = Arc::new(QueuedSteer {
            completion: Arc::clone(completion),
        });
        retained.queued = Arc::downgrade(&queued);
        if let Some(hold) = std::mem::take(&mut retained.blocking).upgrade() {
            *hold
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                completion.get_or_init(Pause::new).register();
        }
        queued
    }

    pub(crate) async fn wait_until_clear(&self) {
        let mut paused = self.tool_results.subscribe();
        let _ = paused.wait_for(|paused| !*paused).await;
    }
}

/// Notifies subscribers only when the first registration arrives or the last one drops.
#[derive(Clone, Debug)]
pub(crate) struct Pause {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    state: Mutex<State>,
    paused: watch::Sender<bool>,
}

#[derive(Default, Debug)]
struct State {
    outstanding: i64,
}

pub(crate) struct PauseGuard {
    service: Pause,
}

impl Pause {
    fn new() -> Self {
        let (paused, _paused_rx) = watch::channel(false);
        Self {
            inner: Arc::new(Inner {
                state: Mutex::new(State::default()),
                paused,
            }),
        }
    }

    pub(crate) fn register(&self) -> PauseGuard {
        self.increment();
        PauseGuard {
            service: self.clone(),
        }
    }

    fn increment(&self) {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let was_clear = state.outstanding == 0;
        assert_ne!(
            state.outstanding,
            i64::MAX,
            "outstanding elicitation count overflowed"
        );
        state.outstanding += 1;
        if was_clear {
            self.inner.paused.send_replace(true);
        }
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<bool> {
        self.inner.paused.subscribe()
    }

    fn decrement(&self) {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(
            state.outstanding > 0,
            "elicitation registration count underflowed"
        );
        state.outstanding -= 1;
        if state.outstanding == 0 {
            self.inner.paused.send_replace(false);
        }
    }
}

impl Drop for PauseGuard {
    fn drop(&mut self) {
        self.service.decrement();
    }
}

#[cfg(test)]
#[path = "elicitation_tests.rs"]
mod tests;
