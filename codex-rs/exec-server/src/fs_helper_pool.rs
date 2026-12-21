//! Cache Linux and Seatbelt read helpers. Only complete responses return a
//! child to the cache, so cancellation and broken pipes retire it automatically.

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use codex_sandboxing::SandboxExecRequest;
use codex_sandboxing::SandboxType;
use codex_utils_pty::Child;
use codex_utils_pty::ChildStdin;
use lru::LruCache;
use tokio::io::AsyncWriteExt;
use tokio::sync::Semaphore;
#[cfg(target_os = "linux")]
use tokio_util::sync::CancellationToken;

use crate::fs_helper::FsHelperRequest;
use crate::fs_helper::FsHelperResponse;
use crate::fs_sandbox::drain_helper_stderr;
use crate::fs_sandbox::read_helper_response;
use crate::fs_sandbox::spawn_command;

struct Entry {
    #[cfg(target_os = "linux")]
    mounts: Arc<codex_linux_sandbox::HelperMounts>,
    // A failed mount handshake means this view needs one-shot launches.
    helper: Option<Child>,
}

struct Slot {
    available: Semaphore,
    entry: Mutex<Option<Entry>>,
    completed: AtomicUsize,
}

impl Default for Slot {
    fn default() -> Self {
        Self {
            available: Semaphore::new(1),
            entry: Mutex::default(),
            completed: AtomicUsize::default(),
        }
    }
}

pub(crate) struct HelperPool {
    slots: Mutex<Slots<SandboxExecRequest>>,
}

// Concurrent cold reads share preparation, but cancelled or unsupported
// plans must not evict a ready helper.
struct Slots<K> {
    ready: LruCache<K, Arc<Slot>>,
    pending: LruCache<K, Arc<Slot>>,
}

impl<K: Eq + std::hash::Hash + Clone> Slots<K> {
    fn get(&mut self, key: &K) -> Option<Arc<Slot>> {
        if let Some(slot) = self.ready.get(key).or_else(|| self.pending.get(key)) {
            return Some(Arc::clone(slot));
        }
        Self::reserve(&mut self.pending)?;
        Some(Arc::clone(
            self.pending.get_or_insert_ref(key, Arc::default),
        ))
    }

    // An active reader or waiter owns another reference. Never evict its
    // rendezvous point to make room for a speculative launch.
    fn reserve(cache: &mut LruCache<K, Arc<Slot>>) -> Option<()> {
        if cache.len() == cache.cap().get() {
            let (key, _) = cache
                .iter()
                .rev()
                .find(|(_, slot)| Arc::strong_count(slot) == 1)?;
            cache.pop(&key.clone());
        }
        Some(())
    }

    // A checked-out slot has no idle child. Leave it pending on cancellation,
    // failed preparation, rejected handshake, or transport error.
    fn checkout(&mut self, key: &K, slot: &Arc<Slot>) -> Option<()> {
        if self
            .ready
            .peek(key)
            .is_some_and(|ready| Arc::ptr_eq(ready, slot))
        {
            Self::reserve(&mut self.pending)?;
            let (key, slot) = self.ready.pop_entry(key)?;
            self.pending.put(key, slot);
        }
        Some(())
    }

    fn admit(&mut self, key: &K) -> Option<()> {
        // Waiters can still reference a freshly promoted slot.
        Self::reserve(&mut self.ready)?;
        let (key, slot) = self.pending.pop_entry(key)?;
        self.ready.put(key, slot);
        Some(())
    }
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
            slots: Mutex::new(Slots {
                ready: LruCache::new(capacity),
                pending: LruCache::new(capacity),
            }),
        }
    }
}

impl HelperPool {
    /// Serialize reads per launch plan. Busy or unverifiable helpers fall
    /// back to the existing one-shot path without holding the cache lock.
    pub(crate) async fn try_read(
        &self,
        command: &SandboxExecRequest,
        request: &FsHelperRequest,
        frame: &[u8],
    ) -> Option<FsHelperResponse> {
        let supported = command.sandbox == SandboxType::MacosSeatbelt
            || (cfg!(target_os = "linux") && command.sandbox == SandboxType::LinuxSeccomp);
        if !supported || !request.is_read_only() {
            return None;
        }
        let slot = self.slots.lock().ok()?.get(command)?;
        // Cold startup includes launching the sandbox and verifying mounts.
        // Bound the entire queue wait, even when earlier reads keep completing.
        let wait = if slot.completed.load(Ordering::Relaxed) == 0 {
            Duration::from_secs(2)
        } else {
            Duration::from_millis(250)
        };
        let _permit = tokio::time::timeout(wait, slot.available.acquire())
            .await
            .ok()?
            .ok()?;

        // Keep only the current mount view for this command. A replaced mount
        // must retire the old helper even if its path later resolves back.
        self.slots.lock().ok()?.checkout(command, &slot)?;
        let entry = slot.entry.lock().ok()?.take();
        #[cfg(target_os = "linux")]
        let mounts = {
            let previous = entry.as_ref().map(|entry| Arc::clone(&entry.mounts));
            let args = command.command.clone();
            // Dropping a blocking task's handle alone leaves the walk running.
            let cancelled = CancellationToken::new();
            let _cancel_on_drop = cancelled.clone().drop_guard();
            tokio::task::spawn_blocking(move || {
                codex_linux_sandbox::HelperMounts::prepare(&args, previous.as_ref(), &|| {
                    cancelled.is_cancelled()
                })
            })
            .await
            .ok()??
        };
        #[cfg(target_os = "linux")]
        let entry = entry.filter(|entry| {
            // A launch race can reject a valid view. Periodically probe again
            // without paying for two launches on every unsupported read.
            entry.mounts == mounts
                && (entry.helper.is_some()
                    || !slot.completed.load(Ordering::Relaxed).is_multiple_of(64))
        });
        let mut entry = match entry {
            Some(entry) => entry,
            None => {
                Entry::spawn(
                    command.clone(),
                    #[cfg(target_os = "linux")]
                    mounts,
                )
                .await?
            }
        };
        let response = match &mut entry.helper {
            Some(child) => Some(serde_json::from_slice(&exchange_frame(child, frame).await?).ok()?),
            None => None,
        };
        slot.completed.fetch_add(1, Ordering::Relaxed);
        if response.is_none()
            || self
                .slots
                .lock()
                .is_ok_and(|mut slots| slots.admit(command).is_some())
        {
            *slot.entry.lock().ok()? = Some(entry);
        }
        response
    }
}

impl Entry {
    async fn spawn(
        command: SandboxExecRequest,
        #[cfg(target_os = "linux")] mounts: Arc<codex_linux_sandbox::HelperMounts>,
    ) -> Option<Self> {
        #[cfg(target_os = "linux")]
        let (command, checks) = {
            let mut command = command;
            let mut checks = mounts.configure_launch(&mut command.command)?;
            checks.insert(0, b'!');
            (command, checks)
        };
        let mut child = spawn_command(command, ChildStdin::Piped).ok()?;
        drop(drain_helper_stderr(&mut child));
        #[cfg(target_os = "linux")]
        let helper = {
            // A rejected handshake leaves a negative entry for this exact view.
            exchange_frame(&mut child, &checks)
                .await
                .is_some_and(|response| response == b"\n")
                .then_some(child)
        };
        #[cfg(not(target_os = "linux"))]
        let helper = Some(child);
        Some(Self {
            #[cfg(target_os = "linux")]
            mounts,
            helper,
        })
    }
}

async fn exchange_frame(child: &mut Child, frame: &[u8]) -> Option<Vec<u8>> {
    let stdin = child.stdin.as_mut()?;
    stdin.write_all(frame).await.ok()?;
    stdin.write_all(b"\n").await.ok()?;
    stdin.flush().await.ok()?;
    read_helper_response(child.stdout.as_mut()?).await.ok()
}

#[cfg(test)]
#[path = "fs_helper_pool_tests.rs"]
mod tests;
