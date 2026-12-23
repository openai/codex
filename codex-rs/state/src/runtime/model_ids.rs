//! Session-scoped aliases. SQLite commits each assignment before the model can see it.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;

use anyhow::Result;
use codex_protocol::SessionId;
use codex_utils_model_facing_id::ModelEnvironmentId;
use codex_utils_model_facing_id::ModelFacingId;
use codex_utils_model_facing_id::ModelFacingIdGenerator;
use codex_utils_model_facing_id::ModelFacingIdGeneratorState;
use codex_utils_model_facing_id::ModelIdKey;
use codex_utils_model_facing_id::ModelIdKind;
use codex_utils_model_facing_id::ModelIdMap;
use codex_utils_model_facing_id::RegisteredEnvironmentId;
use sqlx::SqliteConnection;
use sqlx::types::Json;

use super::StateRuntime;
use crate::SqlitePoolWriteExt;

pub type ModelIdStoreFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;

/// Only the session owner can open a new namespace for pinned names.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum NamespacePolicy {
    CreateIfMissing,
    RequireExisting,
}

/// Stable aliases shared by a session's root and workers. A fork reads the source maps once
/// and installs them in its new session before it can issue an alias of its own.
pub trait SessionModelIdStore: Send + Sync {
    fn lookup(
        &self,
        session: SessionId,
        key: ModelIdKey,
    ) -> ModelIdStoreFuture<'_, Option<ModelFacingId>>;
    fn get_or_assign(
        &self,
        session: SessionId,
        key: ModelIdKey,
        policy: NamespacePolicy,
    ) -> ModelIdStoreFuture<'_, ModelFacingId>;
    fn snapshot(&self, session: SessionId) -> ModelIdStoreFuture<'_, Vec<ModelIdMap>>;
    fn initialize(&self, session: SessionId, maps: Vec<ModelIdMap>) -> ModelIdStoreFuture<'_, ()>;
}

/// Stable model-facing names for external objects referenced by a session and its workers.
pub struct SessionModelIdMapping {
    session_id: SessionId,
    store: Result<Arc<dyn SessionModelIdStore>>,
    environments: Option<EnvironmentCache>,
}

#[derive(Default)]
struct EnvironmentCache(Mutex<HashMap<String, ModelFacingId>>);

impl EnvironmentCache {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, ModelFacingId>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

// Reserve ordinal zero even when the session starts with no environments. Registered
// IDs serialize as JSON strings, so JSON null can never identify an executor.
const ENVIRONMENT_MARKER: &str = "null";

impl SessionModelIdMapping {
    /// Defer store errors until a caller actually needs a mapped ID.
    pub fn new(session_id: SessionId, store: Result<Arc<dyn SessionModelIdStore>>) -> Self {
        Self {
            session_id,
            store,
            environments: None,
        }
    }

    pub fn session_id(&self) -> SessionId {
        self.session_id
    }

    fn store(&self) -> Result<&dyn SessionModelIdStore> {
        self.store
            .as_deref()
            .map_err(|err| anyhow::anyhow!("session model ID store: {err:#}"))
    }

    pub fn short_environment_ids(&self) -> bool {
        self.environments.is_some()
    }

    /// Reserve the namespace before any worker can publish a name.
    pub async fn start_short_environment_ids(self) -> Result<Self> {
        let mut map = ModelIdMap::new(rand::random(), ModelEnvironmentId::PREFIX);
        map.keys.push(ENVIRONMENT_MARKER.to_owned());
        self.store()?.initialize(self.session_id, vec![map]).await?;
        Ok(self.with_short_environment_ids())
    }

    /// Older clients can rewrite metadata without the naming mode. A legacy
    /// session needs no store, but a failed read cannot establish a missing marker.
    pub async fn has_stored_environment_ids(&self) -> Result<bool> {
        let Ok(store) = &self.store else {
            return Ok(false);
        };
        let marker = ModelIdKey {
            kind: ModelEnvironmentId::PREFIX,
            key: ENVIRONMENT_MARKER.to_owned(),
        };
        Ok(store.lookup(self.session_id, marker).await?.is_some())
    }

    /// Pin the naming mode from session metadata without creating a missing namespace.
    pub fn with_short_environment_ids(mut self) -> Self {
        self.environments = Some(EnvironmentCache::default());
        self
    }

    /// Another process may have assigned names since a loaded sibling last used this cache.
    pub async fn refresh_environment_ids(&self) -> Result<()> {
        self.snapshot().await?;
        Ok(())
    }

    async fn snapshot(&self) -> Result<Vec<ModelIdMap>> {
        // Only names known before the read must already be in this snapshot. A worker
        // can commit a new name while the read is in flight.
        let confirmed = self.environments.as_ref().map(|ids| ids.lock().clone());
        let maps = self.store()?.snapshot(self.session_id).await?;
        if let (Some(cache), Some(confirmed)) = (&self.environments, confirmed) {
            let restored = environment_ids(&maps)?;
            anyhow::ensure!(
                confirmed
                    .iter()
                    .all(|(key, id)| restored.get(key) == Some(id)),
                "session environment IDs changed"
            );
            cache.lock().extend(restored);
        }
        Ok(maps)
    }

    /// Check a name from retained model context without allocating it.
    pub fn validate_environment_id(
        &self,
        key: &RegisteredEnvironmentId,
        id: ModelEnvironmentId,
    ) -> Result<()> {
        let key = serde_json::to_string(key)?;
        let stored = self
            .environments
            .as_ref()
            .and_then(|cache| cache.lock().get(&key).cloned());
        anyhow::ensure!(
            stored.map(ModelEnvironmentId::from) == Some(id),
            "saved environment ID disagrees with session storage"
        );
        Ok(())
    }

    /// Assign an alias on first use and pair it with the original external key.
    pub async fn get_or_assign<I: ModelIdKind>(&self, key: I::Key) -> Result<I> {
        let stored_key = ModelIdKey::new::<I>(&key)?;
        let store = self.store()?;
        let alias = if let Some(cache) = &self.environments
            && I::PREFIX == ModelEnvironmentId::PREFIX
        {
            if let Some(alias) = cache.lock().get(&stored_key.key).cloned() {
                return Ok(I::from_parts(key, alias.into()));
            }
            let alias = store
                .get_or_assign(
                    self.session_id,
                    stored_key.clone(),
                    NamespacePolicy::RequireExisting,
                )
                .await?;
            cache.lock().insert(stored_key.key, alias.clone());
            alias
        } else {
            store
                .get_or_assign(
                    self.session_id,
                    stored_key,
                    NamespacePolicy::CreateIfMissing,
                )
                .await?
        };
        Ok(I::from_parts(key, alias.into()))
    }

    /// Copy all namespaces so inherited references keep their names as the sessions diverge.
    pub async fn fork(
        &self,
        session_id: SessionId,
        store: Arc<dyn SessionModelIdStore>,
    ) -> Result<Self> {
        let maps = self.snapshot().await?;
        let mut fork = Self::new(session_id, Ok(store));
        if self.short_environment_ids() {
            fork.environments = Some(EnvironmentCache(Mutex::new(environment_ids(&maps)?)));
        }
        if !maps.is_empty() {
            fork.store()?.initialize(session_id, maps).await?;
        }
        Ok(fork)
    }
}

fn environment_ids(maps: &[ModelIdMap]) -> Result<HashMap<String, ModelFacingId>> {
    let Some(map) = maps
        .iter()
        .find(|map| map.initial.salt() == ModelEnvironmentId::PREFIX)
    else {
        anyhow::bail!("missing session environment IDs");
    };
    anyhow::ensure!(
        map.keys.first().map(String::as_str) == Some(ENVIRONMENT_MARKER),
        "missing session environment ID marker"
    );
    let mut ids = HashMap::new();
    for (ordinal, key) in map.keys.iter().enumerate().skip(1) {
        ids.insert(key.clone(), map.initial.id_at(ordinal as u64)?);
    }
    Ok(ids)
}

impl SessionModelIdStore for StateRuntime {
    fn lookup(
        &self,
        session: SessionId,
        key: ModelIdKey,
    ) -> ModelIdStoreFuture<'_, Option<ModelFacingId>> {
        Box::pin(async move {
            let mut conn = self.pool.acquire().await?;
            lookup(&mut conn, &session.to_string(), &key).await
        })
    }

    fn get_or_assign(
        &self,
        session: SessionId,
        key: ModelIdKey,
        policy: NamespacePolicy,
    ) -> ModelIdStoreFuture<'_, ModelFacingId> {
        Box::pin(async move {
            let session = session.to_string();
            {
                let mut conn = self.pool.acquire().await?;
                if let Some(id) = lookup(&mut conn, &session, &key).await? {
                    return Ok(id);
                }
            }
            // Another writer may have assigned the key since the read, so check again under the lock.
            let mut tx = self.pool.begin_immediate().await?;
            if let Some(id) = lookup(&mut tx, &session, &key).await? {
                tx.commit().await?;
                return Ok(id);
            }
            let initial: Option<Json<ModelFacingIdGeneratorState>> = sqlx::query_scalar(
                "SELECT initial_state FROM session_model_ids WHERE session_id=? AND kind=? AND ordinal=0",
            )
            .bind(&session)
            .bind(key.kind)
            .fetch_optional(&mut *tx)
            .await?;
            let first = initial.is_none();
            anyhow::ensure!(
                !first || policy == NamespacePolicy::CreateIfMissing,
                "missing session model ID namespace"
            );
            let initial = initial.unwrap_or_else(|| {
                Json(ModelFacingIdGenerator::new(rand::random(), key.kind).snapshot())
            });
            let ordinal: i64 = sqlx::query_scalar(
                "INSERT INTO session_model_ids (session_id, kind, external_key, ordinal, initial_state)
                 SELECT ?1, ?2, ?3, COALESCE(MAX(ordinal)+1, 0), ?4 FROM session_model_ids
                 WHERE session_id=?1 AND kind=?2
                 RETURNING ordinal",
            )
            .bind(&session)
            .bind(key.kind)
            .bind(key.key)
            .bind(first.then_some(&initial))
            .fetch_one(&mut *tx)
            .await?;
            let id = initial.id_at(ordinal as u64)?;
            tx.commit().await?;
            Ok(id)
        })
    }

    fn snapshot(&self, session: SessionId) -> ModelIdStoreFuture<'_, Vec<ModelIdMap>> {
        Box::pin(async move {
            let rows: Vec<(Json<ModelFacingIdGeneratorState>, Json<Vec<String>>)> = sqlx::query_as(
                "SELECT CASE WHEN MAX(ordinal) + 1 = COUNT(*) THEN MAX(initial_state) END,
                        json_group_array(external_key ORDER BY ordinal)
                 FROM session_model_ids WHERE session_id=? GROUP BY kind ORDER BY kind",
            )
            .bind(session.to_string())
            .fetch_all(self.pool.as_ref())
            .await?;
            Ok(rows
                .into_iter()
                .map(|(Json(initial), Json(keys))| ModelIdMap { initial, keys })
                .collect())
        })
    }

    fn initialize(&self, session: SessionId, maps: Vec<ModelIdMap>) -> ModelIdStoreFuture<'_, ()> {
        Box::pin(async move {
            let mut tx = self.pool.begin_immediate().await?;
            let session = session.to_string();
            for map in maps {
                sqlx::query(
                    "INSERT INTO session_model_ids (session_id, kind, external_key, ordinal, initial_state)
                     SELECT ?1, ?2, value, key, CASE WHEN key = 0 THEN ?3 END FROM json_each(?4)",
                )
                .bind(&session)
                .bind(map.initial.salt())
                .bind(Json(&map.initial))
                .bind(Json(map.keys))
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await?;
            Ok(())
        })
    }
}

async fn lookup(
    conn: &mut SqliteConnection,
    session: &str,
    key: &ModelIdKey,
) -> Result<Option<ModelFacingId>> {
    let row: Option<(Json<ModelFacingIdGeneratorState>, i64)> = sqlx::query_as(
        "SELECT first.initial_state, b.ordinal FROM session_model_ids b
         JOIN session_model_ids first USING (session_id, kind)
         WHERE b.session_id=? AND b.kind=? AND b.external_key=? AND first.ordinal=0",
    )
    .bind(session)
    .bind(key.kind)
    .bind(&key.key)
    .fetch_optional(conn)
    .await?;
    let Some((initial, ordinal)) = row else {
        return Ok(None);
    };
    Ok(Some(initial.id_at(ordinal as u64)?))
}

/// Remove the names with the rest of the session state in the caller's delete transaction.
pub(super) async fn delete_session(conn: &mut SqliteConnection, session: &str) -> Result<()> {
    sqlx::query("DELETE FROM session_model_ids WHERE session_id = ?")
        .bind(session)
        .execute(conn)
        .await?;
    Ok(())
}

/// Uses the same namespace and fork semantics for ephemeral sessions and in-memory thread stores.
#[derive(Default, Debug)]
pub struct MemoryModelIdStore(Mutex<HashMap<SessionId, Vec<ModelIdMap>>>);

impl MemoryModelIdStore {
    pub fn remove(&self, session: SessionId) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&session);
    }
}

impl SessionModelIdStore for MemoryModelIdStore {
    fn lookup(
        &self,
        session: SessionId,
        key: ModelIdKey,
    ) -> ModelIdStoreFuture<'_, Option<ModelFacingId>> {
        Box::pin(async move {
            let sessions = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let maps = sessions
                .get(&session)
                .map(Vec::as_slice)
                .unwrap_or_default();
            Ok(key.lookup(maps)?)
        })
    }

    fn get_or_assign(
        &self,
        session: SessionId,
        key: ModelIdKey,
        policy: NamespacePolicy,
    ) -> ModelIdStoreFuture<'_, ModelFacingId> {
        Box::pin(async move {
            let mut sessions = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if policy == NamespacePolicy::RequireExisting {
                anyhow::ensure!(
                    sessions
                        .get(&session)
                        .is_some_and(|maps| maps.iter().any(|map| map.initial.salt() == key.kind)),
                    "missing session model ID namespace"
                );
            }
            let maps = sessions.entry(session).or_default();
            Ok(key.get_or_assign(maps, rand::random)?)
        })
    }

    fn snapshot(&self, session: SessionId) -> ModelIdStoreFuture<'_, Vec<ModelIdMap>> {
        Box::pin(async move {
            Ok(self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&session)
                .cloned()
                .unwrap_or_default())
        })
    }

    fn initialize(&self, session: SessionId, maps: Vec<ModelIdMap>) -> ModelIdStoreFuture<'_, ()> {
        Box::pin(async move {
            let mut sessions = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            anyhow::ensure!(
                !sessions.contains_key(&session),
                "session model IDs already initialized"
            );
            sessions.insert(session, maps);
            Ok(())
        })
    }
}

#[cfg(test)]
#[path = "model_ids_tests.rs"]
mod tests;
