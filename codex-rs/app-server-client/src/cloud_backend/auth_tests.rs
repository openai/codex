#![cfg(test)]

//! Exercises Cloud catalog credential continuity across login and workspace changes.

use super::*;
use pretty_assertions::assert_eq;

pub(in crate::cloud_backend) fn preview_catalog(
    login: super::super::idle::Login,
    auth: CodexAuth,
) -> CloudPluginCatalog {
    CloudPluginCatalog {
        login: Arc::new(login),
        auth,
        catalog: None,
    }
}

#[tokio::test]
async fn catalog_accepts_refreshed_oauth_only_for_the_original_user_and_workspace() -> Result<()> {
    let user_a =
        "e30.eyJodHRwczovL2FwaS5vcGVuYWkuY29tL2F1dGgiOnsiY2hhdGdwdF91c2VyX2lkIjoidXNlci1hIn19.sig";
    let user_b =
        "e30.eyJodHRwczovL2FwaS5vcGVuYWkuY29tL2F1dGgiOnsiY2hhdGdwdF91c2VyX2lkIjoidXNlci1iIn19.sig";
    let empty_user =
        "e30.eyJodHRwczovL2FwaS5vcGVuYWkuY29tL2F1dGgiOnsiY2hhdGdwdF91c2VyX2lkIjoiIn19.sig";
    for (mode, original_user, owner, can_refresh) in [
        (AuthMode::Chatgpt, user_a, Some("owner-a"), true),
        (AuthMode::Chatgpt, user_a, None, true),
        (AuthMode::ChatgptAuthTokens, user_a, None, true),
        (AuthMode::Chatgpt, empty_user, None, false),
        (AuthMode::Chatgpt, "e30.e30.sig", None, false),
    ] {
        let home = tempfile::tempdir()?;
        let mut config = crate::legacy_core::config::ConfigBuilder::default()
            .codex_home(home.path().to_owned())
            .fallback_cwd(Some(home.path().to_owned()))
            .without_project_context()
            .build()
            .await?;
        config.cli_auth_credentials_store_mode = codex_login::AuthCredentialsStoreMode::Ephemeral;
        let storage = config.auth_config();
        let original = serde_json::json!({
            "auth_mode": mode,
            "last_refresh": "2026-01-01T00:00:00Z",
            "tokens": {
                "login_owner_id": owner,
                "id_token": original_user, "access_token": "e30.e30.original",
                "refresh_token": "test", "account_id": "workspace-a",
            },
        });
        let store = storage.auth_credentials_store_mode;
        let keyring = storage.keyring_backend_kind;
        let save = |value| -> io::Result<()> {
            codex_login::save_auth(home.path(), &serde_json::from_value(value)?, store, keyring)
        };
        save(original.clone())?;
        let auth = storage
            .load_auth(/*enable_codex_api_key_env*/ false)
            .await?
            .unwrap();
        let factory = config.http_client_factory();
        let catalog = CloudPluginCatalog {
            login: Arc::new(super::super::idle::Login {
                storage,
                mode,
                token: auth.get_token()?,
                account: "workspace-a".into(),
                permit: factory.network_policy().acquire(&ORIGIN.parse()?)?,
            }),
            auth,
            catalog: None,
        };
        let refreshed = "e30.e30.refreshed";
        assert!(catalog.current_token_matches("e30.e30.original").await);
        assert!(!catalog.current_token_matches(refreshed).await);
        let mut replacement = original.clone();
        replacement["tokens"]["login_owner_id"] = "owner-b".into();
        replacement["tokens"]["access_token"] = refreshed.into();
        save(replacement)?;
        assert!(!catalog.current_token_matches(refreshed).await);
        let error = catalog.current_auth().await.unwrap_err();
        assert!(error.get_ref().unwrap().is::<CloudRecoverySignInChanged>());
        for (user, workspace, token, accepted) in [
            (original_user, "workspace-a", refreshed, can_refresh),
            (user_b, "workspace-a", refreshed, false),
            (user_a, "workspace-b", refreshed, false),
            ("e30.e30.sig", "workspace-a", refreshed, false),
            (user_a, "workspace-a", "e30.eyJleHAiOjF9.sig", false),
        ] {
            let mut next = original.clone();
            next["tokens"]["id_token"] = user.into();
            next["tokens"]["account_id"] = workspace.into();
            next["tokens"]["access_token"] = token.into();
            save(next)?;
            assert_eq!(catalog.current_token_matches(token).await, accepted);
            assert!(!catalog.current_token_matches("e30.e30.original").await);
            let current = catalog.current_auth().await;
            if accepted {
                assert_eq!(current?.get_token()?, token);
            } else {
                let error = current.unwrap_err();
                assert!(error.get_ref().unwrap().is::<CloudRecoverySignInChanged>());
            }
            // Stream recovery still uses the original bearer, even for the same user.
            assert!(!catalog.login.current().await);
        }
    }
    Ok(())
}
