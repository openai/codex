//! Registers Guardian classification and handles thread, skill, and tool lifecycle hooks.

use std::sync::Arc;
use std::sync::Weak;

use codex_core::ThreadManager;
use codex_core::config::Config;
use codex_core::context::GuardianReviewEvidence;
use codex_core::context::NodeReplReviewEvidence;
use codex_extension_api::ExtensionEventSink;
use codex_extension_api::ExtensionFuture;
use codex_extension_api::ExtensionRegistryBuilder;
use codex_extension_api::ExtensionWarning;
use codex_extension_api::GuardianV2Enabled;
use codex_extension_api::SkillInvocationContributor;
use codex_extension_api::SkillInvocationInput;
use codex_extension_api::ThreadLifecycleContributor;
use codex_extension_api::ThreadStartInput;
use codex_extension_api::ThreadStopInput;
use codex_extension_api::ToolFinishInput;
use codex_extension_api::ToolLifecycleContributor;
use codex_extension_api::ToolLifecycleFuture;
use codex_extension_api::ToolStartInput;
use codex_features::Feature;
use codex_login::AuthManager;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::protocol::has_full_access;

use super::config::GuardianV2Config;
use super::conversation::ConversationBackend;
use super::coverage::background_scoring_allowed;
use super::sampler::LunaSampler;
use super::trusted_skills::TrustedSkillRoots;

#[derive(Clone)]
pub(super) struct GuardianV2Extension {
    auth_manager: Arc<AuthManager>,
    pub(super) event_sink: Arc<dyn ExtensionEventSink>,
    pub(super) thread_manager: Weak<ThreadManager>,
}

impl ThreadLifecycleContributor<Config> for GuardianV2Extension {
    fn on_thread_start<'a>(
        &'a self,
        input: ThreadStartInput<'a, Config>,
    ) -> ExtensionFuture<'a, ()> {
        Box::pin(async move {
            if !input.config.features.enabled(Feature::GuardianApproval) {
                return;
            }

            let has_explicit_guardian_provider = input.config.guardian_model_provider.is_some();
            let model = if has_explicit_guardian_provider {
                None
            } else {
                input.thread_store.get::<ModelInfo>()
            };
            let thread_id = input.thread_store.level_id().to_string();
            let guardian_config = match GuardianV2Config::resolve(input.config) {
                Ok(config) => config,
                Err(error) => {
                    self.event_sink.emit_warning(ExtensionWarning {
                        thread_id,
                        turn_id: None,
                        message: error,
                    });
                    return;
                }
            };
            let policy = guardian_config.policy_for_model(
                model.as_deref(),
                input.config.config_layer_stack.requirements(),
            );
            let scoring_enabled = policy.scoring_enabled();
            let should_start_scoring = scoring_enabled
                && background_scoring_allowed(input.config.approvals_reviewer, || {
                    has_full_access(
                        input.config.permissions.approval_policy.value(),
                        &input.config.permissions.effective_permission_profile(),
                        input
                            .environments
                            .iter()
                            .map(|environment| &environment.config),
                    )
                });
            let sampler_config = match super::startup::sampler_config(&input).await {
                Ok(config) => config,
                Err(error) => {
                    self.event_sink.emit_warning(ExtensionWarning {
                        thread_id,
                        turn_id: None,
                        message: format!("Guardian inference setup failed: {error}"),
                    });
                    return;
                }
            };

            if scoring_enabled && guardian_config.transcript.include_images {
                input
                    .thread_store
                    .get_or_init(NodeReplReviewEvidence::default)
                    .enable_image_capture();
            }
            input.thread_store.remove::<LunaSampler>();
            let sampler = input
                .thread_store
                .get_or_init(|| LunaSampler::new(sampler_config));
            if should_start_scoring {
                sampler.ensure_catalog_initialized().await;
            }
            ConversationBackend::install(
                input.thread_store,
                ConversationBackend::new(
                    Arc::clone(&sampler),
                    input.config.guardian_policy_revision,
                    input.extension_metrics.clone(),
                ),
            );
            input
                .thread_store
                .remove::<super::decisions::DecisionsSampler>();
            if !has_explicit_guardian_provider
                && input
                    .config
                    .features
                    .enabled(Feature::GuardianV2DecisionsComparison)
                && let Some(decisions_sampler) =
                    super::startup::decisions_sampler(&input, &self.auth_manager)
            {
                input.thread_store.insert(decisions_sampler);
            }
            input.thread_store.insert(guardian_config);

            // Preserve the answer path selected by the host for this thread.
            input.thread_store.get_or_init(|| {
                GuardianReviewEvidence::new(input.config.guardian_async_context_budgeting())
            });
            if scoring_enabled {
                input.thread_store.insert(GuardianV2Enabled);
            }

            // Keep the sampler available for later automatic review, but do not
            // prewarm while User approval mode or Full Access is selected.
            if should_start_scoring {
                tokio::spawn(async move {
                    sampler.prewarm().await;
                });
            }
        })
    }
    fn on_thread_stop<'a>(&'a self, input: ThreadStopInput<'a>) -> ExtensionFuture<'a, ()> {
        Box::pin(async move {
            ConversationBackend::stop(input.thread_store).await;
        })
    }
}

struct LocalSkillTrust;

impl ThreadLifecycleContributor<Config> for LocalSkillTrust {
    fn on_thread_start<'a>(
        &'a self,
        input: ThreadStartInput<'a, Config>,
    ) -> ExtensionFuture<'a, ()> {
        Box::pin(async move {
            if input.thread_store.get::<GuardianV2Config>().is_some() {
                input
                    .thread_store
                    .insert(TrustedSkillRoots::from_config(input.config));
            }
        })
    }
}

impl SkillInvocationContributor for LocalSkillTrust {
    fn requires_host_skill_discovery(&self) -> bool {
        false
    }

    fn on_skill_invocation<'a>(
        &'a self,
        input: SkillInvocationInput<'a>,
    ) -> ExtensionFuture<'a, ()> {
        Box::pin(async move {
            let Some(roots) = input.thread_store.get::<TrustedSkillRoots>() else {
                return;
            };
            let Some(skill_path) = roots.trusted_skill_path(input.skill_resource) else {
                return;
            };
            let Some(evidence) = input.thread_store.get::<GuardianReviewEvidence>() else {
                return;
            };
            evidence.record_trusted_skill(input.turn_id, skill_path);
        })
    }
}

impl ToolLifecycleContributor for GuardianV2Extension {
    fn on_tool_start<'a>(&'a self, input: ToolStartInput<'a>) -> ToolLifecycleFuture<'a> {
        Box::pin(self.score_tool(input))
    }

    fn on_tool_finish<'a>(&'a self, input: ToolFinishInput<'a>) -> ToolLifecycleFuture<'a> {
        Box::pin(async move {
            if let Some(cache) = input.turn_store.get::<ConversationBackend>() {
                cache.progress.finish(input.call_id);
            }
        })
    }
}

/// Installs feature-gated Guardian V2 tool classification for each thread.
pub fn install(
    registry: &mut ExtensionRegistryBuilder<Config>,
    auth_manager: Arc<AuthManager>,
    thread_manager: Weak<ThreadManager>,
) {
    let extension = Arc::new(GuardianV2Extension {
        auth_manager,
        event_sink: registry.event_sink(),
        thread_manager,
    });
    registry.thread_lifecycle_contributor(extension.clone());
    registry.approval_review_contributor(Arc::new(super::approval::GuardianApprovalReviewer {
        thread_manager: extension.thread_manager.clone(),
    }));
    registry.tool_lifecycle_contributor(extension);
}

/// Register after [`crate::install`] when the host's skill directories belong to the user.
pub fn install_local_skill_trust(registry: &mut ExtensionRegistryBuilder<Config>) {
    let trust = Arc::new(LocalSkillTrust);
    registry.thread_lifecycle_contributor(trust.clone());
    registry.skill_invocation_contributor(trust);
}

#[cfg(test)]
#[path = "extension_tests.rs"]
mod tests;
