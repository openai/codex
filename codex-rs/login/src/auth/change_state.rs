//! Tracks credential changes separately from ownership changes, before notifications coalesce.

use super::AuthManager;
use super::CodexAuth;
use crate::OAuthSessionBinding;
use futures::future::select_all;
use sha2::Digest;
use sha2::Sha256;
use std::sync::Arc;

/// An account owner within a particular credential source, retained by in-flight work.
#[derive(Clone)]
pub struct AuthOwner {
    manager: Arc<AuthManager>,
    generation: u64,
    // Each binding captures a Gateway OAuth session and its generation. Logout
    // advances the generation even if the same user signs back in.
    oauth: Arc<[OAuthSessionBinding]>,
}

impl AuthOwner {
    pub(super) fn new(manager: Arc<AuthManager>, generation: u64) -> Self {
        Self {
            manager,
            generation,
            oauth: Arc::default(),
        }
    }

    /// Scope work to both the selected primary account and every required provider session.
    pub fn with_oauth(mut self, bindings: Arc<[OAuthSessionBinding]>) -> Self {
        self.oauth = bindings;
        self
    }

    /// Match local preferences across restarts without storing credentials or account IDs.
    /// This is only an identity check. It confers no access to a service.
    pub fn chatgpt_preference_key(&self) -> Option<String> {
        let auth = self
            .manager
            .auth_cached()
            .filter(CodexAuth::is_chatgpt_auth)?;
        let user = auth.get_chatgpt_user_id()?;
        let workspace = auth.get_account_id()?;
        if user.trim().is_empty()
            || workspace.trim().is_empty()
            || self.manager.auth_owner_for(&auth)?.generation != self.generation
            || !self.is_current()
        {
            return None;
        }
        // Older clients can drop login metadata on a same-account refresh.
        let identity = (auth.api_auth_mode(), user, workspace);
        Some(format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&identity).ok()?)
        ))
    }

    /// Watch primary credential revisions. Use `changed` for owner cancellation.
    pub fn changes(&self) -> tokio::sync::watch::Receiver<AuthChangeState> {
        self.manager.auth_change_state_receiver()
    }

    pub fn is_current(&self) -> bool {
        self.changes().borrow().owner_generation == self.generation
            && self.oauth.iter().all(OAuthSessionBinding::is_current)
    }

    /// Wait for a local owner change, ignoring same-session credential refreshes.
    pub async fn changed(&self) {
        let mut changes = self.changes();
        let primary = changes.wait_for(|state| state.owner_generation != self.generation);
        // Providers without Gateway OAuth depend only on the primary account.
        if self.oauth.is_empty() {
            let _ = primary.await;
            return;
        }

        // A request needs every sign-in, so stop waiting as soon as any one changes.
        // Refreshing a token for the same grant leaves its generation unchanged.
        let sessions = self.oauth.iter().map(|binding| Box::pin(binding.changed()));
        tokio::select! {
            _ = primary => {},
            _ = select_all(sessions) => {},
        }
    }
}

impl PartialEq for AuthOwner {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.manager, &other.manager)
            && self.generation == other.generation
            && self.oauth == other.oauth
    }
}

impl Eq for AuthOwner {}

impl std::fmt::Debug for AuthOwner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthOwner")
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

/// Opaque revisions local to one auth manager. Consumers must reset on reconnect.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AuthChangeState {
    /// Advances on cached credential changes and explicit invalidation of pending reads.
    pub generation: u64,
    /// Advances on login, logout, or changes of user, workspace, service account, or auth mode.
    /// Credential changes with incomplete owner identity also advance this revision.
    /// Losing login metadata alone preserves the account owner.
    pub owner_generation: u64,
    /// Advances on an underlying actor credential/source change, including a new OAuth login.
    /// Renewal within an identifiable OAuth session or WIF subject preserves this revision.
    pub source_generation: u64,
    /// Preserves strict login ownership for EMA, including loss of login metadata.
    pub login_generation: u64,
}

/// Whether request preparation can use the credentials it selected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestAuthChange {
    Unchanged,
    CredentialsChanged,
    OwnerChanged,
}

impl AuthChangeState {
    /// Compare a completed attempt with its original owner and starting credential revision.
    pub fn compare_for_request(&self, expected_owner: u64, prepared: Self) -> RequestAuthChange {
        if self.owner_generation != expected_owner {
            RequestAuthChange::OwnerChanged
        } else if self.generation != prepared.generation {
            RequestAuthChange::CredentialsChanged
        } else {
            RequestAuthChange::Unchanged
        }
    }
}

pub(super) fn same_owner(previous: Option<&CodexAuth>, current: Option<&CodexAuth>) -> bool {
    let (Some(previous), Some(current)) = (previous, current) else {
        return false;
    };
    if previous.api_auth_mode() != current.api_auth_mode() {
        return false;
    }
    if let Some(subject) = previous.api_workload_identity() {
        return current.api_workload_identity() == Some(subject);
    }
    let (Some(user), Some(workspace)) = (previous.get_chatgpt_user_id(), previous.get_account_id())
    else {
        return false;
    };
    let current_login = login_owner_id(Some(current));
    (current_login.is_none() || login_owner_id(Some(previous)) == current_login)
        && !user.trim().is_empty()
        && !workspace.trim().is_empty()
        && current.get_chatgpt_user_id().as_ref() == Some(&user)
        && current.get_account_id().as_ref() == Some(&workspace)
}

pub(super) fn same_login(previous: Option<&CodexAuth>, current: Option<&CodexAuth>) -> bool {
    same_owner(previous, current) && login_owner_id(previous) == login_owner_id(current)
}

fn login_owner_id(auth: Option<&CodexAuth>) -> Option<String> {
    auth.and_then(|auth| auth.get_token_data().ok())
        .and_then(|tokens| tokens.login_owner_id)
}
