//! Shared sections take precedence. While Cloud sections are unavailable, store only
//! ordered IDs for the connected user and workspace. Never upload device pins on refresh.

use super::App;
use super::agents_overview_discovery::AgentsOverviewDiscovery;
use super::agents_overview_discovery::supports_pinning;
use crate::app_event::OverviewThreads;
use crate::backend_id::BackendId;
use codex_app_server_client::AppServerRequestHandle;
use codex_protocol::ThreadId;
use codex_utils_path::write_atomically;
use futures::StreamExt;
use sha2::Digest;
use sha2::Sha256;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fs::File;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use tokio::time::Instant;

#[derive(Clone, Debug, Default)]
pub(crate) struct OverviewPins {
    pub(super) shared: SharedPins,
    device: Option<DevicePins>,
    retry_device_read: bool,
}

// A failed first request does not authorize new device-only pins.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) enum SharedPins {
    #[default]
    Unknown,
    Disabled,
    Listed(Vec<ThreadId>),
}

#[derive(Clone, Debug)]
struct DevicePins {
    file: PathBuf,
    ids: Vec<ThreadId>,
    // Keep retry order independent of the displayed and persisted pin order.
    checks: HashMap<ThreadId, Instant>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PinTarget {
    Shared,
    Device,
    SharedAndDevice,
}

#[derive(Debug)]
pub(crate) enum PinError {
    SignIn,
    Failed(String),
    DeviceCleanup,
}

impl App {
    // A device file cannot establish ownership. A list or search result can.
    pub(super) fn visible_device_pin(&self, owner: BackendId, id: ThreadId) -> bool {
        let rows = &self.threads.overview;
        let listed = rows.listed(id);
        self.backend_registry.owner(id) == Some(owner)
            && !rows.archived_threads.contains(&id)
            && !rows.removed_threads.contains(&id)
            && listed.is_some_and(|row| supports_pinning(row, /*cloud*/ true))
    }
}

impl OverviewPins {
    pub(super) fn saved(&self) -> &[ThreadId] {
        self.device.as_ref().map_or(&[], |pins| &pins.ids)
    }

    pub(super) fn ids(&self, app: &App, owner: BackendId) -> impl Iterator<Item = &ThreadId> {
        let device = self.saved().iter();
        let visible = device.filter(move |&&id| app.visible_device_pin(owner, id));
        let shared = match &self.shared {
            SharedPins::Listed(ids) => ids.as_slice(),
            SharedPins::Unknown | SharedPins::Disabled => &[],
        };
        shared.iter().chain(visible)
    }

    pub(super) fn target(&self, id: ThreadId) -> Option<PinTarget> {
        match (&self.shared, self.saved().contains(&id)) {
            (SharedPins::Listed(_), false) => Some(PinTarget::Shared),
            (SharedPins::Listed(ids), true) if ids.contains(&id) => {
                Some(PinTarget::SharedAndDevice)
            }
            (SharedPins::Unknown, false) => None,
            (_, true) | (SharedPins::Disabled, false) => {
                self.device.as_ref().map(|_| PinTarget::Device)
            }
        }
    }

    pub(super) fn device_file(&self) -> Option<&Path> {
        self.device.as_ref().map(|pins| pins.file.as_path())
    }

    pub(super) fn update(&mut self, id: ThreadId, pinned: bool, target: PinTarget) {
        if let SharedPins::Listed(shared) = &mut self.shared
            && target != PinTarget::Device
        {
            update_ids(shared, id, pinned);
        }
        if let Some(device) = &mut self.device
            && target != PinTarget::Shared
        {
            update_ids(&mut device.ids, id, pinned);
        }
    }

    pub(super) fn pin_check_due(&self) -> bool {
        let now = Instant::now();
        self.retry_device_read
            || matches!(self.shared, SharedPins::Unknown)
            || self.device.as_ref().is_some_and(|device| {
                device
                    .ids
                    .iter()
                    .any(|id| device.checks.get(id).is_none_or(|due| *due <= now))
            })
    }

    pub(super) async fn load_device(
        &mut self,
        handle: &AppServerRequestHandle,
        codex_home: &Path,
        known: HashSet<ThreadId>,
        threads: &mut OverviewThreads,
        discovery: Option<&mut AgentsOverviewDiscovery>,
        refresh_older_pins: bool,
    ) {
        let AppServerRequestHandle::Cloud(cloud) = handle else {
            return;
        };
        let Some(viewer) = cloud.viewer() else {
            self.device = None;
            self.retry_device_read = false;
            return;
        };
        if let Err(error) = self.read_device(pin_file(codex_home, viewer)).await {
            tracing::warn!(%error, "failed to load cloud pins from this device");
        }
        if let (Some(device), Some(page)) = (&mut self.device, discovery) {
            device
                .resolve(known, threads, page, refresh_older_pins, |id| async move {
                    cloud.discover_thread(&id.to_string()).await
                })
                .await;
        }
    }

    async fn read_device(&mut self, file: PathBuf) -> color_eyre::Result<()> {
        if self.device_file() != Some(&file) {
            self.device = None;
        }
        let path = file.clone();
        self.retry_device_read = self.device.is_none();
        let ids = tokio::task::spawn_blocking(move || read_ids(&path)).await??;
        self.retry_device_read = false;
        let device = self.device.get_or_insert_with(|| DevicePins {
            file,
            ids: Vec::new(),
            checks: HashMap::new(),
        });
        device.ids = ids;
        Ok(())
    }
}

impl DevicePins {
    // Reuse the visible inventory poll. Give unstarted IDs priority over timed-out
    // reads so a batch of slow requests cannot starve the rest of the list.
    async fn resolve<F>(
        &mut self,
        known: HashSet<ThreadId>,
        threads: &mut OverviewThreads,
        page: &mut AgentsOverviewDiscovery,
        refresh_older_pins: bool,
        mut lookup: impl FnMut(ThreadId) -> F,
    ) where
        F: Future<Output = color_eyre::Result<Option<(codex_app_server_protocol::Thread, bool)>>>,
    {
        const BATCH: usize = 8;
        const RECHECK: Duration = Duration::from_secs(/*secs*/ 60);
        const RETRY: Duration = Duration::from_secs(/*secs*/ 10);
        let now = Instant::now();
        let deadline = now + Duration::from_secs(/*secs*/ 2);
        let previous = std::mem::take(&mut self.checks);
        let mut missing = Vec::new();
        for &id in &self.ids {
            if threads.contains_key(&id) {
                self.checks.insert(id, now + RECHECK);
                continue;
            }
            let due = previous.get(&id).copied().unwrap_or(now);
            if self.checks.insert(id, due).is_none() && (refresh_older_pins || due <= now) {
                missing.push(id);
            }
        }
        missing.sort_by_key(|id| (refresh_older_pins && known.contains(id), self.checks[id]));
        if !refresh_older_pins {
            missing.truncate(BATCH);
        }
        let mut reads = futures::stream::iter(missing)
            .take_while(|_| std::future::ready(Instant::now() < deadline))
            .map(|id| {
                let read = lookup(id);
                async move { (id, tokio::time::timeout_at(deadline, read).await) }
            })
            .buffer_unordered(BATCH);
        while let Some((id, result)) = reads.next().await {
            let Ok(Ok(row)) = result else {
                self.checks.insert(id, now + RETRY);
                continue;
            };
            self.checks.insert(id, now + RECHECK);
            if let Some((thread, unread)) =
                row.filter(|(row, _)| supports_pinning(row, /*cloud*/ true))
            {
                threads.insert(id, Some((thread, unread, None)));
            } else if known.contains(&id) {
                page.unavailable_cloud_pins.push(id);
            }
        }
    }
}

fn pin_file(codex_home: &Path, viewer: (&str, &str)) -> PathBuf {
    let key = Sha256::digest(serde_json::json!(viewer).to_string());
    codex_home.join(format!("cloud-pins-{key:x}.json"))
}

fn read_ids(path: &Path) -> io::Result<Vec<ThreadId>> {
    match std::fs::read(path) {
        Ok(data) => serde_json::from_slice(&data).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "Cannot read the device pin list.",
            )
        }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

fn update_ids(ids: &mut Vec<ThreadId>, id: ThreadId, pinned: bool) {
    if !pinned {
        ids.retain(|other| *other != id);
    } else if !ids.contains(&id) {
        ids.push(id);
    }
}

pub(super) fn save_device_pin(file: &Path, id: ThreadId, pinned: bool) -> io::Result<()> {
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(file.with_extension("lock"))?;
    lock.try_lock()?;
    let mut ids = read_ids(file)?;
    update_ids(&mut ids, id, pinned);
    write_atomically(file, &serde_json::to_string(&ids)?)
}

#[cfg(test)]
#[path = "agents_overview_pins_tests.rs"]
mod tests;
