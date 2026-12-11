//! Only explicit selection grants command admission to a subscribed Cloud task.

use super::*;
use color_eyre::eyre::ensure;

type Response = oneshot::Sender<io::Result<crate::RequestResult>>;

pub(super) fn rejected(error: color_eyre::Report) -> io::Result<crate::RequestResult> {
    let rpc = error.root_cause().downcast_ref();
    let blocked = rpc.and_then(idle::blocked_recovery);
    if blocked == Some(idle::SIGN_IN_AGAIN) || error.is::<CloudRecoverySignInChanged>() {
        return Err(io::Error::other(CloudRecoverySignInChanged));
    }
    let activation = error.downcast_ref();
    if !idle::transient(rpc) || matches!(activation, Some(cloud::MutationError::OutcomeUnknown(_)))
    {
        // A denied, missing or ambiguously activated task needs an explicit reopen.
        return Err(io::ErrorKind::Unsupported.into());
    }
    Ok(request_result(Err(error)))
}

impl Replies {
    pub(super) async fn authorize(
        &mut self,
        requests: &requests::Requests,
        mut response: Response,
        output: &mpsc::UnboundedSender<AppServerEvent>,
    ) -> Option<Response> {
        let idle = self.idle.as_ref().filter(|r| r.login.supports_recovery());
        let login = idle.map(|r| Arc::clone(&r.login));
        let check = check_login(login.as_deref(), &requests.client);
        tokio::select! {
            biased;
            _ = output.closed() => None,
            _ = response.closed() => None,
            result = self.while_listening(check, output) => match result {
                Ok(()) => Some(response),
                Err(error) => { let _ = response.send(rejected(error)); None }
            }
        }
    }
}

pub(super) async fn check_login(login: Option<&idle::Login>, client: &cloud::Client) -> Result<()> {
    let blocked = CLOUD_RECOVERY_NETWORK_BLOCKED;
    if let Some(login) = login {
        let timeout = std::time::Duration::from_secs(/*secs*/ 8);
        let current = tokio::time::timeout(timeout, login.current()).await?;
        ensure!(current, CloudRecoverySignInChanged);
        ensure!(login.permit.check().is_ok(), blocked);
    }
    ensure!(client.model_catalog_is_current(), blocked);
    Ok(())
}
