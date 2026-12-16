//! Serializes cooperating processes' credential commits, including compare-and-save.
//! Saved-login transactions take the legacy writer lock before the resolved file lock.
//! The stable sidecar is never renamed or removed; network requests never hold it.

use super::*;
use std::fs::OpenOptions;
use std::fs::TryLockError;
use std::time::Duration;
use std::time::Instant;

pub(super) fn wrap(
    inner: Arc<dyn AuthStorageBackend>,
    home: PathBuf,
    mode: AuthCredentialsStoreMode,
) -> Arc<CommittedStorage> {
    Arc::new(CommittedStorage {
        inner,
        home,
        mode,
        saved_accounts: SavedAccountPolicy::default(),
    })
}

/// One manager's live feature assignment, shared with its in-flight credential writes.
/// A standalone CLI has no desktop assignment and must preserve linked grants on refresh.
#[derive(Clone, Debug, Default)]
pub struct SavedAccountPolicy {
    decision: Arc<std::sync::RwLock<Option<bool>>>,
    pending_source: Arc<Mutex<std::sync::Weak<Mutex<TokenData>>>>,
}

impl SavedAccountPolicy {
    pub fn set_enabled(&self, enabled: bool) {
        *self
            .decision
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(enabled);
    }

    pub(in crate::auth) fn clear(&self) {
        *self
            .decision
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    fn decision(&self) -> Option<bool> {
        *self
            .decision
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[derive(Debug, Clone)]
pub(in crate::auth) struct CommittedStorage {
    pub(in crate::auth) saved_accounts: SavedAccountPolicy,
    inner: Arc<dyn AuthStorageBackend>,
    home: PathBuf,
    mode: AuthCredentialsStoreMode,
}

impl CommittedStorage {
    pub(in crate::auth) fn lock(&self) -> std::io::Result<Option<File>> {
        if self.mode == AuthCredentialsStoreMode::Ephemeral {
            return Ok(None);
        }
        let auth_file = get_auth_file(&self.home);
        // Keyring commits can unlink an intermediate symlink used by another
        // home, so resolvable chains must share the target's commit lock.
        let path = match storage_file::resolve_auth_file(auth_file.clone()) {
            Ok(path) => path,
            // Unresolvable fallback links can still be removed by keyring commits.
            Err(_) if self.mode == AuthCredentialsStoreMode::Keyring => auth_file,
            Err(error) => return Err(error),
        }
        .with_extension("json.lock");
        std::fs::create_dir_all(
            path.parent()
                .ok_or_else(|| std::io::Error::other("credential lock has no parent"))?,
        )?;
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(path)?;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Some(file)),
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10))
                }
                Err(TryLockError::WouldBlock) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "credential commit lock timed out",
                    ));
                }
                Err(error) => return Err(error.into()),
            }
        }
    }

    pub(in crate::auth) fn lock_for_write(
        &self,
    ) -> std::io::Result<(std::sync::MutexGuard<'static, ()>, Option<File>)> {
        self.inner.lock_for_write()
    }

    // The app-server owns one browser login at a time. An ownerless source is identified
    // by its refresh token. Only a successful conditional write can advance that identity.
    pub(in crate::auth) fn track_browser_source(&self, source: TokenData) -> Arc<Mutex<TokenData>> {
        let source = Arc::new(Mutex::new(source));
        *self
            .saved_accounts
            .pending_source
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::downgrade(&source);
        source
    }

    pub(in crate::auth) fn saved_accounts_enabled(&self) -> bool {
        self.mode != AuthCredentialsStoreMode::Ephemeral
            && self.saved_accounts.decision() == Some(true)
    }

    pub(in crate::auth) fn load(&self) -> std::io::Result<Option<AuthDotJson>> {
        self.inner.load_active(self.saved_accounts_enabled())
    }

    pub(in crate::auth) fn load_account_grant(&self) -> std::io::Result<Option<AuthDotJson>> {
        self.inner.load_account_grant()
    }

    pub(in crate::auth) fn sessions(&self) -> std::io::Result<Option<AuthDocument>> {
        self.inner.load_sessions(self.saved_accounts_enabled())
    }

    pub(in crate::auth) fn inactive_grants_for_logout(&self) -> std::io::Result<Vec<AuthDotJson>> {
        Ok(self
            .inner
            .load_document()?
            .into_iter()
            .flat_map(|doc| doc.other_sessions)
            .map(|session| session.auth)
            .collect())
    }

    // Startup recovery can delete the entire store, including hidden logins.
    pub(in crate::auth) fn safe_to_auto_logout(&self) -> std::io::Result<bool> {
        // Retry a transient keyring failure before choosing a recovery action.
        let document = self
            .inner
            .load_document()
            .or_else(|_| self.inner.load_document())?;
        Ok(document.is_some_and(|doc| doc.other_sessions.is_empty()))
    }

    pub(in crate::auth) fn save(&self, auth: &AuthDotJson) -> std::io::Result<()> {
        let _guard = self.lock()?;
        if auth.resolved_mode() != AuthMode::Chatgpt || !self.saved_accounts_enabled() {
            return self.inner.save(auth);
        }
        match self.inner.load_document_for_sign_in() {
            Ok(Some(mut doc)) if !doc.other_sessions.is_empty() => {
                doc.install(auth.clone())?;
                self.inner.save_linked(&doc)
            }
            Ok(_) => self.inner.save(auth),
            Err(error) if storage_error::is_invalid_json(&error) => self.inner.save(auth),
            Err(error) => Err(error),
        }
    }

    pub(in crate::auth) fn edit_sessions(
        &self,
        edit: &mut DocumentEdit<'_>,
    ) -> std::io::Result<()> {
        let _commit = self.lock_for_write()?;
        let _guard = self.lock()?;
        if !self.saved_accounts_enabled() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "Saved accounts are disabled",
            ));
        }
        self.inner.edit_document(edit)
    }

    /// A switch can move the same credential while OAuth is in flight. Update
    /// its current position under the commit lock and report whether it is active.
    pub(in crate::auth) fn rotate_grant(
        &self,
        matches: impl Fn(&AuthDotJson) -> bool,
        rotate: impl Fn(&mut AuthDotJson) -> std::io::Result<()>,
    ) -> std::io::Result<(AuthDotJson, bool)> {
        let _commit = self.lock_for_write()?;
        let _guard = self.lock()?;
        let changed = || std::io::Error::other("Account credentials changed during refresh.");
        let original = self.load()?.ok_or_else(changed)?;
        if matches(&original) {
            let mut updated = original.clone();
            rotate(&mut updated)?;
            self.compare_and_save_locked(&original, &updated)?;
            return Ok((updated, true));
        }
        let mut updated = None;
        self.inner.edit_document(&mut |document| {
            let login = document
                .as_mut()
                .ok_or_else(changed)?
                .other_sessions
                .iter_mut()
                .find(|login| matches(&login.auth))
                .ok_or_else(changed)?;
            rotate(&mut login.auth)?;
            updated = Some(login.auth.clone());
            Ok(())
        })?;
        Ok((updated.ok_or_else(changed)?, false))
    }

    pub(in crate::auth) fn compare_and_save(
        &self,
        expected: &AuthDotJson,
        auth: &AuthDotJson,
    ) -> std::io::Result<()> {
        let _guard = self.lock()?;
        self.compare_and_save_locked(expected, auth)
    }

    fn compare_and_save_locked(
        &self,
        expected: &AuthDotJson,
        auth: &AuthDotJson,
    ) -> std::io::Result<()> {
        let preserve_sessions = expected.resolved_mode() == AuthMode::Chatgpt
            && auth.resolved_mode() == AuthMode::Chatgpt
            && self.mode != AuthCredentialsStoreMode::Ephemeral
            && self.saved_accounts.decision() != Some(false);
        self.inner
            .compare_and_save(expected, auth, preserve_sessions)?;
        if let (Some(previous), Some(updated)) = (&expected.tokens, &auth.tokens)
            && previous.login_owner_id.is_none()
            && previous.refresh_token != updated.refresh_token
            && let Some(pending) = self
                .saved_accounts
                .pending_source
                .lock()
                .ok()
                .and_then(|p| p.upgrade())
            && let Ok(mut source) = pending.lock()
            && source.refresh_token == previous.refresh_token
        {
            source.refresh_token.clone_from(&updated.refresh_token);
        }
        Ok(())
    }
    pub(in crate::auth) fn delete_for_logout(
        &self,
        grants: Option<&mut Vec<AuthDotJson>>,
    ) -> std::io::Result<bool> {
        if grants.is_none() {
            return self.delete();
        }
        let _guard = self.lock()?;
        self.inner.delete_for_logout(grants)
    }
    pub(in crate::auth) fn delete(&self) -> std::io::Result<bool> {
        // A missing file-store directory contains no credentials to delete.
        // Linearize this no-op before any concurrent creator, without creating
        // a directory just to leave a lock behind. Secure stores may still have
        // credentials even when the directory is absent and must take the lock.
        if self.mode == AuthCredentialsStoreMode::File && !self.home.try_exists()? {
            return Ok(false);
        }
        let _guard = self.lock()?;
        self.inner.delete()
    }
}

#[cfg(test)]
#[path = "storage_commit_tests.rs"]
mod tests;
