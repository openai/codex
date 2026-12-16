//! Each writer owns a unique sequence of files. Cleanup ages both segments by
//! the newest one's mtime, so a long-idle run keeps its pre-rotation history.

use cap_fs_ext::DirExt;
use cap_std::ambient_authority;
use cap_std::fs::Dir;
use cap_std::fs::DirBuilder;
use cap_std::fs::OpenOptions;
use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::io::Write;
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;
use std::time::SystemTime;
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

fn expired(dir: &Dir, name: &str, now: SystemTime) -> bool {
    dir.symlink_metadata(name)
        .and_then(|m| m.modified())
        .is_ok_and(|mtime| {
            now.duration_since(mtime.into_std())
                .is_ok_and(|age| age >= RETENTION)
        })
}

fn cleanup(dir: &Dir, now: SystemTime) -> io::Result<()> {
    for (id, indices) in segments(dir)? {
        let Some(last) = indices.last() else { continue };
        let latest = format!("{id}.{last}.log");
        // Only the writer knows when rotation succeeds. An extra segment
        // can be a partial write, so other processes only expire whole runs.
        for index in indices {
            if !expired(dir, &latest, now) {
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

#[cfg(test)]
#[path = "files_tests.rs"]
mod tests;
