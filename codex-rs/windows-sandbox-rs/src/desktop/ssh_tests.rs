#![cfg(test)]

use super::DESKTOP_ACCESS;
use super::ensure_access;
use super::is_logon_desktop;
use crate::desktop::DESKTOP_ALL_ACCESS;
use crate::desktop::LaunchDesktop;
use crate::desktop::current_logon_sid;
use crate::winutil::sid_bytes_from_string;
use anyhow::Result;
use pretty_assertions::assert_eq;
use windows_sys::Win32::Foundation::LUID;

#[test]
fn only_grants_access_to_the_current_logon_service_desktop() {
    let id = LUID {
        HighPart: 0,
        LowPart: 0xabcd,
    };
    assert!(is_logon_desktop(id, "Service-0x0-ABCD$", "Default"));
    assert!(!is_logon_desktop(id, "WinSta0", "Default"));
    assert!(!is_logon_desktop(id, "Service-0x0-3e7$", "Default"));
    assert!(!is_logon_desktop(id, "Service-0x0-abcd$", "Other"));
    let system = LUID {
        LowPart: 0x3e7,
        ..id
    };
    assert!(!is_logon_desktop(system, "Service-0x0-3e7$", "Default"));
}

#[test]
fn runner_grant_is_additive_and_idempotent() -> Result<()> {
    // Exercise the real Windows object APIs without touching the user's desktop.
    let desktop = LaunchDesktop::prepare(/*logs_base_dir*/ None)?;
    let handle = desktop._private_desktop.handle;
    let mut original = current_logon_sid()?;
    let mut other = sid_bytes_from_string("S-1-5-21-10-20-30-40")?;
    let changes = unsafe {
        [
            ensure_access(handle, &mut other, super::DESKTOP_READOBJECTS)?,
            ensure_access(handle, &mut other, DESKTOP_ACCESS)?,
            ensure_access(handle, &mut other, DESKTOP_ACCESS)?,
            ensure_access(handle, &mut original, DESKTOP_ALL_ACCESS)?,
        ]
    };
    assert_eq!(changes, [true, true, false, false]);
    Ok(())
}
