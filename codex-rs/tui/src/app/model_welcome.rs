//! One-time model introductions and catalog-gated upgrades for restored threads.

pub(super) mod launch;
mod star;
pub(super) mod target;
#[cfg(test)]
#[path = "model_welcome_tests.rs"]
mod tests;

use super::*;
use crate::empty_state_animation::ComposerState;
use crate::empty_state_animation::EmptyStateAnimation;
use crate::key_hint::ShortcutHint;
use crate::keymap::KeymapContext::Composer;
use codex_app_server_protocol::ThreadSettings;
use codex_protocol::config_types::ModeKind;
use codex_protocol::openai_models::ReasoningEffort;
use ratatui::buffer::Buffer;
use ratatui::widgets::Widget;

/// Keep separate per-launch limits across thread and config changes.
#[derive(Default)]
pub(super) struct Introductions {
    seen: HashSet<String>,
    #[cfg(test)]
    now: Option<i64>,
}

#[derive(Default)]
#[cfg_attr(test, derive(Clone))]
pub(crate) struct ModelWelcome {
    blocked: bool,
    save_pinned: bool,
    resumed: bool,
    dismissed: bool,
    seen: Option<String>,
    visible: Option<(Offer, Rect)>,
    pending: Option<Box<Trial>>,
    writes: std::ops::Range<usize>,
    recent: std::collections::VecDeque<(Box<ThreadSettingsUpdateParams>, bool)>,
    before_switch: usize,
}

#[cfg_attr(test, derive(Clone))]
struct Trial {
    pick: Offer,
    mode: ModeKind,
    acks: std::ops::Range<usize>,
}

impl ModelWelcome {
    pub(crate) fn park(&mut self) {
        self.visible = None;
        self.pending = None;
        self.recent.clear();
        self.writes.start = self.writes.end;
    }

    /// A queued first prompt may need the accepted model after the welcome disappears.
    pub(crate) fn dismiss(&mut self) {
        self.dismissed = true;
        self.visible = None;
        self.seen = None;
    }
}

#[derive(Clone, PartialEq)]
pub(super) struct Offer {
    thread: crate::backend_id::ThreadKey,
    provider: String,
    source: String,
    target: String,
    name: String,
    effort: Option<ReasoningEffort>,
    other_effort: Option<ReasoningEffort>,
    save_default: bool,
    tier: Option<String>,
    shortcut: Option<ShortcutHint>,
    pointer: bool,
    pub(super) resumed: bool,
    key: String,
    started: Option<Instant>,
    drift: Option<Rect>,
}

enum Candidate {
    Screen { owned: bool },
    Restore,
}

impl App {
    /// Call only after restoring the chosen thread's settings and draft.
    pub(super) async fn resume_welcome(&mut self, server: &mut AppServerSession, thread: ThreadId) {
        if self.active_thread_id() == Some(thread)
            && !self.chat_widget.is_user_turn_pending_or_running()
            && let Some(welcome) = &mut self.chat_widget.model_welcome
            && !welcome.dismissed
            && !welcome.resumed
        {
            welcome.resumed = true;
            self.refresh_model_policy(server);
            Box::pin(self.upgrade_restored_model(server)).await;
        }
    }

    pub(super) fn model_offer(&self, fresh: Option<ComposerState>, owned: bool) -> Option<Offer> {
        self.model_candidate(fresh, Candidate::Screen { owned })
    }

    fn model_candidate(&self, fresh: Option<ComposerState>, context: Candidate) -> Option<Offer> {
        let widget = &self.chat_widget;
        let welcome = widget.model_welcome.as_ref().filter(|w| !w.dismissed)?;
        let owned = matches!(context, Candidate::Screen { owned: true });
        let automatic = matches!(context, Candidate::Restore);
        let resumed = welcome.resumed;
        let (composer, surface) = if resumed {
            (self.ordinary_composer()?, "resume")
        } else {
            (fresh.filter(|_| owned)?, "welcome")
        };
        let models = widget.welcome_models()?;
        let target = target::announced_model(models)?;
        let thread = self.thread_views.current_key()?;
        let id = thread.thread_id;
        let store = &self.active_thread_channel()?.store;
        let selection = &widget.rendered_selection;
        let permissions = &self.threads.overview.requested_permission_profiles;
        let source = widget.current_model();
        if (resumed && source.ends_with("-sol"))
            || (!automatic && !self.local_settings.tui.show_tooltips)
            || self.active_thread_id() != Some(id)
            || widget.thread_id() != Some(id)
            || widget.thread_params_mode == crate::ThreadParamsMode::Cloud
            || widget.is_user_turn_pending_or_running()
            || store.try_lock().ok()?.active_turn_id().is_some()
            || self.thread_unavailable(id)
            || self.agents().is_parent_owned(id)
            || self.scrollback_cycle_pending()
            || !self.active_keymap_contexts().contains(Composer)
            || widget.has_queued_follow_up_messages()
            || widget.has_pending_protected_request()
            || permissions.contains_key(&id)
            || widget.initial_user_message.is_some()
            || self.reconnect.offline
            || self.workspace_center_owns_input()
            || self.transcript_view.has_active_interaction()
            || selection.borrow().view.has_active_interaction()
            || !widget.no_modal_or_popup_active()
        {
            return None;
        }
        let model = &target.model;
        let key = format!("{surface}:{model}");
        let shown = welcome.seen.as_ref() == Some(&key);
        let active = model == source;
        let now = chrono::Utc::now().timestamp();
        #[cfg(test)]
        let now = self.model_offers.now.unwrap_or(now);
        if !automatic && model == target::ASTRA && !target::eligible(models, source, now) {
            return None;
        }
        if !automatic && !shown && (active || self.model_offers.seen.contains(&key)) {
            return None;
        }
        let upgrading = !active && model == launch::ASTRA;
        let plan = widget.account_plan;
        let save_default = upgrading
            && (automatic || !welcome.save_pinned)
            && self.can_choose_launch_default((!automatic).then_some(model))
            && (automatic
                || launch::compatible(&self.config, &self.local_settings, models, target, plan));
        let same_effort = upgrading && target::older_astra(source);
        let smaller = !resumed && upgrading && target::SMALLER.contains(&source);
        if resumed && upgrading && !same_effort {
            return None;
        }
        let (effort, other_effort) = if active {
            (None, None)
        } else {
            // Trying a model must not enable or disable a saved preference.
            let supported = crate::daybreak::available(std::slice::from_ref(target));
            if !widget.can_retry_with_model(model)
                || (widget.daybreak_enabled && !supported)
                || widget.service_tier_for(model).as_deref() != widget.current_service_tier()
            {
                return None;
            }
            // Both modes share the model. Keep their separate efforts when supported.
            let choose = |effort| {
                if same_effort {
                    launch::same_effort(models, source, effort, target)
                } else if smaller {
                    target::light(target)
                } else {
                    target::trial_effort(source, effort, target)
                }
            };
            let effort = choose(widget.current_reasoning_effort())?;
            let other = if smaller || source.ends_with("-sol") {
                Some(effort.clone())
            } else if widget.active_mode_kind() == ModeKind::Plan {
                // An unset Default effort uses the target's default. Check it before switching.
                let default = widget.current_collaboration_mode().reasoning_effort();
                let resolved = choose(default.clone())?;
                (same_effort || default.is_some()).then_some(resolved)
            } else if let Some(plan) = &widget.config_ref().plan_mode_reasoning_effort {
                Some(choose(Some(plan.clone()))?)
            } else if let Some(preset) = widget
                .model_catalog()
                .collaboration_modes
                .iter()
                .find(|m| m.mode == Some(ModeKind::Plan))
                .and_then(|m| m.reasoning_effort.as_ref())
            {
                // Override a discovered preset only if the new model cannot use it.
                let valid = choose(preset.clone())?;
                matches!(preset, Some(e) if *e != valid).then_some(valid)
            } else {
                None
            };
            (Some(effort), other)
        };
        let empty = composer == ComposerState::Empty && widget.composer_is_empty();
        let queue = self.keymap.primary_hint(Composer, "queue");
        let last = welcome.visible.as_ref().filter(|(o, _)| o.key == key);
        let start = !resumed && !shown && last.is_none();
        Some(Offer {
            key,
            started: start.then(Instant::now).or_else(|| last?.0.started),
            drift: last.and_then(|(o, _)| o.drift),
            thread,
            provider: widget.config_ref().model_provider_id.clone(),
            source: source.to_owned(),
            target: model.clone(),
            name: target.display_name.clone(),
            shortcut: queue.filter(|_| empty && effort.is_some()),
            pointer: owned && !tui::mouse_capture_disabled(),
            effort,
            other_effort,
            save_default,
            tier: widget.configured_service_tier(),
            resumed,
        })
    }

    pub(super) fn present_model_welcome(&mut self, shown: Option<(Offer, Rect)>) {
        let Some(welcome) = &mut self.chat_widget.model_welcome else {
            return;
        };
        // A passive hint beside a draft must leave the offer available.
        welcome.visible = shown;
        if let Some((offer, _)) = welcome.visible.as_ref().filter(|(o, _)| o.usable())
            && welcome.seen.as_ref() != Some(&offer.key)
        {
            let key = offer.key.clone();
            welcome.seen = Some(key.clone());
            self.model_offers.seen.insert(key);
        }
    }

    pub(super) fn presented_trial(&self) -> Option<&(Offer, Rect)> {
        let shown = self.chat_widget.model_welcome.as_ref()?.visible.as_ref()?;
        (shown.0.effort.is_some() && shown.0.usable()).then_some(shown)
    }

    /// Recheck ownership and the live catalog before applying exactly what was drawn.
    pub(super) async fn try_model_welcome(
        &mut self,
        tui: &mut tui::Tui,
        server: &mut AppServerSession,
        event: &TuiEvent,
    ) -> bool {
        self.refresh_model_policy(server);
        let Some((offer, action)) = self.presented_trial() else {
            return false;
        };
        let triggered = match event {
            TuiEvent::Key(key) => {
                key.kind == KeyEventKind::Press
                    && offer.shortcut.is_some()
                    && self.keymap.composer.queue.is_pressed(*key)
                    && !self.voice_toggle_pressed(*key)
            }
            TuiEvent::Mouse(mouse) => {
                offer.pointer
                    && mouse.kind == MouseEventKind::Down(MouseButton::Left)
                    && mouse.modifiers.is_empty()
                    && action.contains((mouse.column, mouse.row).into())
            }
            _ => false,
        };
        if !triggered || offer.thread.backend_id != server.backend_id() {
            return false;
        }
        let Some(pick) = self.model_offer(self.first_screen_composer(), tui.is_owned_screen())
        else {
            return false;
        };
        // The action doesn't display effort. Honor changes made since the last frame.
        let mut shown = offer.clone();
        shown.effort.clone_from(&pick.effort);
        shown.other_effort.clone_from(&pick.other_effort);
        shown.tier.clone_from(&pick.tier);
        if shown != pick {
            return false;
        }
        if self.apply_model_change(server, shown).await && pick.save_default {
            self.save_launch_choice(server, &pick.target).await;
        }
        tui.frame_requester().schedule_frame();
        true
    }

    async fn apply_model_change(&mut self, server: &mut AppServerSession, pick: Offer) -> bool {
        // Writes before the last switch may confirm an identical earlier pick.
        let welcome = &self.chat_widget.model_welcome;
        let prior = welcome.as_ref().map_or(0, |w| w.before_switch);
        let mode = self.chat_widget.active_mode_kind();
        let (model, effort) = (pick.target.clone(), pick.effort.clone());
        let tier = None;
        let applied = self
            .apply_local_session_model(server, model, effort, tier, pick.save_default)
            .await;
        if applied.is_some() {
            let widget = &mut self.chat_widget;
            if mode == ModeKind::Plan {
                widget.set_reasoning_effort(pick.other_effort.clone());
            } else {
                widget.set_plan_mode_reasoning_effort(pick.other_effort.clone());
            }
            widget.on_sparkle_model_selected_from_picker(&pick.target);
            if let Some(welcome) = &mut widget.model_welcome {
                let acks = prior..welcome.writes.end;
                welcome.pending = (server.thread_settings_update_supported
                    && !welcome.writes.is_empty())
                .then(|| Box::new(Trial { pick, mode, acks }));
            }
        }
        applied.is_some()
    }

    /// The server skips notifications for repeat selections, even across controls.
    pub(super) fn track_welcome_write(&mut self, mut req: Box<ThreadSettingsUpdateParams>) {
        let ui = &mut self.chat_widget;
        let switch = req.model.is_some();
        let live = || ui.effective_collaboration_mode();
        let mode = req.collaboration_mode.get_or_insert_with(live);
        let instructions = Some(None);
        *mode = mode.with_updates(req.model.take(), req.effort.take().map(Some), instructions);
        let inherit = req.service_tier.is_none();
        req.service_tier.get_or_insert(ui.configured_service_tier());
        let state = ui.model_welcome.as_mut().filter(|w| !w.dismissed);
        if let Some(w) = state.filter(|w| w.recent.back().is_none_or(|r| r.0 != req)) {
            if switch {
                w.before_switch = w.writes.end;
            }
            w.writes.end += 1;
            if w.recent.len() == 16 {
                w.recent.pop_front();
            }
            w.recent.push_back((req, inherit));
        }
    }

    /// A confirmation retires coalesced writes up to the trial. Later choices stay pending.
    pub(super) fn reconcile_model_trial(&mut self, settings: &mut ThreadSettings) {
        let (key, widget) = (self.thread_views.current_key(), &mut self.chat_widget);
        let Some(mut welcome) = widget.model_welcome.take() else {
            return;
        };
        let local = settings.model_provider == widget.config_ref().model_provider_id;
        let mode = &mut settings.collaboration_mode;
        if !local || welcome.writes.is_empty() {
            welcome.recent.clear();
        } else if let Some(start) = welcome.recent.len().checked_sub(welcome.writes.len()) {
            // A snapshot can skip writes. A repeated choice confirms only its first match.
            let skip = welcome.recent.range(start..).position(|(r, inherit)| {
                (*inherit || r.service_tier.as_ref() == Some(&settings.service_tier))
                    && r.collaboration_mode.as_ref().is_some_and(|m| {
                        m.mode == mode.mode
                            && m.settings.model == settings.model
                            && m.settings.reasoning_effort == settings.effort
                    })
            });
            let ack = welcome.writes.start + skip.unwrap_or_default();
            if welcome.pending.as_ref().is_none_or(|t| ack >= t.acks.end) {
                welcome.writes.start = ack;
            }
        }
        let (reply, newer) = (welcome.writes.next(), !welcome.writes.is_empty());
        let (earlier, confirmed) = if let Some(trial) = &welcome.pending {
            let pick = &trial.pick;
            let own = local && key == Some(pick.thread) && settings.model_provider == pick.provider;
            let matched = own
                && settings.model == pick.target
                && settings.effort == pick.effort
                && mode.mode == trial.mode;
            let earlier = own && newer && (!matched || reply.is_some_and(|n| n < trial.acks.start));
            if matched && !earlier {
                welcome.writes.start = welcome.writes.start.max(trial.acks.end);
            }
            (earlier, matched.then_some(pick))
        } else {
            (local && newer && welcome.seen.is_some(), None)
        };
        if earlier || confirmed.is_some() {
            // A promotion omits speed. Honor the confirmed tier unless a newer
            // local choice or earlier reply would undo a Fast opt-out.
            let tier = widget.configured_service_tier();
            if earlier || confirmed.is_none_or(|p| !p.save_default || p.tier != tier) {
                settings.service_tier = tier;
            }
            let mut live = widget.effective_collaboration_mode();
            if mode.mode == live.mode {
                live.settings.developer_instructions = mode.settings.developer_instructions.take();
            }
            settings.model.clone_from(&live.settings.model);
            settings.effort.clone_from(&live.settings.reasoning_effort);
            *mode = live;
        }
        welcome.pending = welcome.pending.filter(|_| earlier);
        widget.model_welcome = (!welcome.dismissed || welcome.pending.is_some()).then_some(welcome);
    }
}

impl Offer {
    fn usable(&self) -> bool {
        self.effort.is_none() || self.shortcut.is_some() || self.pointer
    }

    fn action_line(&self) -> Line<'static> {
        let (save, trial) = ("Use and set as default", "Try in this thread");
        let label = if self.save_default { save } else { trial }.fg(crate::style::accent_color());
        match (&self.effort, self.shortcut) {
            (None, _) => "Active in this thread".dim().into(),
            (_, Some(key)) => vec![key.into(), "  ".into(), label].into(),
            (_, None) if self.pointer => label.underlined().into(),
            (_, None) => "Available in /model".dim().into(),
        }
    }

    pub(super) fn compact_hint(&self) -> Line<'static> {
        let star = "✶ ".fg(crate::style::accent_color());
        let mut parts = vec![star, self.name.clone().bold(), " · ".dim()];
        parts.extend(self.action_line().spans);
        Line::from(parts).left_aligned()
    }

    pub(super) fn render_inline(self, row: Rect, buffer: &mut Buffer) -> Option<(Self, Rect)> {
        let hint = self.compact_hint();
        if row.is_empty() || hint.width() + 2 > usize::from(row.width) {
            return None;
        }
        let target = Rect::new(row.x, row.y, hint.width() as u16, /*height*/ 1);
        hint.render(target, buffer);
        Some(self.compact(target))
    }

    pub(super) fn compact(self, area: Rect) -> (Self, Rect) {
        let width = self.action_line().width() as u16;
        let action = Rect::new(area.right() - width, area.y, width, /*height*/ 1);
        (self, action)
    }

    pub(super) fn render(
        &mut self,
        area: Rect,
        buffer: &mut Buffer,
        art: bool,
        blossom: &EmptyStateAnimation,
    ) -> Option<(Rect, Option<Duration>)> {
        let title = match self.effort {
            Some(_) => format!("{} is here", self.name).bold(),
            None => format!("Using {}", self.name).bold(),
        };
        let action = self.action_line();
        if area.height < 2 || title.width().max(action.width()) > usize::from(area.width) {
            return None;
        }
        let centered =
            |width, y, height| Rect::new(area.x + (area.width - width) / 2, y, width, height);
        let rows = area.height.saturating_sub(4).min(star::HEIGHT);
        let (y, tick) = if art && rows >= 8 {
            // Leave room for the blossom to open without moving the action underneath it.
            let slack = area.height - rows - 3;
            let y = area.y + (slack / 2 + 3).min(slack);
            let stage = centered(area.width.min(star::WIDTH), y, rows);
            self.drift = self
                .drift
                .or_else(|| blossom.visible_stage())
                .filter(|from| self.started.is_some() && from.intersection(area) == *from);
            let tick = star::render(
                stage,
                buffer,
                self.started.map(|at| at.elapsed()),
                crate::motion::elapsed_since_start(),
                self.drift.map(|from| (from, blossom)),
                &self.target,
            );
            (y + rows + 1, tick)
        } else {
            self.started = None;
            self.drift = None;
            (area.y + (area.height - 2) / 2, None)
        };
        let target = centered(action.width() as u16, y + 1, 1);
        Widget::render(&title, centered(title.width() as u16, y, 1), buffer);
        action.render(target, buffer);
        Some((target, tick))
    }
}
