//! Passively observe powerd without making macOS wait for a reply from the TUI.
//! The pipe stays registered through Ctrl-Z. After resume the kernel's sleep
//! timestamp also covers a coalesced notification or a disconnect delivered first.

use super::SleepState;
use super::SystemSleepSender;
use crate::app_event::AppEvent;
use core_foundation::base::CFType;
use core_foundation::base::CFTypeRef;
use core_foundation::base::TCFType;
use core_foundation::number::CFNumber;
use core_foundation::string::CFString;
use core_foundation::string::CFStringRef;
use std::ffi::c_char;
use std::ffi::c_int;
use std::ffi::c_void;
use std::os::fd::BorrowedFd;
use std::ptr;
use std::time::Duration;
use std::time::Instant;
use tokio::io::AsyncReadExt;
use tokio::net::unix::pipe::Receiver;
use tokio_util::task::AbortOnDropHandle;

#[link(name = "SystemConfiguration", kind = "framework")]
unsafe extern "C" {
    fn SCDynamicStoreCopyValue(store: *const c_void, key: CFStringRef) -> CFTypeRef;
}

#[repr(C)]
struct Timebase {
    numer: u32,
    denom: u32,
}

unsafe extern "C" {
    fn notify_register_file_descriptor(
        name: *const c_char,
        fd: *mut c_int,
        flags: c_int,
        token: *mut c_int,
    ) -> u32;
    fn notify_cancel(token: c_int) -> u32;
    fn mach_absolute_time() -> u64;
    fn mach_timebase_info(info: *mut Timebase) -> c_int;
}

// XNU publishes the last sleep in Mach absolute ticks. Instant uses the same
// uptime clock on macOS, so neither wall-clock changes nor time asleep count.
pub(super) fn last_sleep() -> Option<Instant> {
    let mut ticks = 0_u64;
    let mut size = size_of_val(&ticks);
    // SAFETY: only the bounded output buffer and its size are writable.
    let result = unsafe {
        libc::sysctlbyname(
            c"kern.sleep_abs_time".as_ptr(),
            (&raw mut ticks).cast(),
            &raw mut size,
            ptr::null_mut(),
            /*newlen*/ 0,
        )
    };
    if result != 0 || size != size_of_val(&ticks) || ticks == 0 {
        return None;
    }
    let mut scale = Timebase { numer: 0, denom: 0 };
    // SAFETY: Timebase has the layout of mach_timebase_info_data_t.
    if unsafe { mach_timebase_info(&raw mut scale) } != 0 || scale.denom == 0 {
        return None;
    }
    // Read Instant first, so preemption cannot move an old sleep into a new call.
    let now = Instant::now();
    // SAFETY: reading the local uptime clock has no preconditions.
    let elapsed = unsafe { mach_absolute_time() }.checked_sub(ticks)?;
    let nanos = u128::from(elapsed) * u128::from(scale.numer) / u128::from(scale.denom);
    now.checked_sub(Duration::from_nanos(nanos.try_into().ok()?))
}

// powerd posts the same notification on wake. Only zero capabilities means
// it is about to sleep. If delivery was delayed, consult the kernel instead.
fn power_change() -> Option<Instant> {
    let received = Instant::now();
    let key = CFString::new("State:/IOKit/SystemPowerCapabilities");
    // SAFETY: a null store requests the default session. The key outlives this call.
    let value = unsafe { SCDynamicStoreCopyValue(ptr::null(), key.as_concrete_TypeRef()) };
    if !value.is_null() {
        // SAFETY: Copy returns an owned property list. Check its type before reading it.
        let value = unsafe { CFType::wrap_under_create_rule(value) };
        if value
            .downcast::<CFNumber>()
            .and_then(|number| number.to_i64())
            == Some(0)
        {
            return Some(received);
        }
    }
    last_sleep()
}

pub(super) fn observe(state: &mut SleepState, source: impl FnOnce() -> Option<Instant>) -> bool {
    if state.first.is_none()
        && let Some(start) = state.started
        && let Some(sleep) = source()
        && sleep >= start
    {
        state.first = Some(sleep);
        return true;
    }
    false
}

struct Registration(c_int);

impl Drop for Registration {
    fn drop(&mut self) {
        // SAFETY: libnotify owns the original descriptor and releases it with this token.
        unsafe { notify_cancel(self.0) };
    }
}

pub(crate) struct SystemSleepMonitor {
    _task: AbortOnDropHandle<()>,
    _registration: Registration,
}

async fn listen(
    sender: SystemSleepSender,
    mut pipe: Receiver,
    mut read_sleep: impl FnMut() -> Option<Instant>,
) {
    // Each token wakes us to read current state. Never interpret a wake as sleep.
    while pipe.read_u32().await.is_ok() {
        let sleep = read_sleep();
        let mut state = sender.state();
        if observe(&mut state, || sleep) {
            let _ = state.sender.send(AppEvent::SystemSleep);
        }
    }
}

pub(crate) fn start(sender: SystemSleepSender) -> Option<SystemSleepMonitor> {
    let mut fd = -1;
    let mut token = 0;
    // SAFETY: libnotify writes a fresh descriptor and token. No Rust pointer is retained.
    let status = unsafe {
        notify_register_file_descriptor(
            c"com.apple.powermanagement.systempowerstate".as_ptr(),
            &raw mut fd,
            /*flags*/ 0,
            &raw mut token,
        )
    };
    if status != 0 {
        tracing::debug!(status, "power notification registration unavailable");
        return None;
    }
    let registration = Registration(token);
    // SAFETY: a successful registration keeps fd valid until notify_cancel.
    // Tokio owns only a duplicate, so cancellation cannot close a reused fd.
    let pipe = unsafe { BorrowedFd::borrow_raw(fd) }
        .try_clone_to_owned()
        .and_then(Receiver::from_owned_fd)
        .inspect_err(|error| tracing::debug!(%error, "power notification pipe unavailable"))
        .ok()?;
    let task = tokio::spawn(listen(sender, pipe, power_change));
    Some(SystemSleepMonitor {
        _task: AbortOnDropHandle::new(task),
        _registration: registration,
    })
}

#[cfg(test)]
#[path = "macos_tests.rs"]
mod tests;
