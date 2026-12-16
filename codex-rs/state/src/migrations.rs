use std::collections::HashMap;

use crate::telemetry::DbKind;
use sqlx::AssertSqlSafe;
use sqlx::SqlSafeStr;
use sqlx::migrate::Migrate;
use sqlx::migrate::MigrateError;
use sqlx::migrate::Migration;
use sqlx::migrate::Migrator;
use sqlx_sqlite::SqliteConnection;

pub(crate) static STATE_MIGRATOR: Migrator = sqlx_macros::migrate!("./migrations");
pub(crate) static LOGS_MIGRATOR: Migrator = sqlx_macros::migrate!("./logs_migrations");
pub(crate) static GOALS_MIGRATOR: Migrator = sqlx_macros::migrate!("./goals_migrations");
pub(crate) static MEMORIES_MIGRATOR: Migrator = sqlx_macros::migrate!("./memory_migrations");
pub(crate) static QUEUE_MIGRATOR: Migrator = sqlx_macros::migrate!("./queue_migrations");
pub(crate) static THREAD_HISTORY_MIGRATOR: Migrator =
    sqlx_macros::migrate!("./thread_history_migrations");

/// Allow an older Codex binary to open a database that has already been
/// migrated by a newer binary running in parallel.
///
/// We intentionally ignore applied migration versions that are newer than the
/// embedded migration set. Known migration versions are still validated by
/// checksum, so this only relaxes the "database is ahead of me" case.
fn runtime_migrator(base: &Migrator) -> Migrator {
    Migrator {
        migrations: base.migrations.clone(),
        ignore_missing: true,
        locking: base.locking,
        no_tx: base.no_tx,
        table_name: base.table_name.clone(),
        create_schemas: base.create_schemas.clone(),
    }
}

pub(crate) fn runtime_state_migrator() -> Migrator {
    runtime_migrator(&STATE_MIGRATOR)
}

pub(crate) fn runtime_logs_migrator() -> Migrator {
    runtime_migrator(&LOGS_MIGRATOR)
}

pub(crate) fn runtime_goals_migrator() -> Migrator {
    runtime_migrator(&GOALS_MIGRATOR)
}

pub(crate) fn runtime_memories_migrator() -> Migrator {
    runtime_migrator(&MEMORIES_MIGRATOR)
}

pub(crate) fn runtime_queue_migrator() -> Migrator {
    runtime_migrator(&QUEUE_MIGRATOR)
}

pub(crate) fn runtime_rollout_images_migrator() -> Migrator {
    runtime_migrator(&sqlx_macros::migrate!("./rollout_images_migrations"))
}

// The paginated history projector will call this when it takes ownership of opening the database.
#[allow(dead_code)]
pub(crate) fn runtime_thread_history_migrator() -> Migrator {
    runtime_migrator(&THREAD_HISTORY_MIGRATOR)
}

/// Run inside the caller's migration transaction. Only mismatched histories
/// need a second pass, with checksums selected for this database snapshot.
pub(crate) async fn run_migrations(
    conn: &mut SqliteConnection,
    migrator: &Migrator,
    kind: DbKind,
) -> Result<(), MigrateError> {
    match migrator
        .run_direct(/*target*/ None, conn, /*skip*/ false)
        .await
    {
        Err(MigrateError::VersionMismatch(_)) => {}
        result => return result,
    }

    let mut applied: HashMap<_, _> = conn
        .list_applied_migrations(&migrator.table_name)
        .await?
        .into_iter()
        .map(|row| (row.version, row.checksum))
        .collect();

    // Some state databases recorded the recency migration as 38 before it
    // moved to 39. Keep its original checksum and let SQLx apply the real 38.
    if matches!(kind, DbKind::State)
        && !applied.contains_key(&39)
        && let Some(recency) = migrator.iter().find(|m| m.version == 39)
        && let Some(checksum) = applied.get(&38)
        && matches_checksum(recency, checksum)
    {
        sqlx::query("UPDATE _sqlx_migrations SET version = 39, description = ? WHERE version = 38")
            .bind(recency.description.as_ref())
            .execute(&mut *conn)
            .await?;
        applied.insert(39, checksum.clone());
        applied.remove(&38);
    }

    let mut compatible = Migrator {
        ignore_missing: migrator.ignore_missing,
        ..runtime_migrator(migrator)
    };
    for migration in compatible.migrations.to_mut() {
        if let Some(checksum) = applied.remove(&migration.version) {
            if !matches_checksum(migration, &checksum) {
                return Err(MigrateError::VersionMismatch(migration.version));
            }
            migration.checksum = checksum;
        }
    }
    compatible
        .run_direct(/*target*/ None, conn, /*skip*/ false)
        .await
}

/// SQLx hashes the raw SQL. Windows and Linux builds have embedded the
/// same migrations with CRLF and LF respectively.
fn matches_checksum(migration: &Migration, checksum: &[u8]) -> bool {
    migration.checksum.as_ref() == checksum
        || with_opposite_line_endings(migration).checksum.as_ref() == checksum
}

fn with_opposite_line_endings(migration: &Migration) -> Migration {
    let sql = migration.sql.as_str();
    let alternate = if sql.contains("\r\n") {
        sql.replace("\r\n", "\n")
    } else {
        sql.replace('\n', "\r\n")
    };
    Migration::new(
        migration.version,
        migration.description.clone(),
        migration.migration_type,
        AssertSqlSafe(alternate).into_sql_str(),
        migration.no_tx,
    )
}

#[cfg(test)]
#[path = "migrations_tests.rs"]
mod tests;
