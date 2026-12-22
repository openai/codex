//! The image database follows the rollouts in Codex home, even when SQLite home is elsewhere.
//! Open it lazily. Rollouts only retain references, so corruption must never trigger a rebuild.

use super::SqliteConfig;
use super::private::Access;
use super::private::PrivateDbPath;
use crate::migrations::runtime_rollout_images_migrator;
use crate::telemetry::DbKind;
use codex_protocol::SessionId;
use codex_protocol::ThreadId;
use codex_utils_absolute_path::AbsolutePathBuf;
use sqlx::Sqlite;
use sqlx::SqlitePool;
use sqlx::Transaction;
use sqlx::types::Json;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::path::PathBuf;

const IMAGE_DIRECTORY: &str = "rollout-images";
/// Filename of the image database in a Codex home or a feedback attachment.
pub const FILENAME: &str = "images_1.sqlite";

/// Returns the path to the rollout image database in this Codex home.
pub fn image_db_path(codex_home: &Path) -> PathBuf {
    codex_home.join(IMAGE_DIRECTORY).join(FILENAME)
}

/// Identifies the session and persisted thread that own a rollout's images.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RolloutImageOwner {
    /// Session whose rollout references the images.
    pub session_id: SessionId,
    /// Persisted thread responsible for the lifetime of this ownership row.
    pub thread_id: ThreadId,
}

impl RolloutImageOwner {
    /// Creates an image owner from its persisted session and thread identifiers.
    pub const fn new(session_id: SessionId, thread_id: ThreadId) -> Self {
        Self {
            session_id,
            thread_id,
        }
    }
}

/// A shared image store. Reads require an ownership row for the source rollout.
pub struct RolloutImageDb {
    pool: SqlitePool,
    _path: PrivateDbPath,
}

/// Standalone tools can read an image store without loading app-server configuration.
pub fn standalone_config(home: &Path) -> io::Result<SqliteConfig> {
    Ok(SqliteConfig::from_sqlite_home_with_nfs_enforcement(
        AbsolutePathBuf::from_absolute_path(std::path::absolute(home)?)?,
        /*enforce_delete_on_nfs*/ true,
    ))
}

impl RolloutImageDb {
    /// Creates or migrates the private image database before writing rollout references.
    pub async fn create(home: &Path, sqlite: &SqliteConfig) -> io::Result<Self> {
        Self::open(home, sqlite, Access::Create).await
    }

    /// Opens an existing database without creating storage for image-free history.
    pub async fn open_read_only(home: &Path) -> io::Result<Self> {
        let sqlite = standalone_config(home)?;
        let reader = Self::open(home, &sqlite, Access::Read).await;
        // The first reader after a crash may need SQLite to recover a hot journal.
        if let Err(err) = &reader
            && err.kind() == io::ErrorKind::Other
            && image_db_path(home)
                .with_file_name(format!("{FILENAME}-journal"))
                .try_exists()?
        {
            let writer = Self::open(home, &sqlite, Access::Write).await?;
            writer.pool.close().await;
            return Self::open(home, &sqlite, Access::Read).await;
        }
        reader
    }

    async fn open(home: &Path, sqlite: &SqliteConfig, access: Access) -> io::Result<Self> {
        let create = matches!(access, Access::Create | Access::Export);
        let path = PrivateDbPath::open(image_db_path(home), create)?;
        let pool = path
            .open_pool(sqlite, access)
            .await
            .map_err(io::Error::other)?;
        // Another process can create the file before its first schema transaction commits.
        if !create
            && sqlx::query_scalar::<_, i64>("PRAGMA schema_version")
                .fetch_one(&pool)
                .await
                .map_err(io::Error::other)?
                == 0
        {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "image database is empty",
            ));
        }
        if access != Access::Read {
            super::migrate(
                &pool,
                &runtime_rollout_images_migrator(),
                DbKind::RolloutImages,
            )
            .await
            .map_err(io::Error::other)?;
        }
        Ok(Self { pool, _path: path })
    }

    /// Waits for the SQLite connections to close before releasing the private path guard.
    pub async fn close(self) {
        self.pool.close().await;
    }

    /// Starts a transaction for a batch of images from the same rollout.
    pub async fn start_write(&self, owner: RolloutImageOwner) -> io::Result<ImageWrite> {
        let transaction = begin_write_transaction(&self.pool).await?;
        Ok(ImageWrite { transaction, owner })
    }

    /// Check ownership and size inside SQLite before allocating the payload in Rust.
    pub async fn load(
        &self,
        owner: RolloutImageOwner,
        digest: &str,
        limit: u64,
    ) -> io::Result<Vec<u8>> {
        let bytes: Option<Option<Vec<u8>>> = sqlx::query_scalar(
            "SELECT CASE WHEN length(bytes) <= ? THEN bytes END
             FROM image_owners JOIN images USING (digest)
             WHERE thread_id = ? AND session_id = ? AND digest = ?",
        )
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .bind(owner.thread_id.to_string())
        .bind(owner.session_id.to_string())
        .bind(digest)
        .fetch_optional(&self.pool)
        .await
        .map_err(io::Error::other)?;
        let bytes = bytes
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "rollout does not own this image")
            })?
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "stored image exceeds the materialization limit",
                )
            })?;
        let (bytes, hash) = tokio::task::spawn_blocking(move || {
            let hash = blake3::hash(&bytes);
            (bytes, hash)
        })
        .await
        .map_err(io::Error::other)?;
        if hash.to_hex().as_str() != digest {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "image digest mismatch",
            ));
        }
        Ok(bytes)
    }
}

/// Syncs each commit to disk so a saved rollout can still load its images after a crash.
async fn begin_write_transaction(pool: &SqlitePool) -> io::Result<Transaction<'static, Sqlite>> {
    pool.begin_with("PRAGMA synchronous = EXTRA; BEGIN IMMEDIATE")
        .await
        .map_err(io::Error::other)
}

/// Atomically records payloads and their ownership for one rollout.
pub struct ImageWrite {
    transaction: Transaction<'static, Sqlite>,
    owner: RolloutImageOwner,
}

impl ImageWrite {
    /// Records bytes under their BLAKE3 digest and grants access to this rollout.
    pub async fn store(&mut self, digest: &str, bytes: Vec<u8>) -> io::Result<()> {
        sqlx::query(
            "INSERT INTO images (digest, bytes) VALUES (?, ?)
                     ON CONFLICT(digest) DO UPDATE SET bytes = excluded.bytes
                     WHERE images.bytes <> excluded.bytes",
        )
        .bind(digest)
        .bind(bytes)
        .execute(&mut *self.transaction)
        .await
        .map_err(io::Error::other)?;
        sqlx::query(
            "INSERT INTO image_owners (thread_id, session_id, digest) VALUES (?, ?, ?)
                     ON CONFLICT DO NOTHING",
        )
        .bind(self.owner.thread_id.to_string())
        .bind(self.owner.session_id.to_string())
        .bind(digest)
        .execute(&mut *self.transaction)
        .await
        .map_err(io::Error::other)?;
        Ok(())
    }

    /// Persists the bytes and ownership before the rollout can refer to them.
    pub async fn commit(self) -> io::Result<()> {
        self.transaction.commit().await.map_err(io::Error::other)
    }
}

/// Images selected for a feedback report. Each owner must be able to read its own references.
#[derive(Default)]
pub struct FeedbackImages {
    bytes: HashMap<String, Vec<u8>>,
    owners: HashMap<RolloutImageOwner, BTreeSet<String>>,
}

impl FeedbackImages {
    /// Adds an image after checking this rollout's ownership, even when another owner shares it.
    pub async fn include(
        &mut self,
        source: &RolloutImageDb,
        owner: RolloutImageOwner,
        digest: &str,
        remaining: &mut usize,
    ) -> io::Result<()> {
        let limit = self.bytes.get(digest).map_or(*remaining, Vec::len);
        let bytes = source.load(owner, digest, limit as u64).await?;
        self.bytes.entry(digest.to_owned()).or_insert_with(|| {
            *remaining -= bytes.len();
            bytes
        });
        self.owners
            .entry(owner)
            .or_default()
            .insert(digest.to_owned());
        Ok(())
    }

    /// Builds a fresh image database containing only the selected bytes and ownership rows.
    pub async fn into_database(self, max_bytes: usize) -> io::Result<Option<Vec<u8>>> {
        if self.bytes.is_empty() {
            return Ok(None);
        }
        let home = tempfile::tempdir()?;
        let db = RolloutImageDb::open(
            home.path(),
            &standalone_config(home.path())?,
            Access::Export,
        )
        .await?;
        for (owner, digests) in self.owners {
            let mut write = db.start_write(owner).await?;
            for digest in digests {
                write.store(&digest, self.bytes[&digest].clone()).await?;
            }
            write.commit().await?;
        }
        db.pool.close().await;
        drop(db);
        let path = image_db_path(home.path());
        if tokio::fs::metadata(&path).await?.len() > max_bytes as u64 {
            return Err(io::Error::other(
                "image database exceeds the feedback size limit",
            ));
        }
        tokio::fs::read(path).await.map(Some)
    }
}

/// Reports remaining ownership even if a previous delete already removed the rollout.
pub async fn has_thread_images(home: &Path, threads: &[ThreadId]) -> io::Result<bool> {
    let db = match RolloutImageDb::open_read_only(home).await {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        result => result?,
    };
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM image_owners WHERE thread_id IN (SELECT value FROM json_each(?)))")
        .bind(Json(threads))
        .fetch_one(&db.pool)
        .await
        .map_err(io::Error::other)
}

impl RolloutImageDb {
    /// Check the database once for the entire deletion. Image-free threads need no writer.
    pub async fn open_for_deletion(
        home: &Path,
        sqlite: &SqliteConfig,
        threads: &[ThreadId],
    ) -> io::Result<Option<Self>> {
        if !has_thread_images(home, threads).await? {
            return Ok(None);
        }
        let db = Self::open(home, sqlite, Access::Write).await?;
        // BEGIN IMMEDIATE can succeed on a read-only database. Exercise one journal
        // write without deleting any blobs or holding the lock during thread teardown.
        let mut transaction = begin_write_transaction(&db.pool).await?;
        sqlx::query(
            "UPDATE image_owners SET session_id = session_id
             WHERE (thread_id, session_id, digest) = (
                 SELECT thread_id, session_id, digest FROM image_owners
                 WHERE thread_id IN (SELECT value FROM json_each(?)) LIMIT 1
             )",
        )
        .bind(Json(threads))
        .execute(&mut *transaction)
        .await
        .map_err(io::Error::other)?;
        transaction.rollback().await.map_err(io::Error::other)?;
        Ok(Some(db))
    }

    /// Release ownership atomically for the subtree. The trigger removes last-owner blobs.
    pub async fn delete_thread_images(&self, threads: &[ThreadId]) -> io::Result<bool> {
        let mut transaction = begin_write_transaction(&self.pool).await?;
        let result = sqlx::query(
            "DELETE FROM image_owners WHERE thread_id IN (SELECT value FROM json_each(?))",
        )
        .bind(Json(threads))
        .execute(&mut *transaction)
        .await
        .map_err(io::Error::other)?;
        transaction.commit().await.map_err(io::Error::other)?;
        Ok(result.rows_affected() != 0)
    }
}

#[cfg(test)]
#[path = "rollout_images_tests.rs"]
mod tests;
