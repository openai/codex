use std::fs::File;
use std::io;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

mod access_metadata;
mod blocking_reader;
mod error_metrics;
mod path_metadata;
mod read_diagnostics;
mod read_metrics;

pub use blocking_reader::read_bounded_rollout_lines;
pub use blocking_reader::read_rollout_lines;
use error_metrics::FailureMetric;
pub(crate) use path_metadata::existing_rollout_with_metadata_sync;
use read_metrics::ReadFailureSource;
use read_metrics::ReadMetrics;

const COMPRESSED_SUFFIX: &str = ".zst";
const MAX_NOT_FOUND_RETRIES: usize = 3;
const OPEN_ROLLOUT_LINE_READER_RETRY_DELAY: Duration = Duration::from_millis(50);

/// The entry point that requested a compression pass, not a Statsig cohort.
#[derive(Clone, Copy, Debug)]
pub enum RolloutCompressionTrigger {
    Startup,
    Rpc,
}

impl RolloutCompressionTrigger {
    fn tag(self) -> &'static str {
        match self {
            Self::Startup => "startup",
            Self::Rpc => "rpc",
        }
    }
}

/// Starts a best-effort background job that compresses cold local rollout files.
///
/// The worker runs in the background and logs failures. The maintenance lock
/// prevents overlapping runs, and a completed pass leaves a cooldown marker.
pub fn spawn_rollout_compression_worker(codex_home: PathBuf, trigger: RolloutCompressionTrigger) {
    worker::spawn(codex_home, trigger)
}

/// Returns the modified time for the existing plain or compressed rollout file.
pub(crate) async fn file_modified_time(path: &Path) -> io::Result<Option<time::OffsetDateTime>> {
    Ok(path::existing_rollout_with_metadata(path)
        .await
        .and_then(|(_, metadata)| metadata.modified().ok())
        .map(time::OffsetDateTime::from))
}

/// Opens a rollout line reader that transparently handles plain `.jsonl` and `.jsonl.zst` files.
///
/// If the requested path disappears during a representation transition, this briefly retries
/// resolution so callers do not need to know which representation is on disk.
pub async fn open_rollout_line_reader(path: &Path) -> io::Result<RolloutLineReader> {
    open_line_reader(path, /*max_bytes*/ None).await
}

/// Reads at most the given number of decoded bytes, including JSONL delimiters.
/// An oversized rollout returns an error even if its last record has no newline.
/// Only canonical rollouts can switch representations. A custom attachment names one file.
pub async fn open_bounded_rollout_line_reader(
    path: &Path,
    max_bytes: usize,
) -> io::Result<RolloutLineReader> {
    open_line_reader(path, Some(max_bytes)).await
}

async fn open_line_reader(path: &Path, max_bytes: Option<usize>) -> io::Result<RolloutLineReader> {
    let started_at = Instant::now();
    let mut metrics = ReadMetrics::default();
    let result = async {
        for _ in 0..MAX_NOT_FOUND_RETRIES {
            match reader::open_once(path, &mut metrics, max_bytes).await {
                Ok(reader) => return Ok(reader),
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    tokio::time::sleep(OPEN_ROLLOUT_LINE_READER_RETRY_DELAY).await;
                }
                Err(err) => return Err(err),
            }
        }
        reader::open_once(path, &mut metrics, max_bytes).await
    }
    .await;
    metrics.duration = started_at.elapsed();
    match result {
        Ok(inner) => Ok(RolloutLineReader { inner, metrics }),
        Err(err) => {
            metrics.failed("open", ReadFailureSource::Stream, &err);
            Err(err)
        }
    }
}

/// Returns the compressed `.jsonl.zst` path for a rollout path.
pub(crate) fn compressed_rollout_path(path: &Path) -> PathBuf {
    path::compressed_rollout_path(path)
}

/// Materializes a compressed rollout back to plain `.jsonl` for async append paths.
pub(crate) async fn materialize_rollout_for_append(
    path: &Path,
    writer_lock: Option<std::sync::Arc<crate::WriterLockGuard>>,
) -> io::Result<PathBuf> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let _writer_lock = writer_lock;
        materialize_rollout_for_append_blocking(path.as_path())
    })
    .await
    .map_err(io::Error::other)
    .inspect_err(|err| FailureMetric::Materialize.record("task_join", err))?
}

/// Materializes a compressed rollout back to plain `.jsonl` for blocking append paths.
pub(crate) fn materialize_rollout_for_append_blocking(path: &Path) -> io::Result<PathBuf> {
    let plain_path = plain_rollout_path(path);
    if plain_path.exists() {
        metrics::materialize("plain_exists");
        return Ok(plain_path);
    }
    let compressed_path = path::compressed_rollout_path(plain_path.as_path());
    if !compressed_path.exists() {
        metrics::materialize("missing");
        return Ok(plain_path);
    }

    let started_at = Instant::now();
    let mut stage = "prepare_directory";
    let result: io::Result<()> = (|| {
        if let Some(parent) = plain_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        stage = "open_source";
        let input = File::open(compressed_path.as_path())?;
        stage = "create_temp";
        // Restoring mtime makes this file look stale before publication. Older
        // workers delete *.tmp without coordinating with materialization.
        let mut output = tempfile::Builder::new()
            .prefix(".rollout-materialize-")
            .make_in(
                plain_path.parent().unwrap_or_else(|| Path::new(".")),
                |path| {
                    // Hard-link publication must not retain Windows' temporary-file attribute.
                    let mut options = std::fs::OpenOptions::new();
                    options.write(true).create_new(true);
                    #[cfg(unix)]
                    options.mode(0o600);
                    options.open(path)
                },
            )?;
        {
            stage = "decode_and_write";
            let mut decoder = zstd::stream::read::Decoder::new(&input)?;
            io::copy(&mut decoder, &mut output)?;
        }
        stage = "flush";
        output.flush()?;
        stage = "set_metadata";
        access_metadata::copy(&input, output.as_file())?;
        stage = "verify";
        File::open(output.path())?;
        stage = "sync";
        output.as_file().sync_all()?;
        stage = "publish";
        persist_temp_file_noclobber(output, plain_path.as_path())?;
        drop(input);
        stage = "remove_source";
        match std::fs::remove_file(compressed_path.as_path()) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        Ok(())
    })();
    if let Err(err) = &result {
        FailureMetric::Materialize.record(stage, err);
        metrics::materialize_duration("failed", started_at.elapsed());
    }
    result?;
    metrics::materialize("decompressed");
    metrics::materialize_duration("decompressed", started_at.elapsed());
    Ok(plain_path)
}

fn persist_temp_file_noclobber(
    temp_file: tempfile::NamedTempFile,
    destination: &Path,
) -> io::Result<()> {
    match std::fs::hard_link(temp_file.path(), destination) {
        Ok(()) => return Ok(()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => return Ok(()),
        Err(_) => {}
    }
    match temp_file.persist_noclobber(destination) {
        Ok(_) => Ok(()),
        Err(err) if err.error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(err) => Err(err.error),
    }
}

/// Returns the plain `.jsonl` path for a plain or compressed rollout path.
pub fn plain_rollout_path(path: &Path) -> PathBuf {
    path::plain_rollout_path(path)
}

/// Parses a rollout file name, returning its plain `.jsonl` name when valid.
pub(crate) fn parse_rollout_file_name(name: &str) -> Option<&str> {
    file_name::parse_rollout_file_name(name)
}

/// A discovered rollout file, represented by exactly one physical path.
///
/// This keeps directory walkers from reimplementing the plain/compressed
/// precedence rules. The physical path may point at either `.jsonl` or
/// `.jsonl.zst`, while `plain_file_name` is always the canonical `.jsonl`
/// filename used for timestamp and id parsing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RolloutFile {
    path: PathBuf,
    plain_file_name: String,
}

impl RolloutFile {
    /// Creates a logical rollout file from a physical path found during discovery.
    ///
    /// Returns `None` for non-rollout names and for compressed siblings hidden by
    /// an existing plain `.jsonl` file.
    pub(crate) fn from_path(path: PathBuf) -> Option<Self> {
        let file_name = path.file_name().and_then(|name| name.to_str())?;
        let plain_file_name = file_name::parse_rollout_file_name(file_name)?.to_string();
        if path::should_skip_compressed_sibling(path.as_path()) {
            return None;
        }

        Some(Self {
            path,
            plain_file_name,
        })
    }

    /// Returns the physical path that should be opened for reads.
    pub(crate) fn path(&self) -> &Path {
        self.path.as_path()
    }

    /// Returns the canonical `.jsonl` filename for timestamp and id parsing.
    pub(crate) fn plain_file_name(&self) -> &str {
        self.plain_file_name.as_str()
    }

    /// Returns whether the physical path is the compressed representation.
    pub(crate) fn is_compressed(&self) -> bool {
        path::is_compressed_rollout_path(self.path.as_path())
    }

    /// Consumes the entry and returns the physical path that should be read.
    pub(crate) fn into_path(self) -> PathBuf {
        self.path
    }
}

/// Line-oriented rollout reader returned by [`open_rollout_line_reader`].
pub struct RolloutLineReader {
    inner: RolloutLineReaderInner,
    metrics: ReadMetrics,
}

enum RolloutLineReaderInner {
    Plain(tokio::io::Lines<tokio::io::BufReader<tokio::fs::File>>),
    Blocking(Option<BlockingLineReader>),
}

impl RolloutLineReader {
    /// Reads the next JSONL record from the rollout.
    pub async fn next_line(&mut self) -> io::Result<Option<String>> {
        let started_at = Instant::now();
        self.metrics.reached_eof = false;
        let mut failure_source = ReadFailureSource::Stream;
        let result = async {
            match &mut self.inner {
                RolloutLineReaderInner::Plain(lines) => lines.next_line().await,
                RolloutLineReaderInner::Blocking(slot) => {
                    let Some(mut reader) = slot.take() else {
                        failure_source = ReadFailureSource::ReaderBusy;
                        return Err(io::Error::other("compressed rollout reader is busy"));
                    };
                    let (line, reader) =
                        tokio::task::spawn_blocking(move || (reader.next().transpose(), reader))
                            .await
                            .map_err(|err| {
                                failure_source = ReadFailureSource::TaskJoin;
                                io::Error::other(err)
                            })?;
                    *slot = Some(reader);
                    line
                }
            }
        }
        .await;
        self.metrics.duration = self.metrics.duration.saturating_add(started_at.elapsed());
        match &result {
            Ok(line) => {
                self.metrics.reached_eof = line.is_none();
                self.metrics.read_any_line |= line.is_some();
            }
            Err(err) => self.metrics.failed("read", failure_source, err),
        }
        result
    }

    /// Keeps a compressed scan on one worker while retaining this reader's format and I/O metrics.
    pub(crate) async fn find_map<T: Send + 'static>(
        mut self,
        mut find: impl FnMut(&str) -> Option<T> + Send + 'static,
    ) -> io::Result<Option<T>> {
        let RolloutLineReaderInner::Blocking(Some(reader)) = self.inner else {
            while let Some(line) = self.next_line().await? {
                if let Some(found) = find(&line) {
                    return Ok(Some(found));
                }
            }
            return Ok(None);
        };
        blocking_reader::scan_lines(reader, self.metrics, move |lines| {
            for line in lines {
                if let Some(found) = find(&line?) {
                    return Ok(Some(found));
                }
            }
            Ok(None)
        })
        .await
    }
}

type BlockingLineReader = std::io::Lines<std::io::BufReader<Box<dyn Read + Send>>>;

mod worker {
    use std::ffi::OsStr;
    use std::fs::File;
    use std::fs::Permissions;
    use std::io;
    use std::io::Write;
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;
    use std::time::Instant;
    use std::time::SystemTime;

    use tracing::debug;
    use tracing::info;
    use tracing::warn;

    use tokio::task::JoinSet;

    use crate::ARCHIVED_SESSIONS_SUBDIR;
    use crate::SESSIONS_SUBDIR;

    use super::RolloutCompressionTrigger;
    use super::RolloutFile;
    use super::access_metadata;
    use super::error_metrics::FailureMetric;
    use super::metrics;
    use super::path;

    // Older workers could release the maintenance lock while a blocking job was still writing.
    // Only jobs that hold the lock through publication use this prefix.
    const LOCKED_TEMP_PREFIX: &str = "rollout-compress-locked-";
    const TEMP_SUFFIX: &str = ".tmp";
    const COMPRESSION_LEVEL: i32 = 3;
    const MIN_ROLLOUT_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
    const RUN_MARKER_STALE_AFTER: Duration = Duration::from_secs(6 * 60 * 60);
    const TEMP_FILE_STALE_AFTER: Duration = RUN_MARKER_STALE_AFTER;
    const WORKER_MAX_RUNTIME: Duration = Duration::from_secs(5 * 60 * 60);
    const RUN_MARKER_FILE_NAME: &str = "rollout-compression.lock";
    const MAX_CONCURRENT_COMPRESSION_JOBS: usize = 2;
    const MAX_METADATA_WARNINGS_PER_RUN: usize = 5;

    // Blocking jobs can outlive cancellation of the async worker. Keep ownership until
    // every job has published or dropped its temporary file.
    struct CompressionPass {
        _maintenance: crate::RolloutMaintenanceGuard,
        writer_locks: crate::WriterLockCoordinator,
    }

    #[derive(Default)]
    struct CompressionStats {
        scanned: usize,
        compressed: usize,
        skipped: usize,
        failed: usize,
        scan_errors: bool,
        metadata_read_failures: usize,
        cleanup_errors: bool,
        time_budget_exhausted: bool,
    }

    impl CompressionStats {
        fn scanned_file(&mut self, trigger: RolloutCompressionTrigger) {
            self.scanned = self.scanned.saturating_add(1);
            metrics::file(trigger, "scanned");
        }

        fn measured_file(
            &mut self,
            trigger: RolloutCompressionTrigger,
            duration: Duration,
            measurement: CompressionMeasurement,
        ) {
            let outcome = measurement.outcome;
            match outcome {
                CompressionOutcome::Compressed => {
                    self.compressed = self.compressed.saturating_add(1)
                }
                CompressionOutcome::SkippedNotCold
                | CompressionOutcome::SkippedBusy
                | CompressionOutcome::SkippedChanged
                | CompressionOutcome::SkippedAlreadyCompressed => {
                    self.skipped = self.skipped.saturating_add(1)
                }
            }
            metrics::file(trigger, outcome.tag());
            metrics::file_duration(trigger, outcome.tag(), duration);
            if let Some(source_bytes) = measurement.source_bytes {
                metrics::source_bytes(trigger, outcome.tag(), source_bytes);
            }
            if let Some(compressed_bytes) = measurement.compressed_bytes {
                metrics::compressed_bytes(trigger, outcome.tag(), compressed_bytes);
                if let Some(source_bytes) = measurement.source_bytes {
                    metrics::compression_ratio(
                        trigger,
                        outcome.tag(),
                        source_bytes,
                        compressed_bytes,
                    );
                }
            }
        }
    }

    pub(super) fn spawn(codex_home: PathBuf, trigger: RolloutCompressionTrigger) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            metrics::run(trigger, "skipped_no_runtime");
            warn!(
                "failed to start rollout compression worker for {}: no Tokio runtime",
                codex_home.display()
            );
            return;
        };
        handle.spawn(async move {
            if let Err(err) = run(codex_home.clone(), trigger).await {
                warn!(
                    "rollout compression worker failed for {}: {err}",
                    codex_home.display()
                );
            }
        });
    }

    pub(super) async fn run(
        codex_home: PathBuf,
        trigger: RolloutCompressionTrigger,
    ) -> io::Result<()> {
        let Some(maintenance_guard) =
            crate::try_acquire_rollout_maintenance_lock(codex_home.as_path())
                .inspect_err(|err| FailureMetric::Run(trigger).record("maintenance_lock", err))?
        else {
            metrics::run(trigger, "skipped_maintenance");
            debug!(
                "rollout maintenance is already running for {}",
                codex_home.display()
            );
            return Ok(());
        };
        let marker_path = codex_home.join(".tmp").join(RUN_MARKER_FILE_NAME);
        match std::fs::metadata(&marker_path).and_then(|metadata| metadata.modified()) {
            Ok(modified) if modified.elapsed().unwrap_or_default() < RUN_MARKER_STALE_AFTER => {
                metrics::run(trigger, "skipped_already_running");
                debug!(
                    "rollout compression worker recently ran for {}",
                    codex_home.display()
                );
                return Ok(());
            }
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                FailureMetric::Run(trigger).record("run_marker", &err);
                return Err(err);
            }
        }

        metrics::run(trigger, "started");
        let run_started_at = SystemTime::now();
        let started_at = Instant::now();
        let mut stage = "temp_cleanup";
        let result = async {
            let pass = Arc::new(CompressionPass {
                _maintenance: maintenance_guard,
                writer_locks: crate::WriterLockCoordinator::new(&codex_home),
            });
            let mut stats = CompressionStats {
                cleanup_errors: cleanup_stale_temps(codex_home.as_path(), trigger).await?,
                ..Default::default()
            };
            stage = "scan";
            for root in [
                codex_home.join(ARCHIVED_SESSIONS_SUBDIR),
                codex_home.join(SESSIONS_SUBDIR),
            ] {
                if started_at.elapsed() >= WORKER_MAX_RUNTIME {
                    stats.time_budget_exhausted = true;
                    break;
                }
                compress_rollouts_in_root(root.as_path(), started_at, &mut stats, &pass, trigger)
                    .await?;
            }

            // Publish only completed passes, but keep measuring the cooldown from the start.
            stage = "run_marker";
            // The maintenance lock makes it safe to reclaim a previous interrupted write.
            let pending = marker_path.with_extension("pending");
            if let Err(err) = std::fs::remove_file(&pending)
                && err.kind() != io::ErrorKind::NotFound
            {
                return Err(err);
            }
            let mut marker = File::create_new(&pending)?;
            writeln!(
                marker,
                "pid={} started_at={run_started_at:?}",
                std::process::id()
            )?;
            marker.set_modified(run_started_at)?;
            drop(marker);
            std::fs::rename(pending, marker_path)?;
            Ok::<_, io::Error>(stats)
        }
        .await;
        let stats = match result {
            Ok(stats) => stats,
            Err(err) => {
                FailureMetric::Run(trigger).record(stage, &err);
                metrics::run_duration(trigger, "failed", started_at.elapsed());
                return Err(err);
            }
        };
        info!(
            metadata_read_failures = stats.metadata_read_failures,
            "rollout compression worker finished: scanned={}, compressed={}, skipped={}, failed={}",
            stats.scanned,
            stats.compressed,
            stats.skipped,
            stats.failed
        );
        // Keep the existing completed outcome: it means the pass returned, not
        // that every directory was scanned or every file was compressed.
        let completion = if stats.time_budget_exhausted {
            "time_budget"
        } else {
            "scan_finished"
        };
        let tags = [
            ("status", "completed"),
            ("trigger", trigger.tag()),
            ("completion_reason", completion),
            (
                "file_errors",
                if stats.failed > 0 { "true" } else { "false" },
            ),
            (
                "scan_errors",
                if stats.scan_errors { "true" } else { "false" },
            ),
            (
                "cleanup_errors",
                if stats.cleanup_errors {
                    "true"
                } else {
                    "false"
                },
            ),
        ];
        metrics::counter(metrics::RUN_COUNTER, &tags);
        metrics::duration_histogram(metrics::RUN_DURATION_HISTOGRAM, started_at.elapsed(), &tags);
        Ok(())
    }

    async fn compress_rollouts_in_root(
        root: &Path,
        started_at: Instant,
        stats: &mut CompressionStats,
        pass: &Arc<CompressionPass>,
        trigger: RolloutCompressionTrigger,
    ) -> io::Result<()> {
        if !tokio::fs::try_exists(root)
            .await
            .inspect_err(|err| {
                stats.scan_errors = true;
                FailureMetric::Scan(trigger).record("check_root", err);
            })
            .unwrap_or(false)
        {
            return Ok(());
        }
        let mut stack = vec![root.to_path_buf()];
        let mut jobs = JoinSet::new();
        while let Some(dir) = stack.pop() {
            if started_at.elapsed() >= WORKER_MAX_RUNTIME {
                stats.time_budget_exhausted = true;
                break;
            }
            let mut read_dir = match tokio::fs::read_dir(dir.as_path()).await {
                Ok(read_dir) => read_dir,
                Err(err) => {
                    stats.scan_errors = true;
                    FailureMetric::Scan(trigger).record("read_directory", &err);
                    warn!(
                        "failed to read rollout compression directory {}: {err}",
                        dir.display()
                    );
                    continue;
                }
            };
            loop {
                let entry = match read_dir.next_entry().await {
                    Ok(Some(entry)) => entry,
                    Ok(None) => break,
                    Err(err) => {
                        drain_compression_jobs(&mut jobs, stats, trigger).await;
                        return Err(err);
                    }
                };
                if started_at.elapsed() >= WORKER_MAX_RUNTIME {
                    stats.time_budget_exhausted = true;
                    break;
                }
                let path = entry.path();
                let file_type = match entry.file_type().await {
                    Ok(file_type) => file_type,
                    Err(err) => {
                        stats.scan_errors = true;
                        FailureMetric::Scan(trigger).record("read_file_type", &err);
                        warn!(
                            "failed to read rollout compression file type {}: {err}",
                            path.display()
                        );
                        continue;
                    }
                };
                if file_type.is_dir() {
                    stack.push(path);
                    continue;
                }
                if !file_type.is_file() {
                    continue;
                }
                let Some(rollout_file) = RolloutFile::from_path(path) else {
                    continue;
                };
                if rollout_file.is_compressed() {
                    continue;
                }
                let path = rollout_file.into_path();
                let Some(rollout_id) = crate::rollout_id_from_path(path.as_path()) else {
                    stats.scan_errors = true;
                    stats.skipped = stats.skipped.saturating_add(1);
                    metrics::file(trigger, "skipped_unreadable_meta");
                    continue;
                };
                // Recent files cannot be compressed. Only open the header for a
                // possible candidate; the job rechecks its age before encoding.
                let checked_at = Instant::now();
                if let Ok(metadata) = entry.metadata().await
                    && let Ok(modified) = metadata.modified()
                    && !is_cold(modified)
                {
                    stats.scanned_file(trigger);
                    stats.measured_file(
                        trigger,
                        checked_at.elapsed(),
                        CompressionMeasurement::new(
                            CompressionOutcome::SkippedNotCold,
                            Some(metadata.len()),
                            /*compressed_bytes*/ None,
                        ),
                    );
                    continue;
                }
                let thread_id = match crate::read_session_meta_line(path.as_path()).await {
                    Ok(metadata) => metadata.meta.id,
                    Err(err) => {
                        stats.scan_errors = true;
                        let reason = err
                            .get_ref()
                            .and_then(|error| {
                                error.downcast_ref::<crate::list::MetadataReadError>()
                            })
                            .map_or("io", |error| error.reason);
                        let error_kind = super::error_metrics::error_kind(&err);
                        metrics::counter(
                            "codex.rollout_compression.scan",
                            &[
                                ("outcome", "failed"),
                                ("stage", "read_metadata"),
                                ("error_kind", error_kind),
                                ("trigger", trigger.tag()),
                                ("reason", reason),
                            ],
                        );
                        stats.metadata_read_failures =
                            stats.metadata_read_failures.saturating_add(1);
                        if stats.metadata_read_failures <= MAX_METADATA_WARNINGS_PER_RUN {
                            let metadata = tokio::fs::metadata(&path).await.ok();
                            let file_size_bytes = metadata.as_ref().map(std::fs::Metadata::len);
                            let mtime_age_seconds = metadata
                                .and_then(|metadata| metadata.modified().ok())
                                .and_then(|modified| modified.elapsed().ok())
                                .map(|age| age.as_secs());
                            // Only bounded labels and parsed IDs, never paths or error messages.
                            warn!(
                                trigger = trigger.tag(),
                                %rollout_id,
                                reason,
                                error_kind,
                                file_size_bytes,
                                mtime_age_seconds,
                                "skipping rollout compression because session metadata could not be read"
                            );
                        }
                        stats.skipped = stats.skipped.saturating_add(1);
                        metrics::file(trigger, "skipped_unreadable_meta");
                        continue;
                    }
                };
                stats.scanned_file(trigger);
                while jobs.len() >= MAX_CONCURRENT_COMPRESSION_JOBS {
                    collect_next_compression_job(&mut jobs, stats, trigger).await;
                }
                let pass = Arc::clone(pass);
                jobs.spawn_blocking(move || {
                    let started_at = Instant::now();
                    let result = compress_rollout_if_cold_blocking(
                        path.as_path(),
                        &pass,
                        thread_id,
                        trigger,
                    );
                    let duration = started_at.elapsed();
                    (path, duration, result)
                });
            }
        }
        drain_compression_jobs(&mut jobs, stats, trigger).await;
        Ok(())
    }

    type CompressionJobResult = (PathBuf, Duration, io::Result<CompressionMeasurement>);

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum CompressionOutcome {
        Compressed,
        SkippedNotCold,
        SkippedBusy,
        SkippedChanged,
        SkippedAlreadyCompressed,
    }

    impl CompressionOutcome {
        fn tag(self) -> &'static str {
            match self {
                CompressionOutcome::Compressed => "compressed",
                CompressionOutcome::SkippedNotCold => "skipped_not_cold",
                CompressionOutcome::SkippedBusy => "skipped_busy",
                CompressionOutcome::SkippedChanged => "skipped_changed",
                CompressionOutcome::SkippedAlreadyCompressed => "skipped_already_compressed",
            }
        }
    }

    struct CompressionMeasurement {
        outcome: CompressionOutcome,
        source_bytes: Option<u64>,
        compressed_bytes: Option<u64>,
    }

    impl CompressionMeasurement {
        fn new(
            outcome: CompressionOutcome,
            source_bytes: Option<u64>,
            compressed_bytes: Option<u64>,
        ) -> Self {
            Self {
                outcome,
                source_bytes,
                compressed_bytes,
            }
        }
    }

    enum ColdFileState {
        Cold(FileState),
        NotCold(Option<FileState>),
    }

    async fn drain_compression_jobs(
        jobs: &mut JoinSet<CompressionJobResult>,
        stats: &mut CompressionStats,
        trigger: RolloutCompressionTrigger,
    ) {
        while !jobs.is_empty() {
            collect_next_compression_job(jobs, stats, trigger).await;
        }
    }

    async fn collect_next_compression_job(
        jobs: &mut JoinSet<CompressionJobResult>,
        stats: &mut CompressionStats,
        trigger: RolloutCompressionTrigger,
    ) {
        let Some(result) = jobs.join_next().await else {
            return;
        };
        match result {
            Ok((_, duration, Ok(measurement))) => {
                stats.measured_file(trigger, duration, measurement);
            }
            Ok((path, duration, Err(err))) => {
                stats.failed = stats.failed.saturating_add(1);
                // The failing operation records its stage before returning the error.
                metrics::file_duration(trigger, "failed", duration);
                warn!("failed to compress rollout {}: {err}", path.display());
            }
            Err(err) => {
                stats.failed = stats.failed.saturating_add(1);
                warn!("rollout compression task failed: {err}");
                FailureMetric::File(trigger).record("task_join", &io::Error::other(err));
            }
        }
    }

    fn compress_rollout_if_cold_blocking(
        path: &Path,
        pass: &CompressionPass,
        thread_id: codex_protocol::ThreadId,
        trigger: RolloutCompressionTrigger,
    ) -> io::Result<CompressionMeasurement> {
        let before = match cold_file_state(path)
            .inspect_err(|err| FailureMetric::File(trigger).record("read_metadata", err))?
        {
            ColdFileState::Cold(state) => state,
            ColdFileState::NotCold(state) => {
                return Ok(CompressionMeasurement::new(
                    CompressionOutcome::SkippedNotCold,
                    state.map(|state| state.len),
                    /*compressed_bytes*/ None,
                ));
            }
        };
        let source_bytes = Some(before.len);
        let compressed_path = path::compressed_rollout_path(path);
        if compressed_path.exists() {
            return Ok(CompressionMeasurement::new(
                CompressionOutcome::SkippedAlreadyCompressed,
                source_bytes,
                /*compressed_bytes*/ None,
            ));
        }

        let temp_dir = compressed_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(temp_dir)
            .inspect_err(|err| FailureMetric::File(trigger).record("prepare_directory", err))?;
        let mut temp_file = tempfile::Builder::new()
            .prefix(LOCKED_TEMP_PREFIX)
            .suffix(TEMP_SUFFIX)
            .tempfile_in(temp_dir)
            .inspect_err(|err| FailureMetric::File(trigger).record("create_temp", err))?;
        let input = File::open(path)
            .inspect_err(|err| FailureMetric::File(trigger).record("open_source", err))?;
        encode_zstd_to_writer(&input, temp_file.as_file_mut())
            .inspect_err(|err| FailureMetric::File(trigger).record("encode_and_write", err))?;
        temp_file
            .as_file_mut()
            .flush()
            .inspect_err(|err| FailureMetric::File(trigger).record("flush", err))?;
        if !same_file_state(path, &before)
            .inspect_err(|err| FailureMetric::File(trigger).record("recheck_source", err))?
        {
            return Ok(CompressionMeasurement::new(
                CompressionOutcome::SkippedChanged,
                source_bytes,
                /*compressed_bytes*/ None,
            ));
        }
        access_metadata::copy(&input, temp_file.as_file())
            .inspect_err(|err| FailureMetric::File(trigger).record("set_metadata", err))?;
        // Reopen after applying final access metadata: verifying the initial
        // owner-only temporary would miss an inaccessible published file.
        verify_zstd(temp_file.path())
            .inspect_err(|err| FailureMetric::File(trigger).record("verify", err))?;
        temp_file
            .as_file()
            .sync_all()
            .inspect_err(|err| FailureMetric::File(trigger).record("sync", err))?;
        let compressed_bytes = temp_file
            .as_file()
            .metadata()
            .inspect_err(|err| FailureMetric::File(trigger).record("read_metadata", err))?
            .len();

        // Encoding and verification do not block writers. Coordination prevents writer
        // acquisition while we recheck, publish, and remove the original file.
        let Some(_publication_guard) = pass
            .writer_locks
            .try_acquire_for_publication(thread_id)
            .inspect_err(|err| FailureMetric::File(trigger).record("writer_lock", err))?
        else {
            return Ok(CompressionMeasurement::new(
                CompressionOutcome::SkippedBusy,
                source_bytes,
                /*compressed_bytes*/ None,
            ));
        };
        if !same_file_state(path, &before)
            .inspect_err(|err| FailureMetric::File(trigger).record("recheck_source", err))?
        {
            return Ok(CompressionMeasurement::new(
                CompressionOutcome::SkippedChanged,
                source_bytes,
                /*compressed_bytes*/ None,
            ));
        }

        match temp_file.persist_noclobber(compressed_path.as_path()) {
            Ok(_) => {}
            Err(err) if err.error.kind() == io::ErrorKind::AlreadyExists => {
                return Ok(CompressionMeasurement::new(
                    CompressionOutcome::SkippedAlreadyCompressed,
                    source_bytes,
                    /*compressed_bytes*/ None,
                ));
            }
            Err(err) => {
                FailureMetric::File(trigger).record("publish", &err.error);
                return Err(err.error);
            }
        }
        if !same_file_state(path, &before)
            .inspect_err(|err| FailureMetric::File(trigger).record("recheck_source", err))?
        {
            let _ = std::fs::remove_file(compressed_path.as_path());
            return Ok(CompressionMeasurement::new(
                CompressionOutcome::SkippedChanged,
                source_bytes,
                /*compressed_bytes*/ None,
            ));
        }
        std::fs::remove_file(path)
            .inspect_err(|err| FailureMetric::File(trigger).record("remove_source", err))?;
        Ok(CompressionMeasurement::new(
            CompressionOutcome::Compressed,
            source_bytes,
            Some(compressed_bytes),
        ))
    }

    struct FileState {
        len: u64,
        modified: SystemTime,
        permissions: Permissions,
        #[cfg(unix)]
        change_time: (i64, i64),
    }

    fn cold_file_state(path: &Path) -> io::Result<ColdFileState> {
        let metadata = match std::fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Ok(ColdFileState::NotCold(None));
            }
            Err(err) => return Err(err),
        };
        if !metadata.is_file() {
            return Ok(ColdFileState::NotCold(None));
        }
        let modified = metadata.modified()?;
        let state = FileState {
            len: metadata.len(),
            modified,
            permissions: metadata.permissions(),
            #[cfg(unix)]
            change_time: (metadata.ctime(), metadata.ctime_nsec()),
        };
        if !is_cold(modified) {
            return Ok(ColdFileState::NotCold(Some(state)));
        }
        Ok(ColdFileState::Cold(state))
    }

    fn is_cold(modified: SystemTime) -> bool {
        modified.elapsed().unwrap_or_default() >= MIN_ROLLOUT_AGE
    }

    fn same_file_state(path: &Path, expected: &FileState) -> io::Result<bool> {
        match std::fs::metadata(path) {
            Ok(metadata) => {
                // Ownership and ACL edits change ctime even when mode, length
                // and mtime are unchanged. Do not publish stale access metadata.
                #[cfg(unix)]
                if (metadata.ctime(), metadata.ctime_nsec()) != expected.change_time {
                    return Ok(false);
                }
                Ok(metadata.len() == expected.len
                    && metadata.modified()? == expected.modified
                    && metadata.permissions() == expected.permissions)
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err),
        }
    }

    fn encode_zstd_to_writer(mut input: &File, output: impl Write) -> io::Result<()> {
        let mut encoder = zstd::stream::write::Encoder::new(output, COMPRESSION_LEVEL)?;
        // Preserve fast byte-bound checks for paginated history without decoding the whole file.
        encoder.set_pledged_src_size(Some(input.metadata()?.len()))?;
        io::copy(&mut input, &mut encoder)?;
        encoder.finish()?;
        Ok(())
    }

    fn verify_zstd(path: &Path) -> io::Result<()> {
        let input = File::open(path)?;
        let mut decoder = zstd::stream::read::Decoder::new(input)?;
        let mut sink = io::sink();
        io::copy(&mut decoder, &mut sink)?;
        Ok(())
    }

    async fn cleanup_stale_temps(
        codex_home: &Path,
        trigger: RolloutCompressionTrigger,
    ) -> io::Result<bool> {
        let mut errors = false;
        for root in [
            codex_home.join(SESSIONS_SUBDIR),
            codex_home.join(ARCHIVED_SESSIONS_SUBDIR),
        ] {
            errors |= cleanup_stale_temps_in_root(root.as_path(), trigger).await?;
        }
        Ok(errors)
    }

    async fn cleanup_stale_temps_in_root(
        root: &Path,
        trigger: RolloutCompressionTrigger,
    ) -> io::Result<bool> {
        let mut errors = false;
        if !tokio::fs::try_exists(root)
            .await
            .inspect_err(|err| {
                errors = true;
                FailureMetric::TempCleanup(trigger).record("check_root", err);
            })
            .unwrap_or(false)
        {
            return Ok(errors);
        }
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let mut read_dir = match tokio::fs::read_dir(dir.as_path()).await {
                Ok(read_dir) => read_dir,
                Err(err) => {
                    errors = true;
                    FailureMetric::TempCleanup(trigger).record("read_directory", &err);
                    warn!(
                        "failed to read rollout temp cleanup directory {}: {err}",
                        dir.display()
                    );
                    continue;
                }
            };
            while let Some(entry) = read_dir.next_entry().await? {
                let path = entry.path();
                let file_type = match entry.file_type().await {
                    Ok(file_type) => file_type,
                    Err(err) => {
                        errors = true;
                        FailureMetric::TempCleanup(trigger).record("read_file_type", &err);
                        warn!(
                            "failed to read rollout temp cleanup file type {}: {err}",
                            path.display()
                        );
                        continue;
                    }
                };
                if file_type.is_dir() {
                    stack.push(path);
                    continue;
                }
                if file_type.is_file()
                    && let Some(name) = path.file_name().and_then(OsStr::to_str)
                    && name.ends_with(TEMP_SUFFIX)
                {
                    let stale = name.starts_with(LOCKED_TEMP_PREFIX)
                        || entry
                            .metadata()
                            .await
                            .and_then(|metadata| metadata.modified())
                            .inspect_err(|err| {
                                errors = true;
                                FailureMetric::TempCleanup(trigger).record("read_metadata", err);
                            })
                            .ok()
                            .and_then(|modified| SystemTime::now().duration_since(modified).ok())
                            .is_some_and(|age| age >= TEMP_FILE_STALE_AFTER);
                    if !stale {
                        continue;
                    }
                    match tokio::fs::remove_file(path.as_path()).await {
                        Ok(()) => metrics::temp_cleanup(trigger, "removed"),
                        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                        Err(err) => {
                            errors = true;
                            FailureMetric::TempCleanup(trigger).record("remove_temp", &err);
                            warn!(
                                "failed to remove stale rollout temp {}: {err}",
                                path.display()
                            );
                        }
                    }
                }
            }
        }
        Ok(errors)
    }
}

mod metrics {
    use super::RolloutCompressionTrigger;
    use std::time::Duration;

    const FILE_COMPRESSED_BYTES_HISTOGRAM: &str = "codex.rollout_compression.file.compressed_bytes";
    pub(super) const FILE_COUNTER: &str = "codex.rollout_compression.file";
    const FILE_DURATION_HISTOGRAM: &str = "codex.rollout_compression.file.duration_ms";
    const FILE_SOURCE_BYTES_HISTOGRAM: &str = "codex.rollout_compression.file.source_bytes";
    const FILE_COMPRESSION_RATIO_HISTOGRAM: &str =
        "codex.rollout_compression.file.compression_ratio";
    pub(super) const MATERIALIZE_COUNTER: &str = "codex.rollout_compression.materialize";
    pub(super) const RUN_COUNTER: &str = "codex.rollout_compression.run";
    pub(super) const RUN_DURATION_HISTOGRAM: &str = "codex.rollout_compression.run.duration_ms";
    const RATIO_BASIS_POINTS: u128 = 10_000;
    pub(super) const TEMP_CLEANUP_COUNTER: &str = "codex.rollout_compression.temp_cleanup";

    pub(super) fn file(trigger: RolloutCompressionTrigger, outcome: &'static str) {
        counter(
            FILE_COUNTER,
            &[("outcome", outcome), ("trigger", trigger.tag())],
        );
    }

    pub(super) fn file_duration(
        trigger: RolloutCompressionTrigger,
        outcome: &'static str,
        duration: Duration,
    ) {
        duration_histogram(
            FILE_DURATION_HISTOGRAM,
            duration,
            &[("outcome", outcome), ("trigger", trigger.tag())],
        );
    }

    pub(super) fn source_bytes(
        trigger: RolloutCompressionTrigger,
        outcome: &'static str,
        bytes: u64,
    ) {
        histogram(
            FILE_SOURCE_BYTES_HISTOGRAM,
            saturating_i64(bytes),
            &[("outcome", outcome), ("trigger", trigger.tag())],
        );
    }

    pub(super) fn compressed_bytes(
        trigger: RolloutCompressionTrigger,
        outcome: &'static str,
        bytes: u64,
    ) {
        histogram(
            FILE_COMPRESSED_BYTES_HISTOGRAM,
            saturating_i64(bytes),
            &[("outcome", outcome), ("trigger", trigger.tag())],
        );
    }

    pub(super) fn compression_ratio(
        trigger: RolloutCompressionTrigger,
        outcome: &'static str,
        source_bytes: u64,
        compressed_bytes: u64,
    ) {
        if source_bytes == 0 {
            return;
        }
        // Keep the ratio histogram integer-valued while preserving sub-percent precision.
        let ratio = (u128::from(compressed_bytes) * RATIO_BASIS_POINTS) / u128::from(source_bytes);
        histogram(
            FILE_COMPRESSION_RATIO_HISTOGRAM,
            saturating_i64(ratio),
            &[("outcome", outcome), ("trigger", trigger.tag())],
        );
    }

    pub(super) fn materialize(outcome: &'static str) {
        counter(MATERIALIZE_COUNTER, &[("outcome", outcome)]);
    }

    pub(super) fn materialize_duration(outcome: &'static str, duration: Duration) {
        duration_histogram(
            "codex.rollout_compression.materialize.duration_ms",
            duration,
            &[("outcome", outcome)],
        );
    }

    pub(super) fn run(trigger: RolloutCompressionTrigger, status: &'static str) {
        counter(
            RUN_COUNTER,
            &[("status", status), ("trigger", trigger.tag())],
        );
    }

    pub(super) fn run_duration(
        trigger: RolloutCompressionTrigger,
        status: &'static str,
        duration: Duration,
    ) {
        duration_histogram(
            RUN_DURATION_HISTOGRAM,
            duration,
            &[("status", status), ("trigger", trigger.tag())],
        );
    }

    pub(super) fn temp_cleanup(trigger: RolloutCompressionTrigger, outcome: &'static str) {
        counter(
            TEMP_CLEANUP_COUNTER,
            &[("outcome", outcome), ("trigger", trigger.tag())],
        );
    }

    pub(super) fn counter(name: &str, tags: &[(&str, &str)]) {
        let Some(metrics) = codex_otel::global() else {
            return;
        };
        let _ = metrics.counter(name, /*inc*/ 1, tags);
    }

    fn histogram(name: &str, value: i64, tags: &[(&str, &str)]) {
        let Some(metrics) = codex_otel::global() else {
            return;
        };
        let _ = metrics.histogram(name, value, tags);
    }

    pub(super) fn duration_histogram(name: &str, duration: Duration, tags: &[(&str, &str)]) {
        let Some(metrics) = codex_otel::global() else {
            return;
        };
        let _ = metrics.record_duration(name, duration, tags);
    }

    fn saturating_i64(value: impl TryInto<i64>) -> i64 {
        value.try_into().unwrap_or(i64::MAX)
    }
}

/// Returns the existing rollout path, preferring the plain `.jsonl` file over
/// its `.jsonl.zst` compressed sibling.
pub async fn existing_rollout_path(path: &Path) -> Option<PathBuf> {
    path::existing_rollout_path(path).await
}

mod path {
    use std::ffi::OsStr;
    use std::fs::Metadata;
    use std::path::Path;
    use std::path::PathBuf;

    use super::COMPRESSED_SUFFIX;

    pub(super) fn compressed_rollout_path(path: &Path) -> PathBuf {
        if is_compressed_rollout_path(path) {
            return path.to_path_buf();
        }
        let mut file_name = path
            .file_name()
            .map(OsStr::to_os_string)
            .unwrap_or_else(|| OsStr::new("rollout.jsonl").to_os_string());
        file_name.push(COMPRESSED_SUFFIX);
        path.with_file_name(file_name)
    }

    pub(super) fn plain_rollout_path(path: &Path) -> PathBuf {
        let Some(file_name) = path.file_name().and_then(OsStr::to_str) else {
            return path.to_path_buf();
        };
        let Some(plain_file_name) = file_name.strip_suffix(COMPRESSED_SUFFIX) else {
            return path.to_path_buf();
        };
        path.with_file_name(plain_file_name)
    }

    pub(super) fn is_compressed_rollout_path(path: &Path) -> bool {
        path.file_name()
            .and_then(OsStr::to_str)
            .is_some_and(|name| name.ends_with(".jsonl.zst"))
    }

    pub(super) fn should_skip_compressed_sibling(path: &Path) -> bool {
        is_compressed_rollout_path(path) && plain_rollout_path(path).exists()
    }

    pub(super) async fn existing_rollout_path(path: &Path) -> Option<PathBuf> {
        existing_rollout_with_metadata(path)
            .await
            .map(|(path, _)| path)
    }

    /// Resolves the plain rollout before its compressed sibling and retains the lookup metadata.
    ///
    /// Returning the metadata lets callers inspect the selected file without a second stat.
    pub(super) async fn existing_rollout_with_metadata(path: &Path) -> Option<(PathBuf, Metadata)> {
        let path = path.to_path_buf();
        tokio::task::spawn_blocking(move || super::existing_rollout_with_metadata_sync(&path))
            .await
            .ok()
            .flatten()
    }
}

mod file_name {
    use super::COMPRESSED_SUFFIX;

    pub(super) fn parse_rollout_file_name(name: &str) -> Option<&str> {
        let name = name.strip_suffix(COMPRESSED_SUFFIX).unwrap_or(name);
        if name.starts_with("rollout-") && name.ends_with(".jsonl") {
            Some(name)
        } else {
            None
        }
    }
}

mod reader {
    use std::fs::File;
    use std::io;
    use std::io::BufRead;
    use std::io::Read;
    use std::path::Path;

    use super::ReadFailureSource;
    use super::ReadMetrics;
    use super::RolloutLineReaderInner;
    use super::path;
    use tokio::io::AsyncBufReadExt;

    struct LimitedRead<R>(io::Take<R>);

    impl<R: Read> Read for LimitedRead<R> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            // Return every byte in the budget before probing for excess on the next read.
            if self.0.limit() == 0 && !buf.is_empty() && self.0.get_mut().read(&mut [0])? != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::FileTooLarge,
                    "decoded rollout exceeds the size limit",
                ));
            }
            self.0.read(buf)
        }
    }

    pub(super) async fn open_once(
        path: &Path,
        metrics: &mut ReadMetrics,
        max_bytes: Option<usize>,
    ) -> io::Result<RolloutLineReaderInner> {
        let path = if max_bytes.is_some() && crate::rollout_id_from_path(path).is_none() {
            path.to_path_buf()
        } else {
            path::existing_rollout_path(path)
                .await
                .unwrap_or_else(|| path.to_path_buf())
        };
        let compressed = path::is_compressed_rollout_path(path.as_path());
        metrics.format = if compressed { "zstd" } else { "plain" };
        if compressed || max_bytes.is_some() {
            let reader = tokio::task::spawn_blocking(move || {
                let input = File::open(path.as_path())?;
                let mut source: Box<dyn Read + Send> = if compressed {
                    Box::new(super::read_diagnostics::DiagnosticDecoder::new(input)?)
                } else {
                    Box::new(input)
                };
                if let Some(max_bytes) = max_bytes {
                    source = Box::new(LimitedRead(source.take(max_bytes as u64)));
                }
                Ok::<_, io::Error>(io::BufReader::new(source).lines())
            })
            .await
            .map_err(io::Error::other)
            .inspect_err(|err| metrics.failed("open", ReadFailureSource::TaskJoin, err))??;
            return Ok(RolloutLineReaderInner::Blocking(Some(reader)));
        }
        let file = tokio::fs::File::open(path).await?;
        Ok(RolloutLineReaderInner::Plain(
            tokio::io::BufReader::new(file).lines(),
        ))
    }
}

#[cfg(test)]
#[path = "compression_tests.rs"]
mod tests;
