#![cfg(test)]

use super::*;
use codex_state::SqliteConfig;
use codex_utils_absolute_path::test_support::PathExt;
use pretty_assertions::assert_eq;
use tempfile::TempDir;
use tracing_subscriber::layer::SubscriberExt;

async fn test_config() -> anyhow::Result<(TempDir, Config)> {
    let home = TempDir::new()?;
    let mut config =
        Config::load_default_with_cli_overrides_for_codex_home(home.path().into(), Vec::new())
            .await?;
    config.sqlite = SqliteConfig::new_for_testing(home.path().abs());
    Ok((home, config))
}

#[tokio::test]
async fn reconnect_reuses_the_writer_without_redirecting_detached_events() -> anyhow::Result<()> {
    let (_home, mut config) = test_config().await?;
    let feedback = CodexFeedback::new();
    let (mut storage, layer) = EmbeddedStorage::with_log_layer();
    let subscriber = tracing::Dispatch::new(tracing_subscriber::registry().with(layer));
    // Reload rebuilds callsite interest using the active dispatcher.
    let _guard = tracing::dispatcher::set_default(&subscriber);
    let server_tracing = || tracing::enabled!(tracing::Level::TRACE);
    assert!(!server_tracing());
    let (first, _) = storage.open(&config, &feedback).await?;
    assert!(server_tracing());
    let (second, _) = storage.open(&config, &feedback).await?;
    assert!(Arc::ptr_eq(&first.state, &second.state));
    tracing::info!(target: "codex_tui::chatwidget", "storage-marker client");
    tracing::info!("storage-marker server");
    first.writer.as_ref().unwrap().flush().await;
    config.sqlite = config
        .sqlite
        .clone()
        .enable_delete_mode_on_nfs(/*enabled*/ true);
    let (refreshed, _) = storage.open(&config, &feedback).await?;
    tracing::info!("storage-marker refreshed");
    let other = TempDir::new()?;
    config.sqlite = SqliteConfig::new_for_testing(other.path().abs());
    let (replacement, _) = storage.open(&config, &feedback).await?;
    tracing::info!("storage-marker detached");
    refreshed.writer.unwrap().flush().await;
    assert!(replacement.writer.is_none());
    assert!(!server_tracing());
    let query = codex_state::LogQuery {
        search: Some("storage-marker".into()),
        include_threadless: true,
        ..Default::default()
    };
    let rows = first.state.query_logs(&query).await?;
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row.target == module_path!()));
    assert!(replacement.state.query_logs(&query).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn reports_the_backup_if_a_later_database_fails() -> anyhow::Result<()> {
    let (home, config) = test_config().await?;
    std::fs::write(config.sqlite.state_db_path(), "damaged sqlite file")?;
    std::fs::create_dir(config.sqlite.goals_db_path())?;
    let error = EmbeddedStorage::default()
        .open(&config, &CodexFeedback::new())
        .await
        .err()
        .expect("blocked goals database");
    let backup = std::fs::read_dir(home.path().join("db-backups"))?
        .next()
        .expect("backup folder")?
        .path();
    assert!(error.to_string().contains(&backup.display().to_string()));
    Ok(())
}

#[tokio::test]
async fn failed_backup_preserves_the_damaged_database_path() -> anyhow::Result<()> {
    let (home, config) = test_config().await?;
    let goals = config.sqlite.goals_db_path();
    std::fs::write(&goals, "damaged sqlite file")?;
    std::fs::write(home.path().join("db-backups"), "blocked")?;
    let error = EmbeddedStorage::default()
        .open(&config, &CodexFeedback::new())
        .await
        .err()
        .expect("backup must fail");
    let startup = error
        .get_ref()
        .unwrap()
        .downcast_ref::<LocalStateDbStartupError>()
        .unwrap();
    assert!(startup.is_corruption());
    assert_eq!(startup.database_path(), goals);
    Ok(())
}
