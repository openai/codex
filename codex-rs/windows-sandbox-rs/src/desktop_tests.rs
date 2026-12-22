use super::DesktopPolicy;
use super::LaunchDesktop;
use super::PRIVATE_DESKTOP_PREFIX;
use super::current_window_station_name;
use super::shared_private_desktop_for_user;
use crate::resolved_permissions::ResolvedWindowsSandboxPermissions;
use crate::setup::SandboxSetupRequest;
use crate::setup::SetupRootOverrides;
use crate::spawn_prep::legacy_session_capability_roots;
use crate::spawn_prep::prepare_legacy_session_security;
use crate::winutil::to_wide;
use anyhow::Result;
use codex_protocol::models::PermissionProfile;
use codex_protocol::permissions::NetworkSandboxPolicy;
use codex_utils_absolute_path::AbsolutePathBuf;
use pretty_assertions::assert_eq;
use rand::Rng;
use rand::SeedableRng;
use rand::rngs::SmallRng;
use std::collections::HashMap;
use std::os::windows::io::FromRawHandle;
use std::os::windows::io::OwnedHandle;
use std::path::Path;
use std::process::Command;
use std::ptr;
use tempfile::TempDir;
use windows_sys::Win32::NetworkManagement::NetManagement::DNLEN;
use windows_sys::Win32::NetworkManagement::NetManagement::UNLEN;
use windows_sys::Win32::Security::Authentication::Identity::GetUserNameExW;
use windows_sys::Win32::Security::Authentication::Identity::NameSamCompatible;
use windows_sys::Win32::System::StationsAndDesktops::CreateWindowStationW;
use windows_sys::Win32::System::StationsAndDesktops::SetProcessWindowStation;
use windows_sys::Win32::System::SystemServices::MAXIMUM_ALLOWED;

#[test]
fn private_desktop_uses_process_window_station() -> Result<()> {
    // Changing the window station affects every thread, so isolate it from other tests.
    const CHILD: &str = "CODEX_TEST_PRIVATE_DESKTOP_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "desktop::tests::private_desktop_uses_process_window_station",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("verified private desktop names"),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    }

    // Let Windows derive a noninteractive station name from the logon ID. Explicit
    // names require administrator privileges.
    let station = unsafe {
        CreateWindowStationW(
            ptr::null(),
            /*dwflags*/ 0,
            MAXIMUM_ALLOWED,
            ptr::null(),
        )
    };
    if station.is_null() || unsafe { SetProcessWindowStation(station) } == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let station_name = String::from_utf16(&current_window_station_name()?)?;
    assert!(!station_name.eq_ignore_ascii_case("WinSta0"));
    let created = LaunchDesktop::prepare(/*logs_base_dir*/ None)?;
    let name = &created._private_desktop.name;
    let reopened = LaunchDesktop::open_private(name)?;
    let expected = to_wide(format!(r"{station_name}\{name}"));
    assert_eq!(created.startup_name, expected);
    assert_eq!(reopened.startup_name, expected);
    println!("verified private desktop names on {station_name}");
    Ok(())
}

#[test]
fn private_desktop_rejects_interactive_and_injected_names() {
    for name in [
        "Default",
        r"Winsta0\Default",
        "CodexSandboxDesktop-",
        r"CodexSandboxDesktop-abcd\Default",
        "CodexSandboxDesktop-abcd\0Default",
        "CodexSandboxDesktop-0123456789abcdef0123456789abcdef0",
    ] {
        assert!(LaunchDesktop::open_private(name).is_err(), "{name:?}");
    }
}

#[test]
fn opening_missing_private_desktop_does_not_create_or_fall_back() {
    let name = format!(
        "{PRIVATE_DESKTOP_PREFIX}{:032x}",
        SmallRng::from_entropy().r#gen::<u128>(),
    );
    assert!(LaunchDesktop::open_private(&name).is_err());
}

#[test]
fn shared_desktop_survives_launch_handles_and_concurrent_requests() -> Result<()> {
    let policy = DesktopPolicy {
        uses_write_capabilities: false,
        capability_sids: Default::default(),
        network_enabled: false,
        network_proxy_restricting_sid: None,
        read_roots: Some(Default::default()),
        write_roots: Default::default(),
        deny_read_paths: Default::default(),
        deny_write_paths: Default::default(),
    };
    let account = current_account_name()?;
    let names = std::thread::scope(|scope| {
        let workers = [(); 4].map(|_| {
            let account = &account;
            let policy = &policy;
            scope.spawn(move || {
                shared_private_desktop_for_user(account, policy, /*logs_base_dir*/ None)
            })
        });
        workers
            .into_iter()
            .map(|worker| worker.join().expect("desktop request panicked"))
            .collect::<Result<Vec<_>>>()
    })?;
    let name = names[0].clone();
    assert_eq!(names, vec![name.clone(); 4]);
    drop(LaunchDesktop::open_private(&name)?);
    assert_eq!(
        shared_private_desktop_for_user(
            &account.to_ascii_lowercase(),
            &policy,
            /*logs_base_dir*/ None
        )?,
        name,
    );
    drop(LaunchDesktop::open_private(&name)?);
    Ok(())
}

#[test]
fn shared_desktop_reuses_only_equivalent_permissions() -> Result<()> {
    let temp = TempDir::new()?;
    let workspace = temp.path().join("workspace");
    let readable = temp.path().join("readable");
    let writable = temp.path().join("writable");
    for path in [&workspace, &readable, &writable] {
        std::fs::create_dir(path)?;
    }
    let codex_home = temp.path().join("codex-home");
    let permissions = workspace_permissions(&workspace)?;
    let env = HashMap::new();
    let account = current_account_name()?;
    let sids = ["S-1-5-21-10-20-30-40".into(), "S-1-5-21-10-20-30-41".into()];
    let proxy_sid = "S-1-5-21-50-60-70-80";
    let overrides = || SetupRootOverrides {
        read_roots: Some(vec![readable.clone()]),
        write_roots: Some(vec![workspace.clone(), writable.clone()]),
        ..Default::default()
    };
    let desktop = |overrides, capability_sids: &[String], network_proxy_restricting_sid| {
        let policy = DesktopPolicy::elevated(
            SandboxSetupRequest {
                permissions: &permissions,
                command_cwd: &workspace,
                env_map: &env,
                codex_home: &codex_home,
                proxy_enforced: true,
            },
            overrides,
            capability_sids,
            Some(network_proxy_restricting_sid),
        )?;
        shared_private_desktop_for_user(&account, &policy, /*logs_base_dir*/ None)
    };
    let name = desktop(overrides(), &sids, proxy_sid)?;
    assert_eq!(
        desktop(
            SetupRootOverrides {
                read_roots: Some(vec![readable.clone(), readable.clone()]),
                write_roots: Some(vec![
                    writable.join("..").join("writable"),
                    workspace.clone(),
                    writable.clone(),
                ]),
                ..Default::default()
            },
            &[sids[1].clone(), sids[0].clone(), sids[1].clone()],
            proxy_sid,
        )?,
        name,
    );
    for (reason, changed) in [
        (
            "read roots",
            SetupRootOverrides {
                read_roots: Some(vec![workspace.clone()]),
                ..overrides()
            },
        ),
        (
            "write roots",
            SetupRootOverrides {
                write_roots: Some(vec![workspace.clone()]),
                ..overrides()
            },
        ),
        (
            "deny reads",
            SetupRootOverrides {
                deny_read_paths: Some(vec![readable.clone()]),
                ..overrides()
            },
        ),
        (
            "deny writes",
            SetupRootOverrides {
                deny_write_paths: Some(vec![writable.clone()]),
                ..overrides()
            },
        ),
    ] {
        let changed_name = desktop(changed, &sids, proxy_sid)?;
        assert_ne!(changed_name, name, "{reason}");
        drop(LaunchDesktop::open_private(&changed_name)?);
    }
    assert_ne!(desktop(overrides(), &sids[..1], proxy_sid)?, name);
    assert_ne!(desktop(overrides(), &sids, "S-1-5-21-50-60-70-81")?, name,);
    assert_eq!(desktop(overrides(), &sids, proxy_sid)?, name);
    Ok(())
}

#[test]
fn legacy_desktop_reuses_only_equivalent_permissions() -> Result<()> {
    let temp = TempDir::new()?;
    let workspace = temp.path().join("workspace");
    std::fs::create_dir(&workspace)?;
    let codex_home = temp.path().join("codex-home");
    let permissions = workspace_permissions(&workspace)?;
    let env = HashMap::new();
    let security = prepare_legacy_session_security(
        /*uses_write_capabilities*/ true,
        &codex_home,
        &workspace,
        legacy_session_capability_roots(&permissions, &workspace, &env, &codex_home),
    )?;
    let _token = unsafe { OwnedHandle::from_raw_handle(security.h_token as *mut _) };
    let desktop = |deny_write_paths| {
        LaunchDesktop::prepare_legacy(
            &permissions,
            &workspace,
            &env,
            &security,
            deny_write_paths,
            /*logs_base_dir*/ None,
        )
    };
    let first = desktop(&[])?;
    let name = first.startup_name.clone();
    drop(first);
    assert_eq!(desktop(&[])?.startup_name, name);
    assert_ne!(
        desktop(std::slice::from_ref(&workspace))?.startup_name,
        name
    );
    assert_eq!(desktop(&[])?.startup_name, name);
    Ok(())
}

fn current_account_name() -> Result<String> {
    // Bazel does not provide USERDOMAIN or USERNAME in the test environment.
    let mut account = [0; (DNLEN + UNLEN + 2) as usize];
    let mut length = account.len() as u32;
    if !unsafe { GetUserNameExW(NameSamCompatible, account.as_mut_ptr(), &mut length) } {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(String::from_utf16(&account[..length as usize])?)
}

fn workspace_permissions(workspace: &Path) -> Result<ResolvedWindowsSandboxPermissions> {
    ResolvedWindowsSandboxPermissions::try_from_permission_profile_for_workspace_roots(
        &PermissionProfile::workspace_write_with(
            &[],
            NetworkSandboxPolicy::Restricted,
            /*exclude_tmpdir_env_var*/ true,
            /*exclude_slash_tmp*/ true,
        ),
        &[AbsolutePathBuf::from_absolute_path(workspace)?],
    )
}
