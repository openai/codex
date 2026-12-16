//! Exercises configured storage policy and its emitted metadata.

use super::*;
use codex_keyring_store::CredentialStoreError;
use opentelemetry_sdk::metrics::data::AggregatedMetrics;
use opentelemetry_sdk::metrics::data::MetricData;
use pretty_assertions::assert_eq;

#[derive(Debug)]
struct ReadOnlyKeyring(MockKeyringStore);

impl KeyringStore for ReadOnlyKeyring {
    fn load(&self, service: &str, account: &str) -> Result<Option<String>, CredentialStoreError> {
        self.0.load(service, account)
    }

    fn save(&self, _: &str, _: &str, _: &str) -> Result<(), CredentialStoreError> {
        Err(CredentialStoreError::new(access_denied()))
    }

    fn delete(&self, _: &str, _: &str) -> Result<bool, CredentialStoreError> {
        panic!("unexpected delete")
    }
}

fn access_denied() -> KeyringError {
    KeyringError::PlatformFailure(Box::new(std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        "private account path error",
    )))
}

#[test]
fn storage_metrics_distinguish_explicit_file_from_secure_failure_fallback() -> anyhow::Result<()> {
    if std::env::var_os("CODEX_AUTH_STORAGE_TEST_CHILD").is_none() {
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                std::thread::current().name().unwrap(),
                "--nocapture",
            ])
            .env("CODEX_AUTH_STORAGE_TEST_CHILD", "1")
            .output()?;
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    }
    use std::collections::BTreeMap;
    let metrics = codex_otel::install_global_metrics(codex_otel::MetricsClient::new(
        codex_otel::MetricsConfig::in_memory("test", "test", "1", Default::default())
            .with_runtime_reader(),
    )?);
    let login = |user: &str| {
        let id = jwt_with_payload(json!({"https://api.openai.com/auth": {
            "chatgpt_user_id": user
        }}));
        serde_json::from_value::<AuthDotJson>(json!({"tokens": {
            "id_token": id, "access_token": user, "refresh_token": user
        }}))
    };
    let first = login("first")?;
    let other = login("other")?;
    let mut expected = BTreeMap::new();
    for kind in [
        AuthKeyringBackendKind::Direct,
        AuthKeyringBackendKind::Secrets,
    ] {
        let selected = storage_telemetry::keyring_store(kind);
        let failed_save = |scenario, mode, error| {
            (
                scenario,
                mode,
                "save",
                selected.as_ref(),
                "error",
                "error",
                "none",
                error,
            )
        };
        for (scenario, mode, operation, actual, secure, outcome, reason, error) in [
            (
                "success",
                AuthCredentialsStoreMode::Auto,
                "save",
                storage_telemetry::keyring_store(kind).as_ref(),
                "success",
                "success",
                "none",
                "none",
            ),
            (
                "cleanup_failed",
                AuthCredentialsStoreMode::Auto,
                "save",
                storage_telemetry::keyring_store(kind).as_ref(),
                "success",
                "success",
                "none",
                "none",
            ),
            (
                "success",
                AuthCredentialsStoreMode::Keyring,
                "save",
                storage_telemetry::keyring_store(kind).as_ref(),
                "success",
                "success",
                "none",
                "none",
            ),
            (
                "cleanup_failed",
                AuthCredentialsStoreMode::Keyring,
                "save",
                storage_telemetry::keyring_store(kind).as_ref(),
                "success",
                "success",
                "none",
                "none",
            ),
            (
                "denied",
                AuthCredentialsStoreMode::Auto,
                "save",
                "file",
                "error",
                "success",
                "secure_error",
                "access_denied",
            ),
            failed_save(
                "linked_denied",
                AuthCredentialsStoreMode::Auto,
                "access_denied",
            ),
            failed_save("bad_encoding", AuthCredentialsStoreMode::Keyring, "other"),
            failed_save(
                "sign_in_load_denied",
                AuthCredentialsStoreMode::Keyring,
                "access_denied",
            ),
            failed_save(
                "sign_in_load_denied",
                AuthCredentialsStoreMode::Auto,
                "access_denied",
            ),
            failed_save(
                "edit_load_denied",
                AuthCredentialsStoreMode::Keyring,
                "other",
            ),
            failed_save(
                "edit_interrupted",
                AuthCredentialsStoreMode::Keyring,
                "other",
            ),
            failed_save("edit_rejected", AuthCredentialsStoreMode::Keyring, "other"),
            failed_save("edit_rejected", AuthCredentialsStoreMode::Auto, "other"),
            failed_save("stale_grant", AuthCredentialsStoreMode::Auto, "other"),
            (
                "linked_file",
                AuthCredentialsStoreMode::Auto,
                "save",
                "file",
                "not_found",
                "success",
                "secure_entry_missing",
                "none",
            ),
            (
                "single_refresh",
                AuthCredentialsStoreMode::Auto,
                "save",
                selected.as_ref(),
                "success",
                "success",
                "none",
                "none",
            ),
            (
                "explicit",
                AuthCredentialsStoreMode::File,
                "save",
                "file",
                "not_attempted",
                "success",
                "none",
                "none",
            ),
            (
                "missing",
                AuthCredentialsStoreMode::Auto,
                "load",
                "file",
                "not_found",
                "success",
                "secure_entry_missing",
                "none",
            ),
            (
                "failed_file",
                AuthCredentialsStoreMode::Auto,
                "load",
                "file",
                "error",
                "error",
                "secure_error",
                "access_denied",
            ),
        ] {
            let home = tempdir()?;
            let keyring = MockKeyringStore::default();
            let key = match kind {
                AuthKeyringBackendKind::Direct => compute_store_key(home.path())?,
                AuthKeyringBackendKind::Secrets => {
                    compute_keyring_account(home.path(), LocalSecretsNamespace::CodexAuth)
                }
            };
            let auth = auth_with_prefix("private credential value");
            if operation == "load" || scenario == "success" {
                FileAuthStorage::new(home.path().to_path_buf()).save(&auth)?;
            }
            if scenario == "cleanup_failed" {
                std::fs::create_dir(get_auth_file(home.path()))?;
            }
            if scenario == "failed_file" {
                std::fs::write(get_auth_file(home.path()), "invalid private file contents")?;
            }
            if scenario == "bad_encoding" {
                keyring.set_error(
                    &key,
                    KeyringError::BadEncoding(b"private credential value".to_vec()),
                );
            }
            let read_denied = matches!(scenario, "edit_load_denied" | "sign_in_load_denied");
            if read_denied || matches!(scenario, "denied" | "failed_file") {
                keyring.set_error(&key, access_denied());
                // Secrets loads consult the keyring only when an encrypted file exists.
                if (operation == "load" || read_denied) && kind == AuthKeyringBackendKind::Secrets {
                    let manager = SecretsManager::new_with_keyring_store_and_namespace(
                        home.path().to_path_buf(),
                        SecretsBackendKind::Local,
                        Arc::new(MockKeyringStore::default()),
                        LocalSecretsNamespace::CodexAuth,
                    );
                    manager.set(&SecretScope::Global, &CODEX_AUTH_SECRET_NAME, "{}")?;
                }
            }
            let storage = create_auth_storage_with_store(
                home.path().to_path_buf(),
                mode,
                Arc::new(keyring.clone()),
                kind,
            );
            let mut count = 1;
            if matches!(scenario, "linked_denied" | "edit_rejected" | "stale_grant") {
                match kind {
                    AuthKeyringBackendKind::Direct => {
                        keyring.save(KEYRING_SERVICE, &key, &serde_json::to_string(&first)?)?;
                    }
                    AuthKeyringBackendKind::Secrets => {
                        seed_secrets_backend_with_auth(&keyring, home.path(), &first)?;
                    }
                }
                storage.saved_accounts.set_enabled(/*enabled*/ true);
            } else if matches!(scenario, "linked_file" | "single_refresh") {
                FileAuthStorage::new(home.path().to_path_buf()).save(&first)?;
                storage.saved_accounts.set_enabled(/*enabled*/ true);
            }
            if scenario == "linked_denied" {
                let result = storage.edit_sessions(&mut |doc| {
                    doc.as_mut().unwrap().add(other.clone(), vec![])?;
                    keyring.set_error(&key, access_denied());
                    Ok(())
                });
                assert!(result.is_err());
                if kind == AuthKeyringBackendKind::Direct {
                    let mut linked = AuthDocument::single(first.clone());
                    linked.add(other.clone(), vec![])?;
                    keyring.save(KEYRING_SERVICE, &key, &serde_json::to_string(&linked)?)?;
                    let storage = create_auth_storage_with_store(
                        home.path().into(),
                        mode,
                        Arc::new(ReadOnlyKeyring(keyring)),
                        kind,
                    );
                    storage.saved_accounts.set_enabled(/*enabled*/ true);
                    assert!(storage.compare_and_save(&first, &first).is_err());
                    assert!(storage.save(&other).is_err());
                    count += 2;
                }
                assert!(!get_auth_file(home.path()).exists());
            } else if scenario == "edit_rejected" {
                let error = storage
                    .edit_sessions(&mut |doc| doc.as_mut().unwrap().add(first.clone(), vec![]))
                    .unwrap_err();
                assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
            } else if scenario == "stale_grant" {
                assert!(storage.compare_and_save(&other, &first).is_err());
            } else if scenario == "linked_file" {
                storage
                    .edit_sessions(&mut |doc| doc.as_mut().unwrap().add(other.clone(), vec![]))?;
                storage.compare_and_save(&first, &first)?;
                storage.save(&other)?;
                count = 3;
            } else if scenario == "single_refresh" {
                // For a file-owned grant, only the successful retry should count as a secure save.
                assert!(storage.compare_and_save(&other, &first).is_err());
                storage.compare_and_save(&first, &first)?;
                assert!(!get_auth_file(home.path()).exists());
            } else if operation == "load" {
                let result = storage.load();
                if outcome == "error" {
                    assert!(result.is_err());
                } else {
                    assert_eq!(result?, Some(auth.clone()));
                }
            } else if matches!(scenario, "sign_in_load_denied" | "success") {
                storage.saved_accounts.set_enabled(/*enabled*/ true);
                let chatgpt = AuthDotJson {
                    auth_mode: Some(AuthMode::Chatgpt),
                    openai_api_key: None,
                    ..auth
                };
                if read_denied {
                    assert!(storage.save(&chatgpt).is_err());
                } else {
                    // Explicit sign-in can recover bad JSON without emitting a failed save.
                    if kind == AuthKeyringBackendKind::Direct {
                        keyring.save(KEYRING_SERVICE, &key, "invalid credential JSON")?;
                    }
                    storage.save(&chatgpt)?;
                }
                assert!(!get_auth_file(home.path()).exists());
            } else if matches!(scenario, "edit_interrupted" | "edit_load_denied") {
                storage.saved_accounts.set_enabled(/*enabled*/ true);
                let result =
                    storage.edit_sessions(&mut |_| Err(std::io::ErrorKind::Interrupted.into()));
                assert!(result.is_err());
            } else if outcome == "error" {
                assert!(storage.save(&auth).is_err());
            } else {
                storage.save(&auth)?;
            }
            let store_mode = match mode {
                AuthCredentialsStoreMode::Auto => "auto",
                AuthCredentialsStoreMode::Keyring => "keyring",
                AuthCredentialsStoreMode::File => "file",
                AuthCredentialsStoreMode::Ephemeral => "ephemeral",
            };
            let mut tags: BTreeMap<String, String> = BTreeMap::from([
                ("credential_kind".into(), "codex".into()),
                ("store_mode".into(), store_mode.into()),
                (
                    "selected_store".into(),
                    storage_telemetry::keyring_store(kind).as_ref().into(),
                ),
                ("actual_store".into(), actual.into()),
                ("operation".into(), operation.into()),
                ("secure_outcome".into(), secure.into()),
                ("outcome".into(), outcome.into()),
                ("fallback_reason".into(), reason.into()),
                ("secure_error".into(), error.into()),
                ("storage_phase".into(), "policy".into()),
                ("originator".into(), "none".into()),
            ]);
            if operation == "save" && secure == "error" {
                let (stage, detail) = if scenario == "edit_interrupted" {
                    ("document_edit", "interrupted")
                } else if scenario == "edit_rejected" {
                    ("document_edit", "already_exists")
                } else if scenario == "stale_grant" {
                    ("document_edit", "unknown")
                } else {
                    let stage = match kind {
                        AuthKeyringBackendKind::Direct if read_denied => "document_load",
                        AuthKeyringBackendKind::Direct => "keyring_write",
                        AuthKeyringBackendKind::Secrets => "keyring_load",
                    };
                    (
                        stage,
                        if scenario == "bad_encoding" {
                            "bad_encoding"
                        } else {
                            "access_denied"
                        },
                    )
                };
                tags.extend([
                    ("failure_stage".into(), stage.into()),
                    ("failure_reason".into(), detail.into()),
                ]);
            }
            if secure == "success" {
                let mut cleanup_tags = tags.clone();
                cleanup_tags.extend([
                    ("actual_store".into(), "file".into()),
                    ("operation".into(), "cleanup".into()),
                    ("secure_outcome".into(), "not_attempted".into()),
                    (
                        "outcome".into(),
                        if scenario == "cleanup_failed" {
                            "error"
                        } else {
                            "success"
                        }
                        .into(),
                    ),
                ]);
                *expected.entry(cleanup_tags).or_insert(0) += 1;
            }
            *expected.entry(tags).or_insert(0) += count;
        }
    }
    let snapshot = metrics.snapshot()?;
    let mut actual = Vec::new();
    let mut durations = Vec::new();
    for metric in snapshot
        .scope_metrics()
        .flat_map(opentelemetry_sdk::metrics::data::ScopeMetrics::metrics)
    {
        if metric.name() == "codex.auth_storage.operation"
            && let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data()
        {
            for point in sum.data_points() {
                let tags: BTreeMap<String, String> = point
                    .attributes()
                    .map(|a| (a.key.to_string(), a.value.to_string()))
                    .collect();
                actual.push((point.value(), tags));
            }
        }
        if metric.name() == "codex.auth_storage.duration"
            && let AggregatedMetrics::F64(MetricData::Histogram(histogram)) = metric.data()
        {
            for point in histogram.data_points() {
                let tags = point
                    .attributes()
                    .map(|a| (a.key.to_string(), a.value.to_string()))
                    .collect::<BTreeMap<_, _>>();
                durations.push((point.count(), tags));
            }
        }
    }
    let mut expected: Vec<_> = expected
        .into_iter()
        .map(|(tags, count)| (count, tags))
        .collect();
    actual.sort();
    durations.sort();
    expected.sort();
    assert_eq!(actual, expected);
    assert_eq!(durations, expected);
    metrics.shutdown()?;
    Ok(())
}

#[test]
fn auto_auth_storage_load_prefers_keyring_value() -> anyhow::Result<()> {
    let codex_home = tempdir()?;
    let mock_keyring = MockKeyringStore::default();
    let storage = AutoAuthStorage::new(
        codex_home.path().to_path_buf(),
        Arc::new(mock_keyring.clone()),
        AuthKeyringBackendKind::Secrets,
    );
    let keyring_auth = auth_with_prefix("keyring");
    seed_secrets_backend_with_auth(&mock_keyring, codex_home.path(), &keyring_auth)?;

    let file_auth = auth_with_prefix("file");
    storage.file_storage.save(&file_auth)?;

    let loaded = storage.load()?;
    assert_eq!(loaded, Some(keyring_auth));
    Ok(())
}

#[test]
fn auto_auth_storage_load_uses_file_when_keyring_empty() -> anyhow::Result<()> {
    let codex_home = tempdir()?;
    let mock_keyring = MockKeyringStore::default();
    let storage = AutoAuthStorage::new(
        codex_home.path().to_path_buf(),
        Arc::new(mock_keyring),
        AuthKeyringBackendKind::Secrets,
    );

    let expected = auth_with_prefix("file-only");
    storage.file_storage.save(&expected)?;

    let loaded = storage.load()?;
    assert_eq!(loaded, Some(expected));
    Ok(())
}

#[test]
fn auto_auth_storage_load_falls_back_when_keyring_errors() -> anyhow::Result<()> {
    let codex_home = tempdir()?;
    let mock_keyring = MockKeyringStore::default();
    let storage = AutoAuthStorage::new(
        codex_home.path().to_path_buf(),
        Arc::new(mock_keyring.clone()),
        AuthKeyringBackendKind::Secrets,
    );
    let key = compute_keyring_account(codex_home.path(), LocalSecretsNamespace::CodexAuth);

    let encrypted = auth_with_prefix("encrypted");
    seed_secrets_backend_with_auth(&mock_keyring, codex_home.path(), &encrypted)?;
    assert_eq!(storage.load()?, Some(encrypted.clone()));
    mock_keyring.set_error(&key, KeyringError::Invalid("error".into(), "load".into()));

    let expected = auth_with_prefix("fallback");
    storage.file_storage.save(&expected)?;

    let loaded = storage.load()?;
    assert_eq!(loaded, Some(expected.clone()));
    mock_keyring.set_error(&key, KeyringError::Invalid("error".into(), "load".into()));
    assert!(storage.load_account_grant().is_err());
    assert_eq!(storage.load()?, Some(encrypted.clone()));
    assert_eq!(storage.file_storage.load()?, Some(expected.clone()));
    mock_keyring.set_error(&key, KeyringError::Invalid("error".into(), "load".into()));
    let refreshed_fallback = auth_with_prefix("refreshed-fallback");
    storage.compare_and_save(
        &expected,
        &refreshed_fallback,
        /*preserve_sessions*/ false,
    )?;
    // Recovery must not promote the fallback over an unread keyring generation.
    assert_eq!(storage.load()?, Some(encrypted));
    assert_eq!(storage.file_storage.load()?, Some(refreshed_fallback));

    // A recovered keyring may contain a newer generation than the fallback.
    // Never overwrite it with a response obtained using the fallback token.
    let mut previous = auth_with_prefix("same-login");
    previous.auth_mode = Some(AuthMode::Chatgpt);
    previous.openai_api_key = None;
    let backend = storage_commit::wrap(
        Arc::new(storage.clone()),
        codex_home.path().to_path_buf(),
        AuthCredentialsStoreMode::Auto,
    );
    for recover_before_persist in [false, true] {
        seed_secrets_backend_with_auth(&mock_keyring, codex_home.path(), &previous)?;
        let mut cached = previous.clone();
        if recover_before_persist {
            let tokens = cached.tokens.as_mut().context("fallback account tokens")?;
            tokens.access_token = "fallback-access".into();
            tokens.refresh_token = "fallback-refresh".into();
        }
        storage.file_storage.save(&cached)?;
        mock_keyring.set_error(&key, KeyringError::Invalid("error".into(), "load".into()));
        if recover_before_persist {
            assert_eq!(storage.load()?, Some(cached.clone()));
        }
        let refreshed = crate::auth::manager::persist_tokens(
            &backend,
            cached.tokens.as_ref().context("stored account tokens")?,
            /*provenance*/ None,
            /*id_token*/ None,
            Some("rotated-access".into()),
            Some("rotated-refresh".into()),
        );
        if recover_before_persist {
            assert!(refreshed.is_err());
            assert_eq!(storage.load()?, Some(previous.clone()));
            assert_eq!(storage.file_storage.load()?, Some(cached));
        } else {
            // Matching keyring and fallback generations can safely commit.
            let refreshed = refreshed?;
            assert_eq!(storage.load()?, Some(refreshed.clone()));
            assert_keyring_saved_auth_and_removed_fallback(
                &mock_keyring,
                codex_home.path(),
                &refreshed,
            )?;
        }
    }

    // Once the selected source is stable, a fresh exchange can commit normally.
    let refreshed = crate::auth::manager::persist_tokens(
        &backend,
        previous.tokens.as_ref().context("stored account tokens")?,
        /*provenance*/ None,
        /*id_token*/ None,
        Some("rotated-access".into()),
        Some("rotated-refresh".into()),
    )?;
    let tokens = refreshed
        .tokens
        .as_ref()
        .context("refreshed account tokens")?;
    assert_eq!(tokens.access_token, "rotated-access");
    assert_eq!(tokens.refresh_token, "rotated-refresh");
    assert_eq!(storage.load()?, Some(refreshed.clone()));
    assert_keyring_saved_auth_and_removed_fallback(&mock_keyring, codex_home.path(), &refreshed)?;
    // An absent fallback must not select a plaintext destination for cached credentials.
    storage.file_storage.delete()?;
    mock_keyring.set_error(&key, KeyringError::Invalid("error".into(), "load".into()));
    assert_eq!(storage.load()?, None);
    storage.save(&auth_with_prefix("cached"))?;
    assert_keyring_saved_auth_and_removed_fallback(
        &mock_keyring,
        codex_home.path(),
        &auth_with_prefix("cached"),
    )?;
    Ok(())
}

#[test]
fn auto_auth_storage_refresh_preserves_fallback_when_keyring_stays_unreadable() -> anyhow::Result<()>
{
    let home = tempdir()?;
    let keyring = MockKeyringStore::default();
    let key = compute_store_key(home.path())?;
    // A malformed entry keeps every keyring read failing, while writes would
    // succeed. Reuse the keyring mock without a one-shot failure that recovers.
    keyring.save(KEYRING_SERVICE, &key, "unreadable credential document")?;
    let storage = create_auth_storage_with_store(
        home.path().to_path_buf(),
        AuthCredentialsStoreMode::Auto,
        Arc::new(keyring.clone()),
        AuthKeyringBackendKind::Direct,
    );
    let file = FileAuthStorage::new(home.path().to_path_buf());
    let mut previous = auth_with_prefix("fallback");
    previous.auth_mode = Some(AuthMode::Chatgpt);
    previous.openai_api_key = None;
    file.save(&previous)?;
    let previous_tokens = previous.tokens.as_ref().context("fallback tokens")?;
    let refreshed = crate::auth::manager::persist_tokens(
        &storage,
        previous_tokens,
        /*provenance*/ None,
        /*id_token*/ None,
        Some("rotated-access".into()),
        Some("rotated-refresh".into()),
    )?;
    assert_eq!(
        refreshed.tokens,
        Some(TokenData {
            access_token: "rotated-access".into(),
            refresh_token: "rotated-refresh".into(),
            ..previous_tokens.clone()
        })
    );
    assert_eq!(storage.load()?, Some(refreshed.clone()));
    assert_eq!(file.load()?, Some(refreshed.clone()));

    // Fallback commits must still reject stale generations and logout.
    assert!(storage.compare_and_save(&previous, &refreshed).is_err());
    assert_eq!(file.load()?, Some(refreshed.clone()));
    file.delete()?;
    assert!(storage.compare_and_save(&refreshed, &previous).is_err());
    assert_eq!(file.load()?, None);
    assert_eq!(
        keyring.saved_value(&key),
        Some("unreadable credential document".into())
    );
    Ok(())
}

#[test]
fn auto_auth_storage_save_prefers_keyring() -> anyhow::Result<()> {
    let codex_home = tempdir()?;
    let mock_keyring = MockKeyringStore::default();
    let storage = AutoAuthStorage::new(
        codex_home.path().to_path_buf(),
        Arc::new(mock_keyring.clone()),
        AuthKeyringBackendKind::Secrets,
    );
    let stale = auth_with_prefix("stale");
    storage.file_storage.save(&stale)?;

    let expected = auth_with_prefix("to-save");
    storage.save(&expected)?;

    assert_keyring_saved_auth_and_removed_fallback(&mock_keyring, codex_home.path(), &expected)?;
    Ok(())
}

#[test]
fn auto_auth_storage_save_falls_back_when_keyring_errors() -> anyhow::Result<()> {
    let codex_home = tempdir()?;
    let mock_keyring = MockKeyringStore::default();
    let storage = AutoAuthStorage::new(
        codex_home.path().to_path_buf(),
        Arc::new(mock_keyring.clone()),
        AuthKeyringBackendKind::Secrets,
    );
    let key = compute_keyring_account(codex_home.path(), LocalSecretsNamespace::CodexAuth);
    mock_keyring.set_error(&key, KeyringError::Invalid("error".into(), "save".into()));

    let auth = auth_with_prefix("fallback");
    storage.save(&auth)?;

    let auth_file = get_auth_file(codex_home.path());
    assert!(
        auth_file.exists(),
        "fallback auth.json should be created when keyring save fails"
    );
    let saved = storage
        .file_storage
        .load()?
        .context("fallback auth should exist")?;
    assert_eq!(saved, auth);
    assert!(
        mock_keyring.saved_value(&key).is_none(),
        "keyring should not contain value when save fails"
    );
    Ok(())
}

#[test]
fn auto_auth_storage_delete_removes_keyring_and_file() -> anyhow::Result<()> {
    let codex_home = tempdir()?;
    let mock_keyring = MockKeyringStore::default();
    let storage = AutoAuthStorage::new(
        codex_home.path().to_path_buf(),
        Arc::new(mock_keyring.clone()),
        AuthKeyringBackendKind::Secrets,
    );
    let auth = auth_with_prefix("to-delete");
    let auth_file = seed_secrets_backend_and_fallback_auth_file_for_delete(
        &mock_keyring,
        codex_home.path(),
        &auth,
    )?;

    let removed = storage.delete()?;

    assert!(removed, "delete should report removal");
    assert_eq!(storage.load()?, None, "encrypted auth should be removed");
    assert!(
        !auth_file.exists(),
        "fallback auth.json should be removed after delete"
    );
    Ok(())
}

#[test]
fn direct_keyring_auth_storage_saves_legacy_keyring_entry() -> anyhow::Result<()> {
    let codex_home = tempdir()?;
    let mock_keyring = MockKeyringStore::default();
    let storage = DirectKeyringAuthStorage::new(
        codex_home.path().to_path_buf(),
        Arc::new(mock_keyring.clone()),
        AuthCredentialsStoreMode::Keyring,
    );
    let auth_file = get_auth_file(codex_home.path());
    std::fs::write(&auth_file, "stale")?;
    let auth = auth_with_prefix("direct");

    storage.save(&auth)?;

    let legacy_key = compute_store_key(codex_home.path())?;
    let saved_value = mock_keyring
        .saved_value(&legacy_key)
        .context("direct keyring auth entry should exist")?;
    assert_eq!(saved_value, serde_json::to_string(&auth)?);
    assert!(!encrypted_auth_file(codex_home.path()).exists());
    assert!(
        !auth_file.exists(),
        "fallback auth.json should be removed after keyring save"
    );
    assert_eq!(storage.load()?, Some(auth));
    Ok(())
}

#[test]
fn secrets_keyring_auth_storage_save_persists_and_removes_fallback_file() -> anyhow::Result<()> {
    let codex_home = tempdir()?;
    let mock_keyring = MockKeyringStore::default();
    let storage = SecretsKeyringAuthStorage::new(
        codex_home.path().to_path_buf(),
        Arc::new(mock_keyring.clone()),
        AuthCredentialsStoreMode::Keyring,
    );
    let auth_file = get_auth_file(codex_home.path());
    std::fs::write(&auth_file, "stale")?;
    let auth = AuthDotJson {
        auth_mode: Some(AuthMode::Chatgpt),
        openai_api_key: None,
        tokens: Some(TokenData {
            id_token: Default::default(),
            access_token: "access".to_string(),
            refresh_token: "refresh".to_string(),
            oauth_provenance: None,
            login_owner_id: None,
            account_id: Some("account".to_string()),
        }),
        last_refresh: Some(Utc::now()),
        agent_identity: None,
        personal_access_token: None,
        bedrock_api_key: None,
        bedrock_access_keys: None,
    };

    storage.save(&auth)?;

    assert_keyring_saved_auth_and_removed_fallback(&mock_keyring, codex_home.path(), &auth)?;
    Ok(())
}
