//! Verifies that independent logins retain their grants across storage backends.
use super::*;
use crate::auth::storage::create_auth_storage_with_store;
use base64::Engine;
use codex_config::types::AuthCredentialsStoreMode;
use codex_config::types::AuthKeyringBackendKind;
use codex_keyring_store::tests::MockKeyringStore;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::sync::Arc;

fn credential(user: &str, workspace: &str) -> anyhow::Result<AuthDotJson> {
    let claims = json!({"email": format!("{user}@example.test"), "https://api.openai.com/auth": {
        "chatgpt_user_id": user, "chatgpt_account_id": workspace
    }});
    let jwt = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string());
    Ok(serde_json::from_value(json!({"tokens": {
        "id_token": format!("e30.{jwt}.sig"), "access_token": format!("access-{user}"),
        "refresh_token": format!("refresh-{user}"), "account_id": workspace
    }}))?)
}

#[test]
fn independent_login_survives_refresh() -> anyhow::Result<()> {
    for mode in [
        AuthCredentialsStoreMode::File,
        AuthCredentialsStoreMode::Keyring,
        AuthCredentialsStoreMode::Auto,
    ] {
        let home = tempfile::tempdir()?;
        let store = create_auth_storage_with_store(
            home.path().into(),
            mode,
            Arc::new(MockKeyringStore::default()),
            AuthKeyringBackendKind::Direct,
        );
        store.saved_accounts.set_enabled(/*enabled*/ true);
        let first = credential("ada", "team-a")?;
        let second = credential("kai", "team-b")?;
        store.save(&first)?;
        store.edit_sessions(&mut |doc| doc.as_mut().unwrap().add(second.clone(), vec![]))?;
        assert_eq!(store.load()?, Some(first.clone()));
        let mut refreshed = first.clone();
        refreshed.tokens.as_mut().unwrap().refresh_token = "rotated".into();
        store.compare_and_save(&first, &refreshed)?;
        assert!(
            store
                .edit_sessions(&mut |doc| doc
                    .as_mut()
                    .unwrap()
                    .add(credential("third", "team-c").unwrap(), vec![]))
                .is_err()
        );
        // A refresh started before another process made Kai inactive.
        let result = crate::auth::manager::persist_tokens(
            &store,
            second.tokens.as_ref().unwrap(),
            /*provenance*/ None,
            /*id_token*/ None,
            /*access_token*/ None,
            Some("rotated-kai".into()),
        );
        assert!(result.is_err());
        let document = store.sessions()?.unwrap();
        assert_eq!(document.active.auth, refreshed);
        let [other] = document.other_sessions.as_slice() else {
            panic!("expected Kai")
        };
        assert_eq!(
            other.auth.tokens.as_ref().unwrap().refresh_token,
            "rotated-kai"
        );
        if mode == AuthCredentialsStoreMode::File {
            let bytes = std::fs::read(home.path().join("auth.json"))?;
            let legacy: AuthDotJson = serde_json::from_slice(&bytes)?;
            assert_eq!(legacy, refreshed);
            let record: serde_json::Value = serde_json::from_slice(&bytes)?;
            assert!(record["other_sessions"][0].get("other_sessions").is_none());
            // An older writer only knows the root grant. No marker or recovery step is required.
            std::fs::write(home.path().join("auth.json"), serde_json::to_vec(&legacy)?)?;
            assert_eq!(store.load()?, Some(refreshed.clone()));
            assert!(store.sessions()?.unwrap().other_sessions.is_empty());
            store.edit_sessions(&mut |doc| doc.as_mut().unwrap().add(second.clone(), vec![]))?;
        }
    }
    Ok(())
}

/// Disabling switching hides parked grants immediately. Only the next write removes them.
#[test]
fn cli_refresh_preserves_saved_login_while_explicit_disable_uses_single_login() -> anyhow::Result<()>
{
    let home = tempfile::tempdir()?;
    let open = || {
        super::super::create_auth_storage(
            home.path().into(),
            AuthCredentialsStoreMode::File,
            AuthKeyringBackendKind::Direct,
        )
    };
    let desktop = open();
    let cli = open();
    let first = credential("ada", "team-a")?;
    let other = credential("kai", "team-b")?;
    desktop.save(&first)?;
    let add = || desktop.edit_sessions(&mut |doc| doc.as_mut().unwrap().add(other.clone(), vec![]));
    assert!(add().is_err());
    for refresh in [true, false] {
        desktop.saved_accounts.set_enabled(/*enabled*/ true);
        add()?;
        assert!(cli.sessions()?.unwrap().other_sessions.is_empty());
        let mut rotated = first.clone();
        rotated.tokens.as_mut().unwrap().refresh_token = "rotated".into();
        cli.compare_and_save(&first, &rotated)?;
        assert_eq!(desktop.load()?, Some(rotated.clone()));
        assert!(cli.compare_and_save(&first, &first).is_err());
        assert_eq!(desktop.sessions()?.unwrap().other_sessions[0].auth, other);
        desktop.saved_accounts.set_enabled(/*enabled*/ false);
        assert_eq!(desktop.load()?, Some(rotated.clone()));
        assert!(cli.sessions()?.unwrap().other_sessions.is_empty());
        assert!(!cli.safe_to_auto_logout()?);
        assert!(add().is_err());
        if refresh {
            desktop.compare_and_save(&rotated, &first)?;
        } else {
            desktop.save(&first)?;
        }
        let stored: serde_json::Value =
            serde_json::from_slice(&std::fs::read(home.path().join("auth.json"))?)?;
        assert_eq!(stored, serde_json::to_value(&first)?);
    }
    Ok(())
}

#[test]
fn reauth_aborts_on_keyring_read_failure_and_preserves_both_logins_on_retry() -> anyhow::Result<()>
{
    for mode in [
        AuthCredentialsStoreMode::Keyring,
        AuthCredentialsStoreMode::Auto,
    ] {
        let home = tempfile::tempdir()?;
        let keyring = MockKeyringStore::default();
        let store = create_auth_storage_with_store(
            home.path().into(),
            mode,
            Arc::new(keyring.clone()),
            AuthKeyringBackendKind::Direct,
        );
        store.saved_accounts.set_enabled(/*enabled*/ true);
        let first = credential("ada", "team-a")?;
        let other = credential("kai", "team-b")?;
        store.save(&first)?;
        let key = super::super::compute_store_key(home.path())?;
        keyring.set_error(&key, keyring::Error::Invalid("error".into(), "load".into()));
        assert!(store.safe_to_auto_logout()?);
        store.edit_sessions(&mut |doc| doc.as_mut().unwrap().add(other.clone(), vec![]))?;
        keyring.set_error(&key, keyring::Error::Invalid("error".into(), "load".into()));
        assert!(!store.safe_to_auto_logout()?);
        keyring.set_error(&key, keyring::Error::Invalid("error".into(), "load".into()));
        let updated = credential("ada", "team-c")?;
        assert!(store.save(&updated).is_err());
        let before = store.sessions()?.unwrap();
        assert_eq!(before.active.auth, first);
        assert_eq!(before.login("kai")?.auth, other);
        store.save(&updated)?;
        let after = store.sessions()?.unwrap();
        assert_eq!(after.active.auth, updated);
        assert_eq!(after.login("kai")?.auth, other);
    }
    Ok(())
}

/// Reads and refreshes cannot repair malformed credentials. Explicit sign-in can.
#[test]
fn explicit_sign_in_recovers_malformed_credentials() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let path = home.path().join("auth.json");
    let first = credential("ada", "team-a")?;
    let mut record = serde_json::to_value(&first)?;
    record["other_sessions"] = json!("invalid");
    let bytes = serde_json::to_vec(&record)?;
    std::fs::write(&path, &bytes)?;
    let store = super::super::create_auth_storage(
        home.path().into(),
        AuthCredentialsStoreMode::File,
        AuthKeyringBackendKind::Direct,
    );
    store.saved_accounts.set_enabled(/*enabled*/ true);
    assert!(store.load().is_err());
    assert!(store.safe_to_auto_logout().is_err());
    assert!(store.compare_and_save(&first, &first).is_err());
    assert_eq!(std::fs::read(&path)?, bytes);
    store.save(&first)?;
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&std::fs::read(&path)?)?,
        serde_json::to_value(first)?
    );
    Ok(())
}

#[test]
fn logout_collects_the_keyring_grant_even_when_file_cleanup_fails() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let store = create_auth_storage_with_store(
        home.path().into(),
        AuthCredentialsStoreMode::Auto,
        Arc::new(MockKeyringStore::default()),
        AuthKeyringBackendKind::Direct,
    );
    let auth = credential("ada", "team-a")?;
    store.save(&auth)?;
    std::fs::create_dir(home.path().join("auth.json"))?;
    let mut grants = Vec::new();
    assert!(store.delete_for_logout(Some(&mut grants)).is_err());
    assert_eq!(grants, vec![auth]);
    Ok(())
}

#[test]
fn logout_collects_readable_grants_with_malformed_session_metadata() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let store = super::super::create_auth_storage(
        home.path().into(),
        AuthCredentialsStoreMode::File,
        AuthKeyringBackendKind::Direct,
    );
    let auth = credential("ada", "team-a")?;
    let mut record = serde_json::to_value(&auth)?;
    record["other_sessions"] = json!("invalid");
    std::fs::write(home.path().join("auth.json"), serde_json::to_vec(&record)?)?;
    let mut grants = Vec::new();
    assert!(store.delete_for_logout(Some(&mut grants))?);
    assert_eq!(grants, vec![auth]);
    Ok(())
}
