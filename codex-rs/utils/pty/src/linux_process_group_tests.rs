use super::*;
use crate::Command;
use crate::ProcessMode;

#[tokio::test]
async fn exited_leader_does_not_consume_the_grace_period() -> io::Result<()> {
    let mut command = Command::new("/bin/true");
    command.process_mode(ProcessMode::NewGroup);
    let mut child = command.spawn()?;
    let pid = child
        .id()
        .ok_or_else(|| io::Error::other("missing leader"))?;
    let group = match PidfdGroup::terminate(pid) {
        Ok(group) => group,
        Err(error)
            if matches!(
                error.raw_os_error(),
                Some(libc::ENOSYS | libc::EINVAL | libc::EPERM | libc::EACCES)
            ) =>
        {
            eprintln!("pidfd process-group signaling unavailable: {error}");
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    assert!(group.wait_for_exit(&mut child, Duration::from_secs(5)));
    Ok(())
}
