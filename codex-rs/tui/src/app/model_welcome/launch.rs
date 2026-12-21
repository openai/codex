//! Picker access gates new threads. The announcement gates restores and opt-ins.
use super::*;
use crate::app::model_defaults::DefaultSave;
use crate::config_update::replace_config_value;
use crate::local_settings::LocalSettings;
use crate::service_tier_resolution::effective_service_tier;
use codex_model_provider_info::OPENAI_PROVIDER_ID;
use codex_protocol::account::PlanType;

pub(super) use super::target::ASTRA;
use super::target::older_astra;
const SOL: &str = "gpt-6.2-sol";
const PLAN_EFFORT: &str = "plan_mode_reasoning_effort";
const SETTINGS: [&str; 3] = ["model", "model_reasoning_effort", PLAN_EFFORT];

fn consumer_or_business(plan: PlanType) -> bool {
    use PlanType::*;
    plan.is_team_like() || matches!(plan, Free | Go | Plus | Pro | ProLite | ProMax | Business)
}

/// Project and launch pins block promotion. Keep an explicitly saved opt-out.
fn user_defaults(config: &Config, save: Option<&str>) -> bool {
    use codex_config::ConfigLayerSource::*;
    let stack = &config.config_layer_stack;
    let policy = stack.requirements_toml().models.as_ref();
    let managed = policy.and_then(|m| m.new_thread.as_ref());
    let provider = config.model_providers.get(OPENAI_PROVIDER_ID);
    let opt_out = save.is_some_and(older_astra);
    config.model_provider_id == OPENAI_PROVIDER_ID
        && provider.is_some_and(|p| p.is_openai() && p.base_url.is_none())
        && config.model_catalog.is_none()
        && !stack.requirements().auto_review_required_for_model(ASTRA)
        && !managed.is_some_and(|d| d.model.is_some() || d.model_reasoning_effort.is_some())
        && (save != Some(ASTRA) || managed.is_none())
        && stack.layers_high_to_low().all(|l| {
            let has = |k: &str| k.split('.').try_fold(&l.config, |v, k| v.get(k)).is_some();
            // A saved model outlives any temporary speed and access settings.
            let speed = ["service_tier", "notice.fast_default_opt_out"];
            let fast = ["features.fast_mode", "features.ultrafast_mode"];
            let access = ["daybreak", "features.cli_daybreak"];
            let temporary = || [speed, fast, access].into_iter().flatten().any(has);
            matches!(l.name, User { profile: None, .. })
                || (opt_out && matches!(l.name, SessionFlags | Project { .. }))
                || (!SETTINGS.into_iter().any(has) && (save != Some(ASTRA) || !temporary()))
        })
}

fn visible<'a>(models: &'a [ModelPreset], id: &str) -> Option<&'a ModelPreset> {
    if id == ASTRA && target::superseded(models) {
        return None;
    }
    let mut visible = models.iter().filter(|m| m.show_in_picker);
    visible.find(|m| m.model == id && m.model_specialty.is_none())
}

fn supported(m: &ModelPreset, e: &ReasoningEffort) -> bool {
    m.supported_reasoning_efforts.iter().any(|l| &l.effort == e)
}

pub(super) fn same_effort(
    models: &[ModelPreset],
    source: &str,
    effort: Option<ReasoningEffort>,
    target: &ModelPreset,
) -> Option<ReasoningEffort> {
    let previous = models.iter().find(|m| m.model == source);
    if previous.is_some_and(|m| m.model_specialty.is_some()) {
        return None;
    }
    let effort = effort.or_else(|| {
        let previous = previous?;
        let default = &previous.default_reasoning_effort;
        (!matches!(default, ReasoningEffort::Max | ReasoningEffort::Ultra)).then(|| default.clone())
    })?;
    supported(target, &effort).then_some(effort)
}

pub(in crate::app) fn skipped_upgrade(models: &[ModelPreset], model: &str) -> Option<&'static str> {
    (older_astra(model) && visible(models, ASTRA).is_some()).then_some(ASTRA)
}

fn declined(settings: &LocalSettings, source: &str) -> bool {
    matches!(settings.notices.model_migrations.get(source), Some(id) if id == ASTRA)
}

/// Stage the first frame and thread/start together, without saving automatic choices.
pub(in crate::app) fn new_thread(
    config: &mut Config,
    choices: &mut crate::app_server_session::StartupLaunchChoices,
    settings: &LocalSettings,
    models: &[ModelPreset],
    plan: Option<PlanType>,
) {
    let plan = plan.filter(|p| consumer_or_business(*p) || p.is_workspace_account());
    let (Some(plan), Some(astra)) = (plan, visible(models, ASTRA)) else {
        return;
    };
    let pinned = choices.model.is_some() || choices.effort.is_some();
    if pinned || !user_defaults(config, /*save*/ None) {
        return;
    }
    let effort = config.model_reasoning_effort.clone();
    let upgrade = |e| (astra, e);
    let selected = match config.model.as_deref() {
        Some(old) if older_astra(old) && !declined(settings, old) => {
            same_effort(models, old, effort, astra).map(upgrade)
        }
        Some(_) => return,
        None if consumer_or_business(plan) => effort.or_else(|| target::light(astra)).map(upgrade),
        None => visible(models, SOL).map(|m| (m, effort.unwrap_or(ReasoningEffort::Medium))),
    };
    let plan = config.plan_mode_reasoning_effort.as_ref();
    if let Some((target, effort)) = selected
        && compatible(config, settings, models, target, /*saving_for*/ None)
        && supported(target, &effort)
        && plan.is_none_or(|p| supported(target, p))
    {
        config.model = Some(target.model.clone());
        choices.model.clone_from(&config.model);
        choices.effort = Some(serde_json::json!(effort));
        config.model_reasoning_effort = Some(effort);
    }
}

/// Future threads use device preferences, which can differ from a restored thread.
pub(super) fn compatible(
    config: &Config,
    settings: &LocalSettings,
    models: &[ModelPreset],
    target: &ModelPreset,
    saving_for: Option<PlanType>,
) -> bool {
    let default = models.iter().find(|m| m.is_default);
    let fallback = default.or_else(|| models.first()).map_or(SOL, |m| &m.model);
    // Switching tasks can replace App's tier with the restored thread's explicit Standard.
    let user = config.config_layer_stack.get_active_user_layer();
    let saved = |key: &str| user?.config.get(key)?.as_str();
    let tier = saved("service_tier").map(crate::service_tier_resolution::normalize_tier);
    let (source, tier) = if saving_for.is_some() {
        (saved("model"), tier.as_deref())
    } else {
        (config.model.as_deref(), config.service_tier.as_deref())
    };
    let (opt_out, features) = (settings.notices.fast_default_opt_out, config.features.get());
    let speed = |id: &str, tier, opt| effective_service_tier(tier, opt, features, id, models);
    let daybreak = config.daybreak_enabled && features.enabled(Feature::CliDaybreak);
    let accessible = match &target.available_access_programs {
        Some(p) if p.daybreak().is_some() => daybreak || p.standard().is_some(),
        _ => !config.daybreak_enabled,
    };
    // Enterprise can start on Standard Sol even if the picker defaults to Fast.
    let enterprise = target.model == SOL || saving_for.is_some_and(|p| !consumer_or_business(p));
    let standard_sol = enterprise && speed(SOL, tier, opt_out).is_none();
    let source = source.unwrap_or(if standard_sol { SOL } else { fallback });
    let next = speed(&target.model, tier, opt_out);
    // Core can drop an unsupported preference, exposing a paid default.
    let stable = next.is_some() || speed(&target.model, None, None).is_none();
    accessible && stable && speed(source, tier, opt_out) == next
}

/// A later switch back is a per-thread opt-out, even before a turn is sent.
/// Fall back to the offer for missing, partial, compressed, or expensive histories.
fn previously_upgraded(path: &std::path::Path, id: ThreadId) -> Option<bool> {
    use codex_protocol::protocol::EventMsg;
    use codex_rollout::RolloutItem;
    use std::io::Read;

    const LIMIT: u64 = 16 * 1024 * 1024;
    if !std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() < LIMIT) {
        return None;
    }
    let history = std::io::read_to_string(std::fs::File::open(path).ok()?.take(LIMIT)).ok()?;
    if history.len() as u64 == LIMIT || !history.ends_with('\n') {
        return None;
    }
    let mut lines = history.lines();
    let head = codex_rollout::parse_rollout_line(lines.next()?).ok()?;
    if !matches!(head.item, RolloutItem::SessionMeta(m) if m.meta.id == id && m.meta.history_base.is_none())
    {
        return None;
    }
    for line in lines.filter(|l| l.contains("thread_settings_applied")) {
        let item = codex_rollout::parse_rollout_line(line).ok()?.item;
        if matches!(item, RolloutItem::EventMsg { event: EventMsg::ThreadSettingsApplied(e), .. }
            if e.thread_id.is_none_or(|owner| owner == id) && e.thread_settings.model == ASTRA)
        {
            return Some(true);
        }
    }
    Some(false)
}

impl super::ModelWelcome {
    pub(crate) const TARGET: &str = ASTRA;
    pub(crate) fn protected(r: &codex_app_server_protocol::ConfigRequirements) -> bool {
        let policy = r.auto_review.as_ref();
        let defaults = r.models.as_ref().and_then(|m| m.new_thread.as_ref());
        r.model_catalog_json.is_some()
            || defaults.is_some_and(|d| d.model.is_some() || d.model_reasoning_effort.is_some())
            || policy.is_some_and(|p| p.required_on_models.iter().flatten().any(|id| id == ASTRA))
    }

    pub(crate) fn can_promote(response: &crate::config_update::EffectiveConfig) -> bool {
        let config = &response.config;
        let custom = |k: &str| config.additional.get(k).is_some_and(|v| !v.is_null());
        let provider = config.model_provider.as_deref();
        provider.is_none_or(|id| id == OPENAI_PROVIDER_ID)
            && !(custom("openai_base_url") || custom("model_catalog_json"))
            && response.layers.as_ref().is_some_and(|layers| {
                layers.iter().all(|l| {
                    !l["disabledReason"].is_null()
                        || (l["name"]["type"] == "user" && l["name"]["profile"].is_null())
                        || SETTINGS.iter().all(|key| l["config"].get(*key).is_none())
                })
            })
    }
}

impl App {
    pub(in crate::app) fn refresh_model_policy(&mut self, server: &AppServerSession) {
        if let Some(w) = &mut self.chat_widget.model_welcome {
            w.blocked = server.model_upgrades_blocked;
            w.save_pinned = server.save_pinned || server.managed_new_thread_defaults().is_some();
        }
    }

    pub(in crate::app) fn can_choose_launch_default(&self, save: Option<&str>) -> bool {
        let widget = &self.chat_widget;
        let plan = widget.account_plan;
        let catalog = widget.model_catalog();
        let decline = save.is_some_and(older_astra);
        widget.thread_params_mode == crate::ThreadParamsMode::Embedded
            && widget.has_chatgpt_account()
            && (decline || !widget.model_welcome.as_ref().is_some_and(|w| w.blocked))
            && catalog.is_default_provider()
            && catalog.provider() == Some(OPENAI_PROVIDER_ID)
            && !catalog.provider_may_have_changed()
            && plan.is_some_and(|p| consumer_or_business(p) || p.is_workspace_account())
            && self.loader_overrides.user_config_profile.is_none()
            && (self.harness_overrides.model.is_none() || decline)
            && (save != Some(ASTRA) || self.harness_overrides.service_tier.is_none())
            && user_defaults(widget.config_ref(), save)
    }

    pub(super) async fn upgrade_restored_model(&mut self, server: &mut AppServerSession) {
        // Do not rerun on redraw or spend the opt-in when another thread is upgraded.
        let widget = &self.chat_widget;
        if widget.account_plan.is_some_and(consumer_or_business)
            && widget.composer_is_empty()
            && server.thread_settings_update_supported
            && let Some(change) = self.model_candidate(/*fresh*/ None, Candidate::Restore)
            && change.save_default
            && change.thread.backend_id == server.backend_id()
            && !declined(&self.local_settings, &change.source)
            && let Some(path) = widget.rollout_path()
        {
            let thread = change.thread.thread_id;
            let history = tokio::task::spawn_blocking(move || previously_upgraded(&path, thread));
            let timeout = super::Duration::from_millis(250);
            let Ok(Ok(Some(tried))) = tokio::time::timeout(timeout, history).await else {
                return;
            };
            if tried {
                self.chat_widget.model_welcome = None;
                return;
            }
            // Another client of the local daemon may have changed this thread during the read.
            if !server.uses_embedded_app_server() {
                let Ok(live) = server.thread_read(thread, /*include_turns*/ false).await else {
                    return;
                };
                if live.status != codex_app_server_protocol::ThreadStatus::Idle
                    || live.model_provider != change.provider
                    || live.model.as_deref() != Some(&change.source)
                    || live.reasoning_effort != widget.current_reasoning_effort()
                    || live.daybreak_enabled.unwrap_or(false) != widget.daybreak_enabled
                {
                    return;
                }
            }
            let name = change.name.clone();
            if self.apply_model_change(server, change).await {
                if let Some(welcome) = &mut self.chat_widget.model_welcome {
                    welcome.dismiss();
                }
                let message = format!("Upgraded this thread to {name}. Use /model to change it.");
                self.chat_widget.add_info_message(message, /*hint*/ None);
            }
        }
    }

    /// Only an explicit acceptance may promote the user default.
    pub(super) async fn save_launch_choice(&mut self, server: &AppServerSession, model: &str) {
        let widget = &self.chat_widget;
        // Ultra belongs to this thread. Keep the normal Default and Plan preferences.
        let mut effort = widget.current_collaboration_mode().reasoning_effort();
        if effort == Some(ReasoningEffort::Ultra) {
            let saved = self.config.model_reasoning_effort.as_ref();
            effort = self.default_reasoning_effort_for_conversation_model(model, saved);
        }
        let plan = widget.config_ref().plan_mode_reasoning_effort.clone();
        let plan = plan.filter(|p| *p != ReasoningEffort::Ultra);
        let mut edits = crate::config_update::build_model_selection_edits(model, effort.as_ref());
        if let Some(plan) = &plan {
            edits.push(replace_config_value(PLAN_EFFORT, serde_json::json!(plan)));
        }
        let save = self.persist_model_defaults(server.request_handle(), edits, "model defaults");
        match save.await {
            Ok(DefaultSave::Saved) => {}
            Ok(DefaultSave::SessionOnly) => return,
            Err(err) => {
                let error = crate::config_update::format_config_error(&err);
                let message = format!("Changed this thread. Failed to save default model: {error}");
                self.chat_widget.add_error_message(message);
                return;
            }
        }
        // A later Ultra selection recovers the last saved effort from App's config.
        self.config.model = Some(model.into());
        self.config.model_reasoning_effort = effort;
        if plan.is_some() {
            self.config.plan_mode_reasoning_effort = plan;
        }
    }
}
