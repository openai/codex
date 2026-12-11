//! Account session operations on Core-owned credentials. The UI sees display metadata only.
use super::*;
use crate::auth::storage::AuthDocument;
use crate::auth::storage::missing_login;
use std::io;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

/// Retrieves the incoming account's memberships and enforces its workspace policy before commit.
pub trait SavedAccountWorkspaceLoader: Send + Sync {
    fn load<'a>(
        &'a self,
        access_token: &'a str,
        workspace: &'a str,
    ) -> ExternalAuthFuture<'a, Vec<SavedWorkspace>>;
}

pub struct SavedAccount {
    pub id: String,
    pub metadata: SavedSessionMetadata,
    pub user_id: Option<String>,
    pub email: Option<String>,
    pub workspace_id: Option<String>,
    pub active: bool,
}

impl AuthDocument {
    pub(super) fn accounts(&self) -> io::Result<Vec<SavedAccount>> {
        self.logins()
            .enumerate()
            .map(|(index, login)| {
                let tokens = login.auth.tokens.as_ref().ok_or_else(missing_login)?;
                Ok(SavedAccount {
                    id: login.id().ok_or_else(missing_login)?.to_owned(),
                    metadata: login.metadata(),
                    user_id: tokens.id_token.chatgpt_user_id.clone(),
                    email: tokens.id_token.email.clone(),
                    workspace_id: tokens.account_id.clone(),
                    active: index == 0,
                })
            })
            .collect()
    }
}

impl SavedAccount {
    pub fn active(auth: &CodexAuth) -> Option<Self> {
        Some(Self {
            id: auth.managed_account_session_id()?,
            user_id: auth.get_chatgpt_user_id(),
            email: auth.get_account_email(),
            workspace_id: auth.get_account_id(),
            active: true,
            metadata: SavedSessionMetadata {
                last_used_at: Utc::now(),
                workspaces: Vec::new(),
            },
        })
    }
}

/// The credential used for membership checks and its grant through conditional refreshes.
#[derive(Clone)]
pub struct AccountChangeSource {
    pub auth: CodexAuth,
    grant: Arc<Mutex<TokenData>>,
}

impl AccountChangeSource {
    pub(super) fn check(&self, doc: &AuthDocument) -> io::Result<()> {
        let expected = self.grant.lock().map_err(|_| missing_login())?;
        doc.check_source(expected.managed_session_id().ok_or_else(missing_login)?)?;
        let current = doc.active.auth.tokens.as_ref().ok_or_else(missing_login)?;
        if !same_account_grant(&expected, current)
            || (current.login_owner_id.is_none() && current.refresh_token != expected.refresh_token)
        {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "The login that requested this account changed",
            ));
        }
        Ok(())
    }
}

/// Binds a browser add-account callback to its initiating login and credential store.
#[derive(Clone)]
pub struct AddAccountLogin {
    storage: Arc<CommittedStorage>,
    source: AccountChangeSource,
    pub(crate) accepts_callback: Arc<AtomicBool>,
    pub(crate) memberships: Arc<dyn SavedAccountWorkspaceLoader>,
}

impl std::fmt::Debug for AddAccountLogin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AddAccountLogin").finish_non_exhaustive()
    }
}

impl AddAccountLogin {
    pub fn source_auth(&self) -> &CodexAuth {
        &self.source.auth
    }

    pub(crate) fn save(
        &self,
        auth: AuthDotJson,
        workspaces: Vec<SavedWorkspace>,
    ) -> io::Result<()> {
        self.storage.edit_sessions(&mut |document| {
            let doc = document.as_mut().ok_or_else(missing_login)?;
            self.source.check(doc)?;
            // Shutdown and persistence compete for the same one-shot callback.
            if !self.accepts_callback.swap(false, Ordering::AcqRel) {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "Account sign-in was cancelled",
                ));
            }
            doc.add(auth.clone(), workspaces.clone())
        })
    }
}

impl AuthManager {
    fn selected_login(&self) -> io::Result<(Arc<CommittedStorage>, TokenData)> {
        let Some(CodexAuth::Chatgpt(auth)) =
            self.auth_cached().filter(|_| !self.has_external_auth())
        else {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Saved accounts require a managed ChatGPT login",
            ));
        };
        let cached = auth.current_token_data().ok_or_else(missing_login)?;
        Ok((Arc::clone(auth.storage()), cached))
    }

    pub(super) fn saved_document(&self) -> io::Result<(Arc<CommittedStorage>, AuthDocument)> {
        let (storage, cached) = self.selected_login()?;
        let document = Self::document_for(&storage, &cached)?;
        Ok((storage, document))
    }

    pub(super) async fn begin_account_change(
        &self,
    ) -> io::Result<(Arc<CommittedStorage>, AuthDocument, AccountChangeSource)> {
        let (storage, cached) = self.selected_login()?;
        let (document, grant) = {
            let _guard = storage.lock()?;
            let document = Self::document_for(&storage, &cached)?;
            document.active.id().ok_or_else(missing_login)?;
            let tokens = document
                .active
                .auth
                .tokens
                .clone()
                .ok_or_else(missing_login)?;
            let grant = storage.track_browser_source(tokens);
            (document, grant)
        };
        let auth = self
            .auth_for_saved_credential(document.active.auth.clone())
            .await?;
        Ok((storage, document, AccountChangeSource { auth, grant }))
    }

    fn document_for(storage: &CommittedStorage, cached: &TokenData) -> io::Result<AuthDocument> {
        let document = storage.sessions()?.ok_or_else(missing_login)?;
        let stored = document
            .active
            .auth
            .tokens
            .as_ref()
            .ok_or_else(missing_login)?;
        if !same_login_for_persistence(cached, stored) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "The active account changed",
            ));
        }
        Ok(document)
    }

    pub fn safe_to_auto_logout(&self) -> io::Result<bool> {
        match self.auth_cached() {
            Some(CodexAuth::Chatgpt(auth)) if !self.has_external_auth() => {
                auth.storage().safe_to_auto_logout()
            }
            _ => Ok(true),
        }
    }

    pub fn supports_saved_accounts(&self) -> bool {
        !self.has_external_auth()
            && matches!(self.auth_cached(), Some(CodexAuth::Chatgpt(auth)) if auth.storage().saved_accounts_enabled())
    }

    pub fn saved_accounts(&self) -> io::Result<Vec<SavedAccount>> {
        let (_, doc) = self.saved_document()?;
        doc.accounts()
    }

    pub async fn add_account_login(
        &self,
        memberships: Arc<dyn SavedAccountWorkspaceLoader>,
    ) -> io::Result<AddAccountLogin> {
        let (storage, doc, source) = self.begin_account_change().await?;
        if !storage.saved_accounts_enabled() {
            return Err(io::Error::other("Saved accounts are disabled"));
        }
        doc.can_add()?;
        Ok(AddAccountLogin {
            accepts_callback: Arc::new(AtomicBool::new(true)),
            source,
            storage,
            memberships,
        })
    }

    // Callers hold refresh_lock and select a persisted inactive credential.
    async fn refresh_inactive_credential(
        &self,
        storage: &CommittedStorage,
        original: &AuthDotJson,
    ) -> io::Result<CodexAuth> {
        let auth = self.auth_for_saved_credential(original.clone()).await?;
        let Some(reason) = Self::proactive_refresh_reason(&auth) else {
            return Ok(auth);
        };
        let CodexAuth::Chatgpt(managed) = &auth else {
            return Err(missing_login());
        };
        let tokens = original.tokens.as_ref().ok_or_else(missing_login)?;
        let Ok((response, provenance)) = refresh_saved_oauth(managed, tokens, reason).await else {
            // Let the membership endpoint identify a revoked session and offer browser reauthentication.
            return Ok(auth);
        };
        let (updated, _) = persist_rotation(storage, tokens, provenance, response)?;
        self.auth_for_saved_credential(updated).await
    }

    async fn auth_for_saved_credential(&self, credential: AuthDotJson) -> io::Result<CodexAuth> {
        CodexAuth::from_auth_dot_json(
            &self.codex_home,
            credential,
            self.auth_credentials_store_mode,
            self.chatgpt_base_url.as_deref(),
            self.keyring_backend_kind,
            self.agent_identity_authapi_base_url.as_deref(),
            &self.auth_route_config,
            /*cached_auth*/ None,
        )
        .await
    }

    /// Snapshot inactive identities for enterprise cleanup before a flag-off refresh can drop them.
    pub async fn inactive_accounts_for_logout(&self) -> Vec<CodexAuth> {
        let mut accounts = Vec::new();
        let Ok(_guard) = self.refresh_lock.acquire().await else {
            return accounts;
        };
        let Some(CodexAuth::Chatgpt(auth)) = self.auth_cached() else {
            return accounts;
        };
        let Ok(grants) = auth.storage().inactive_grants_for_logout() else {
            tracing::warn!("Failed to read inactive enterprise logout identities");
            return accounts;
        };
        for grant in grants {
            if grant.resolved_mode() != AuthMode::Chatgpt {
                continue;
            }
            if let Ok(inactive) = self
                .refresh_inactive_credential(auth.storage(), &grant)
                .await
            {
                accounts.push(inactive);
            }
        }
        accounts
    }

    pub fn cache_saved_workspaces(
        &self,
        id: &str,
        expected_workspace: Option<&str>,
        workspaces: Vec<SavedWorkspace>,
    ) -> io::Result<()> {
        let (storage, doc) = self.saved_document()?;
        let source = doc.active.id().ok_or_else(missing_login)?;
        if doc.other_sessions.is_empty()
            || doc
                .login(id)?
                .session
                .as_ref()
                .is_some_and(|metadata| metadata.workspaces == workspaces)
        {
            return Ok(());
        }
        storage.edit_sessions(&mut |document| {
            let doc = document.as_mut().ok_or_else(missing_login)?;
            doc.check_source(source)?;
            let login = doc.login_mut(id)?;
            if login
                .auth
                .tokens
                .as_ref()
                .and_then(|t| t.account_id.as_deref())
                != expected_workspace
            {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "The selected workspace changed",
                ));
            }
            let mut metadata = login.metadata();
            metadata.workspaces.clone_from(&workspaces);
            login.session = Some(metadata);
            Ok(())
        })
    }
}
