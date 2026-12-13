//! Windows suspend notifications for active voice sessions.

use super::*;
use std::ffi::c_void;
use windows_sys::Win32::Foundation::ERROR_SUCCESS;
use windows_sys::Win32::System::Power::DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS;
use windows_sys::Win32::System::Power::PowerRegisterSuspendResumeNotification;
use windows_sys::Win32::System::Power::PowerUnregisterSuspendResumeNotification;
use windows_sys::Win32::UI::WindowsAndMessaging::DEVICE_NOTIFY_CALLBACK;
use windows_sys::Win32::UI::WindowsAndMessaging::PBT_APMSUSPEND;

pub(crate) struct SystemSleepMonitor {
    registration: isize,
    _sender: Box<SystemSleepSender>,
}

unsafe extern "system" fn callback(
    context: *const c_void,
    event_type: u32,
    _setting: *const c_void,
) -> u32 {
    if event_type == PBT_APMSUSPEND {
        // SAFETY: registration owns this boxed sender until after unregistering.
        let sender = unsafe { &*(context.cast::<SystemSleepSender>()) };
        publish(sender);
    }
    ERROR_SUCCESS
}

pub(crate) fn start(app_event_tx: SystemSleepSender) -> SystemSleepMonitor {
    let mut sender = Box::new(app_event_tx);
    let mut params = DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
        Callback: Some(callback),
        Context: (&raw mut *sender).cast(),
    };
    let mut registration = std::ptr::null_mut();
    // SAFETY: params and its boxed callback context remain valid through registration.
    let result = unsafe {
        PowerRegisterSuspendResumeNotification(
            DEVICE_NOTIFY_CALLBACK,
            (&raw mut params).cast(),
            &raw mut registration,
        )
    };
    if result != ERROR_SUCCESS {
        tracing::debug!(result, "system sleep observer unavailable");
    }
    SystemSleepMonitor {
        registration: registration as isize,
        _sender: sender,
    }
}

impl Drop for SystemSleepMonitor {
    fn drop(&mut self) {
        if self.registration != 0 {
            // SAFETY: this registration is owned by this monitor.
            unsafe { PowerUnregisterSuspendResumeNotification(self.registration) };
        }
    }
}
