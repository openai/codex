//! Migrates databases after the caller checks the managed policy and detects NFS.
//! Migration errors must not trigger corruption recovery that would discard a WAL backup.

use super::SqliteConfig;
use crate::NfsDbMigration;
use crate::NfsDbMigrationOutcome;
use anyhow::Context;
use std::fs::TryLockError;
use std::path::Path;
use std::time::Duration;
use tokio::time::Instant;

pub(super) async fn prepare_database(
    sqlite: &SqliteConfig,
    path: &Path,
) -> anyhow::Result<NfsDbMigration> {
    // Replacement syncs the source directory, which must not be an empty relative parent.
    let absolute_path = std::path::absolute(path)?;
    let path = absolute_path.as_path();
    let home = path
        .parent()
        .context("database path has no parent directory")?;
    // Concurrent managed startups can briefly hold this lock even after migration is complete.
    let deadline = Instant::now() + super::DEFAULT_BUSY_TIMEOUT;
    let mut migration = loop {
        match NfsDbMigration::lock(home) {
            Ok(migration) => break migration,
            Err(error)
                if matches!(
                    error.downcast_ref::<TryLockError>(),
                    Some(TryLockError::WouldBlock)
                ) && Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_millis(/*millis*/ 100)).await;
            }
            Err(error) => return Err(error),
        }
    };
    // The primary runtime opens state first. Include lazy databases so startup also
    // resumes interrupted migrations whose source path has not been reinstalled yet.
    // A separate logs directory is checked and locked when its own database opens.
    let paths = if path == sqlite.state_db_path() {
        sqlite
            .runtime_db_paths()
            .into_iter()
            .map(|db| db.path)
            .filter(|path| path.parent() == Some(home))
            .collect()
    } else {
        vec![path.to_path_buf()]
    };
    let check_access = |_path: &Path, _original: Option<&std::fs::Metadata>| {
        #[cfg(target_os = "macos")]
        {
            use std::os::unix::fs::MetadataExt;
            super::private::check_acl(_path, super::private::AclPolicy::NoEntries)?;
            if let Some(source) = _original {
                // Copying mode bits onto a new inode can grant access to a different group.
                let replacement = std::fs::metadata(_path)?;
                anyhow::ensure!(
                    group_access_preserved(source.mode(), source.gid(), replacement.gid()),
                    "automatic migration cannot preserve the database group permissions"
                );
            }
        }
        Ok(())
    };
    for path in paths {
        let outcome = migration
            .migrate_with_access_check(&path, &std::env::temp_dir(), check_access)
            .await
            .map_err(|error| {
                // Do not expose a SQLite corruption error to automatic backup-and-rebuild recovery:
                // an interrupted cutover must be resumed by the migration implementation itself.
                let action = if sqlite.local_logs_dir.is_some() && path == sqlite.logs_db_path() {
                    "migrate the configured log directory separately. codex migrate-nfs-db skips log_dir overrides"
                } else {
                    "rerun codex migrate-nfs-db"
                };
                anyhow::anyhow!(
                    "required NFS database migration failed for {}: {error:#}. Stop Codex instances on all hosts and {action}",
                    path.display()
                )
            })?;
        if let NfsDbMigrationOutcome::Migrated { backup_directory } = outcome {
            tracing::info!(database = %path.display(), backup = %backup_directory.display(), "Migrated NFS database to DELETE journaling");
        }
    }
    Ok(migration)
}

// When group and other have identical permissions, group membership does not affect access.
#[cfg(any(test, target_os = "macos"))]
fn group_access_preserved(mode: u32, source_gid: u32, replacement_gid: u32) -> bool {
    source_gid == replacement_gid || (mode >> 3) & 0o7 == mode & 0o7
}

#[cfg(test)]
#[path = "nfs_tests.rs"]
mod tests;
