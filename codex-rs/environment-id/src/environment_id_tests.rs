#![cfg(test)]

use super::*;
use anyhow::Result;
use codex_protocol::SessionId;
use codex_state::SessionModelIdMapping;
use codex_state::SqliteConfig;
use codex_state::StateRuntime;
use codex_utils_absolute_path::test_support::PathExt;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn session_resolves_the_same_environment_pair_after_restart() -> Result<()> {
    let home = tempfile::tempdir()?;
    let config = SqliteConfig::new_for_testing(home.path().abs());
    let session = SessionId::new();
    let registered = RegisteredEnvironmentId::new("remote");
    let store = StateRuntime::init(config.clone(), "test".into()).await?;
    let ids = SessionModelIdMapping::new(session, Ok(store))
        .start_short_environment_ids()
        .await?;
    let id: EnvironmentIdPair = ids.get_or_assign(registered.clone()).await?;
    assert_eq!(id.registered(), &registered);
    drop(ids);

    let reopened = StateRuntime::init(config, "test".into()).await?;
    let ids =
        SessionModelIdMapping::new(session, Ok(reopened.clone())).with_short_environment_ids();
    ids.refresh_environment_ids().await?;
    ids.validate_environment_id(&registered, id.model())?;

    // A second manager can publish a name before this one resumes a sibling.
    let worker =
        SessionModelIdMapping::new(session, Ok(reopened.clone())).with_short_environment_ids();
    let other: EnvironmentIdPair = worker
        .get_or_assign(RegisteredEnvironmentId::new("other"))
        .await?;
    ids.refresh_environment_ids().await?;
    ids.validate_environment_id(other.registered(), other.model())?;
    assert!(
        ids.validate_environment_id(&registered, other.model())
            .is_err()
    );

    // Confirmed names don't require a live database on every step.
    reopened.close().await;
    assert_eq!(
        ids.get_or_assign::<EnvironmentIdPair>(registered).await?,
        id
    );
    Ok(())
}
