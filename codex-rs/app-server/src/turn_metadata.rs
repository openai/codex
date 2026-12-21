//! Stage facts privately until the completion transaction publishes their history position.
//! Equal positions assume the same rollout prefix, including across restarts.
use anyhow::Result;
use codex_app_server_protocol::TURN_METADATA_FORMAT;
use codex_app_server_protocol::ThreadItemPayload;
use codex_protocol::ThreadId;
use codex_state::SqliteConfig;
use codex_state::SqlitePoolWriteExt;
use codex_state::retry_on_sqlite_busy;
use sqlx::SqliteConnection;
use sqlx::SqlitePool;
use tokio::sync::OnceCell;

mod reader;
mod schema;
mod worker;

const CACHE_FILE: &str = "turn_metadata_1.sqlite";

pub(crate) struct TurnCache {
    sqlite: SqliteConfig,
    writer: OnceCell<SqlitePool>,
    reader: OnceCell<SqlitePool>,
}

struct TurnItem {
    ordinal: i64,
    payload: ThreadItemPayload,
    in_summary: bool,
}

struct Contribution {
    ordinal: i64,
    item_id: String,
    // JSON array of facts, or JSON null for unsupported input.
    records: String,
}

impl TurnCache {
    fn new(sqlite: SqliteConfig) -> Self {
        Self {
            sqlite,
            writer: OnceCell::new(),
            reader: OnceCell::new(),
        }
    }

    async fn writer(&self) -> Result<&SqlitePool> {
        self.writer
            .get_or_try_init(|| async {
                let path = self.sqlite.home().join(CACHE_FILE);
                let db = self.sqlite.open_read_write_pool(&path).await?;
                let mut tx = db.begin_immediate().await?;
                if !initialized(&mut tx).await? {
                    let schema = sqlx::AssertSqlSafe(format!(
                        "{} PRAGMA user_version={TURN_METADATA_FORMAT}",
                        schema::SCHEMA
                    ));
                    sqlx::raw_sql(schema).execute(&mut *tx).await?;
                }
                tx.commit().await?;
                Ok(db)
            })
            .await
    }
}

async fn initialized(db: &mut SqliteConnection) -> Result<bool> {
    let version: i64 = sqlx::query_scalar("PRAGMA user_version")
        .fetch_one(db)
        .await?;
    Ok(version == TURN_METADATA_FORMAT)
}

impl TurnCache {
    async fn delete(&self, rollout: ThreadId) -> Result<()> {
        let db = self.writer().await?;
        retry_on_sqlite_busy(|| async {
            sqlx::query("DELETE FROM turns WHERE rollout=?")
                .bind(rollout.to_string())
                .execute(db)
                .await?;
            Ok(())
        })
        .await
    }

    async fn save(
        &self,
        rollout: ThreadId,
        turn: &worker::ActiveTurn,
        items: Vec<TurnItem>,
        completion: Option<(i64, Option<i64>)>,
    ) -> Result<()> {
        let first_batch = turn.count == (items.len() + turn.patches.len()) as i64;
        let mut contributions = worker::extract_item_metadata(items, &turn.id).await?;
        // History ordinals are nonnegative. A private row never matches a read.
        let (position, answer) = completion.unwrap_or((-1, None));
        if completion.is_some() && !turn.patches.is_empty() {
            anyhow::ensure!(turn.counts_ready, "missing final file counts");
            for patch in &turn.patches {
                let records = serde_json::to_string(&[&patch.record])?;
                // SQLite stores the record without the two array brackets.
                anyhow::ensure!(
                    records.len() - 2 < patch.budget,
                    "patch metadata exceeds source"
                );
                contributions.push(Contribution {
                    ordinal: patch.ordinal,
                    item_id: patch.item_id.clone(),
                    records,
                });
            }
        }
        let mut tx = self.writer().await?.begin_immediate().await?;
        let rollout = rollout.to_string();
        let write = if first_batch {
            // The first batch supersedes any abandoned private turn in this rollout.
            sqlx::query("DELETE FROM turns WHERE rollout=? AND turn_id<>? AND position<0")
                .bind(&rollout)
                .bind(&turn.id)
                .execute(&mut *tx)
                .await?;
            sqlx::query_scalar(
                "INSERT INTO turns(rollout,turn_id,position,final_agent_ordinal)
                 VALUES (?,?,?,?) RETURNING id",
            )
        } else {
            // If another worker discarded our prefix, never publish the remaining items alone.
            sqlx::query_scalar(
                "UPDATE turns SET position=?3, final_agent_ordinal=?4
                 WHERE rollout=?1 AND turn_id=?2 AND position<0 RETURNING id",
            )
        };
        let turn: i64 = write
            .bind(rollout)
            .bind(&turn.id)
            .bind(position)
            .bind(answer)
            .fetch_one(&mut *tx)
            .await?;
        for item in contributions {
            if item.records == "[]" {
                continue;
            }
            // json_each('null') emits one null payload, marking unsupported input.
            sqlx::query(
                "INSERT INTO facts(turn,ordinal,item_id,fact_index,payload)
                 SELECT ?1,?2,?3,COALESCE(key,0),CAST(value AS BLOB) FROM json_each(?4)",
            )
            .bind(turn)
            .bind(item.ordinal)
            .bind(item.item_id)
            .bind(item.records)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }
}
