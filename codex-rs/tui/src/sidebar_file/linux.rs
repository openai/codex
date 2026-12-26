//! Keep the inspected file and its resolved path under watch until the portal
//! responds, the owning service goes away, or the request is cancelled.

use super::Action;
use super::ChooserAck;
use super::LocalFile;
use codex_utils_path_uri::PathUri;
use futures::StreamExt;
use nix::sys::inotify::AddWatchFlags as Watch;
use nix::sys::inotify::InitFlags;
use nix::sys::inotify::Inotify;
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::File;
use std::os::fd::AsFd;
use std::os::fd::AsRawFd;
use std::os::fd::RawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::Duration;
use tokio::io::Interest;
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
    changes: Changes,
}

struct Changes {
    events: Inotify,
    name: Option<OsString>,
}

impl AsRawFd for Changes {
    fn as_raw_fd(&self) -> RawFd {
        self.events.as_fd().as_raw_fd()
    }
}

impl Changes {
    fn changed(&self) -> std::io::Result<bool> {
        Ok(self
            .events
            .read_events()?
            .iter()
            .any(|event| event.name.is_none() || event.name == self.name))
    }

    // Drain queued events before submitting a request. After submission the
    // queue must stay intact until we have a request handle we can actually close.
    fn check_current(&self) -> Result<(), &'static str> {
        // Drain before a ready portal response can win. Fail closed under sustained churn.
        const MAX_BATCHES: usize = 32;
        for _ in 0..MAX_BATCHES {
            match self.changed() {
                Ok(true) => return Err(CHANGED),
                Ok(false) => {}
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(()),
                Err(_) => return Err(MONITORING),
            }
        }
        Err(MONITORING)
    }

    async fn wait(source: &AsyncFd<Self>) {
        // Only the immediate parent reports named events. Ignore its other children.
        // A failed monitor also cancels the handoff.
        // An acknowledgement and a response can both be queued before Tokio
        // reports readiness for the directory watch.
        if source.get_ref().check_current().is_ok() {
            while let Ok(false) = source.async_io(Interest::READABLE, Self::changed).await {}
        }
    }
}

impl GuardedFile {
    fn open(path: &Path, expected: LocalFile) -> Result<Self, &'static str> {
        let path = expected.desktop_path(path).map_err(|_| CHANGED)?;
        let path = path.as_path();
        let mut flags = libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY;
        if expected.is_folder() {
            flags |= libc::O_DIRECTORY;
        }
        let file = File::options()
            .read(true)
            .custom_flags(flags)
            .open(path)
            .map_err(|err| match err.raw_os_error() {
                Some(libc::ELOOP | libc::ENOENT | libc::ENOTDIR) => CHANGED,
                _ => "Cannot open file",
            })?;
        let events = Inotify::init(InitFlags::IN_NONBLOCK | InitFlags::IN_CLOEXEC)
            .map_err(|_| MONITORING)?;
        let watch = |target: &Path, mask: Watch| {
            events
                .add_watch(target, Watch::IN_MOVE_SELF | Watch::IN_DELETE_SELF | mask)
                .map_err(|_| MONITORING)
        };

        // The portal derives a pathname from the descriptor. A build can replace
        // an entire output tree without touching the file inside it.
        let fd_path = format!("/proc/self/fd/{}", file.as_raw_fd());
        let mask = if expected.is_folder() {
            Watch::IN_ONLYDIR
        } else {
            Watch::IN_ATTRIB | Watch::IN_MODIFY
        };
        watch(Path::new(&fd_path), mask)?;
        let resolved = std::fs::read_link(&fd_path).map_err(|_| MONITORING)?;
        for parent in resolved.ancestors().skip(1) {
            let mut mask = Watch::IN_ONLYDIR | Watch::IN_DONT_FOLLOW;
            // IN_DELETE_SELF can wait for the last descriptor to close.
            // The parent names the removed entry or a rename over it immediately.
            if expected.is_folder() && Some(parent) == resolved.parent() {
                mask |= Watch::IN_DELETE | Watch::IN_MOVED_TO;
            }
            watch(parent, mask)?;
        }
        let changes = Changes {
            events,
            name: resolved.file_name().map(OsString::from),
        };

        // Recheck both ends after installing the watches, including a move
        // that could have happened before its parent was watched.
        let matches = |metadata: std::fs::Metadata| expected.matches_metadata(path, &metadata);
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
) -> Result<Option<ChooserAck>, &'static str> {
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
        // OpenDirectory selects the item in its parent. OpenFile opens the folder itself.
        Action::Reveal if expected.is_folder() => "OpenFile",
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
    let (done, mut outcome) = tokio::sync::mpsc::channel(1);
    tokio::spawn(async move {
        let _permit = permit;
        let file = guard.file;
        let args = ("", Fd::from(&file), options);
        if let Err(error) = changes.get_ref().check_current() {
            let _ = done.try_send(Err(error));
            return;
        }
        if done.is_closed() {
            return;
        }
        // Once submitted, only the returned handle can cancel the request. Leave
        // changes queued and allow a late acknowledgement even after Esc or timeout.
        let reply = portal.call(method, &args);
        tokio::pin!(reply);
        let request = tokio::select! {
            biased;
            result = &mut reply => result,
            _ = done.closed() => {
                let Ok(result) = tokio::time::timeout(Duration::from_secs(10), reply).await else {
                    return;
                };
                result
            }
        };
        let Ok(request): zbus::Result<OwnedObjectPath> = request else {
            return;
        };
        let status = std::sync::Arc::new(std::sync::OnceLock::new());
        let canceled = async {
            if action == Action::Open {
                let (accepted, confirmation) = oneshot::channel();
                let ack = ChooserAck {
                    accepted,
                    status: status.clone(),
                };
                if done.try_send(Ok(Some(ack))).is_ok() && confirmation.await.is_ok() {
                    std::future::pending::<()>().await;
                }
            } else {
                done.closed().await;
            }
        };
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
                    return portal_outcome(&message, changes.get_ref());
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
        // The monitor can invalidate a chooser acknowledgement queued for the next frame.
        let finish = |result: Result<(), &'static str>| {
            let _ = status.set(result);
            let _ = done.try_send(result.map(|()| None));
        };
        tokio::select! {
            biased;
            _ = Changes::wait(&changes) => finish(Err(CHANGED)),
            _ = lost_owner => return finish(Err(UNAVAILABLE)),
            _ = canceled => {},
            result = response => return finish(result),
            _ = tokio::time::sleep(CHOOSER_TIMEOUT) => finish(Err("Desktop portal timed out")),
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
    outcome.recv().await.unwrap_or(Err(UNAVAILABLE))
}

fn portal_outcome(message: &zbus::Message, changes: &Changes) -> Result<(), &'static str> {
    let (code, _): (u32, HashMap<String, OwnedValue>) =
        message.body().deserialize().map_err(|_| UNAVAILABLE)?;
    match code {
        // The response may be ready before Tokio wakes a pending Changes::wait.
        0 => changes.check_current(),
        // Respect a deliberate cancellation instead of opening a sidebar.
        1 => Ok(()),
        _ => Err("Desktop could not open file"),
    }
}

#[cfg(test)]
#[path = "linux_tests.rs"]
mod tests;
