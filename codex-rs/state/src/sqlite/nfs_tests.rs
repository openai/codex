#![cfg(test)]
//! Managed migration checks access before copying a database and recovering an interrupted cutover.

#[test]
fn group_changes_require_equal_group_and_other_permissions() {
    use super::group_access_preserved;

    let gid = 1;
    let other = 2;
    assert!(group_access_preserved(/*mode*/ 0o640, gid, gid));
    assert!(group_access_preserved(/*mode*/ 0o644, gid, other));
    assert!(!group_access_preserved(/*mode*/ 0o640, gid, other));
    assert!(!group_access_preserved(/*mode*/ 0o604, gid, other));
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn managed_migration_requires_consent_for_a_restrictive_acl() -> anyhow::Result<()> {
    use super::NfsDbMigration;
    use super::NfsDbMigrationOutcome;
    use super::SqliteConfig;
    use super::prepare_database;
    use codex_utils_absolute_path::test_support::PathExt;
    use std::fs;
    use std::process::Command;

    let home = tempfile::tempdir()?;
    let sqlite = SqliteConfig::new_for_testing(home.path().abs());
    let path = sqlite.logs_db_path();
    let pool = sqlite.open_read_write_pool(&path).await?;
    sqlx::query("CREATE TABLE entries(id INTEGER PRIMARY KEY)")
        .execute(&pool)
        .await?;
    pool.close().await;
    let permissions = Command::new("/bin/chmod")
        .args(["+a", "everyone deny writeattr"])
        .arg(&path)
        .output()?;
    assert!(permissions.status.success(), "{permissions:?}");

    let require_consent = async || {
        let Err(error) = prepare_database(&sqlite, &path).await else {
            panic!("managed migration dropped the source ACL");
        };
        assert!(
            error.to_string().contains("cannot preserve extended ACLs"),
            "{error:#}"
        );
    };
    require_consent().await;

    // The explicit migration command obtains consent before calling this entrypoint.
    let staging = tempfile::tempdir()?;
    let NfsDbMigrationOutcome::Migrated { backup_directory } = NfsDbMigration::lock(home.path())?
        .migrate(&path, staging.path())
        .await?
    else {
        panic!("expected an explicit migration");
    };
    // Recreate a crash between backing up the original and installing its replacement.
    fs::rename(&path, backup_directory.join("delete.sqlite"))?;
    require_consent().await;
    assert!(!path.try_exists()?);
    Ok(())
}
