#![cfg(test)]
//! Tests the shared image database and its filesystem permission checks.

use super::*;
use pretty_assertions::assert_eq;
use tempfile::TempDir;

#[cfg(windows)]
#[tokio::test]
async fn image_pool_keeps_the_guarded_path_after_junction_removal() -> anyhow::Result<()> {
    let root = TempDir::new()?;
    let home = root.path().join("home");
    std::fs::create_dir(&home)?;
    let sqlite = standalone_config(&home)?;
    let db = RolloutImageDb::create(&home, &sqlite).await?;
    db.pool.close().await;
    drop(db);

    let alias = root.path().join("alias");
    // Junctions do not require the Windows symlink privilege.
    let output = std::process::Command::new("cmd")
        .current_dir(root.path())
        .args(["/D", "/C", "mklink", "/J", "alias", "home"])
        .output()?;
    assert!(output.status.success(), "mklink /J failed: {output:?}");
    let existing = PrivateDbPath::open(image_db_path(&alias), /*create*/ false)?;
    let writable = PrivateDbPath::open(image_db_path(&alias), /*create*/ true)?;
    std::fs::remove_dir(&alias)?;
    for guarded in [existing, writable] {
        let pool = guarded.open_pool(&sqlite, Access::Read).await?;
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM images")
                .fetch_one(&pool)
                .await?,
            0
        );
        pool.close().await;
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn database_opens_reject_exposed_bytes_and_linked_journals() -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::fs::symlink;
    let home = TempDir::new()?;
    let home = home.path();
    let sqlite = standalone_config(home)?;
    RolloutImageDb::create(home, &sqlite)
        .await?
        .pool
        .close()
        .await;
    let path = image_db_path(home);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))?;
    assert!(RolloutImageDb::open_read_only(home).await.is_err());
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    let sentinel = home.join("sentinel");
    std::fs::write(&sentinel, b"private")?;
    symlink(
        &sentinel,
        path.with_file_name(format!("{FILENAME}-journal")),
    )?;
    assert!(RolloutImageDb::create(home, &sqlite).await.is_err());
    assert_eq!(std::fs::read(sentinel)?, b"private");
    Ok(())
}

#[tokio::test]
async fn image_database_follows_the_rollout_home() -> anyhow::Result<()> {
    let home = TempDir::new()?;
    let sqlite_home = TempDir::new()?;
    let sqlite = standalone_config(sqlite_home.path())?;
    let thread = ThreadId::new();
    assert!(
        RolloutImageDb::open_for_deletion(home.path(), &sqlite, &[thread])
            .await?
            .is_none()
    );
    assert!(!image_db_path(home.path()).exists());

    let db = RolloutImageDb::create(home.path(), &sqlite).await?;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("PRAGMA auto_vacuum")
            .fetch_one(&db.pool)
            .await?,
        1
    );
    assert!(!image_db_path(sqlite_home.path()).exists());
    Ok(())
}

#[tokio::test]
async fn nfs_store_uses_delete_even_without_managed_migration() -> anyhow::Result<()> {
    let home = TempDir::new()?;
    let sqlite = standalone_config(&home.path().join(IMAGE_DIRECTORY))?
        .enable_delete_mode_on_nfs(/*enabled*/ false);
    sqlite.is_nfs.set(/*value*/ true)?;
    let db = RolloutImageDb::create(home.path(), &sqlite).await?;
    let transaction = begin_write_transaction(&db.pool).await?;
    // An up-to-date schema can be opened while another thread holds a writer reservation.
    for access in [Access::Read, Access::Create] {
        let reopened = RolloutImageDb::open(home.path(), &sqlite, access).await?;
        let journal: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(&reopened.pool)
            .await?;
        assert_eq!(journal, "delete");
    }
    transaction.rollback().await?;
    Ok(())
}

#[tokio::test]
async fn nfs_store_rejects_existing_wal_without_retaining_a_backup() -> anyhow::Result<()> {
    let home = TempDir::new()?;
    let directory = home.path().join(IMAGE_DIRECTORY);
    let local = standalone_config(&directory)?;
    local.is_nfs.set(/*value*/ false)?;
    let db = RolloutImageDb::create(home.path(), &local).await?;
    db.pool.close().await;
    drop(db);

    for enforced in [false, true] {
        let nfs = standalone_config(&directory)?.enable_delete_mode_on_nfs(enforced);
        nfs.is_nfs.set(/*value*/ true)?;
        for access in [Access::Read, Access::Write, Access::Create] {
            let error = RolloutImageDb::open(home.path(), &nfs, access)
                .await
                .err()
                .expect("WAL must not be used on NFS");
            assert!(error.to_string().contains("requires DELETE"));
        }
    }
    assert!(crate::NfsDbMigration::needs_migration(&image_db_path(home.path())).await?);
    assert!(
        !directory
            .join(format!("{FILENAME}_wal_migration_backup"))
            .exists()
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn cold_reader_recovers_a_hot_delete_journal() -> anyhow::Result<()> {
    let home = TempDir::new()?;
    let directory = home.path().join(IMAGE_DIRECTORY);
    let sqlite = standalone_config(&directory)?;
    sqlite.is_nfs.set(/*value*/ true)?;
    let db = RolloutImageDb::create(home.path(), &sqlite).await?;
    let thread = ThreadId::new();
    let owner = RolloutImageOwner::new(thread.into(), thread);
    let digest = blake3::hash(b"image").to_hex();
    let mut write = db.start_write(owner).await?;
    write.store(&digest, b"image".to_vec()).await?;
    write.commit().await?;

    // Force a spill so SQLite syncs a hot journal. Restore it after closing the
    // writer to simulate a crash during rollback without killing a process.
    let mut transaction = begin_write_transaction(&db.pool).await?;
    sqlx::raw_sql(
        "PRAGMA cache_size = 2; DELETE FROM image_owners;
         INSERT INTO images VALUES ('spill', zeroblob(1048576))",
    )
    .execute(&mut *transaction)
    .await?;
    let journal = directory.join(format!("{FILENAME}-journal"));
    let saved = directory.join("saved-journal");
    std::fs::copy(&journal, &saved)?;
    transaction.rollback().await?;
    db.pool.close().await;
    std::fs::rename(saved, &journal)?;

    let reader = RolloutImageDb::open_read_only(home.path()).await?;
    assert_eq!(reader.load(owner, &digest, /*limit*/ 5).await?, b"image");
    assert!(!journal.try_exists()?);
    Ok(())
}

#[tokio::test]
async fn unrelated_threads_share_one_blob_until_its_last_owner_is_deleted() -> anyhow::Result<()> {
    let home = TempDir::new()?;
    let home = home.path();
    let sqlite = &standalone_config(home)?;
    let first = ThreadId::new();
    let second = ThreadId::new();
    let first = RolloutImageOwner::new(first.into(), first);
    let second = RolloutImageOwner::new(second.into(), second);
    let digest = blake3::hash(b"shared").to_hex().to_string();
    let save = |owner| {
        let digest = &digest;
        async move {
            let db = RolloutImageDb::create(home, sqlite).await?;
            let mut write = db.start_write(owner).await?;
            write.store(digest, b"shared".to_vec()).await?;
            write.commit().await
        }
    };
    tokio::try_join!(save(first), save(second))?;
    save(first).await?;
    let db = RolloutImageDb::open_read_only(home).await?;
    assert_eq!(
        sqlx::query_as::<_, (i64, i64)>(
            "SELECT (SELECT count(*) FROM images), (SELECT count(*) FROM image_owners)"
        )
        .fetch_one(&db.pool)
        .await?,
        (1, 2)
    );
    assert_eq!(
        db.load(first, &digest, /*limit*/ 5)
            .await
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
    let writer = RolloutImageDb::create(home, sqlite).await?;
    sqlx::query("UPDATE images SET bytes = X'00'")
        .execute(&writer.pool)
        .await?;
    assert_eq!(
        db.load(first, &digest, /*limit*/ 6)
            .await
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
    save(first).await?;
    assert!(writer.delete_thread_images(&[first.thread_id]).await?);
    assert_eq!(
        db.load(first, &digest, /*limit*/ 6)
            .await
            .unwrap_err()
            .kind(),
        io::ErrorKind::NotFound
    );
    assert_eq!(db.load(second, &digest, /*limit*/ 6).await?, b"shared");
    assert!(writer.delete_thread_images(&[second.thread_id]).await?);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM images")
            .fetch_one(&db.pool)
            .await?,
        0
    );
    Ok(())
}

#[tokio::test]
async fn feedback_database_replays_on_nfs_without_migration() -> anyhow::Result<()> {
    let home = TempDir::new()?;
    let owner = RolloutImageOwner::new(SessionId::new(), ThreadId::new());
    let bytes = b"shared";
    let digest = blake3::hash(bytes).to_hex().to_string();
    let images = FeedbackImages {
        bytes: HashMap::from([(digest.clone(), bytes.to_vec())]),
        owners: HashMap::from([(owner, BTreeSet::from([digest.clone()]))]),
    };
    let attachment = images
        .into_database(usize::MAX)
        .await?
        .expect("image attachment");
    let path = image_db_path(home.path());
    let _private = PrivateDbPath::open(path.clone(), /*create*/ true)?;
    std::fs::write(path, attachment)?;
    let sqlite = standalone_config(&home.path().join(IMAGE_DIRECTORY))?;
    sqlite.is_nfs.set(/*value*/ true)?;
    let db = RolloutImageDb::open(home.path(), &sqlite, Access::Read).await?;
    assert_eq!(db.load(owner, &digest, bytes.len() as u64).await?, bytes);
    Ok(())
}
