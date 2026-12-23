//! Coordinates gateway login, readiness, and status notifications.
//! Reports login progress before credential I/O and success only after persistence.
//! Readiness I/O leaves the cache unlocked and preserves newer state.

use super::*;
use crate::oauth::DeviceAuthorizationOptions;
use crate::oauth::authorize_device;
use codex_model_provider_info::OAuthCredentialsStore;
use std::future::Future;
use std::sync::OnceLock;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use tokio::sync::OwnedMutexGuard;
use tokio::sync::broadcast;

const GATEWAY_LOGIN_FAILURE: &str =
    "Gateway sign-in failed; check the gateway configuration and credential store.";

enum LoginMethod<B, D> {
    Browser(B),
    DeviceCode {
        endpoint: String,
        present: D,
        browser_fallback: Option<fn(&str)>,
    },
}

/// Exclusive permission to start a sign-in for this credential across Codex processes.
pub struct OAuthLoginAttempt<'a> {
    manager: &'a OAuthSessionManager,
    _lock: std::fs::File,
}

/// Readiness and browser authorization progress for a gateway credential.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OAuthSessionStatus {
    NotReady,
    Started,
    Succeeded,
    Failed { message: String },
}

// Keep terminal status tied to its credential and retain successful credential expiry for busy reads.
// Deliberately omit Debug: this snapshot contains credentials.
#[derive(Clone)]
pub(super) struct OAuthSessionStatusSnapshot {
    pub(super) status: OAuthSessionStatus,
    pub(super) credential: Option<StoredToken>,
}

/// A credential status change scoped to the configured OAuth account.
#[derive(Clone, Debug)]
pub struct OAuthSessionStatusChange {
    pub config: OAuthSessionConfig,
    pub status: OAuthSessionStatus,
}

/// Browser policy shared by gateway managers with the same home and network configuration.
#[derive(Debug)]
pub struct OAuthLoginControl {
    pub(super) explicit_login: AtomicBool,
    sessions: std::sync::Mutex<Vec<(String, OAuthCredentialsStore, Weak<LocalSession>)>>,
    pub(super) status_tx: broadcast::Sender<OAuthSessionStatusChange>,
}

impl OAuthLoginControl {
    /// Returns the control shared across this runtime's provider configurations.
    pub fn for_runtime(runtime: &crate::AuthRuntimeConfig) -> Arc<Self> {
        Self::for_host(
            &runtime.codex_home,
            runtime.auth_route_config.http_client_factory(),
        )
    }

    pub(super) fn for_host(codex_home: &std::path::Path, factory: &HttpClientFactory) -> Arc<Self> {
        type Controls = Vec<(PathBuf, HttpClientFactory, Arc<OAuthLoginControl>)>;
        static CONTROLS: OnceLock<std::sync::Mutex<Controls>> = OnceLock::new();
        let mut controls = CONTROLS
            .get_or_init(std::sync::Mutex::default)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Keep subscriptions alive between manager lifetimes, including before a gateway is configured.
        controls.retain(|(_, _, control)| {
            Arc::strong_count(control) > 1
                || control.status_tx.strong_count() > 1
                || control.status_tx.receiver_count() > 0
        });
        if let Some((_, _, control)) = controls
            .iter()
            .find(|(home, routes, _)| home == codex_home && routes == factory)
        {
            return Arc::clone(control);
        }
        let control = Arc::new(Self {
            sessions: Default::default(),
            explicit_login: AtomicBool::new(/*v*/ false),
            status_tx: broadcast::channel(/*capacity*/ 16).0,
        });
        controls.push((
            codex_home.to_path_buf(),
            factory.clone(),
            Arc::clone(&control),
        ));
        control
    }

    /// Share credentials within this runtime, even when providers use different redirect ports.
    pub(super) fn session(&self, id: String, store: OAuthCredentialsStore) -> Arc<LocalSession> {
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        sessions.retain(|(_, _, session)| session.strong_count() > 0);
        if let Some(session) = sessions
            .iter()
            .find(|(key, mode, _)| *key == id && *mode == store)
            .and_then(|(_, _, session)| session.upgrade())
        {
            return session;
        }
        let session = Arc::new(LocalSession::default());
        sessions.push((id, store, Arc::downgrade(&session)));
        session
    }

    /// Requires caller-initiated browser login, including during app-server startup.
    pub fn require_explicit_login(&self) {
        self.explicit_login.store(/*val*/ true, Ordering::Relaxed);
    }

    /// Restores automatic browser authorization for legacy clients after initialization.
    pub fn allow_automatic_login(&self) {
        self.explicit_login.store(/*val*/ false, Ordering::Relaxed);
    }
}

/// Subscribes to gateway status changes for this home and network configuration.
/// The subscription also covers managers created after configuration changes.
pub fn subscribe_oauth_session_status(
    runtime: &crate::AuthRuntimeConfig,
) -> broadcast::Receiver<OAuthSessionStatusChange> {
    OAuthLoginControl::for_runtime(runtime)
        .status_tx
        .subscribe()
}

impl OAuthSessionManager {
    /// Reserve a sign-in without changing the saved grant.
    pub fn try_start_login(&self) -> io::Result<OAuthLoginAttempt<'_>> {
        Ok(OAuthLoginAttempt {
            manager: self,
            _lock: storage::try_lock_login(&self.state.codex_home, &self.credential_id())?,
        })
    }

    /// Reuse a saved sign-in, or reserve a new one before releasing the store lock.
    pub async fn start_login_if_missing(&self) -> io::Result<Option<OAuthLoginAttempt<'_>>> {
        let _store_lock = storage::lock_credentials(&self.state.codex_home).await?;
        if self
            .load_token_async()
            .await?
            .is_some_and(|token| token.authorization_id.is_some())
        {
            return Ok(None);
        }
        self.try_start_login().map(Some)
    }

    /// Check whether to prompt after trying to reuse or refresh the saved grant.
    /// Return storage and network errors to the caller so they don't trigger a login.
    pub async fn needs_login(&self) -> io::Result<bool> {
        let session = self.clone().without_interactive_login();
        match session.resolve_access_token().await {
            // A canceled or denied reconnect can leave the old token in storage.
            // It may still be unexpired even though the gateway rejected it.
            Ok(_) => Ok(matches!(
                session.snapshot_status(),
                OAuthSessionStatus::Failed { .. } | OAuthSessionStatus::NotReady
            )),
            Err(error) if login_required(&error) => Ok(true),
            Err(error) => Err(error),
        }
    }

    /// Reserve reauthentication only if the issuer rejected the saved grant.
    pub async fn start_reauth_if_required(&self) -> io::Result<Option<OAuthLoginAttempt<'_>>> {
        let session = self.clone().without_interactive_login();
        let Err(error) = session.resolve_access_token().await else {
            return Ok(None);
        };
        let mut cached = self.lock_cached_token().await?;
        if !login_required(&error) {
            // The startup manager is short-lived. Retry a failed save without
            // requesting another token or overwriting a newer sign-in.
            if cached.pending.is_some() {
                let lock = Arc::new(storage::lock_credentials(&self.state.codex_home).await?);
                self.reconcile_stored_token(&mut cached, &lock).await?;
            }
            return Ok(None);
        }

        // Refresh may have retried a rotated token. Reserve sign-in only for
        // the credential it actually rejected, while it is still current.
        let _store_lock = storage::lock_credentials(&self.state.codex_home).await?;
        if cached.login_required.is_none()
            || self.load_token_async().await? != cached.login_required
        {
            return Ok(None);
        }
        self.try_start_login().map(Some)
    }

    /// Identifies the persisted sign-in without refreshing an expired access token.
    /// Refresh preserves this ID; explicit login creates a new one.
    pub async fn authorization_id(&self) -> io::Result<String> {
        let _lock = storage::lock_credentials(&self.state.codex_home).await?;
        self.load_token_async()
            .await?
            .and_then(|token| token.authorization_id)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    OAuthSessionError::LoginRequired,
                )
            })
    }

    pub async fn login(&self) -> io::Result<()> {
        self.try_start_login()?.login(GATEWAY_LOGIN_FAILURE).await
    }

    /// Returns the OAuth account configuration for this manager.
    pub fn config(&self) -> &OAuthSessionConfig {
        &self.state.config
    }

    /// Match the credential ID and store used to share sessions, regardless of callback port.
    pub fn shares_credentials_with(&self, config: &OAuthSessionConfig) -> bool {
        self.config().credentials_store == config.credentials_store
            && self.credential_id() == Self::storage_id(&self.state.codex_home, config)
    }

    /// Returns whether the status changed and a notification was published.
    pub(super) fn publish_status(
        &self,
        status: OAuthSessionStatus,
        credential: Option<&StoredToken>,
    ) -> bool {
        let credential = match status {
            OAuthSessionStatus::NotReady
            | OAuthSessionStatus::Failed { .. }
            | OAuthSessionStatus::Succeeded => credential.cloned(),
            OAuthSessionStatus::Started => None,
        };
        let mut changed = false;
        self.session.status.send_if_modified(|previous| {
            changed = previous
                .as_ref()
                .is_none_or(|previous| previous.status != status);
            if !changed
                && previous
                    .as_ref()
                    .is_some_and(|previous| previous.credential == credential)
            {
                return false;
            }
            *previous = Some(OAuthSessionStatusSnapshot {
                status: status.clone(),
                credential,
            });
            if changed {
                let _ = self.state.status_tx.send(OAuthSessionStatusChange {
                    config: self.state.config.clone(),
                    status: status.clone(),
                });
            }
            true
        });
        changed
    }

    pub(super) fn login_required_error(&self, credential: Option<&StoredToken>) -> io::Error {
        // Requests must re-prompt even after an earlier NotReady notification was dismissed.
        // Passive readiness reads continue to use the deduplicated publisher above.
        if !self.publish_status(OAuthSessionStatus::NotReady, credential) {
            let _ = self.state.status_tx.send(OAuthSessionStatusChange {
                config: self.state.config.clone(),
                status: OAuthSessionStatus::NotReady,
            });
        }
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            OAuthSessionError::LoginRequired,
        )
    }

    pub(super) async fn lock_cached_token(&self) -> io::Result<OwnedMutexGuard<OAuthSessionCache>> {
        let mut status = self.session.status.subscribe();
        let lock = Arc::clone(&self.session.cached_token).lock_owned();
        tokio::pin!(lock);
        loop {
            if status
                .borrow_and_update()
                .as_ref()
                .is_some_and(|snapshot| snapshot.status == OAuthSessionStatus::Started)
            {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    OAuthSessionError::LoginInProgress,
                ));
            }
            tokio::select! {
                biased;
                _ = status.changed() => {}
                guard = &mut lock => return Ok(guard),
            }
        }
    }

    /// Reads readiness without refreshing credentials, opening a browser, or waiting for login.
    pub async fn status(&self) -> io::Result<OAuthSessionStatus> {
        let manager = self.clone();
        tokio::task::spawn_blocking(move || manager.status_blocking())
            .await
            .map_err(|_| io::Error::other("provider OAuth readiness task failed"))?
    }

    fn status_blocking(&self) -> io::Result<OAuthSessionStatus> {
        let mut status_changes = self.session.status.subscribe();
        let previous_cache = {
            let Ok(cached) = self.session.cached_token.try_lock() else {
                return Ok(self.snapshot_status());
            };
            if status_changes
                .borrow_and_update()
                .as_ref()
                .is_some_and(|snapshot| snapshot.status == OAuthSessionStatus::Started)
            {
                return Ok(OAuthSessionStatus::Started);
            }
            cached.clone()
        };
        // Keyring I/O may stall even after the caller drops this readiness request.
        // Leave the cache available to inference and concurrent login/refresh work.
        let stored = self.load_token();
        let Ok(mut cached) = self.session.cached_token.try_lock() else {
            return Ok(self.snapshot_status());
        };
        if *cached != previous_cache
            || status_changes.has_changed().unwrap_or(/*default*/ true)
        {
            return Ok(self.snapshot_status());
        }
        let snapshot = status_changes.borrow().clone();
        let stored = stored?;
        let terminal = snapshot.as_ref().filter(|snapshot| {
            matches!(
                snapshot.status,
                OAuthSessionStatus::NotReady | OAuthSessionStatus::Failed { .. }
            )
        });
        if stored.as_ref().is_some_and(token_is_usable)
            && (cached.pending.is_none() || stored != cached.token)
            && stored != cached.login_required
            && terminal.is_none_or(|snapshot| stored != snapshot.credential)
        {
            // Only a persisted replacement supersedes a failed-save baseline or rejected token.
            self.set_cached_token(&mut cached, stored);
            cached.pending = None;
            cached.login_required = None;
            self.publish_status(OAuthSessionStatus::Succeeded, cached.token.as_ref());
            return Ok(OAuthSessionStatus::Succeeded);
        }
        if stored.is_none() && cached.token.is_some() {
            self.set_cached_token(&mut cached, /*token*/ None);
            cached.pending = None;
        }
        if let Some(snapshot) = terminal {
            return Ok(snapshot.status.clone());
        }
        self.publish_status(OAuthSessionStatus::NotReady, stored.as_ref());
        Ok(OAuthSessionStatus::NotReady)
    }

    /// Check readiness without reading storage. Unseen sessions return `NotReady`.
    /// If a previously usable token expired, also notify listeners of that change.
    pub fn snapshot_status(&self) -> OAuthSessionStatus {
        let mut status = OAuthSessionStatus::NotReady;
        // Check and downgrade atomically so an expired observation cannot overwrite
        // a completed refresh or newly started login.
        self.session.status.send_if_modified(|snapshot| {
            let Some(snapshot) = snapshot else {
                return false;
            };
            let expired = snapshot.status == OAuthSessionStatus::Succeeded
                && !snapshot.credential.as_ref().is_some_and(token_is_usable);
            if expired {
                snapshot.status = OAuthSessionStatus::NotReady;
                let _ = self.state.status_tx.send(OAuthSessionStatusChange {
                    config: self.state.config.clone(),
                    status: OAuthSessionStatus::NotReady,
                });
            }
            status = snapshot.status.clone();
            expired
        });
        status
    }

    /// Starts browser authorization using a caller-provided URL handoff and cancellation future.
    /// Completion means the credential was saved and is visible to existing request consumers.
    pub async fn login_with_browser(
        &self,
        cancel: impl Future<Output = ()>,
        open_browser: impl FnOnce(&Url),
    ) -> io::Result<()> {
        let _attempt = self.try_start_login()?;
        self.login_with_method(
            cancel,
            LoginMethod::<_, fn(&OAuthDeviceCodePrompt)>::Browser(open_browser),
            GATEWAY_LOGIN_FAILURE,
        )
        .await
    }

    /// Runs RFC 8628 device authorization, exposing only the user-facing code and URL.
    pub async fn login_with_device_code(
        &self,
        cancel: impl Future<Output = ()>,
        present: impl FnOnce(&OAuthDeviceCodePrompt),
    ) -> io::Result<()> {
        self.try_start_login()?
            .login_with_device_code(
                cancel,
                present,
                /*browser_fallback*/ None,
                GATEWAY_LOGIN_FAILURE,
            )
            .await
    }

    async fn authorize_with_device_code(
        &self,
        cached: &mut OAuthSessionCache,
        endpoint: &str,
        previous_token: Option<StoredToken>,
        present: impl FnOnce(&OAuthDeviceCodePrompt),
        browser_fallback: Option<fn(&str)>,
    ) -> io::Result<()> {
        let config = &self.state.config;
        let response = authorize_device(
            &self.state.http_client_factory,
            DeviceAuthorizationOptions {
                device_url: endpoint,
                token_url: &config.token_url,
                client_id: &config.client_id,
                scopes: &config.scopes,
                resource: config.resource.as_deref(),
                request_timeout: HTTP_TIMEOUT,
            },
            present,
        )
        .await;
        if let Some(open_browser) = browser_fallback
            && let Err(error) = &response
            && error.kind() == io::ErrorKind::Unsupported
        {
            return self
                .authorize_with_browser(cached, |url| open_browser(url.as_str()))
                .await
                .map(|_| ());
        }
        let token = TokenResponse::from(response?).into_stored(/*previous_token*/ None)?;
        self.set_cached_token(cached, previous_token);
        // A failed save can be retried only while the previous grant is still stored.
        // If the first save fails, the user must sign in again.
        cached.pending = Some(token);
        let credential_lock = Arc::new(storage::lock_credentials(&self.state.codex_home).await?);
        self.set_cached_token(cached, self.load_token_async().await?);
        self.persist_pending(cached, &credential_lock).await?;
        Ok(())
    }

    async fn login_with_method(
        &self,
        cancel: impl Future<Output = ()>,
        method: LoginMethod<impl FnOnce(&Url), impl FnOnce(&OAuthDeviceCodePrompt)>,
        failure_message: &'static str,
    ) -> io::Result<()> {
        validate_config(&self.state.config)?;
        tokio::pin!(cancel);
        let mut cached = tokio::select! {
            biased;
            cached = Arc::clone(&self.session.cached_token).lock_owned() => cached,
            _ = &mut cancel => return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "Gateway sign-in was canceled",
            )),
        };
        let mut guard = LoginStatusGuard {
            manager: self,
            credential: cached.token.clone(),
            completed: false,
        };
        self.publish_status(OAuthSessionStatus::Started, /*credential*/ None);
        let result = tokio::select! {
            biased;
            _ = &mut cancel => Err(io::Error::new(io::ErrorKind::Interrupted, "Gateway sign-in was canceled")),
            result = async {
                // A blocking read may outlive cancellation; it must not retain the login locks.
                guard.credential = self.load_token_async().await?;
                match method {
                    LoginMethod::Browser(open_browser) => self.authorize_with_browser(&mut cached, open_browser).await.map(|_| ()),
                    LoginMethod::DeviceCode { endpoint, present, browser_fallback } => {
                        self.authorize_with_device_code(&mut cached, &endpoint, guard.credential.clone(), present, browser_fallback).await
                    }
                }
            } => result,
        }
        .map_err(|error| {
            // Issuer errors may echo arbitrary credentials. Only retain safe text in the
            // returned error and shared status, which is broadcast and can be debug-printed.
            if let Some(device_error) = error.get_ref().and_then(|error| error.downcast_ref::<crate::oauth::DeviceAuthorizationError>()) {
                return io::Error::new(error.kind(), *device_error);
            }
            let message = if error.kind() == io::ErrorKind::Interrupted {
                "Gateway sign-in was canceled"
            } else {
                failure_message
            };
            io::Error::new(error.kind(), message)
        });
        if result.is_ok() {
            // Success describes the newly saved credential, not the pre-login baseline.
            guard.credential = cached.token.clone();
        }
        guard.finish(&result);
        result
    }
}

impl OAuthLoginAttempt<'_> {
    /// Runs sign-in and validation against an isolated grant. Neither the token nor
    /// success notifications reach other consumers until validation succeeds.
    pub async fn replace_login<T>(
        &mut self,
        validate: impl AsyncFnOnce(&OAuthSessionManager, OAuthLoginAttempt<'_>) -> io::Result<T>,
    ) -> io::Result<T> {
        let manager = self.manager;
        let candidate = OAuthSessionManager {
            session: Default::default(),
            state: Arc::new(OAuthSessionState {
                config: manager.state.config.clone(),
                codex_home: manager.state.codex_home.clone(),
                storage: OAuthSessionStorage::InMemory(Default::default()),
                http_client: manager.state.http_client.clone(),
                http_client_factory: manager.state.http_client_factory.clone(),
                status_tx: broadcast::channel(/*capacity*/ 1).0,
            }),
            allow_interactive_login: false,
            ..manager.clone()
        };
        let attempt = OAuthLoginAttempt {
            manager: &candidate,
            // Keep the original reservation through validation and cache publication.
            _lock: self._lock.try_clone()?,
        };
        let previous = manager.load_token_async().await?;
        let result = validate(&candidate, attempt).await?;
        let token = candidate
            .load_token()?
            .ok_or_else(|| io::Error::other("No replacement OAuth grant"))?;

        let mut cached = manager.lock_cached_token().await?;
        let lock = Arc::new(storage::lock_credentials(&manager.state.codex_home).await?);
        let current = manager.load_token_async().await?;
        // Refresh can rotate the old token during validation. Respect a concurrent logout.
        if previous != current
            && !previous
                .as_ref()
                .zip(current.as_ref())
                .is_some_and(|(old, new)| {
                    old.authorization_id.is_some() && old.authorization_id == new.authorization_id
                })
        {
            return Err(io::Error::other("Saved OAuth grant changed during sign-in"));
        }
        let mut replacement = OAuthSessionCache {
            token: cached.token.clone(),
            pending: Some(token),
            ..Default::default()
        };
        manager.persist_pending(&mut replacement, &lock).await?;
        *cached = replacement;
        manager.publish_status(OAuthSessionStatus::Succeeded, cached.token.as_ref());
        Ok(result)
    }

    pub async fn login(self, failure_message: &'static str) -> io::Result<()> {
        self.manager
            .login_with_method(
                std::future::pending(),
                LoginMethod::<_, fn(&OAuthDeviceCodePrompt)>::Browser(open_browser),
                failure_message,
            )
            .await
    }

    pub async fn login_with_device_code(
        self,
        cancel: impl Future<Output = ()>,
        present: impl FnOnce(&OAuthDeviceCodePrompt),
        browser_fallback: Option<fn(&str)>,
        failure_message: &'static str,
    ) -> io::Result<()> {
        let device_authorization_url = self.manager.config().device_authorization_url.as_deref()
            .ok_or_else(|| io::Error::other("The configured gateway does not specify gateway_oauth.device_authorization_url"))?;
        validate_oauth_url(
            device_authorization_url,
            "provider OAuth device authorization endpoint",
        )?;
        self.manager
            .login_with_method(
                cancel,
                LoginMethod::<fn(&Url), _>::DeviceCode {
                    endpoint: device_authorization_url.to_owned(),
                    present,
                    browser_fallback,
                },
                failure_message,
            )
            .await
    }
}

struct LoginStatusGuard<'a> {
    manager: &'a OAuthSessionManager,
    credential: Option<StoredToken>,
    completed: bool,
}

impl LoginStatusGuard<'_> {
    fn finish<T>(&mut self, result: &io::Result<T>) {
        self.manager.publish_status(
            match result {
                Ok(_) => OAuthSessionStatus::Succeeded,
                Err(error) => OAuthSessionStatus::Failed {
                    message: error.to_string(),
                },
            },
            self.credential.as_ref(),
        );
        self.completed = true;
    }
}

impl Drop for LoginStatusGuard<'_> {
    fn drop(&mut self) {
        if !self.completed {
            self.manager.publish_status(
                OAuthSessionStatus::Failed {
                    message: "Gateway sign-in was canceled".to_string(),
                },
                self.credential.as_ref(),
            );
        }
    }
}

// The legacy CLI/TUI flow hands browser authorization directly to the user.
pub(super) fn open_browser(url: &Url) {
    eprintln!("Authorize the model provider by opening this URL:\n{url}\n");
    if webbrowser::open(url.as_str()).is_err() {
        eprintln!("Browser launch failed; open the URL above manually.");
    }
}
