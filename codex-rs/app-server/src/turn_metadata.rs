//! Caches item facts and their consumed history position in one transaction.
//! Equal positions assume the same rollout prefix, including across restarts.
use anyhow::Result;
use codex_protocol::ThreadId;
use codex_state::SqliteConfig;
use codex_state::SqlitePoolWriteExt;
use codex_state::retry_on_sqlite_busy;
use codex_thread_store::TurnItemBatch;
use sqlx::Sqlite;
use sqlx::SqliteConnection;
use sqlx::SqlitePool;
use sqlx::Transaction;
use tokio::sync::OnceCell;

use crate::turn_metadata_extractors::FORMAT;

mod schema;
mod worker;

const CACHE_FILE: &str = "turn_metadata_1.sqlite";

pub(crate) struct TurnCache {
    sqlite: SqliteConfig,
    writer: OnceCell<CacheWriter>,
}

struct CacheWriter(SqlitePool);

struct Contribution {
    ordinal: i64,
    item_id: Option<String>,
    // JSON array of facts, or JSON null for unsupported input.
    records: String,
}

impl TurnCache {
    fn new(sqlite: SqliteConfig) -> Self {
        Self {
            sqlite,
            writer: OnceCell::new(),
        }
    }

    async fn writer(&self) -> Result<&CacheWriter> {
        self.writer
            .get_or_try_init(|| async {
                let path = self.sqlite.home().join(CACHE_FILE);
                let db = self.sqlite.open_read_write_pool(&path).await?;
                let mut tx = db.begin_immediate().await?;
                if !initialized(&mut tx).await? {
                    let schema = sqlx::AssertSqlSafe(format!(
                        "{} PRAGMA user_version={FORMAT}",
                        schema::SCHEMA
                    ));
                    sqlx::raw_sql(schema).execute(&mut *tx).await?;
                }
                tx.commit().await?;
                Ok(CacheWriter(db))
            })
            .await
    }
}

async fn initialized(db: &mut SqliteConnection) -> Result<bool> {
    let version: i64 = sqlx::query_scalar("PRAGMA user_version")
        .fetch_one(db)
        .await?;
    Ok(version == FORMAT)
}

impl CacheWriter {
    async fn delete(&self, rollout: ThreadId) -> Result<()> {
        retry_on_sqlite_busy(|| async {
            sqlx::query("DELETE FROM turns WHERE rollout=?")
                .bind(rollout.to_string())
                .execute(&self.0)
                .await?;
            Ok(())
        })
        .await
    }

    async fn position(&self, rollout: ThreadId, turn_id: &str) -> Result<Option<i64>> {
        retry_on_sqlite_busy(|| async {
            sqlx::query_scalar("SELECT position FROM turns WHERE rollout=? AND turn_id=?")
                .bind(rollout.to_string())
                .bind(turn_id)
                .fetch_optional(&self.0)
                .await
                .map_err(Into::into)
        })
        .await
    }

    /// Advance exactly the position this batch started from. This keeps
    /// competing workers from mixing results read from different snapshots.
    async fn extract_batch(
        &self,
        rollout: ThreadId,
        turn_id: &str,
        expected: Option<i64>,
        batch: TurnItemBatch,
    ) -> Result<Option<i64>> {
        if expected.is_some_and(|previous| previous >= batch.position) {
            return Ok(None);
        }
        let contributions = worker::extract_item_metadata(batch.items).await?;
        let mut tx = self.0.begin_immediate().await?;
        let turn: Option<i64> = sqlx::query_scalar(
            "INSERT INTO turns(rollout,turn_id,position,final_agent_ordinal)
             SELECT ?1,?2,?3,?4 WHERE ?5 IS
               (SELECT position FROM turns WHERE rollout=?1 AND turn_id=?2)
             ON CONFLICT(rollout,turn_id) DO UPDATE SET
                 position=excluded.position,final_agent_ordinal=excluded.final_agent_ordinal RETURNING id",
        )
        .bind(rollout.to_string())
        .bind(turn_id)
        .bind(batch.position)
        .bind(batch.final_agent_ordinal)
        .bind(expected)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(turn) = turn else { return Ok(None) };
        for contribution in contributions {
            contribution.replace(&mut tx, turn).await?;
        }
        tx.commit().await?;
        Ok(Some(batch.position))
    }
}

impl Contribution {
    async fn replace(self, tx: &mut Transaction<'_, Sqlite>, turn: i64) -> Result<()> {
        sqlx::query("DELETE FROM facts WHERE turn=? AND ordinal=?")
            .bind(turn)
            .bind(self.ordinal)
            .execute(&mut **tx)
            .await?;
        // json_each('null') emits one null payload, blocking this turn until replaced.
        sqlx::query(
            "INSERT INTO facts(turn,ordinal,item_id,fact_index,payload)
             SELECT ?1,?2,?3,COALESCE(key,0),CAST(value AS BLOB)
             FROM json_each(?4)",
        )
        .bind(turn)
        .bind(self.ordinal)
        .bind(self.item_id)
        .bind(self.records)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }
}

#[cfg(test)]
#[path = "turn_metadata/cache_tests.rs"]
mod tests;
