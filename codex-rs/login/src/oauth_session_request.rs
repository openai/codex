//! Coherent request credentials and unauthorized recovery for configured OAuth consumers.
//! The session manager owns observation, refresh, locking, and persistence; a request
//! retains only its rejected token so transport retries cannot forget recovery.

use super::OAuthSessionManager;
use super::RefreshPolicy;
use super::login;
use std::fmt;
use std::io;
use std::sync::Arc;

/// A token and the identity of the exact grant that supplied it.
pub struct OAuthRequestCredentials {
    pub access_token: String,
    pub authorization_id: Option<String>,
}

impl fmt::Debug for OAuthRequestCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuthRequestCredentials")
            .field("access_token", &"<redacted>")
            .field("authorization_id", &self.authorization_id)
            .finish()
    }
}

/// Snapshot of the OAuth session that supplied a request's headers.
#[derive(Clone, Debug)]
pub struct OAuthSessionBinding {
    manager: OAuthSessionManager,
    generation: u64,
}

impl PartialEq for OAuthSessionBinding {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.manager.session, &other.manager.session)
            && self.generation == other.generation
    }
}

impl Eq for OAuthSessionBinding {}

impl OAuthSessionBinding {
    pub fn is_current(&self) -> bool {
        *self.manager.session.owner.borrow() == self.generation
    }

    pub(crate) async fn changed(&self) {
        let mut owner = self.manager.session.owner.subscribe();
        let _ = owner
            .wait_for(|generation| *generation != self.generation)
            .await;
    }
}

impl OAuthSessionManager {
    pub fn binding(&self) -> OAuthSessionBinding {
        OAuthSessionBinding {
            manager: self.clone(),
            generation: *self.session.owner.borrow(),
        }
    }

    /// Capture the binding under the same cache lock as the resolved token.
    pub async fn resolve_bound_access_token(&self) -> io::Result<(String, OAuthSessionBinding)> {
        let grant = self
            .resolve_credentials_with_browser(RefreshPolicy::WhenExpired, login::open_browser)
            .await?;
        Ok((grant.token.access_token, grant.binding))
    }
}

/// One consumer request and its retries, using the existing session's credential state.
pub struct OAuthSessionRequest {
    manager: OAuthSessionManager,
    policy: RefreshPolicy,
    sent_token: Option<String>,
}

impl OAuthSessionRequest {
    pub(super) fn new(manager: OAuthSessionManager) -> Self {
        Self {
            manager,
            policy: RefreshPolicy::ObserveStored,
            sent_token: None,
        }
    }

    /// Observes persisted credentials using the existing session lifecycle. The returned
    /// identity is captured with the token, never read separately after resolution.
    pub async fn credentials(&mut self) -> io::Result<OAuthRequestCredentials> {
        let token = self
            .manager
            .resolve_credentials_with_browser(self.policy.clone(), login::open_browser)
            .await?
            .token;
        self.sent_token = Some(token.access_token.clone());
        Ok(OAuthRequestCredentials {
            access_token: token.access_token,
            authorization_id: token.authorization_id,
        })
    }

    /// Marks the sent credential as rejected. Callers bound unauthorized replays;
    /// transient transport failures retain this state until resolution succeeds.
    pub fn reject_credentials(&mut self) -> bool {
        let Some(token) = self.sent_token.take() else {
            return false;
        };
        self.policy = RefreshPolicy::AfterRejection(token);
        true
    }

    /// Identifies credential failures that belong to unauthorized recovery.
    pub fn is_recovering(&self) -> bool {
        matches!(self.policy, RefreshPolicy::AfterRejection(_))
    }
}
