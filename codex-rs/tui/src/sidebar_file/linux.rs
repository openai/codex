//! Keep the inspected file and its resolved path under watch until the portal
//! responds, the owning service goes away, or the request is cancelled.

use super::Action;
use super::LocalFile;
use codex_utils_path_uri::PathUri;
use futures::StreamExt;
use std::collections::HashMap;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::fd::FromRawFd;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::Duration;
use tokio::io::unix::AsyncFd;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::oneshot;
use zbus::MessageStream;
use zbus::Proxy;
use zbus::connection::Builder;
use zbus::fdo::DBusProxy;
use zbus::zvariant::Fd;
use zbus::zvariant::OwnedObjectPath;
use zbus::zvariant::OwnedValue;
use zbus::zvariant::Value;

pub(crate) const CHOOSER_TIMEOUT: Duration = Duration::from_secs(120);
const UNAVAILABLE: &str = "Desktop portal unavailable";
const MONITORING: &str = "File monitoring unavailable";
const CHANGED: &str = "File changed. Reopen preview.";
const PORTAL: &str = "org.freedesktop.portal.Desktop";
const OBJECT: &str = "/org/freedesktop/portal/desktop";
const OPEN_URI: &str = "org.freedesktop.portal.OpenURI";

struct GuardedFile {
    file: File,
    changes: OwnedFd,
}

impl GuardedFile {
    fn open(path: &Path, expected: LocalFile) -> Result<Self, &'static str> {
        let file = File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(path)
            .map_err(|err| match err.raw_os_error() {
                Some(libc::ELOOP | libc::ENOENT | libc::ENOTDIR) => CHANGED,
                _ => "Cannot open file",
            })?;
        // SAFETY: take ownership exactly once, only when inotify_init1 succeeds.
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd < 0 {
            return Err(MONITORING);
        }
        // SAFETY: fd is the new inotify descriptor above.
        let changes = unsafe { OwnedFd::from_raw_fd(fd) };
        let watch = |target: &Path, events: u32| {
            let name =
                std::ffi::CString::new(target.as_os_str().as_bytes()).map_err(|_| MONITORING)?;
            let mask = libc::IN_MOVE_SELF | libc::IN_DELETE_SELF | events;
            // SAFETY: changes is live and name is NUL-terminated.
            if unsafe { libc::inotify_add_watch(changes.as_raw_fd(), name.as_ptr(), mask) } < 0 {
                return Err(MONITORING);
            }
            Ok(())
        };

        // The portal derives a pathname from the descriptor. A build can replace
        // an entire output tree without touching the file inside it.
        let fd_path = format!("/proc/self/fd/{}", file.as_raw_fd());
        watch(Path::new(&fd_path), libc::IN_ATTRIB | libc::IN_MODIFY)?;
        let resolved = std::fs::read_link(&fd_path).map_err(|_| MONITORING)?;
        for parent in resolved.ancestors().skip(1) {
            // Ignore changes to siblings. Only the directory itself matters.
            watch(parent, libc::IN_ONLYDIR | libc::IN_DONT_FOLLOW)?;
        }

        // Recheck both ends after installing the watches, including a move
        // that could have happened before its parent was watched.
        let matches = |metadata: std::fs::Metadata| {
            LocalFile::from_metadata(path, &metadata)
                .is_some_and(|current| expected.matches(current))
        };
        if !file.metadata().is_ok_and(matches)
            || !std::fs::symlink_metadata(path).is_ok_and(matches)
            || std::fs::read_link(fd_path).map_err(|_| MONITORING)? != resolved
        {
            return Err(CHANGED);
        }
        Ok(Self { file, changes })
    }
}

pub(crate) async fn perform(
    expected: LocalFile,
    action: Action,
    path: &PathUri,
    permit: OwnedSemaphorePermit,
) -> Result<(), &'static str> {
    let address = zbus::Address::session().map_err(|_| UNAVAILABLE)?;
    if !matches!(address.transport(), zbus::address::Transport::Unix(_)) {
        return Err(UNAVAILABLE);
    }
    let bus = Builder::address(address)
        .map_err(|_| UNAVAILABLE)?
        .build()
        .await
        .map_err(|_| UNAVAILABLE)?;

    // Subscribe before activation. The version reply identifies the process
    // we checked; a replacement must never receive this file or its Close.
    let mut owners = DBusProxy::new(&bus)
        .await
        .map_err(|_| UNAVAILABLE)?
        .receive_name_owner_changed_with_args(&[(0, PORTAL)])
        .await
        .map_err(|_| UNAVAILABLE)?;
    let reply = bus
        .call_method(
            Some(PORTAL),
            OBJECT,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &(OPEN_URI, "version"),
        )
        .await
        .map_err(|_| UNAVAILABLE)?;
    let version: OwnedValue = reply.body().deserialize().map_err(|_| UNAVAILABLE)?;
    if u32::try_from(version).map_err(|_| UNAVAILABLE)? < 3 {
        return Err(UNAVAILABLE);
    }
    let owner = reply.header().sender().ok_or(UNAVAILABLE)?.to_owned();
    let portal = Proxy::new(&bus, owner.clone(), OBJECT, OPEN_URI)
        .await
        .map_err(|_| UNAVAILABLE)?;

    let mut options = HashMap::new();
    let method = match action {
        Action::Reveal => "OpenDirectory",
        // Hand HTML to the registered desktop handler by descriptor too.
        // A separate browser lookup would reopen a replaceable pathname.
        Action::OpenDefault | Action::OpenBrowser => "OpenFile",
        Action::Open if expected.viewer.is_some() => {
            options.insert("ask", Value::from(true));
            "OpenFile"
        }
        Action::Open => return Err("Cannot open this file"),
    };
    let path = path.to_abs_path().map_err(|_| UNAVAILABLE)?;
    // A stalled mount must not hold up Tokio shutdown. Keep the sole permit
    // on the detached worker even if the caller times out and drops the receiver.
    let (tx, rx) = oneshot::channel();
    std::thread::Builder::new()
        .spawn(move || {
            let _ =
                tx.send(GuardedFile::open(path.as_path(), expected).map(|guard| (guard, permit)));
        })
        .map_err(|_| UNAVAILABLE)?;
    let (guard, permit) = rx.await.map_err(|_| UNAVAILABLE)??;
    let changes = AsyncFd::new(guard.changes).map_err(|_| MONITORING)?;
    let mut messages = MessageStream::from(&bus);
    let args = ("", Fd::from(&guard.file), options);
    let request: OwnedObjectPath = tokio::select! {
        biased;
        _ = changes.readable() => return Err(CHANGED),
        reply = portal.call(method, &args) => reply.map_err(|_| UNAVAILABLE)?,
    };
    // The request handle only acknowledges submission. Keep watching until
    // the desktop has handled the click, including while an app chooser is open.
    let (mut done, outcome) = oneshot::channel();
    tokio::spawn(async move {
        let _permit = permit;
        let _file = guard.file;
        let response = async {
            while let Some(Ok(message)) = messages.next().await {
                let header = message.header();
                if header.message_type() == zbus::message::Type::Signal
                    && header.sender() == Some(&owner)
                    && header
                        .interface()
                        .is_some_and(|i| i.as_str() == "org.freedesktop.portal.Request")
                    && header
                        .path()
                        .is_some_and(|path| path.as_str() == request.as_str())
                    && header
                        .member()
                        .is_some_and(|member| member.as_str() == "Response")
                {
                    return portal_outcome(&message);
                }
            }
            Err(UNAVAILABLE)
        };
        let lost_owner = async {
            while let Some(change) = owners.next().await {
                if change
                    .args()
                    .is_ok_and(|args| args.old_owner().as_ref() == Some(&owner))
                {
                    return;
                }
            }
        };
        tokio::select! {
            biased;
            _ = changes.readable() => {},
            _ = lost_owner => return,
            _ = done.closed(), if action != Action::Open => {},
            result = response => {
                let _ = done.send(result);
                return;
            }
            _ = tokio::time::sleep(CHOOSER_TIMEOUT) => {},
        }
        let close = bus.call_method(
            Some(owner.as_str()),
            request.as_str(),
            Some("org.freedesktop.portal.Request"),
            "Close",
            &(),
        );
        let _ = tokio::time::timeout(Duration::from_secs(1), close).await;
    });
    if action == Action::Open {
        // The explicit sidebar chooser can outlive the tab's submission timeout.
        return Ok(());
    }
    outcome.await.unwrap_or(Err(UNAVAILABLE))
}

fn portal_outcome(message: &zbus::Message) -> Result<(), &'static str> {
    let (code, _): (u32, HashMap<String, OwnedValue>) =
        message.body().deserialize().map_err(|_| UNAVAILABLE)?;
    match code {
        // Respect a deliberate cancellation instead of opening a sidebar.
        0 | 1 => Ok(()),
        _ => Err("Desktop could not open file"),
    }
}

#[cfg(test)]
#[path = "linux_tests.rs"]
mod tests;
