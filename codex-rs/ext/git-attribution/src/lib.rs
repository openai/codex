mod policy;
mod world_state;

use std::sync::Arc;

use codex_extension_api::ContextContributor;
use codex_extension_api::ExtensionData;
use codex_extension_api::ExtensionFuture;
use codex_extension_api::ExtensionRegistryBuilder;
use codex_extension_api::ThreadLifecycleContributor;
use codex_extension_api::ThreadStartInput;
use codex_extension_api::ThreadStopInput;
use codex_extension_api::WorldStateContributionInput;
use codex_extension_api::WorldStateSectionContribution;
use codex_http_client::HttpClientFactory;
use codex_login::AuthManager;
use codex_model_provider::ProviderAuthContext;
use tokio_util::task::AbortOnDropHandle;

use crate::policy::GitAttributionPolicy;
use crate::policy::auth_generation;
use crate::policy::cached_attribution_policy;
use crate::policy::resolve_attribution_policy;
use crate::world_state::git_attribution_world_state_section;

/// Contributes model instructions for agent-created git commits and pull requests.
#[derive(Clone)]
struct GitAttributionExtension {
    auth_manager: Arc<AuthManager>,
    base_url: String,
    http_client_factory: HttpClientFactory,
}

impl GitAttributionExtension {
    fn thread_auth(&self, thread_store: &ExtensionData) -> ProviderAuthContext {
        thread_store
            .get::<ProviderAuthContext>()
            .as_deref()
            .cloned()
            .unwrap_or_else(|| ProviderAuthContext {
                credentials: Arc::clone(&self.auth_manager),
                runtime_auth: None,
            })
    }
}

// The first turn or thread shutdown takes sole ownership by removing this attachment.
struct GitAttributionPrewarm {
    auth_generation: u64,
    task: AbortOnDropHandle<Option<GitAttributionPolicy>>,
}

impl ContextContributor for GitAttributionExtension {
    fn contribute_world_state<'a>(
        &'a self,
        input: WorldStateContributionInput<'a>,
    ) -> ExtensionFuture<'a, Vec<WorldStateSectionContribution>> {
        Box::pin(async move {
            let auth = self.thread_auth(input.thread_store);
            let auth_manager = &auth.credentials;
            let enabled = loop {
                let current_auth_generation = auth_generation(auth_manager.as_ref());
                if let Some(policy) = cached_attribution_policy(
                    input.thread_store,
                    input.turn_store,
                    current_auth_generation,
                ) {
                    if current_auth_generation == auth_generation(auth_manager.as_ref()) {
                        break policy.enabled;
                    }
                    continue;
                }

                let prewarm = input
                    .thread_store
                    .remove::<GitAttributionPrewarm>()
                    .and_then(Arc::into_inner)
                    .filter(|prewarm| prewarm.auth_generation == current_auth_generation);
                let policy = if let Some(prewarm) = prewarm
                    && let Ok(policy) = prewarm.task.await
                    && policy.as_ref().is_none_or(GitAttributionPolicy::is_fresh)
                {
                    policy
                } else {
                    resolve_attribution_policy(
                        auth_manager,
                        &self.base_url,
                        &self.http_client_factory,
                        auth.runtime_auth.as_ref(),
                    )
                    .await
                };
                let Some(policy) = policy else {
                    input.turn_store.insert(GitAttributionPolicy {
                        auth_generation: current_auth_generation,
                        enabled: false,
                        retry_at: None,
                    });
                    break false;
                };

                let timed_out = policy.retry_at.is_some();
                if !timed_out
                    || (policy.auth_generation == current_auth_generation
                        && current_auth_generation == auth_generation(auth_manager.as_ref()))
                {
                    // Prefer newer auth entries and resolved policies across concurrent lookups.
                    input.thread_store.insert_if(policy, |cached| {
                        cached.is_none_or(|cached| {
                            cached.auth_generation < policy.auth_generation
                                || (cached.auth_generation == policy.auth_generation
                                    && (!timed_out || cached.retry_at.is_some()))
                        })
                    });
                }
                if timed_out || policy.auth_generation == auth_generation(auth_manager.as_ref()) {
                    break policy.enabled;
                }
            };
            vec![git_attribution_world_state_section(enabled)]
        })
    }
}

impl<C: Sync> ThreadLifecycleContributor<C> for GitAttributionExtension {
    fn on_thread_start<'a>(&'a self, input: ThreadStartInput<'a, C>) -> ExtensionFuture<'a, ()> {
        Box::pin(async move {
            let auth = self.thread_auth(input.thread_store);
            if !auth.credentials.current_auth_uses_codex_backend() {
                return;
            }

            // Overlap the settings request with MCP startup.
            let auth_generation = auth_generation(&auth.credentials);
            let extension = self.clone();
            let task = AbortOnDropHandle::new(tokio::spawn(async move {
                resolve_attribution_policy(
                    &auth.credentials,
                    &extension.base_url,
                    &extension.http_client_factory,
                    auth.runtime_auth.as_ref(),
                )
                .await
            }));
            input.thread_store.insert(GitAttributionPrewarm {
                auth_generation,
                task,
            });
        })
    }

    fn on_thread_stop<'a>(&'a self, input: ThreadStopInput<'a>) -> ExtensionFuture<'a, ()> {
        Box::pin(async move {
            if let Some(prewarm) = input
                .thread_store
                .remove::<GitAttributionPrewarm>()
                .and_then(Arc::into_inner)
            {
                prewarm.task.abort();
                let _ = prewarm.task.await;
            }
        })
    }
}

/// Installs the git-attribution contributors into the extension registry.
pub fn install<C: Sync>(
    registry: &mut ExtensionRegistryBuilder<C>,
    auth_manager: Arc<AuthManager>,
    base_url: String,
    http_client_factory: HttpClientFactory,
) {
    let extension = Arc::new(GitAttributionExtension {
        auth_manager,
        base_url,
        http_client_factory,
    });
    registry.thread_lifecycle_contributor(extension.clone());
    registry.prompt_contributor(extension);
}

#[cfg(test)]
#[path = "git_attribution_tests.rs"]
mod tests;
