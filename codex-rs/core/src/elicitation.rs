use std::sync::Arc;
use std::sync::Mutex;

use tokio::sync::watch;

/// Most elicitations pause both result delivery and command timeouts. A command
/// proposal holds delivery through setup and resolution. Its prompt pauses
/// one-shot runtime limits while awaiting a decision.
#[derive(Clone)]
pub(crate) struct ElicitationService {
    pub(crate) tool_results: Pause,
    pub(crate) command_timeouts: Pause,
}

pub(crate) struct ElicitationRegistration {
    _command_timeouts: PauseGuard,
    _tool_results: PauseGuard,
}

impl ElicitationService {
    pub(crate) fn new() -> Self {
        Self {
            tool_results: Pause::new(),
            command_timeouts: Pause::new(),
        }
    }

    pub(crate) fn register(&self) -> ElicitationRegistration {
        ElicitationRegistration {
            _tool_results: self.tool_results.register(),
            _command_timeouts: self.command_timeouts.register(),
        }
    }

    pub(crate) async fn wait_until_clear(&self) {
        let mut paused = self.tool_results.subscribe();
        let _ = paused.wait_for(|paused| !*paused).await;
    }
}

/// Notifies subscribers only when the first registration arrives or the last one drops.
#[derive(Clone)]
pub(crate) struct Pause {
    inner: Arc<Inner>,
}

struct Inner {
    state: Mutex<State>,
    paused: watch::Sender<bool>,
}

#[derive(Default)]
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
