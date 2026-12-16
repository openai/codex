use chrono::DateTime;
use chrono::Utc;
use codex_otel::auth_storage::Operation;
use codex_otel::auth_storage::StorageTelemetry;
use codex_otel::auth_storage::Store;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;
use std::collections::HashMap;
use std::fmt::Debug;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use tracing::warn;

mod saved_sessions;
pub(super) use saved_sessions::AuthDocument;
pub(super) use saved_sessions::DocumentEdit;
pub use saved_sessions::SavedSessionMetadata;
pub use saved_sessions::SavedWorkspace;
pub(super) use saved_sessions::missing_login;
pub(super) use saved_sessions::replace_grant;

#[path = "storage_error.rs"]
mod storage_error;

#[path = "storage_file.rs"]
mod storage_file;

#[path = "storage_commit.rs"]
mod storage_commit;
pub(super) use storage_commit::CommittedStorage;
pub use storage_commit::SavedAccountPolicy;

#[path = "storage_telemetry.rs"]
mod storage_telemetry;

use super::BedrockAccessKeysAuth;
use super::BedrockApiKeyAuth;
use crate::token_data::TokenData;
use codex_agent_identity::AgentIdentityJwtClaims;
use codex_agent_identity::decode_agent_identity_jwt;
use codex_config::types::AuthCredentialsStoreMode;
pub use codex_config::types::AuthKeyringBackendKind;
use codex_keyring_store::DefaultKeyringStore;
use codex_keyring_store::KeyringStore;
use codex_protocol::account::PlanType as AccountPlanType;
use codex_protocol::auth::AuthMode;
use codex_secrets::LocalSecretsNamespace;
use codex_secrets::SecretName;
use codex_secrets::SecretScope;
use codex_secrets::SecretsBackendKind;
use codex_secrets::SecretsManager;
use once_cell::sync::Lazy;

/// Expected structure for $CODEX_HOME/auth.json.
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
pub struct AuthDotJson {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_mode: Option<AuthMode>,

    #[serde(rename = "OPENAI_API_KEY")]
    pub openai_api_key: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<TokenData>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_refresh: Option<DateTime<Utc>>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_identity: Option<AgentIdentityStorage>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub personal_access_token: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bedrock_api_key: Option<BedrockApiKeyAuth>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bedrock_access_keys: Option<BedrockAccessKeysAuth>,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(untagged)]
pub enum AgentIdentityStorage {
    Jwt(String),
    Record(AgentIdentityAuthRecord),
}

impl AgentIdentityStorage {
    pub fn has_auth_material(&self) -> bool {
        match self {
            Self::Jwt(jwt) => !jwt.trim().is_empty(),
            Self::Record(record) => {
                !record.agent_runtime_id.trim().is_empty()
                    && !record.agent_private_key.trim().is_empty()
            }
        }
    }

    pub(crate) fn as_record(&self) -> Option<&AgentIdentityAuthRecord> {
        match self {
            Self::Jwt(_) => None,
            Self::Record(record) => Some(record),
        }
    }
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Eq)]
pub struct AgentIdentityAuthRecord {
    pub agent_runtime_id: String,
    pub agent_private_key: String,
    pub account_id: String,
    pub chatgpt_user_id: String,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_non_empty_string",
        serialize_with = "serialize_optional_string_as_empty"
    )]
    pub email: Option<String>,
    pub plan_type: AccountPlanType,
    pub chatgpt_account_is_fedramp: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
}

fn deserialize_optional_non_empty_string<'de, D>(
    deserializer: D,
) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer).map(|value| value.filter(|value| !value.is_empty()))
}

fn serialize_optional_string_as_empty<S>(
    value: &Option<String>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    value.as_deref().unwrap_or_default().serialize(serializer)
}

impl AgentIdentityAuthRecord {
    pub(crate) fn from_agent_identity_jwt(jwt: &str) -> std::io::Result<Self> {
        let claims = decode_agent_identity_jwt(jwt, /*jwks*/ None).map_err(|error| {
            storage_error::with_context("failed to decode agent identity JWT", error)
        })?;

        Ok(claims.into())
    }
}

impl From<AgentIdentityJwtClaims> for AgentIdentityAuthRecord {
    fn from(claims: AgentIdentityJwtClaims) -> Self {
        Self {
            agent_runtime_id: claims.agent_runtime_id,
            agent_private_key: claims.agent_private_key,
            account_id: claims.account_id,
            chatgpt_user_id: claims.chatgpt_user_id,
            email: claims.email,
            plan_type: claims.plan_type.into(),
            chatgpt_account_is_fedramp: claims.chatgpt_account_is_fedramp,
            task_id: None,
        }
    }
}

pub(super) fn get_auth_file(codex_home: &Path) -> PathBuf {
    codex_home.join("auth.json")
}

pub(super) fn delete_file_if_exists(codex_home: &Path) -> std::io::Result<bool> {
    let auth_file = get_auth_file(codex_home);
    match std::fs::remove_file(&auth_file) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

// Protect in-process read-modify-write commits, never network requests.
static AUTH_STORAGE_COMMIT: Mutex<()> = Mutex::new(());

pub(super) fn auth_storage_commit_guard() -> std::io::Result<std::sync::MutexGuard<'static, ()>> {
    AUTH_STORAGE_COMMIT
        .lock()
        .map_err(|_| std::io::Error::other("Auth storage commit lock is unavailable."))
}

pub(super) trait AuthStorageBackend: Debug + Send + Sync {
    fn persistent_home(&self) -> Option<&Path> {
        None
    }

    /// Serialize the whole read/modify/write across managers and processes.
    fn lock_for_write(
        &self,
    ) -> std::io::Result<(std::sync::MutexGuard<'static, ()>, Option<File>)> {
        let guard = auth_storage_commit_guard()?;
        let file = if let Some(home) = self.persistent_home() {
            std::fs::create_dir_all(home)?;
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(home.join("auth.lock"))?;
            file.lock()?;
            Some(file)
        } else {
            None
        };
        Ok((guard, file))
    }

    fn load(&self) -> std::io::Result<Option<AuthDotJson>>;
    fn load_active(&self, enabled: bool) -> std::io::Result<Option<AuthDotJson>> {
        if enabled {
            Ok(self.load_document()?.map(|doc| doc.active.auth))
        } else {
            self.load()
        }
    }
    /// An unavailable keyring cannot authorize using an older fallback record.
    fn load_account_grant(&self) -> std::io::Result<Option<AuthDotJson>> {
        self.load()
    }
    fn save(&self, auth: &AuthDotJson) -> std::io::Result<()>;
    fn load_document(&self) -> std::io::Result<Option<AuthDocument>> {
        Ok(self.load()?.map(AuthDocument::single))
    }
    /// An explicit sign-in can replace malformed credentials. Other read failures abort the save.
    fn load_document_for_sign_in(&self) -> std::io::Result<Option<AuthDocument>> {
        self.load_document()
    }
    fn save_linked(&self, _document: &AuthDocument) -> std::io::Result<()> {
        Err(std::io::Error::other(
            "Saved accounts require persistent storage",
        ))
    }
    fn write_back(&self, doc: &AuthDocument) -> std::io::Result<()> {
        if doc.other_sessions.is_empty() {
            self.save(&doc.active.auth)
        } else {
            self.save_linked(doc)
        }
    }
    fn edit_document(&self, edit: &mut DocumentEdit<'_>) -> std::io::Result<()> {
        let mut document = self.load_document()?;
        edit(&mut document)?;
        match document {
            Some(document) => self.write_back(&document),
            None => self.delete().map(|_| ()),
        }
    }
    fn load_sessions(&self, enabled: bool) -> std::io::Result<Option<AuthDocument>> {
        if enabled {
            self.load_document()
        } else {
            Ok(self.load_account_grant()?.map(AuthDocument::single))
        }
    }
    fn compare_and_save(
        &self,
        expected: &AuthDotJson,
        auth: &AuthDotJson,
        preserve_sessions: bool,
    ) -> std::io::Result<()> {
        if preserve_sessions {
            return self.edit_document(&mut |document| replace_grant(document, expected, auth));
        }
        if self.load_account_grant()?.as_ref() != Some(expected) {
            return Err(std::io::Error::other(
                "Credentials changed before refresh commit.",
            ));
        }
        self.save(auth)
    }
    fn delete_for_logout(&self, grants: Option<&mut Vec<AuthDotJson>>) -> std::io::Result<bool>;
    fn delete(&self) -> std::io::Result<bool> {
        self.delete_for_logout(/*grants*/ None)
    }
}

// Each physical store contributes grants only after its own deletion succeeds.
// Decode credentials separately so damaged session metadata cannot prevent revocation.
fn remove_record(
    grants: Option<&mut Vec<AuthDotJson>>,
    read: impl FnOnce() -> std::io::Result<Option<serde_json::Value>>,
    delete: impl FnOnce() -> std::io::Result<bool>,
) -> std::io::Result<bool> {
    let Some(grants) = grants else {
        return delete();
    };
    let record = read().unwrap_or_else(|_| {
        tracing::warn!("Could not read stored grants for logout revocation");
        None
    });
    let removed = delete()?;
    if removed && let Some(mut record) = record {
        let others = record
            .as_object_mut()
            .and_then(|obj| obj.remove("other_sessions"));
        let root = serde_json::from_value::<AuthDotJson>(record);
        if let Ok(auth) = root {
            if auth.resolved_mode() != AuthMode::Chatgpt {
                return Ok(removed);
            }
            super::revoke::collect_logout_grant(grants, &auth);
        }
        if let Some(serde_json::Value::Array(others)) = others {
            for login in others {
                if let Ok(auth) = serde_json::from_value(login) {
                    super::revoke::collect_logout_grant(grants, &auth);
                }
            }
        }
    }
    Ok(removed)
}

#[derive(Clone, Debug)]
pub(super) struct FileAuthStorage {
    codex_home: PathBuf,
}

impl FileAuthStorage {
    pub(super) fn new(codex_home: PathBuf) -> Self {
        Self { codex_home }
    }

    /// Attempt to read and parse the `auth.json` file in the given `CODEX_HOME` directory.
    fn read_record<T: serde::de::DeserializeOwned>(&self, auth_file: &Path) -> std::io::Result<T> {
        let mut file = File::open(auth_file)?;
        let mut contents = String::new();
        file.read_to_string(&mut contents)?;
        let auth_dot_json: T = serde_json::from_str(&contents).map_err(|err| {
            storage_error::invalid_json("failed to deserialize CLI auth from file", err)
        })?;

        Ok(auth_dot_json)
    }
}

impl FileAuthStorage {
    #[cfg(test)]
    pub(super) fn try_read_auth_json(&self, path: &Path) -> std::io::Result<AuthDotJson> {
        self.read_record(path)
    }

    fn read<T: serde::de::DeserializeOwned>(&self) -> std::io::Result<Option<T>> {
        let auth_file = get_auth_file(&self.codex_home);
        let auth_dot_json = match self.read_record(&auth_file) {
            Ok(auth) => auth,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        Ok(Some(auth_dot_json))
    }

    fn write(&self, auth_dot_json: &impl Serialize) -> std::io::Result<()> {
        let auth_file = storage_file::resolve_auth_file(get_auth_file(&self.codex_home))?;
        let parent = auth_file
            .parent()
            .ok_or_else(|| std::io::Error::other("auth file has no parent"))?;
        std::fs::create_dir_all(parent)?;
        let json_data = serde_json::to_string_pretty(auth_dot_json)?;
        storage_file::check_replaceable(&auth_file)?;
        // tempfile creates a private (0600 on Unix) file in the same filesystem.
        // Readers see the complete old or new document, never a truncated auth.json.
        let mut replacement = storage_file::replacement(&auth_file)?;
        replacement.write_all(json_data.as_bytes())?;
        replacement.as_file().sync_all()?;
        // Clear Windows' temporary attribute, then restore cleanup protection.
        // std::fs::rename can replace a file held open by a reader on Windows;
        // tempfile::persist only uses MoveFileExW, which rejects that case.
        let (_file, path) = replacement.keep().map_err(|error| error.error)?;
        let mut path = tempfile::TempPath::try_from_path(path)?;
        std::fs::rename(&path, auth_file)?;
        path.disable_cleanup(/*disable_cleanup*/ true);
        Ok(())
    }
}

impl AuthStorageBackend for FileAuthStorage {
    fn persistent_home(&self) -> Option<&Path> {
        Some(&self.codex_home)
    }

    fn load(&self) -> std::io::Result<Option<AuthDotJson>> {
        self.read()
    }

    fn load_document(&self) -> std::io::Result<Option<AuthDocument>> {
        self.read()
    }

    fn save(&self, auth: &AuthDotJson) -> std::io::Result<()> {
        self.write(auth)
    }

    fn save_linked(&self, document: &AuthDocument) -> std::io::Result<()> {
        self.write(document)
    }

    fn delete_for_logout(&self, grants: Option<&mut Vec<AuthDotJson>>) -> std::io::Result<bool> {
        remove_record(
            grants,
            || self.read(),
            || delete_file_if_exists(&self.codex_home),
        )
    }
}

static CODEX_AUTH_SECRET_NAME: Lazy<SecretName> =
    Lazy::new(|| match SecretName::new("CODEX_AUTH") {
        Ok(name) => name,
        Err(err) => unreachable!("CODEX_AUTH should be a valid secret name: {err}"),
    });
const KEYRING_SERVICE: &str = "Codex Auth";

// turns codex_home path into a stable, short key string
fn compute_store_key(codex_home: &Path) -> std::io::Result<String> {
    let canonical = codex_home
        .canonicalize()
        .unwrap_or_else(|_| codex_home.to_path_buf());
    let path_str = canonical.to_string_lossy();
    let mut hasher = Sha256::new();
    hasher.update(path_str.as_bytes());
    let digest = hasher.finalize();
    let hex = format!("{digest:x}");
    let truncated = hex.get(..16).unwrap_or(&hex);
    Ok(format!("cli|{truncated}"))
}

#[derive(Clone, Debug)]
struct DirectKeyringAuthStorage {
    codex_home: PathBuf,
    mode: AuthCredentialsStoreMode,
    keyring_store: Arc<dyn KeyringStore>,
}

impl DirectKeyringAuthStorage {
    fn new(
        codex_home: PathBuf,
        keyring_store: Arc<dyn KeyringStore>,
        mode: AuthCredentialsStoreMode,
    ) -> Self {
        Self {
            codex_home,
            keyring_store,
            mode,
        }
    }

    fn load_from_keyring<T: serde::de::DeserializeOwned>(
        &self,
        key: &str,
    ) -> std::io::Result<Option<T>> {
        match self
            .keyring_store
            .load(KEYRING_SERVICE, key)
            .map_err(std::io::Error::from)
            .map_err(|error| {
                storage_error::with_context("failed to load CLI auth from keyring", error)
            })? {
            Some(serialized) => serde_json::from_str(&serialized).map(Some).map_err(|err| {
                storage_error::invalid_json("failed to deserialize CLI auth from keyring", err)
            }),
            None => Ok(None),
        }
    }

    fn save_to_keyring(&self, key: &str, value: &str) -> std::io::Result<()> {
        self.keyring_store
            .save(KEYRING_SERVICE, key, value)
            .map_err(std::io::Error::from)
            .map_err(|error| {
                let error =
                    storage_error::with_context("failed to write OAuth tokens to keyring", error);
                if self.mode == AuthCredentialsStoreMode::Keyring {
                    warn!("{error}");
                }
                error
            })
    }
}

impl DirectKeyringAuthStorage {
    fn read<T: serde::de::DeserializeOwned>(&self) -> std::io::Result<Option<T>> {
        let key = compute_store_key(&self.codex_home)?;
        self.load_from_keyring(&key)
    }

    fn write(&self, auth: &impl Serialize) -> std::io::Result<()> {
        let key = compute_store_key(&self.codex_home)?;
        // Simpler error mapping per style: prefer method reference over closure
        let serialized = serde_json::to_string(auth).map_err(std::io::Error::other)?;
        self.save_to_keyring(&key, &serialized)?;
        let mut telemetry = storage_telemetry::telemetry(
            self.mode,
            AuthKeyringBackendKind::Direct,
            Operation::Cleanup,
        );
        let result = delete_file_if_exists(&self.codex_home);
        telemetry.record_delete_attempt(Store::File, &result);
        if let Err(err) = &result {
            warn!("failed to remove CLI auth fallback file: {err}");
        }
        drop(telemetry);
        Ok(())
    }
}

impl AuthStorageBackend for DirectKeyringAuthStorage {
    fn persistent_home(&self) -> Option<&Path> {
        Some(&self.codex_home)
    }

    fn load(&self) -> std::io::Result<Option<AuthDotJson>> {
        self.read()
    }

    fn load_document(&self) -> std::io::Result<Option<AuthDocument>> {
        self.read()
    }

    fn save(&self, auth: &AuthDotJson) -> std::io::Result<()> {
        self.write(auth)
    }

    fn save_linked(&self, document: &AuthDocument) -> std::io::Result<()> {
        self.write(document)
    }

    fn delete_for_logout(
        &self,
        mut grants: Option<&mut Vec<AuthDotJson>>,
    ) -> std::io::Result<bool> {
        let key = compute_store_key(&self.codex_home)?;
        let keyring_removed = remove_record(
            grants.as_deref_mut(),
            || self.read(),
            || {
                self.keyring_store
                    .delete(KEYRING_SERVICE, &key)
                    .map_err(std::io::Error::from)
                    .map_err(|error| {
                        storage_error::with_context("failed to delete auth from keyring", error)
                    })
            },
        )?;
        let file_removed =
            FileAuthStorage::new(self.codex_home.clone()).delete_for_logout(grants)?;
        Ok(keyring_removed || file_removed)
    }
}

#[derive(Clone)]
struct SecretsKeyringAuthStorage {
    codex_home: PathBuf,
    mode: AuthCredentialsStoreMode,
    direct_storage: DirectKeyringAuthStorage,
    secrets_manager: SecretsManager,
}

impl Debug for SecretsKeyringAuthStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretsKeyringAuthStorage")
            .field("codex_home", &self.codex_home)
            .finish_non_exhaustive()
    }
}

impl SecretsKeyringAuthStorage {
    fn new(
        codex_home: PathBuf,
        keyring_store: Arc<dyn KeyringStore>,
        mode: AuthCredentialsStoreMode,
    ) -> Self {
        let direct_storage =
            DirectKeyringAuthStorage::new(codex_home.clone(), Arc::clone(&keyring_store), mode);
        let secrets_manager = SecretsManager::new_with_keyring_store_and_namespace(
            codex_home.clone(),
            SecretsBackendKind::Local,
            keyring_store,
            LocalSecretsNamespace::CodexAuth,
        );
        Self {
            codex_home,
            mode,
            direct_storage,
            secrets_manager,
        }
    }
}

impl SecretsKeyringAuthStorage {
    fn read<T: serde::de::DeserializeOwned>(&self) -> std::io::Result<Option<T>> {
        match self
            .secrets_manager
            .get(&SecretScope::Global, &CODEX_AUTH_SECRET_NAME)
            .map_err(|error| {
                storage_error::with_context(
                    "failed to load CLI auth from encrypted auth storage",
                    error,
                )
            })? {
            Some(serialized) => serde_json::from_str(&serialized).map(Some).map_err(|err| {
                storage_error::invalid_json(
                    "failed to deserialize CLI auth from encrypted auth storage",
                    err,
                )
            }),
            None => Ok(None),
        }
    }

    fn write(&self, auth: &impl Serialize) -> std::io::Result<()> {
        let serialized = serde_json::to_string(auth).map_err(std::io::Error::other)?;
        self.secrets_manager
            .set(&SecretScope::Global, &CODEX_AUTH_SECRET_NAME, &serialized)
            .map_err(|error| {
                let error = storage_error::with_context(
                    "failed to write OAuth tokens to encrypted auth storage",
                    error,
                );
                if self.mode == AuthCredentialsStoreMode::Keyring {
                    warn!("{error}");
                }
                error
            })?;
        let mut telemetry = storage_telemetry::telemetry(
            self.mode,
            AuthKeyringBackendKind::Secrets,
            Operation::Cleanup,
        );
        let result = delete_file_if_exists(&self.codex_home);
        telemetry.record_delete_attempt(Store::File, &result);
        if let Err(err) = &result {
            warn!("failed to remove CLI auth fallback file: {err}");
        }
        drop(telemetry);
        Ok(())
    }
}

impl AuthStorageBackend for SecretsKeyringAuthStorage {
    fn persistent_home(&self) -> Option<&Path> {
        Some(&self.codex_home)
    }

    fn load(&self) -> std::io::Result<Option<AuthDotJson>> {
        self.read()
    }

    fn load_document(&self) -> std::io::Result<Option<AuthDocument>> {
        self.read()
    }

    fn save(&self, auth: &AuthDotJson) -> std::io::Result<()> {
        self.write(auth)
    }

    fn save_linked(&self, document: &AuthDocument) -> std::io::Result<()> {
        self.write(document)
    }

    fn delete_for_logout(
        &self,
        mut grants: Option<&mut Vec<AuthDotJson>>,
    ) -> std::io::Result<bool> {
        let keyring_removed = remove_record(
            grants.as_deref_mut(),
            || self.read(),
            || {
                self.secrets_manager
                    .delete(&SecretScope::Global, &CODEX_AUTH_SECRET_NAME)
                    .map_err(|error| {
                        storage_error::with_context(
                            "failed to delete auth from encrypted auth storage",
                            error,
                        )
                    })
            },
        )?;
        let direct_removed = self.direct_storage.delete_for_logout(grants)?;
        Ok(keyring_removed || direct_removed)
    }
}

#[derive(Clone, Debug)]
struct AutoAuthStorage {
    keyring_storage: Arc<dyn AuthStorageBackend>,
    file_storage: Arc<FileAuthStorage>,
    keyring_backend_kind: AuthKeyringBackendKind,
}

impl AutoAuthStorage {
    fn new(
        codex_home: PathBuf,
        keyring_store: Arc<dyn KeyringStore>,
        keyring_backend_kind: AuthKeyringBackendKind,
    ) -> Self {
        Self {
            keyring_storage: create_keyring_auth_storage(
                codex_home.clone(),
                keyring_store,
                keyring_backend_kind,
                AuthCredentialsStoreMode::Auto,
            ),
            file_storage: Arc::new(FileAuthStorage::new(codex_home)),
            keyring_backend_kind,
        }
    }

    fn save_telemetry(&self) -> StorageTelemetry {
        storage_telemetry::telemetry(
            AuthCredentialsStoreMode::Auto,
            self.keyring_backend_kind,
            Operation::Save,
        )
    }

    fn load_for_update(
        &self,
        telemetry: &mut StorageTelemetry,
    ) -> std::io::Result<Option<AuthDocument>> {
        self.keyring_storage.load_document().inspect_err(|error| {
            storage_telemetry::record_save_read_error(telemetry, self.keyring_backend_kind, error);
        })
    }

    fn record_edit_error(
        &self,
        telemetry: &mut StorageTelemetry,
        from_keyring: bool,
        error: &std::io::Error,
    ) {
        if from_keyring {
            let store = storage_telemetry::keyring_store(self.keyring_backend_kind);
            telemetry.record_save_attempt(store, &Err(error));
            let (stage, reason) = storage_error::save_failure(error, "document_edit");
            telemetry.record_save_failure(stage, reason);
        }
    }

    // Write back to the owner. A stale secure document would mask a file fallback.
    fn write_to_owner(
        &self,
        telemetry: &mut StorageTelemetry,
        from_keyring: bool,
        document: &AuthDocument,
    ) -> std::io::Result<()> {
        let secure_store = storage_telemetry::keyring_store(self.keyring_backend_kind);
        let (store, result) = if from_keyring {
            (secure_store, self.keyring_storage.write_back(document))
        } else {
            // Only a missing secure entry selects the file as the document owner.
            let missing: std::io::Result<Option<()>> = Ok(None);
            telemetry.record_load_attempt(secure_store, &missing);
            (Store::File, self.file_storage.write_back(document))
        };
        storage_telemetry::record_save_attempt(telemetry, store, &result);
        result
    }
}

impl AuthStorageBackend for AutoAuthStorage {
    fn persistent_home(&self) -> Option<&Path> {
        Some(&self.file_storage.codex_home)
    }

    fn load_account_grant(&self) -> std::io::Result<Option<AuthDotJson>> {
        match self.keyring_storage.load()? {
            Some(auth) => Ok(Some(auth)),
            None => self.file_storage.load(),
        }
    }

    fn load_document(&self) -> std::io::Result<Option<AuthDocument>> {
        match self.keyring_storage.load_document()? {
            Some(auth) => Ok(Some(auth)),
            None => self.file_storage.load_document(),
        }
    }

    fn load_document_for_sign_in(&self) -> std::io::Result<Option<AuthDocument>> {
        match storage_telemetry::load_for_sign_in(
            self.keyring_storage.as_ref(),
            AuthCredentialsStoreMode::Auto,
            self.keyring_backend_kind,
        )? {
            Some(doc) => Ok(Some(doc)),
            None => self.file_storage.load_document(),
        }
    }

    fn save(&self, auth: &AuthDotJson) -> std::io::Result<()> {
        let mut telemetry = self.save_telemetry();
        let result = self.keyring_storage.save(auth);
        storage_telemetry::record_save_attempt(
            &mut telemetry,
            storage_telemetry::keyring_store(self.keyring_backend_kind),
            &result,
        );
        match result {
            Ok(()) => Ok(()),
            Err(err) => {
                warn!("failed to save auth to keyring, falling back to file storage: {err}");
                let result = self.file_storage.save(auth);
                telemetry.record_save_attempt(Store::File, &result);
                result
            }
        }
    }

    fn compare_and_save(
        &self,
        expected: &AuthDotJson,
        auth: &AuthDotJson,
        preserve_sessions: bool,
    ) -> std::io::Result<()> {
        let mut telemetry = self.save_telemetry();
        let keyring_auth = self.keyring_storage.load_sessions(preserve_sessions);
        let from_keyring = matches!(&keyring_auth, Ok(Some(_)));
        let current = match keyring_auth {
            Ok(Some(current)) => Some(current),
            Ok(None) => self.file_storage.load_sessions(preserve_sessions)?,
            Err(ref error) => {
                // Preserve refreshed fallback tokens without writing to a keyring
                // whose current generation we could not read, even if it recovers.
                storage_telemetry::record_save_read_error(
                    &mut telemetry,
                    self.keyring_backend_kind,
                    error,
                );
                let result = self
                    .file_storage
                    .compare_and_save(expected, auth, preserve_sessions);
                telemetry.record_save_attempt(Store::File, &result);
                return result;
            }
        };
        let mut current = current;
        replace_grant(&mut current, expected, auth).inspect_err(|error| {
            self.record_edit_error(&mut telemetry, from_keyring, error);
        })?;
        let document = current.as_ref().ok_or_else(missing_login)?;
        if document.other_sessions.is_empty() {
            self.save(auth)
        } else {
            self.write_to_owner(&mut telemetry, from_keyring, document)
        }
    }

    fn edit_document(&self, edit: &mut DocumentEdit<'_>) -> std::io::Result<()> {
        let mut telemetry = self.save_telemetry();
        let mut document = self.load_for_update(&mut telemetry)?;
        let from_keyring = document.is_some();
        if !from_keyring {
            document = self.file_storage.load_document()?;
        }
        edit(&mut document).inspect_err(|error| {
            self.record_edit_error(&mut telemetry, from_keyring, error);
        })?;
        match document {
            Some(document) => self.write_to_owner(&mut telemetry, from_keyring, &document),
            None => self.delete().map(|_| ()),
        }
    }

    fn load(&self) -> std::io::Result<Option<AuthDotJson>> {
        self.load_active(/*enabled*/ false)
    }

    fn load_active(&self, enabled: bool) -> std::io::Result<Option<AuthDotJson>> {
        let mut telemetry = storage_telemetry::telemetry(
            AuthCredentialsStoreMode::Auto,
            self.keyring_backend_kind,
            Operation::Load,
        );
        let result = self.keyring_storage.load_active(enabled);
        telemetry.record_load_attempt(
            storage_telemetry::keyring_store(self.keyring_backend_kind),
            &result,
        );
        match result {
            Ok(Some(auth)) => Ok(Some(auth)),
            Ok(None) => {
                let result = self.file_storage.load_active(enabled);
                telemetry.record_load_attempt(Store::File, &result);
                result
            }
            Err(err) => {
                warn!("failed to load CLI auth from keyring, falling back to file storage: {err}");
                telemetry.record_secure_error(&err);
                let result = self.file_storage.load_active(enabled);
                telemetry.record_load_attempt(Store::File, &result);
                result
            }
        }
    }

    fn save_linked(&self, document: &AuthDocument) -> std::io::Result<()> {
        let mut telemetry = self.save_telemetry();
        let from_keyring = self.load_for_update(&mut telemetry)?.is_some();
        self.write_to_owner(&mut telemetry, from_keyring, document)
    }

    fn delete_for_logout(&self, grants: Option<&mut Vec<AuthDotJson>>) -> std::io::Result<bool> {
        // Keyring storage will delete from disk as well
        let mut telemetry = storage_telemetry::telemetry(
            AuthCredentialsStoreMode::Auto,
            self.keyring_backend_kind,
            Operation::Delete,
        );
        let result = self.keyring_storage.delete_for_logout(grants);
        telemetry.record_delete_attempt(Store::Multiple, &result);
        result
    }
}

// A global in-memory store for mapping codex_home -> AuthDotJson.
static EPHEMERAL_AUTH_STORE: Lazy<Mutex<HashMap<String, AuthDotJson>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

#[derive(Clone, Debug)]
struct EphemeralAuthStorage {
    codex_home: PathBuf,
}

impl EphemeralAuthStorage {
    fn new(codex_home: PathBuf) -> Self {
        Self { codex_home }
    }

    fn with_store<F, T>(&self, action: F) -> std::io::Result<T>
    where
        F: FnOnce(&mut HashMap<String, AuthDotJson>, String) -> std::io::Result<T>,
    {
        let key = compute_store_key(&self.codex_home)?;
        let mut store = EPHEMERAL_AUTH_STORE
            .lock()
            .map_err(|_| std::io::Error::other("failed to lock ephemeral auth storage"))?;
        action(&mut store, key)
    }
}

impl AuthStorageBackend for EphemeralAuthStorage {
    fn load(&self) -> std::io::Result<Option<AuthDotJson>> {
        self.with_store(|store, key| Ok(store.get(&key).cloned()))
    }

    fn save(&self, auth: &AuthDotJson) -> std::io::Result<()> {
        self.with_store(|store, key| {
            store.insert(key, auth.clone());
            Ok(())
        })
    }

    fn delete_for_logout(&self, grants: Option<&mut Vec<AuthDotJson>>) -> std::io::Result<bool> {
        self.with_store(|store, key| {
            let Some(auth) = store.remove(&key) else {
                return Ok(false);
            };
            if let Some(grants) = grants {
                super::revoke::collect_logout_grant(grants, &auth);
            }
            Ok(true)
        })
    }
}

pub(super) fn create_auth_storage(
    codex_home: PathBuf,
    mode: AuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
) -> Arc<CommittedStorage> {
    let keyring_store: Arc<dyn KeyringStore> = Arc::new(DefaultKeyringStore);
    create_auth_storage_with_store(codex_home, mode, keyring_store, keyring_backend_kind)
}

fn create_auth_storage_with_store(
    codex_home: PathBuf,
    mode: AuthCredentialsStoreMode,
    keyring_store: Arc<dyn KeyringStore>,
    keyring_backend_kind: AuthKeyringBackendKind,
) -> Arc<CommittedStorage> {
    let commit_home = codex_home.clone();
    let storage: Arc<dyn AuthStorageBackend> = match mode {
        AuthCredentialsStoreMode::File => Arc::new(FileAuthStorage::new(codex_home)),
        AuthCredentialsStoreMode::Keyring => {
            create_keyring_auth_storage(codex_home, keyring_store, keyring_backend_kind, mode)
        }
        AuthCredentialsStoreMode::Auto => Arc::new(AutoAuthStorage::new(
            codex_home,
            keyring_store,
            keyring_backend_kind,
        )),
        AuthCredentialsStoreMode::Ephemeral => Arc::new(EphemeralAuthStorage::new(codex_home)),
    };
    storage_commit::wrap(
        storage_telemetry::observe(storage, mode, keyring_backend_kind),
        commit_home,
        mode,
    )
}

fn create_keyring_auth_storage(
    codex_home: PathBuf,
    keyring_store: Arc<dyn KeyringStore>,
    keyring_backend_kind: AuthKeyringBackendKind,
    mode: AuthCredentialsStoreMode,
) -> Arc<dyn AuthStorageBackend> {
    match keyring_backend_kind {
        AuthKeyringBackendKind::Direct => Arc::new(DirectKeyringAuthStorage::new(
            codex_home,
            keyring_store,
            mode,
        )),
        AuthKeyringBackendKind::Secrets => Arc::new(SecretsKeyringAuthStorage::new(
            codex_home,
            keyring_store,
            mode,
        )),
    }
}

#[cfg(test)]
#[path = "storage_tests.rs"]
mod tests;
