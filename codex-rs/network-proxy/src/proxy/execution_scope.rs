use super::*;

pub(super) struct ExecutionScope {
    pub(super) environment_id: String,
    pub(super) execution_id: String,
    pub(super) attribution_token: String,
    pub(super) environment_policy: Option<crate::EnvironmentNetworkPolicy>,
    // Dropping the execution scope closes this channel and cancels remote reviews.
    pub(super) lifetime_tx: tokio::sync::watch::Sender<()>,
    state: Arc<NetworkProxyState>,
}

impl Drop for ExecutionScope {
    fn drop(&mut self) {
        self.state.unregister_execution(&self.attribution_token);
    }
}

impl NetworkProxy {
    /// Waits until every remote decision callback and in-flight request for this
    /// execution has been dropped. Call after the executor has started, when no
    /// further callbacks will be installed for this scope. An unscoped proxy
    /// cannot establish this boundary, so its wait remains pending.
    pub async fn wait_for_remote_policy_deciders(&self) {
        match &self.execution_scope {
            Some(scope) => scope.lifetime_tx.closed().await,
            None => std::future::pending().await,
        }
    }

    /// Returns a proxy with execution-specific attribution and attachment policy.
    pub fn for_execution(
        &self,
        environment_id: &str,
        execution_id: &str,
        attribution_token: String,
        environment_policy: Option<crate::EnvironmentNetworkPolicy>,
        fallback_policy_decider: Option<Arc<dyn NetworkPolicyDecider>>,
    ) -> Result<Self> {
        anyhow::ensure!(
            self.execution_scope.is_none(),
            "cannot scope an execution-scoped network proxy"
        );
        self.state
            .register_execution(&attribution_token, environment_id, execution_id)?;

        let (lifetime_tx, _) = tokio::sync::watch::channel(());
        let mut proxy = self.clone();
        proxy.policy_decider = proxy.policy_decider.or(fallback_policy_decider);
        // Strict attachment allowlists cannot be expanded through approval callbacks.
        if matches!(&environment_policy, Some(policy) if policy.managed_allowed_domains_only) {
            proxy.policy_decider = None;
        }
        proxy.execution_scope = Some(Arc::new(ExecutionScope {
            environment_id: environment_id.to_string(),
            execution_id: execution_id.to_string(),
            attribution_token,
            environment_policy,
            lifetime_tx,
            state: Arc::clone(&self.state),
        }));
        Ok(proxy)
    }

    /// End this execution's file grants without closing its proxy or affecting other commands.
    pub fn revoke_credential_files(&self) {
        if let Some(scope) = &self.execution_scope {
            self.state
                .revoke_execution_file_credentials(&scope.attribution_token);
        }
    }

    /// Prepares masked file contents for this command. Only its attributed proxy connections
    /// can redeem issued placeholders on the supplied HTTPS routes, until the execution ends.
    /// The proxy replaces an exact placeholder in a Bearer token or either decoded Basic field.
    /// A password placeholder used as a Basic username can expose the password in origin logs.
    pub async fn prepare_credential_file(
        &self,
        contents: &[u8],
        extraction: crate::CredentialFileExtraction<'_>,
        https_routes: &[String],
    ) -> Result<Option<Vec<u8>>> {
        let scope = self
            .execution_scope
            .as_ref()
            .context("credential files require an execution-scoped proxy")?;
        self.state
            .for_execution_token(&scope.attribution_token)
            .context("credential file execution has ended")?
            .prepare_credential_file(contents, extraction, https_routes)
            .await
    }
}
