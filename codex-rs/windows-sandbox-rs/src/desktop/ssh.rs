//! Allow the elevated runner to start on the noninteractive desktop inherited from Windows SSH.

use super::grant_window_access;
use super::user_object_name;
use crate::token::get_current_token_for_restriction;
use crate::token::get_logon_sid_bytes;
use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use std::os::windows::io::AsRawHandle;
use std::os::windows::io::FromRawHandle;
use std::os::windows::io::OwnedHandle;
use std::ptr;
use windows::Win32::Foundation::HLOCAL;
use windows::core::Owned;
use windows_sys::Win32::Foundation::ERROR_SUCCESS;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Foundation::LUID;
use windows_sys::Win32::Security::ACCESS_ALLOWED_ACE;
use windows_sys::Win32::Security::ACE_HEADER;
use windows_sys::Win32::Security::Authorization::GetSecurityInfo;
use windows_sys::Win32::Security::Authorization::SE_WINDOW_OBJECT;
use windows_sys::Win32::Security::DACL_SECURITY_INFORMATION;
use windows_sys::Win32::Security::EqualSid;
use windows_sys::Win32::Security::GetAce;
use windows_sys::Win32::Security::GetTokenInformation;
use windows_sys::Win32::Security::INHERIT_ONLY_ACE;
use windows_sys::Win32::Security::TOKEN_STATISTICS;
use windows_sys::Win32::Security::TokenStatistics;
use windows_sys::Win32::Storage::FileSystem::READ_CONTROL;
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows_sys::Win32::System::StationsAndDesktops::DESKTOP_READOBJECTS;
use windows_sys::Win32::System::StationsAndDesktops::DESKTOP_WRITEOBJECTS;
use windows_sys::Win32::System::StationsAndDesktops::GetProcessWindowStation;
use windows_sys::Win32::System::StationsAndDesktops::GetThreadDesktop;
use windows_sys::Win32::System::SystemServices::ACCESS_ALLOWED_ACE_TYPE;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::WindowsAndMessaging::WINSTA_ACCESSGLOBALATOMS;
use windows_sys::Win32::UI::WindowsAndMessaging::WINSTA_EXITWINDOWS;
use windows_sys::Win32::UI::WindowsAndMessaging::WINSTA_READATTRIBUTES;

// USER32 initialization needs global atoms and EXITWINDOWS even for a headless
// process. The runner also reads the station name to open the private desktop.
const STATION_ACCESS: u32 =
    READ_CONTROL | (WINSTA_ACCESSGLOBALATOMS | WINSTA_EXITWINDOWS | WINSTA_READATTRIBUTES) as u32;
const DESKTOP_ACCESS: u32 = DESKTOP_READOBJECTS | DESKTOP_WRITEOBJECTS;

pub(super) fn ensure_ssh_runner_access() -> Result<()> {
    if std::env::var_os("SSH_CONNECTION").is_none() && std::env::var_os("SSH_CLIENT").is_none() {
        return Ok(());
    }
    // SSH environment variables alone must never authorize changing an interactive desktop.
    let mut session = 0;
    if unsafe { ProcessIdToSessionId(std::process::id(), &mut session) } == 0 || session != 0 {
        return Ok(());
    }
    let station = unsafe { GetProcessWindowStation() };
    let desktop = unsafe { GetThreadDesktop(GetCurrentThreadId()) };
    let token = unsafe { OwnedHandle::from_raw_handle(get_current_token_for_restriction()?) };
    let mut stats = TOKEN_STATISTICS::default();
    let mut size = 0;
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenStatistics,
            ptr::from_mut(&mut stats).cast(),
            size_of::<TOKEN_STATISTICS>() as u32,
            &mut size,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error()).context("identify SSH logon");
    }
    if !is_logon_desktop(
        stats.AuthenticationId,
        &String::from_utf16(&user_object_name(station)?)?,
        &String::from_utf16(&user_object_name(desktop)?)?,
    ) {
        return Ok(());
    }

    // CreateProcessWithLogonW shares this logon SID. Leave the non-inheriting
    // grants in place for other runners in this SSH login, including concurrent launches.
    let mut sid = unsafe { get_logon_sid_bytes(token.as_raw_handle())? };
    unsafe {
        ensure_access(station, &mut sid, STATION_ACCESS)
            .context("grant SSH window station access")?;
        ensure_access(desktop, &mut sid, DESKTOP_ACCESS).context("grant SSH desktop access")?;
    }
    Ok(())
}

// Windows names noninteractive stations after the authentication LUID.
fn is_logon_desktop(id: LUID, station: &str, desktop: &str) -> bool {
    // Built-in service accounts use shared stations (NetworkService, LocalService, SYSTEM).
    if id.HighPart == 0 && matches!(id.LowPart, 0x3e4 | 0x3e5 | 0x3e7) {
        return false;
    }
    let expected = format!("Service-0x{:x}-{:x}$", id.HighPart, id.LowPart);
    station.eq_ignore_ascii_case(&expected) && desktop.eq_ignore_ascii_case("Default")
}

unsafe fn ensure_access(handle: HANDLE, sid: &mut [u8], mask: u32) -> Result<bool> {
    let mut descriptor = ptr::null_mut();
    let mut acl = ptr::null_mut();
    let code = GetSecurityInfo(
        handle,
        SE_WINDOW_OBJECT,
        DACL_SECURITY_INFORMATION,
        ptr::null_mut(),
        ptr::null_mut(),
        &mut acl,
        ptr::null_mut(),
        &mut descriptor,
    );
    ensure!(code == ERROR_SUCCESS, "GetSecurityInfo failed: {code}");
    let _descriptor = Owned::new(HLOCAL(descriptor));
    // A null DACL already allows everyone. Never replace it with a restrictive one.
    if acl.is_null() {
        return Ok(false);
    }
    // These are window-object rights. The file ACL helpers map generic bits as file rights.
    let mut missing = mask;
    for i in 0..(*acl).AceCount {
        let mut entry = ptr::null_mut();
        if GetAce(acl, u32::from(i), &mut entry) == 0 {
            return Err(std::io::Error::last_os_error()).context("GetAce");
        }
        let header = &*entry.cast::<ACE_HEADER>();
        // Don't insert an allow ahead of an inherited deny or other custom entry.
        if u32::from(header.AceType) != ACCESS_ALLOWED_ACE_TYPE {
            return Ok(false);
        }
        if u32::from(header.AceFlags) & INHERIT_ONLY_ACE != 0 {
            continue;
        }
        let ace = &mut *entry.cast::<ACCESS_ALLOWED_ACE>();
        if EqualSid((&raw mut ace.SidStart).cast(), sid.as_mut_ptr().cast()) != 0 {
            missing &= !ace.Mask;
        }
    }
    if missing == 0 {
        return Ok(false);
    }
    grant_window_access(handle, acl, sid, missing)?;
    Ok(true)
}

#[cfg(test)]
#[path = "ssh_tests.rs"]
mod tests;
