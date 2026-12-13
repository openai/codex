//! Observe logind while a voice call owns the delay inhibitor.
//! One cancellable task polls the bus and the pending Inhibit call together.
//! Job control can close a held descriptor synchronously before SIGTSTP.

use super::SystemSleepSender;
use super::publish;
use futures::Stream;
use futures::StreamExt;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::time::Duration;
use tokio::sync::Notify;
use tokio_util::task::AbortOnDropHandle;
use zbus::zvariant::OwnedFd;

// Bound the delay even if the app cannot process the wakeup or finish its stop RPC.
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(/*secs*/ 1);
const INITIAL_RETRY: Duration = Duration::from_secs(/*secs*/ 1);
const MAX_RETRY: Duration = Duration::from_secs(/*secs*/ 30);

#[derive(Default, Debug)]
struct State {
    voice: bool,
    suspended: bool,
    generation: u64,
    acquiring: bool,
    held: Option<OwnedFd>,
}

#[derive(Default, Debug)]
struct Shared {
    state: Mutex<State>,
    changed: Notify,
    idle: Condvar,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Control(Arc<Shared>);

pub(crate) struct VoiceSession(Control);

impl Drop for VoiceSession {
    fn drop(&mut self) {
        self.0.update(|state| state.voice = false);
    }
}

impl Control {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn update(&self, change: impl FnOnce(&mut State)) {
        let mut state = self.state();
        change(&mut state);
        // Even a rapid stop/start or Ctrl-Z/fg invalidates a pending D-Bus reply.
        state.generation = state.generation.wrapping_add(1);
        state.held.take();
        self.0.changed.notify_one();
    }

    pub(crate) fn start_voice(&self) -> VoiceSession {
        self.update(|state| state.voice = true);
        VoiceSession(self.clone())
    }

    pub(crate) fn prepare_for_job_control_suspend(&self) {
        self.update(|state| state.suspended = true);
        // Give a pending call time to drop its reply stream. A stalled bus must
        // never prevent Ctrl-Z from suspending the process.
        let _wait = self
            .0
            .idle
            .wait_timeout_while(
                self.state(),
                Duration::from_millis(/*millis*/ 250),
                |state| state.acquiring,
            )
            .unwrap_or_else(PoisonError::into_inner);
    }

    pub(crate) fn resume_after_job_control_suspend(&self) {
        self.update(|state| state.suspended = false);
    }
}

async fn bus_call<T>(call: impl Future<Output = zbus::Result<T>>) -> zbus::Result<T> {
    tokio::time::timeout(Duration::from_secs(/*secs*/ 3), call)
        .await
        .map_err(|_| zbus::Error::Failure("logind request timed out".into()))?
}

async fn backoff(delay: &mut Duration) {
    tokio::time::sleep(*delay).await;
    *delay = (*delay * 2).min(MAX_RETRY);
}

fn denied(error: &zbus::Error) -> bool {
    if let zbus::Error::FDO(error) = error {
        return matches!(
            &**error,
            zbus::fdo::Error::AccessDenied(_)
                | zbus::fdo::Error::AuthFailed(_)
                | zbus::fdo::Error::InteractiveAuthorizationRequired(_)
        );
    }
    matches!(error, zbus::Error::MethodError(name, _, _) if matches!(name.as_str(),
        "org.freedesktop.DBus.Error.AccessDenied"
        | "org.freedesktop.DBus.Error.AuthFailed"
        | "org.freedesktop.DBus.Error.InteractiveAuthorizationRequired"
        | "org.freedesktop.PolicyKit1.Error.NotAuthorized"))
}

// Dropping the pending future also acknowledges job-control cancellation.
struct Acquisition<'a> {
    control: &'a Control,
}

impl Drop for Acquisition<'_> {
    fn drop(&mut self) {
        self.control.state().acquiring = false;
        self.control.0.idle.notify_all();
    }
}

async fn acquire<F: Future<Output = zbus::Result<OwnedFd>>>(
    control: &Control,
    generation: u64,
    request: impl Fn() -> F,
) {
    let mut delay = INITIAL_RETRY;
    loop {
        {
            let mut state = control.state();
            if state.generation != generation {
                return;
            }
            state.acquiring = true;
        }
        let acquiring = Acquisition { control };
        match bus_call(request()).await {
            Ok(fd) => {
                let mut state = control.state();
                if state.generation == generation {
                    state.held = Some(fd);
                }
                return;
            }
            // Keep listening for sleep. A new call or logind owner will try again.
            Err(error) if denied(&error) => return,
            Err(_) => {}
        }
        drop(acquiring);
        backoff(&mut delay).await;
    }
}

async fn observe(sender: &SystemSleepSender, generation: u64) -> zbus::Result<()> {
    let connection = bus_call(zbus::Connection::system()).await?;
    let manager = bus_call(zbus::Proxy::new(
        &connection,
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    ))
    .await?;
    let signals = bus_call(manager.receive_signal("PrepareForSleep"))
        .await?
        .map(|signal| {
            let (preparing,): (bool,) = signal.body().deserialize()?;
            Ok(preparing)
        });
    let mut owners = bus_call(manager.receive_owner_changed()).await?;
    let request = || async {
        manager
            .call(
                "Inhibit",
                &(
                    "sleep",
                    "Codex",
                    "Record active voice sessions before system sleep",
                    "delay",
                ),
            )
            .await
    };
    tokio::select! {
        result = listen(sender, generation, signals, request) => result,
        _ = owners.next() => Ok(()),
    }
}

async fn listen<F: Future<Output = zbus::Result<OwnedFd>>>(
    sender: &SystemSleepSender,
    generation: u64,
    mut signals: impl Stream<Item = zbus::Result<bool>> + Unpin,
    request: impl Fn() -> F,
) -> zbus::Result<()> {
    let control = &sender.linux;
    let mut sleeping = false;
    loop {
        let request = &request;
        let pending = async move {
            if sleeping {
                // The voice owner drops its session on stop acknowledgement or reset.
                // A blocked owner must not hold up suspend until logind's own timeout.
                tokio::time::sleep(CLEANUP_TIMEOUT).await;
                control.state().held.take();
            } else {
                acquire(control, generation, request).await;
            }
        };
        tokio::pin!(pending);
        let mut running = true;
        sleeping = loop {
            tokio::select! {
                biased;
                signal = signals.next() => {
                    let Some(signal) = signal else { return Ok(()) };
                    let preparing = signal?;
                    if preparing != sleeping {
                        break preparing;
                    }
                }
                () = &mut pending, if running => running = false,
            }
        };
        let mut state = control.state();
        if state.generation != generation {
            return Ok(());
        }
        if sleeping {
            // PrepareForSleep(true) is the last guaranteed signal before sleep,
            // even if suspend is later cancelled.
            publish(sender);
        } else {
            // A cancelled suspend can resume before the acknowledgement deadline.
            state.held.take();
        }
    }
}

async fn monitor<F: Future<Output = zbus::Result<()>>>(
    control: &Control,
    subscribe: impl Fn(u64) -> F,
) {
    let mut delay = INITIAL_RETRY;
    loop {
        let active = {
            let state = control.state();
            (state.voice && !state.suspended).then_some(state.generation)
        };
        let Some(generation) = active else {
            control.0.changed.notified().await;
            delay = INITIAL_RETRY;
            continue;
        };
        tokio::select! {
            biased;
            () = control.0.changed.notified() => delay = INITIAL_RETRY,
            () = async {
                // An ended stream and a failed subscription both require a new bus connection.
                let _ = subscribe(generation).await;
                control.state().held.take();
                backoff(&mut delay).await;
            } => {}
        }
    }
}

pub(crate) struct SystemSleepMonitor {
    control: Control,
    _task: AbortOnDropHandle<()>,
}

impl Drop for SystemSleepMonitor {
    fn drop(&mut self) {
        self.control.update(|state| state.voice = false);
    }
}

pub(crate) fn start(sender: SystemSleepSender) -> SystemSleepMonitor {
    let control = sender.linux.clone();
    let task = tokio::spawn(async move {
        monitor(&sender.linux, |generation| observe(&sender, generation)).await;
    });
    SystemSleepMonitor {
        control,
        _task: AbortOnDropHandle::new(task),
    }
}

#[cfg(test)]
#[path = "linux_tests.rs"]
mod tests;
