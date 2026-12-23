#![cfg(test)]

use super::*;
use crate::SqliteConfig;
use codex_utils_absolute_path::test_support::PathExt;
use pretty_assertions::assert_eq;

/// Concurrent writers reserve a key once, and an independent connection observes the winner.
#[tokio::test]
async fn concurrent_assignments_share_a_durable_alias() -> Result<()> {
    let home = tempfile::tempdir()?;
    let config = SqliteConfig::new_for_testing(home.path().abs());
    let a = StateRuntime::init(config.clone(), "test".into()).await?;
    let b = StateRuntime::init(config, "test".into()).await?;
    let session = SessionId::new();
    let key = ModelIdKey {
        kind: "env",
        key: serde_json::to_string("first")?,
    };
    let (left, right) = tokio::try_join!(
        a.get_or_assign(session, key.clone(), NamespacePolicy::CreateIfMissing),
        b.get_or_assign(session, key.clone(), NamespacePolicy::CreateIfMissing),
    )?;
    assert_eq!(left, right);
    let second = ModelIdKey {
        kind: "env",
        key: serde_json::to_string("second")?,
    };
    let next = b
        .get_or_assign(session, second.clone(), NamespacePolicy::CreateIfMissing)
        .await?;
    assert_ne!(left, next);
    assert_eq!(a.lookup(session, key.clone()).await?, Some(left));
    let maps = a.snapshot(session).await?;
    assert_eq!(maps[0].keys, vec![key.key, second.key]);
    Ok(())
}

/// The same external key can occur in multiple namespaces in an inherited prompt.
#[tokio::test]
async fn a_fork_inherits_every_namespace_and_assigns_independently() -> Result<()> {
    let store = Arc::new(MemoryModelIdStore::default());
    let parent = SessionModelIdMapping::new(SessionId::new(), Ok(store.clone()));
    for kind in ["env", "file"] {
        let key = ModelIdKey {
            kind,
            key: serde_json::to_string("shared")?,
        };
        store
            .get_or_assign(parent.session_id(), key, NamespacePolicy::CreateIfMissing)
            .await?;
    }
    let inherited = store.snapshot(parent.session_id()).await?;
    let saved = serde_json::to_string(&inherited)?;
    assert_eq!(serde_json::from_str::<Vec<ModelIdMap>>(&saved)?, inherited);
    let home = tempfile::tempdir()?;
    let config = SqliteConfig::new_for_testing(home.path().abs());
    let destination = StateRuntime::init(config, "test".into()).await?;
    // Force the second namespace to fail after the first has been written.
    let occupied = SessionId::new();
    let existing = vec![inherited[1].clone()];
    destination.initialize(occupied, existing.clone()).await?;
    assert!(parent.fork(occupied, destination.clone()).await.is_err());
    assert_eq!(destination.snapshot(occupied).await?, existing);

    let fork = parent.fork(SessionId::new(), destination.clone()).await?;
    assert_eq!(destination.snapshot(fork.session_id()).await?, inherited);

    let key = ModelIdKey {
        kind: "file",
        key: serde_json::to_string("child-only")?,
    };
    destination
        .get_or_assign(fork.session_id(), key, NamespacePolicy::CreateIfMissing)
        .await?;
    assert_eq!(store.snapshot(parent.session_id()).await?, inherited);
    Ok(())
}

#[tokio::test]
async fn a_lost_namespace_cannot_restart_even_before_the_first_environment() -> Result<()> {
    let home = tempfile::tempdir()?;
    let store = StateRuntime::init(
        SqliteConfig::new_for_testing(home.path().abs()),
        "test".into(),
    )
    .await?;
    let session = SessionId::new();
    let mapping = SessionModelIdMapping::new(session, Ok(store.clone()))
        .start_short_environment_ids()
        .await?;
    let fork = mapping
        .fork(SessionId::new(), Arc::new(MemoryModelIdStore::default()))
        .await?;
    assert!(fork.short_environment_ids());
    fork.refresh_environment_ids().await?;

    sqlx::query("DELETE FROM session_model_ids")
        .execute(store.pool.as_ref())
        .await?;
    assert!(mapping.refresh_environment_ids().await.is_err());
    let key = ModelIdKey {
        kind: "env",
        key: serde_json::to_string("new")?,
    };
    assert!(
        store
            .get_or_assign(session, key, NamespacePolicy::RequireExisting)
            .await
            .is_err()
    );
    assert!(store.snapshot(session).await?.is_empty());
    Ok(())
}
