//! Linux 6.9+ can signal a process group through its leader's pidfd even after
//! the leader is reaped. An unreaped leader would keep the group visible for
//! the entire grace period even if all the server processes had exited.

use std::io;
use std::os::fd::AsRawFd;
use std::os::fd::FromRawFd;
use std::os::fd::OwnedFd;
use std::time::Duration;

use crate::Child;

/// Signal and wait for a group started with [`crate::ProcessMode::NewGroup`].
/// Only `Ok(false)` permits falling back to a numeric group ID. In that case
/// `leader` is still unreaped. This call blocks during the grace period.
pub fn try_terminate_process_group_via_pidfd(
    leader: &mut Child,
    grace: Duration,
) -> io::Result<bool> {
    let pid = leader
        .id()
        .ok_or_else(|| io::Error::other("missing process group leader"))?;
    let Ok(group) = PidfdGroup::terminate(pid) else {
        return Ok(false);
    };
    if !group.wait_for_exit(leader, grace) {
        match group.signal(libc::SIGKILL) {
            Ok(()) => {
                group.wait_for_exit(leader, Duration::from_secs(1));
            }
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(true)
}

struct PidfdGroup(OwnedFd);

impl PidfdGroup {
    /// Probe and signal the group while the caller still owns its unreaped leader.
    /// Older kernels or restrictive sandboxes can reject either syscall.
    fn terminate(pid: u32) -> io::Result<Self> {
        // SAFETY: pidfd_open takes a PID and flags and returns a new descriptor.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0_u32) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: This is the sole owner of the descriptor just returned by pidfd_open.
        let group = Self(unsafe { OwnedFd::from_raw_fd(fd as _) });
        group.signal(0)?;
        group.signal(libc::SIGTERM)?;
        Ok(group)
    }

    fn signal(&self, signal: libc::c_int) -> io::Result<()> {
        // SAFETY: The descriptor is live and a null siginfo asks the kernel to fill it in.
        let result = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.0.as_raw_fd(),
                signal,
                std::ptr::null::<libc::siginfo_t>(),
                libc::PIDFD_SIGNAL_PROCESS_GROUP,
            )
        };
        if result < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn wait_for_exit(&self, leader: &mut Child, grace: Duration) -> bool {
        super::wait_for_exit(grace, || {
            // Reap even if the Tokio runtime is idle. Only ESRCH for the group
            // confirms that there are no surviving descendants.
            let _ = leader.try_wait();
            self.signal(0)
                .is_err_and(|err| err.raw_os_error() == Some(libc::ESRCH))
        })
    }
}

#[cfg(test)]
#[path = "linux_process_group_tests.rs"]
mod tests;
