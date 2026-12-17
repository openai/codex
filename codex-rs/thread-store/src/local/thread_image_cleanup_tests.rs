#![cfg(test)]
//! Tests that a retried thread deletion releases its images.

use codex_protocol::ThreadId;
use codex_rollout::RolloutImageOwner;
use pretty_assertions::assert_eq;
use tempfile::TempDir;
use uuid::Uuid;

use crate::DeleteThreadParams;
use crate::ThreadStore;
use crate::local::LocalThreadStore;
use crate::local::test_support::store_image;
use crate::local::test_support::test_config;
use crate::local::test_support::write_session_file;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[tokio::test]
async fn delete_thread_preserves_rollout_then_spawn_edge_on_image_failures() -> TestResult {
    let home = TempDir::new()?;
    let home = home.path();
    let config = test_config(home);
    let state = codex_state::StateRuntime::init(
        config.sqlite.clone(),
        config.default_model_provider_id.clone(),
    )
    .await?;
    let store = LocalThreadStore::new(config, Some(state.clone()));
    let parent = ThreadId::new();
    let thread_id = ThreadId::from_u128(/*value*/ 326);
    let path = write_session_file(home, "2025-01-03T12-00-06", Uuid::from_u128(326))?;
    state
        .upsert_thread_spawn_edge(
            parent,
            thread_id,
            codex_state::DirectionalThreadSpawnEdgeStatus::Closed,
        )
        .await?;
    store_image(
        home,
        RolloutImageOwner::new(parent.into(), thread_id),
        "data:image/png;base64,YQ==",
    )
    .await;
    let db = store
        .config
        .sqlite
        .open_read_write_pool(&codex_rollout::image_db_path(home))
        .await?;
    let params = DeleteThreadParams { thread_id };
    for (trigger, rollout_exists) in [
        (
            "CREATE TRIGGER fail BEFORE UPDATE ON image_owners
          BEGIN SELECT RAISE(ABORT, 'blocked'); END",
            true,
        ),
        (
            "CREATE TRIGGER fail BEFORE DELETE ON image_owners
          BEGIN SELECT RAISE(ABORT, 'blocked'); END",
            false,
        ),
    ] {
        sqlx::query(trigger).execute(&db).await?;
        let error = store.delete_thread(params.clone()).await.unwrap_err();
        assert!(error.to_string().contains("blocked"), "{error}");
        assert_eq!(path.exists(), rollout_exists);
        assert_eq!(
            state.list_thread_spawn_children(parent).await?,
            vec![thread_id]
        );
        sqlx::query("DROP TRIGGER fail").execute(&db).await?;
    }
    store.delete_thread(params).await?;
    assert!(state.list_thread_spawn_children(parent).await?.is_empty());
    assert!(!store.has_owned_thread_images(thread_id).await?);
    Ok(())
}

#[tokio::test]
async fn image_only_thread_remains_discoverable_when_state_cleanup_fails() -> TestResult {
    let home = TempDir::new()?;
    let config = test_config(home.path());
    let runtime = codex_state::StateRuntime::init(
        config.sqlite.clone(),
        config.default_model_provider_id.clone(),
    )
    .await?;
    let pool = config
        .sqlite
        .open_read_write_pool(&config.sqlite.state_db_path())
        .await?;
    let store = LocalThreadStore::new(config, Some(runtime));
    let thread_id = ThreadId::new();
    store_image(
        home.path(),
        RolloutImageOwner::new(thread_id.into(), thread_id),
        "data:image/png;base64,YQ==",
    )
    .await;
    let params = DeleteThreadParams { thread_id };
    sqlx::query("ALTER TABLE thread_read_receipts RENAME TO unavailable_receipts")
        .execute(&pool)
        .await?;
    let error = store.delete_thread(params.clone()).await.unwrap_err();
    assert!(
        error.to_string().contains("failed to delete thread state"),
        "{error}"
    );
    assert!(store.has_owned_thread_images(thread_id).await?);
    sqlx::query("ALTER TABLE unavailable_receipts RENAME TO thread_read_receipts")
        .execute(&pool)
        .await?;
    store.delete_thread(params).await?;
    assert!(!store.has_owned_thread_images(thread_id).await?);
    Ok(())
}

#[tokio::test]
async fn image_free_thread_can_be_deleted_while_another_thread_is_writing_images() -> TestResult {
    let home = TempDir::new()?;
    let config = test_config(home.path());
    let db =
        codex_state::rollout_images::RolloutImageDb::create(home.path(), &config.sqlite).await?;
    let store = LocalThreadStore::new(config, /*state_db*/ None);
    let thread_id = ThreadId::from_u128(/*value*/ 327);
    let path = write_session_file(home.path(), "2025-01-03T12-00-07", Uuid::from_u128(327))?;
    let other = ThreadId::new();
    let _write = db
        .start_write(RolloutImageOwner::new(other.into(), other))
        .await?;
    store
        .delete_thread(DeleteThreadParams { thread_id })
        .await?;
    assert!(!path.exists());
    Ok(())
}
