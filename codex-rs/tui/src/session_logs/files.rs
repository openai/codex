//! Each writer owns a unique sequence of files. Cleanup ages both segments by
//! the newest one's mtime, so a long-idle run keeps its pre-rotation history.

use cap_fs_ext::DirExt;
use cap_fs_ext::FollowSymlinks;
use cap_fs_ext::OpenOptionsFollowExt;
use cap_std::ambient_authority;
use cap_std::fs::Dir;
use cap_std::fs::DirBuilder;
use cap_std::fs::OpenOptions;
use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;
use std::time::SystemTime;
use tokio::sync::Mutex;
use uuid::Uuid;

const SEGMENT_BYTES: usize = 1024 * 1024;
const HEARTBEAT: Duration = Duration::from_secs(3600);
const RETENTION: Duration = Duration::from_secs(72 * 3600);

// A configured log root can also hold the server's diagnostics database.
// Match LocalLogsDir's creation mode without taking its cleanup lock.
pub(crate) fn create_log_root(root: &Path) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(root)
}

fn open_dir(root: &Path) -> io::Result<Dir> {
    create_log_root(root)?;
    let parent = Dir::open_ambient_dir(root, ambient_authority())?;
    let builder = &mut DirBuilder::new();
    #[cfg(unix)]
    cap_std::fs::DirBuilderExt::mode(builder, 0o700);
    if let Err(err) = parent.create_dir_with("tui", builder)
        && err.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(err);
    }
    parent.open_dir_nofollow("tui")
}

fn segments(dir: &Dir) -> io::Result<BTreeMap<Uuid, Vec<u64>>> {
    let mut runs = BTreeMap::<Uuid, Vec<u64>>::new();
    for entry in dir.entries()? {
        let name = entry?.file_name();
        if let Some(name) = name.to_str()
            && let Some((run, number)) = name.strip_suffix(".log").and_then(|s| s.split_once('.'))
            && let Ok(id) = Uuid::parse_str(run)
            && let Ok(index) = number.parse::<u64>()
            && index > 0
            && name == format!("{id}.{index}.log")
        {
            runs.entry(id).or_default().push(index);
        }
    }
    for indices in runs.values_mut() {
        indices.sort_unstable();
    }
    Ok(runs)
}

fn modified(dir: &Dir, name: &str) -> Option<SystemTime> {
    let meta = dir.symlink_metadata(name).ok()?;
    if !meta.is_file() {
        return None;
    }
    Some(meta.modified().ok()?.into_std())
}

fn cleanup(dir: &Dir, now: SystemTime) -> io::Result<()> {
    for (id, indices) in segments(dir)? {
        let Some(last) = indices.last() else { continue };
        let latest = format!("{id}.{last}.log");
        // Only the writer knows when rotation succeeds. An extra segment
        // can be a partial write, so other processes only expire whole runs.
        for index in indices {
            if modified(dir, &latest)
                .is_none_or(|time| now.duration_since(time).unwrap_or_default() < RETENTION)
            {
                break;
            }
            let _ = dir.remove_file(format!("{id}.{index}.log"));
        }
    }
    Ok(())
}

struct Run {
    id: Uuid,
    index: u64,
    file: Option<File>,
    size: usize,
    pending_prune: Option<String>,
    last_activity: SystemTime,
}

impl Run {
    fn new() -> Self {
        Self {
            id: Uuid::new_v4(),
            index: 0,
            file: None,
            size: 0,
            pending_prune: None,
            last_activity: SystemTime::now(),
        }
    }

    fn write(&mut self, dir: &Dir, line: &[u8], now: SystemTime) -> io::Result<()> {
        if let Some(file) = &mut self.file
            && self.size + line.len() <= SEGMENT_BYTES
            && now.duration_since(self.last_activity).unwrap_or_default() < RETENTION
        {
            file.write_all(line)?;
            self.size += line.len();
        } else {
            // A reader can temporarily prevent deletion on Windows. Let the
            // current segment fill, but never accumulate more stale files.
            if let Some(name) = self.pending_prune.take()
                && let Err(err) = dir.remove_file(name)
                && err.kind() != io::ErrorKind::NotFound
            {
                return Err(err);
            }
            let id = self.id;
            let next = self.index + 1;
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            cap_std::fs::OpenOptionsExt::mode(&mut options, 0o600);
            let name = format!("{id}.{next}.log");
            let mut file = dir.open_with(&name, &options)?;
            // Creating an empty file can succeed on a full volume.
            if let Err(err) = file.write_all(line) {
                drop(file);
                let _ = dir.remove_file(name);
                return Err(err);
            }
            self.file = Some(file.into_std());
            self.size = line.len();
            self.index = next;
            if next > 2 {
                let name = format!("{id}.{}.log", next - 2);
                if let Err(err) = dir.remove_file(&name)
                    && err.kind() != io::ErrorKind::NotFound
                {
                    self.pending_prune = Some(name);
                }
            }
        }
        self.last_activity = now;
        Ok(())
    }

    fn heartbeat(&mut self, dir: &Dir, now: SystemTime) -> io::Result<()> {
        if let Some(file) = &self.file {
            let name = format!("{}.{}.log", self.id, self.index);
            let gap = now.duration_since(self.last_activity).unwrap_or_default();
            if gap >= RETENTION || !dir.try_exists(name)? {
                self.file = None;
            } else {
                file.set_modified(now)?;
                self.last_activity = now;
            }
        }
        Ok(())
    }
}

// File errors stop this launch's writer. Never discard the previous pair
// until the new segment has accepted its first record.
pub(super) fn run(root: &Path, receiver: mpsc::Receiver<Vec<u8>>) -> io::Result<()> {
    let dir = open_dir(root)?;
    let _ = cleanup(&dir, SystemTime::now());
    let mut run = Run::new();
    loop {
        match receiver.recv_timeout(HEARTBEAT) {
            Ok(line) => run.write(&dir, &line, SystemTime::now())?,
            Err(mpsc::RecvTimeoutError::Timeout) => run.heartbeat(&dir, SystemTime::now())?,
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
        }
    }
}

// Leave room for base64 and the JSON envelope in a single 16 MiB fs/writeFile.
const FEEDBACK_BYTES: usize = 8 * 1024 * 1024;

// At most one collector per TUI, even if a shared mount outlives the deadline.
pub(crate) type LogSource = Arc<Mutex<PathBuf>>;

pub(crate) async fn recent_logs(root: LogSource) -> Vec<u8> {
    let Ok(root) = root.try_lock_owned() else {
        return Vec::new();
    };
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    // A stalled network mount must not hold up Tokio runtime shutdown.
    let _ = std::thread::Builder::new()
        .name("tui-feedback".into())
        .spawn(move || {
            if let Err(err) = collect(&root, &tx) {
                tracing::warn!("Failed to collect TUI diagnostics: {err}");
            }
        });
    let mut logs = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while let Ok(Some(chunk)) = tokio::time::timeout_at(deadline, rx.recv()).await {
        logs.extend_from_slice(chunk.as_bytes());
    }
    logs
}

fn collect(root: &Path, tx: &tokio::sync::mpsc::Sender<String>) -> io::Result<()> {
    let dir = Dir::open_ambient_dir(root, ambient_authority())?.open_dir_nofollow("tui")?;
    let now = SystemTime::now();
    let mut runs = Vec::new();
    for (id, mut indices) in segments(&dir)? {
        if tx.is_closed() {
            return Ok(());
        }
        // A failed rotation can leave an unusable entry after the last good segment.
        indices.retain(|index| {
            dir.symlink_metadata(format!("{id}.{index}.log"))
                .is_ok_and(|meta| eligible(&meta))
        });
        if let Some(last) = indices.last()
            && let Some(time) = modified(&dir, &format!("{id}.{last}.log"))
            && now.duration_since(time).unwrap_or_default() < RETENTION
        {
            runs.push((time, id, indices));
        }
    }
    runs.sort_unstable_by_key(|(time, ..)| std::cmp::Reverse(*time));
    // Share the budget across runs so a busy terminal cannot crowd out a crash.
    let per_run = FEEDBACK_BYTES / runs.len().max(1);
    for (_, id, indices) in runs {
        if tx.is_closed() {
            break;
        }
        let mut remaining = per_run;
        let mut included = 0;
        for index in indices.iter().rev() {
            let name = format!("{id}.{index}.log");
            let header = format!("\n--- {name} ---\n");
            if remaining <= header.len() || included == 2 {
                break;
            }
            let limit = remaining - header.len();
            let Ok(text) = read_segment(&dir, &name, limit) else {
                continue;
            };
            let start = text.ceil_char_boundary(text.len().saturating_sub(limit));
            if start < text.len() {
                let chunk = header + &text[start..];
                remaining -= chunk.len();
                included += 1;
                if tx.blocking_send(chunk).is_err() {
                    return Ok(());
                }
            }
        }
    }
    Ok(())
}

fn eligible(meta: &cap_std::fs::Metadata) -> bool {
    meta.is_file()
        && (1..=SEGMENT_BYTES as u64).contains(&meta.len())
        && cap_fs_ext::MetadataExt::nlink(meta) == 1
}

fn read_segment(dir: &Dir, name: &str, limit: usize) -> io::Result<String> {
    if !dir.symlink_metadata(name)?.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    cap_std::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK | libc::O_NOCTTY);
    let mut file = dir.open_with(name, &options)?;
    let metadata = file.metadata()?;
    if !eligible(&metadata) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let size = metadata.len() as usize;
    let start = size.saturating_sub(limit);
    if start != 0 {
        file.seek(SeekFrom::Start(start as u64))?;
    }
    let mut data = vec![0; size - start];
    file.read_exact(&mut data)?;
    // A crash may tear the final UTF-8 character. Preserve earlier records.
    Ok(String::from_utf8_lossy(&data).into_owned())
}

#[cfg(test)]
#[path = "files_tests.rs"]
mod tests;
