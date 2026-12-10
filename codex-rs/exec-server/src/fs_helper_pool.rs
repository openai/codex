//! Reuse verified Linux and Seatbelt helpers for reads. Only a complete response returns a
//! child to the cache, so cancellation and broken pipes retire it automatically.

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::Mutex;

use codex_protocol::permissions::FileSystemPath;
use codex_sandboxing::SandboxExecRequest;
use codex_sandboxing::SandboxType;
use codex_utils_path_uri::PathUri;
use codex_utils_pty::Child;
use codex_utils_pty::ChildStdin;
use lru::LruCache;
use tokio::io::AsyncWriteExt;

use crate::fs_helper::FsHelperRequest;
use crate::fs_helper::FsHelperResponse;
use crate::fs_sandbox::drain_helper_stderr;
use crate::fs_sandbox::read_helper_response;
use crate::fs_sandbox::spawn_command;

#[derive(PartialEq, Eq)]
struct Launch {
    command: SandboxExecRequest,
    #[cfg(target_os = "linux")]
    mounts: Arc<codex_linux_sandbox::HelperMounts>,
}

struct Entry {
    launch: Launch,
    // A failed mount handshake means this view needs one-shot launches.
    helper: Option<Helper>,
}

type Slot = Arc<tokio::sync::Mutex<Option<Entry>>>;

pub(crate) struct HelperPool {
    slots: Mutex<LruCache<PathUri, Slot>>,
}

impl Default for HelperPool {
    fn default() -> Self {
        let capacity = 64;
        // Budget at most a quarter of the soft limit for three pipes and a
        // possible process descriptor per idle helper.
        #[cfg(unix)]
        let capacity = rustix::process::getrlimit(rustix::process::Resource::Nofile)
            .current
            .map_or(capacity, |limit| (limit / 16).min(capacity as u64) as usize);
        let capacity = NonZeroUsize::new(capacity).unwrap_or(NonZeroUsize::MIN);
        Self {
            slots: Mutex::new(LruCache::new(capacity)),
        }
    }
}

impl HelperPool {
    /// Serialize short reads per workspace. Busy or unverifiable helpers fall
    /// back to the existing one-shot path without holding the cache lock.
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "each helper has one response stream and requires exclusive access until the reply arrives"
    )]
    pub(crate) async fn try_read(
        &self,
        command: &SandboxExecRequest,
        request: &FsHelperRequest,
        frame: &[u8],
    ) -> Option<FsHelperResponse> {
        if !request.is_read_only() || !Launch::supports(command) {
            return None;
        }

        let slot = Arc::clone(
            self.slots
                .lock()
                .ok()?
                .get_or_insert(command.sandbox_policy_cwd.clone(), Slot::default),
        );
        let mut slot = slot.try_lock().ok()?;
        let launch = Launch::prepare(command, slot.as_ref().map(|entry| &entry.launch)).await?;
        let mut entry = match slot.take().filter(|entry| entry.launch == launch) {
            Some(entry) => entry,
            None => launch.spawn().await?,
        };
        let response = match &mut entry.helper {
            Some(helper) => Some(helper.execute(frame).await?),
            None => None,
        };
        *slot = Some(entry);
        response
    }
}

impl Launch {
    fn supports(command: &SandboxExecRequest) -> bool {
        let supported = command.sandbox == SandboxType::MacosSeatbelt
            || (cfg!(target_os = "linux") && command.sandbox == SandboxType::LinuxSeccomp);
        supported
            && !command
                .permission_profile
                .file_system_sandbox_policy()
                .entries
                .iter()
                .any(|entry| matches!(entry.path, FileSystemPath::GlobPattern { .. }))
    }

    #[cfg(target_os = "linux")]
    async fn prepare(command: &SandboxExecRequest, previous: Option<&Self>) -> Option<Self> {
        let previous = previous.map(|launch| Arc::clone(&launch.mounts));
        let command = command.clone();
        tokio::task::spawn_blocking(move || {
            let mounts =
                codex_linux_sandbox::HelperMounts::prepare(&command.command, previous.as_ref())?;
            Some(Self { command, mounts })
        })
        .await
        .ok()?
    }

    #[cfg(not(target_os = "linux"))]
    async fn prepare(command: &SandboxExecRequest, _previous: Option<&Self>) -> Option<Self> {
        Some(Self {
            command: command.clone(),
        })
    }

    async fn spawn(self) -> Option<Entry> {
        let command = self.command.clone();
        #[cfg(target_os = "linux")]
        let (command, checks) = {
            let mut command = command;
            let checks = self.mounts.configure_launch(&mut command.command)?;
            (command, checks)
        };
        let mut child = spawn_command(command, ChildStdin::Piped).ok()?;
        drop(drain_helper_stderr(&mut child));
        let helper = Helper { child };
        #[cfg(target_os = "linux")]
        let helper = helper.verify_mounts(&checks).await;
        #[cfg(not(target_os = "linux"))]
        let helper = Some(helper);
        Some(Entry {
            launch: self,
            helper,
        })
    }
}

struct Helper {
    child: Child,
}

impl Helper {
    /// Require the child to confirm its actual mounts before sending the first read.
    #[cfg(target_os = "linux")]
    async fn verify_mounts(mut self, checks: &[u8]) -> Option<Self> {
        self.child.stdin.as_mut()?.write_all(b"!").await.ok()?;
        (self.exchange(checks).await? == b"\n").then_some(self)
    }

    async fn execute(&mut self, frame: &[u8]) -> Option<FsHelperResponse> {
        serde_json::from_slice(&self.exchange(frame).await?).ok()
    }

    async fn exchange(&mut self, frame: &[u8]) -> Option<Vec<u8>> {
        let stdin = self.child.stdin.as_mut()?;
        stdin.write_all(frame).await.ok()?;
        stdin.write_all(b"\n").await.ok()?;
        stdin.flush().await.ok()?;
        read_helper_response(self.child.stdout.as_mut()?).await.ok()
    }
}
