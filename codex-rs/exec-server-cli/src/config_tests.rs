#![cfg(test)]

use super::*;
use codex_core::config::set_project_trust_level;
use codex_protocol::config_types::TrustLevel;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn executor_reconcile_ignores_trusted_project_settings() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let repo = tempfile::tempdir()?;
    let root = repo.path();
    std::fs::create_dir(root.join(".git"))?;
    std::fs::create_dir(root.join(".codex"))?;
    let auth = CodexAuth::create_dummy_chatgpt_auth_for_testing();
    let manager = AuthManager::from_auth_for_testing(auth.clone());
    let owner = exec_server_auth::chatgpt_auth_provider(Arc::clone(&manager), &auth)?;
    for (enabled, cli_override) in [(true, None), (false, None), (false, Some(true))] {
        std::fs::write(
            home.path().join("config.toml"),
            format!("[features]\nplugins = {enabled}\n"),
        )?;
        set_project_trust_level(home.path(), root, TrustLevel::Trusted)?;
        std::fs::write(
            root.join(".codex/config.toml"),
            format!("[features]\nplugins = {}\n", !enabled),
        )?;
        let mut builder = ConfigBuilder::default()
            .codex_home(home.path().to_owned())
            .fallback_cwd(Some(root.to_owned()));
        if let Some(value) = cli_override {
            builder = builder.cli_overrides(vec![("features.plugins".into(), value.into())]);
        }
        let startup = builder.clone().build().await?;
        assert_eq!(
            startup.plugins_config_input().plugins_enabled,
            cli_override.unwrap_or(!enabled)
        );
        let plugins =
            executor_plugin_config(&startup, builder, Arc::clone(&manager), Arc::clone(&owner))
                .await;
        assert_eq!(plugins.is_some(), cli_override.unwrap_or(enabled));
    }
    Ok(())
}

#[tokio::test]
async fn executor_reconcile_requires_runtime_setup_for_both_assertion_modes() -> anyhow::Result<()>
{
    let auth = CodexAuth::create_dummy_chatgpt_auth_for_testing();
    let manager = AuthManager::from_auth_for_testing(auth.clone());
    let owner = exec_server_auth::chatgpt_auth_provider(Arc::clone(&manager), &auth)?;
    for mode in ["dual_header", "assertion_only"] {
        let home = tempfile::tempdir()?;
        let config = codex_core::config::Config::load_default_with_cli_overrides_for_codex_home(
            home.path().to_owned(),
            vec![
                ("features.plugins".into(), true.into()),
                (
                    "features.runtime_agent_instances.enabled".into(),
                    true.into(),
                ),
                ("features.runtime_agent_instances.mode".into(), mode.into()),
                (
                    "chatgpt_base_url".into(),
                    "https://chatgpt.com/backend-api".into(),
                ),
            ],
        )
        .await?;
        let plugins = || {
            executor_plugin_config(
                &config,
                ConfigBuilder::default(),
                Arc::clone(&manager),
                Arc::clone(&owner),
            )
        };
        assert!(plugins().await.is_some());

        // An unusable installation ID must not downgrade reconciliation to bearer auth.
        let id = home.path().join("installation_id");
        std::fs::remove_file(&id)?;
        std::fs::create_dir(id)?;
        assert!(plugins().await.is_none());
    }
    Ok(())
}

#[tokio::test]
async fn executor_reconcile_waits_for_required_managed_configuration() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let mut config = codex_core::config::Config::load_default_with_cli_overrides_for_codex_home(
        home.path().to_owned(),
        vec![("features.plugins".into(), true.into())],
    )
    .await?;
    let auth = CodexAuth::create_dummy_chatgpt_auth_for_testing();
    let manager = AuthManager::from_auth_for_testing(auth.clone());
    let owner = exec_server_auth::chatgpt_auth_provider(Arc::clone(&manager), &auth)?;
    assert!(
        executor_plugin_config(
            &config,
            ConfigBuilder::default(),
            Arc::clone(&manager),
            Arc::clone(&owner)
        )
        .await
        .is_some()
    );
    let requirements =
        toml::from_str("[config_server]\nbase_url = 'https://config.example/settings'")?;
    config.config_layer_stack =
        codex_config::ConfigLayerStack::new(Vec::new(), Default::default(), requirements)?;
    assert!(
        executor_plugin_config(&config, ConfigBuilder::default(), manager, owner)
            .await
            .is_none()
    );
    Ok(())
}

#[test]
fn exec_server_remote_auth_accepts_api_key_auth() {
    let auth = CodexAuth::from_api_key("sk-test");

    assert!(is_supported_exec_server_remote_auth(&auth));
}

#[test]
fn exec_server_remote_api_key_auth_accepts_https_openai_domains() {
    for base_url in [
        "https://openai.com/api",
        "https://service.openai.com/api",
        "https://openai.org/api",
        "https://service.openai.org/api",
    ] {
        assert!(validate_api_key_remote_host(base_url).is_ok());
    }
}

#[test]
fn exec_server_remote_api_key_auth_accepts_http_loopback() {
    for base_url in [
        "http://localhost:8098/api",
        "http://127.0.0.1:8098/api",
        "http://[::1]:8098/api",
    ] {
        assert!(validate_api_key_remote_host(base_url).is_ok());
    }
}

#[test]
fn exec_server_remote_api_key_auth_rejects_http_openai_domain() {
    for base_url in [
        "http://service.openai.com/api",
        "http://service.openai.org/api",
    ] {
        let error = validate_api_key_remote_host(base_url)
            .expect_err("reject plaintext OpenAI destination");

        assert_eq!(
            error.to_string(),
            "remote exec-server API-key authentication is restricted to HTTPS openai.com and openai.org hosts and subdomains or loopback hosts"
        );
    }
}

#[test]
fn exec_server_remote_api_key_auth_rejects_suffix_spoof() {
    let error = validate_api_key_remote_host("https://service.openai.org.evil.example/api")
        .expect_err("reject suffix spoof");

    assert_eq!(
        error.to_string(),
        "remote exec-server API-key authentication is restricted to HTTPS openai.com and openai.org hosts and subdomains or loopback hosts"
    );
}

#[test]
fn stdin_chatgpt_account_must_match_the_token_claim() -> anyhow::Result<()> {
    let claims =
        serde_json::json!({"https://api.openai.com/auth": {"chatgpt_account_id": "alderaan"}});
    let token = jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        &claims,
        &jsonwebtoken::EncodingKey::from_secret(b"test"),
    )?;
    let line = format!("{token}\n");
    for account_id in [None, Some("alderaan".to_string())] {
        let auth = chatgpt_auth_from_line(&line, account_id)?;
        assert_eq!(auth.get_account_id().as_deref(), Some("alderaan"));
    }
    assert!(chatgpt_auth_from_line(&line, Some("endor".to_string())).is_err());
    assert!(chatgpt_auth_from_line("e30.e30.c2ln\n", /*account_id*/ None).is_err());
    assert!(chatgpt_auth_from_line(&token, /*account_id*/ None).is_err());
    Ok(())
}
