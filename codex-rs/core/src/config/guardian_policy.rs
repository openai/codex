//! Resolves Guardian requirements and retained configuration fallbacks identically
//! during startup and runtime publication.

use super::guardian_policy_config_from_requirements;
use super::normalize_guardian_policy_config;
use codex_config::ConfigRequirements;
use codex_config::ConfigRequirementsToml;
use codex_config::GuardianPolicySnapshot;
use codex_config::config_toml::AutoReviewToml;
use codex_protocol::config_types::ApprovalsReviewer;
use codex_protocol::openai_models::ModelOrigin;

impl super::Config {
    pub(crate) fn requires_trusted_guardian_template(&self) -> bool {
        self.managed_guardian_policy().is_some() || self.has_guardian_extra_policy()
    }

    pub(crate) fn has_guardian_extra_policy(&self) -> bool {
        self.guardian_extra_policy
            .as_deref()
            .is_some_and(|policy| !policy.trim().is_empty())
    }

    /// Only an organization-pinned local catalog may tune a managed review.
    pub(crate) fn allows_guardian_threshold(&self, origin: ModelOrigin) -> bool {
        origin != ModelOrigin::ExplicitConfig
            || self.config_layer_stack.loaded_model_catalog_is_pinned()
            || !(self.requires_trusted_guardian_template()
                || self.config_layer_stack.has_managed_guardian_fallback())
    }

    pub(crate) fn apply_guardian_policy(
        &mut self,
        snapshot: &GuardianPolicySnapshot,
    ) -> std::io::Result<()> {
        self.config_layer_stack.apply_guardian_policy(snapshot);
        let fallback = self.config_layer_stack.guardian_config()?;
        (self.guardian_policy_config, self.guardian_extra_policy) = resolve_guardian_policy_text(
            self.config_layer_stack.requirements_toml(),
            Some(&fallback),
        );
        self.guardian_policy_revision = snapshot.revision;
        Ok(())
    }
}

pub(crate) fn resolve_guardian_policy_text(
    requirements: &ConfigRequirementsToml,
    fallback: Option<&AutoReviewToml>,
) -> (Option<String>, Option<String>) {
    let policy = guardian_policy_config_from_requirements(requirements).or_else(|| {
        normalize_guardian_policy_config(fallback.and_then(|fallback| fallback.policy.as_deref()))
    });
    let extra = normalize_guardian_policy_config(requirements.guardian_extra_policy.as_deref());
    (policy, extra)
}

/// Resolves the effective reviewer without replacing the retained request.
/// Trusted private reviewers omit the model to bypass model-required review.
pub(crate) fn resolve_guardian_reviewer(
    requested: ApprovalsReviewer,
    model: Option<&str>,
    requirements: &ConfigRequirements,
) -> super::ConstraintResult<ApprovalsReviewer> {
    let reviewer = if model.is_some_and(|model| requirements.auto_review_required_for_model(model))
    {
        ApprovalsReviewer::AutoReview
    } else if requirements.approvals_reviewer.can_set(&requested).is_ok() {
        requested
    } else {
        requirements.approvals_reviewer.value()
    };
    requirements.approvals_reviewer.can_set(&reviewer)?;
    Ok(reviewer)
}
