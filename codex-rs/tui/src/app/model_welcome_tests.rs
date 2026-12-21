#![cfg(test)]
//! Exercise both introductions through the ordinary conversation layout and input paths.

use super::*;
use crate::app::owned_transcript::tests::buffer_text;
use crate::app::owned_transcript::tests::mouse;
use crate::app::owned_transcript::tests::user_cell;
use crate::chatwidget::tests::helpers::set_chatgpt_auth;
use crate::chatwidget::tests::helpers::set_test_model_catalog;
use crate::custom_terminal::test_support::last_rendered_buffer;
use ReasoningEffort::High;
use ReasoningEffort::Low;
use codex_protocol::account::PlanType;
use codex_protocol::openai_models::ModelAccessPrograms;
use codex_protocol::turn_input::CyberAccessProgram::DaybreakBlue;
use codex_protocol::turn_input::CyberAccessProgram::Standard;
use pretty_assertions::assert_eq;
use serde_json::json;

#[test]
fn blossom_dots_arrive_before_the_star_stops() {
    let screen = Rect::from(Size::new(/*width*/ 84, /*height*/ 31));
    let mut blossom = EmptyStateAnimation::default();
    blossom.start_fresh();
    let mut previous = Buffer::empty(screen);
    let free = Rect::new(/*x*/ 0, /*y*/ 4, screen.width, /*height*/ 21);
    let motion = crate::motion::MotionMode::Animated;
    let draft = Some(ComposerState::Draft);
    blossom.render_first_screen(screen, free, &mut previous, draft, motion);
    let origin = blossom.visible_stage().unwrap();
    assert_eq!(origin.bottom(), free.bottom());
    let sky = Rect::new(origin.x, origin.y + 3, origin.width, /*height*/ 15);
    let draw = |seconds| {
        let mut frame = Buffer::empty(screen);
        let elapsed = Some(Duration::from_secs_f64(seconds));
        let source = Some((origin, &blossom));
        let model = "gpt-1.1-demo";
        let delay = star::render(sky, &mut frame, elapsed, Duration::ZERO, source, model);
        (frame, delay)
    };
    assert_eq!(draw(0.0).0, previous);
    // A late palette reply must not recolor the source of the handoff.
    let colors = crate::terminal_palette::DefaultColors {
        fg: Some((0, 0, 0)),
        bg: (255, 255, 255),
    };
    crate::terminal_palette::with_test_palette(Some(colors), || assert_eq!(draw(0.0).0, previous));
    let landed = buffer_text(&draw(4.4).0);
    assert_eq!(draw(4.4 - 1e-9).0, draw(4.4).0);
    assert_ne!(buffer_text(&draw(1.7).0), landed);
    assert_ne!(buffer_text(&draw(5.7).0), landed);
    let (still, tick) = draw(7.4);
    // The field keeps moving beneath the flat, clockwise turn.
    let midway = draw(5.9).0;
    let mut diff = midway.diff_iter(&still);
    assert!(diff.any(|(x, y, cell)| y >= sky.y + 9 && cell.symbol() != midway[(x, y)].symbol()));
    let digits = |frame: &Buffer| {
        [20, 33].map(|dx| {
            let mut rows = (1..7)
                .filter(|&dy| (0..8).any(|i| frame[(sky.x + dx + i, sky.y + dy)].symbol() != " "));
            let top = rows.next().unwrap();
            (top, rows.next_back().unwrap() - top + 1)
        })
    };
    let [(left, h1), (right, h2)] = digits(&draw(6.7).0);
    assert!(left > right && h1.abs_diff(h2) <= 1);
    let [left, right] = digits(&still);
    assert_eq!(left, right);
    assert_ne!(buffer_text(&still), landed);
    assert_eq!(still, draw(17.4).0);
    assert_eq!(tick, Some(Duration::from_millis(200)));
}

#[test]
fn settled_welcome_keeps_a_few_lights_moving_even_with_a_draft() {
    let tick = Some(Duration::from_millis(200));
    let day = Duration::from_secs(86_400);
    let number = "gpt-1.1-demo";
    for (width, height, model) in [(60, 15, number), (30, 8, number), (60, 15, "unknown")] {
        let area = Rect::new(/*x*/ 0, /*y*/ 0, width, height);
        let paint = |entrance, sky_time| {
            let mut buffer = Buffer::empty(area);
            let delay = crate::terminal_palette::with_test_palette(/*colors*/ None, || {
                let source = None;
                star::render(area, &mut buffer, entrance, sky_time, source, model)
            });
            (buffer, delay)
        };
        let entrance = paint(Some(Duration::ZERO), Duration::ZERO);
        assert_eq!(entrance.1, Some(Duration::from_millis(50)));
        let (settled, delay) = paint(Some(Duration::from_millis(2400)), Duration::ZERO);
        let (draft, later) = paint(/*entrance*/ None, day + Duration::from_secs(2));
        assert_eq!((delay, later), (tick, tick));
        assert_eq!(buffer_text(&settled), buffer_text(&draft));
        assert!((1..=30).contains(&settled.diff_iter(&draft).count()));
        for (x, y, cell) in settled.diff_iter(&draft) {
            assert_ne!(settled[(x, y)].fg, cell.fg);
            assert_ne!(cell.fg, ratatui::style::Color::Reset);
        }
        assert_eq!(paint(/*entrance*/ None, day), (settled, tick));
    }
}

fn examples() -> (ModelPreset, &'static str) {
    let models = &crate::test_support::TEST_MODEL_PRESETS;
    let older = models.iter().find(|p| p.model == "gpt-6.2-astra").unwrap();
    let mut model = older.clone();
    model.model = "gpt-6.3-astra".into();
    model.id.clone_from(&model.model);
    model.display_name = "GPT-6.3 Astra".into();
    let message = "Now available".into();
    model.availability_nux = Some(ModelAvailabilityNux { message });
    (model, &older.model)
}

#[test]
fn intro_retires_on_a_successor_or_at_midnight_pacific() {
    let (astra, old) = examples();
    let mut catalog = [astra.clone(), astra];
    catalog[1].model = "gpt-99-test".into();
    assert!(target::announced_model(&catalog).is_none());
    catalog[1].model_specialty = Some("test".into());
    assert!(target::announced_model(&catalog).is_some());
    let last = target::END - 1;
    assert!(target::eligible(&catalog, "gpt-6.1-sol", last));
    assert!(target::eligible(&catalog, old, last));
    assert!(!target::eligible(&catalog, old, last + 1));
    assert!(!target::eligible(&catalog, "gpt-6.3-sol", last));
    let successor = serde_json::json!({"id":"successor","migration_config_key":"test"});
    catalog[0].upgrade = Some(serde_json::from_value(successor).unwrap());
    assert!(target::announced_model(&catalog).is_none());
    catalog[1].model = old.into();
    assert!(!target::eligible(&catalog, old, last));
}

#[test]
fn offers_respect_version_family_and_supported_efforts() {
    let (mut target, older) = examples();
    let choose = |source: &str| target::trial_effort(source, Some(ReasoningEffort::High), &target);
    assert_eq!(choose(older), Some(ReasoningEffort::High));
    assert_eq!(choose("gpt-6-sol"), Some(ReasoningEffort::Low));
    assert_eq!(choose("gpt-99-sol"), None);
    assert_eq!(choose("custom-model"), None);
    target.supported_reasoning_efforts.clear();
    assert!(target::trial_effort("gpt-6-sol", /*effort*/ None, &target).is_none());
    let fallback = target::trial_effort(older, Some(ReasoningEffort::High), &target);
    assert_eq!(fallback.as_ref(), Some(&target.default_reasoning_effort));
    target.default_reasoning_effort = ReasoningEffort::Max;
    assert_eq!(target::trial_effort(older, /*effort*/ None, &target), None);
    target.show_in_picker = false;
    assert_eq!(target::announced_model(&[target, examples().0]), None);
}

fn draw(app: &mut App, tui: &mut tui::Tui, width: u16) -> Result<String> {
    let size = Size::new(width, tui.terminal.size()?.height);
    tui.screen_size_for_event(&TuiEvent::Resize(size))?;
    app.render_chat_widget_frame(tui, size)?;
    Ok(buffer_text(last_rendered_buffer(&tui.terminal)))
}

#[tokio::test]
async fn fresh_and_resumed_trials_only_accept_a_visible_action() -> Result<()> {
    let (mut app, events, _ops) = crate::app::tests::make_test_app_with_channels().await;
    app.model_offers.now = Some(target::END - 1);
    let (source, width) = ("gpt-6-sol", 80);
    app.config.model = Some(source.into());
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    app.bind_test_backend(server.backend_id());
    let started = server.start_thread(&app.config).await?;
    app.enqueue_primary_thread_session(started.session, started.turns)
        .await?;
    let (mut model, older) = examples();
    // Check ordinary trial fallback independently of the exact rollout pair.
    model.model.push_str("-preview");
    model.id.clone_from(&model.model);
    let widget = &mut app.chat_widget;
    widget.model_welcome = Some(ModelWelcome::default());
    widget.empty_state_animation.borrow_mut().start_fresh();
    let mut quota = serde_json::json!({"primary":{"usedPercent":92,"windowDurationMins":300}});
    widget.on_rate_limit_snapshot(serde_json::from_value(quota.clone())?);
    let mut tui = tui::test_support::make_test_tui_with_size(Size::new(width, /*height*/ 38))?;
    tui.set_owned_screen(/*owned*/ true)?;
    let tab = || TuiEvent::Key(KeyCode::Tab.into());
    fn welcome(app: &mut App) -> &mut ModelWelcome {
        app.chat_widget.model_welcome.as_mut().unwrap()
    }
    let (low, high) = (Some(ReasoningEffort::Low), Some(ReasoningEffort::High));
    // Reject trials that could change a saved preference, including during discovery.
    for (enabled, programs, expected) in [
        (true, None, false),
        (true, Some(vec![Standard]), false),
        (true, Some(vec![Standard, DaybreakBlue]), true),
        (false, Some(vec![DaybreakBlue]), false),
    ] {
        let mut target = model.clone();
        target.available_access_programs = programs.map(|cyber| ModelAccessPrograms {
            daybreak_availability: Default::default(),
            has_unknown_cyber_programs: false,
            cyber,
        });
        app.chat_widget.daybreak_enabled = enabled;
        set_test_model_catalog(&mut app.chat_widget, vec![target]);
        let offer = app.model_offer(app.first_screen_composer(), /*owned*/ true);
        assert_eq!(offer.is_some(), expected);
    }
    set_test_model_catalog(&mut app.chat_widget, vec![model.clone()]);
    app.chat_widget.set_model(&model.model);
    assert!(!draw(&mut app, &mut tui, width)?.contains("Active in this thread"));
    app.chat_widget.set_model(source);
    assert!(draw(&mut app, &mut tui, /*width*/ 18)?.contains("8% left"));
    assert!(welcome(&mut app).seen.is_none() && app.presented_trial().is_none());

    // A key can refresh the transcript. It must not accept an offer it just revealed.
    app.local_settings.tui.show_tooltips = false;
    draw(&mut app, &mut tui, width)?;
    app.local_settings.tui.show_tooltips = true;
    let draft = app.model_offer(Some(ComposerState::Draft), /*owned*/ true);
    assert!(draft.is_some_and(|o| o.started.is_some() && o.shortcut.is_none()));
    Box::pin(app.handle_tui_event(&mut tui, &mut server, tab())).await?;
    assert_eq!(app.chat_widget.current_model(), source);
    assert!(draw(&mut app, &mut tui, width)?.contains("tab  Try"));
    let start = app.presented_trial().unwrap().0.started.unwrap();
    app.chat_widget.apply_external_edit("draft ".repeat(20));
    draw(&mut app, &mut tui, width)?;
    assert_eq!(app.presented_trial().unwrap().0.started, Some(start));
    assert!(app.presented_trial().unwrap().0.drift.is_some());
    app.chat_widget.apply_external_edit(String::new());
    draw(&mut app, &mut tui, width / 2)?;
    draw(&mut app, &mut tui, width)?;
    assert!(app.presented_trial().unwrap().0.drift.is_none());
    let store = app.active_thread_channel().unwrap().store.clone();
    store.lock().await.set_active_turn_id("other client".into());
    assert!(!app.try_model_welcome(&mut tui, &mut server, &tab()).await);
    store.lock().await.clear_active_turn_id();
    set_test_model_catalog(&mut app.chat_widget, vec![]);
    assert!(!app.try_model_welcome(&mut tui, &mut server, &tab()).await);
    let mut faster = model.clone();
    faster.default_service_tier = Some("priority".into());
    app.chat_widget
        .set_feature_enabled(codex_features::Feature::FastMode, /*enabled*/ true);
    set_test_model_catalog(&mut app.chat_widget, vec![faster]);
    assert!(!app.try_model_welcome(&mut tui, &mut server, &tab()).await);
    set_test_model_catalog(&mut app.chat_widget, vec![model.clone()]);
    let thread = app.thread_views.current_key().unwrap();
    app.chat_widget.park_view(thread);
    app.chat_widget.view_id().set_parked_key(/*key*/ None);
    assert!(!app.try_model_welcome(&mut tui, &mut server, &tab()).await);
    draw(&mut app, &mut tui, width)?;
    app.chat_widget.apply_external_edit("First draft".into());
    assert!(!app.try_model_welcome(&mut tui, &mut server, &tab()).await);
    let draft = draw(&mut app, &mut tui, width)?;
    let braille = |c| ('\u{2801}'..='\u{28ff}').contains(&c);
    let draft_welcome = draft
        .lines()
        .filter(|s| s.contains("Astra is here") || s.contains("Try in") || s.contains(braille))
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!("welcome_while_drafting", draft_welcome);
    app.chat_widget.apply_external_edit(String::new());
    let widget = &mut app.chat_widget;
    let support = crate::pets::PetImageSupport::Supported(crate::pets::ImageProtocol::Kitty);
    widget.set_pet_image_support_for_tests(support);
    widget.install_test_ambient_pet_for_tests(/*animations_enabled*/ false);
    widget.set_plan_mode_reasoning_effort(Some(ReasoningEffort::Max));
    let (priority, speed) = (Some("priority".to_owned()), Some("default".to_owned()));
    widget.set_service_tier(speed.clone());
    let reserved = widget.history_wrap_width(width);
    app.local_settings.tui.effects.welcome = false;
    let quiet = draw(&mut app, &mut tui, width)?;
    assert!(quiet.contains("8% left"));
    assert!(quiet.contains("GPT-6.3 Astra is here") && !quiet.contains(braille));
    let (_, hit) = app.presented_trial().unwrap();
    assert_eq!(hit.x, (reserved - hit.width) / 2);
    let id = thread.thread_id;
    let mut snapshots = Vec::new();
    for effort in [low.clone(), Some(ReasoningEffort::Medium), high.clone()] {
        app.chat_widget.set_reasoning_effort(effort.clone());
        app.sync_active_thread_reasoning_setting(&mut server, effort.clone())
            .await;
        app.sync_active_thread_model_setting(&mut server, source.into(), effort)
            .await;
        snapshots.push(crate::app::tests::next_thread_settings_updated(&mut server, id).await);
    }
    // The server combines three local writes into High. Another client then selects Low.
    let waiting = welcome(&mut app).clone();
    for index in [2, 0] {
        let event = ServerNotification::ThreadSettingsUpdated(snapshots[index].clone());
        app.enqueue_thread_notification(id, event).await?;
    }
    assert_eq!(app.chat_widget.current_reasoning_effort(), low);
    assert_eq!(app.root_session().await.unwrap().reasoning_effort, low);
    *welcome(&mut app) = waiting;
    app.chat_widget.set_service_tier(speed.clone());
    app.chat_widget.set_reasoning_effort(high.clone());
    let mut stale = snapshots.remove(0).thread_settings;
    stale.service_tier.clone_from(&priority);
    app.reconcile_model_trial(&mut stale);
    assert_eq!((&stale.effort, &stale.service_tier), (&high, &speed));
    app.chat_widget.set_service_tier(priority.clone());
    Box::pin(app.handle_tui_event(&mut tui, &mut server, tab())).await?;
    assert!(draw(&mut app, &mut tui, width)?.contains("Active in this thread"));
    let accepted = crate::app::tests::next_thread_settings_updated(&mut server, id).await;
    assert_eq!(app.chat_widget.config_ref().plan_mode_reasoning_effort, low);
    assert_eq!(accepted.thread_settings.service_tier, priority);
    let armed = welcome(&mut app).clone();
    stale.model_provider = "other".into();
    app.reconcile_model_trial(&mut stale);
    assert!(stale.model == source && welcome(&mut app).pending.is_none());
    *welcome(&mut app) = armed.clone();
    welcome(&mut app).park();
    assert!(welcome(&mut app).pending.is_none());
    *welcome(&mut app) = armed.clone();
    let mut plan = app.chat_widget.effective_collaboration_mode();
    plan.mode = ModeKind::Plan;
    plan.settings.model = older.into();
    plan.settings.developer_instructions = Some("Plan first".into());
    app.chat_widget
        .set_effective_collaboration_mode(plan.clone());
    let mut different = accepted.thread_settings.clone();
    different.effort.clone_from(&high);
    let mut old = different.clone();
    app.reconcile_model_trial(&mut old);
    assert_eq!((&old.collaboration_mode, &old.effort), (&plan, &low));
    // After the three unique writes, another client's change must come through.
    app.reconcile_model_trial(&mut snapshots[1].thread_settings.clone());
    app.reconcile_model_trial(&mut different);
    assert_eq!(different.collaboration_mode.mode, ModeKind::Default);
    assert!(welcome(&mut app).pending.is_none());
    *welcome(&mut app) = armed.clone();
    // A newer picker selection in Plan must survive the delayed trial confirmation.
    snapshots[0] = accepted.clone();
    let ack = ServerNotification::ThreadSettingsUpdated(accepted);
    app.enqueue_thread_notification(id, ack.clone()).await?;
    assert_eq!(app.chat_widget.effective_collaboration_mode(), plan);
    assert!(welcome(&mut app).pending.is_none());
    app.enqueue_thread_notification(id, ack.clone()).await?;
    let mut latest = app.chat_widget.effective_collaboration_mode();
    assert_eq!(latest.mode, ModeKind::Default);
    // Keep the server's instructions, the newer effort and the user's Fast opt-out.
    latest.settings.reasoning_effort.clone_from(&high);
    *welcome(&mut app) = armed.clone();
    app.chat_widget.set_reasoning_effort(high.clone());
    app.chat_widget.toggle_fast_mode_from_ui();
    app.enqueue_thread_notification(id, ack).await?;
    assert_eq!(app.chat_widget.configured_service_tier(), speed);
    assert_eq!(app.chat_widget.effective_collaboration_mode(), latest);
    // Submit after reselecting the same target. The first identical reply may be stale.
    *welcome(&mut app) = armed;
    welcome(&mut app).dismiss();
    app.resume_welcome(&mut server, id).await;
    assert!(app.model_offer(/*fresh*/ None, /*owned*/ true).is_none());
    let w = welcome(&mut app);
    w.pending.as_mut().unwrap().acks.start = w.writes.start + 1;
    snapshots[1].thread_settings.service_tier = priority.clone();
    for snapshot in &snapshots {
        let event = ServerNotification::ThreadSettingsUpdated(snapshot.clone());
        app.enqueue_thread_notification(id, event).await?;
        assert_eq!(app.chat_widget.current_model(), model.model);
        assert_eq!(app.chat_widget.current_reasoning_effort(), high);
    }
    let s = app.root_session().await.unwrap();
    assert_eq!((&s.model, &s.service_tier), (&model.model, &speed));
    let later = ServerNotification::ThreadSettingsUpdated(snapshots.pop().unwrap());
    app.enqueue_thread_notification(id, later).await?;
    assert_eq!(app.chat_widget.current_model(), source);
    assert!(app.chat_widget.model_welcome.is_none());

    // Seeing the full introduction doesn't spend the offer on an older thread.
    app.chat_widget.model_welcome = Some(ModelWelcome::default());
    app.chat_widget.set_reasoning_effort(low.clone());
    assert!(!draw(&mut app, &mut tui, width)?.contains("GPT-6.3 Astra is here"));
    let seen = std::mem::take(&mut app.model_offers.seen);
    assert!(
        app.model_offer(Some(ComposerState::Empty), /*owned*/ true)
            .is_some()
    );
    app.model_offers.seen = seen;
    app.transcript_cells.push(user_cell("Previous question"));
    app.resume_welcome(&mut server, id).await;
    assert!(app.model_offer(/*fresh*/ None, /*owned*/ true).is_none());
    app.chat_widget.set_model(older);
    // In Plan, an unset Default override can otherwise hide an expensive model default.
    let normal = app.chat_widget.effective_collaboration_mode();
    app.chat_widget
        .set_effective_collaboration_mode(plan.clone());
    app.chat_widget.set_reasoning_effort(/*effort*/ None);
    assert!(app.model_offer(/*fresh*/ None, /*owned*/ true).is_some());
    let mut costly = model.clone();
    costly.default_reasoning_effort = ReasoningEffort::Max;
    set_test_model_catalog(&mut app.chat_widget, vec![costly]);
    assert!(app.model_offer(/*fresh*/ None, /*owned*/ true).is_none());
    app.chat_widget.set_effective_collaboration_mode(normal);
    // The built-in Plan preset uses Medium even without a user override.
    let mut catalog = app.chat_widget.model_catalog();
    let presets = Arc::make_mut(&mut catalog);
    presets.collaboration_modes =
        codex_models_manager::collaboration_mode_presets::builtin_collaboration_mode_presets();
    let target = &mut presets.models_mut()[0];
    target.default_reasoning_effort = ReasoningEffort::Low;
    target
        .supported_reasoning_efforts
        .retain(|l| l.effort != ReasoningEffort::Medium);
    app.chat_widget.refresh_retained_model_catalog(catalog);
    app.chat_widget
        .set_plan_mode_reasoning_effort(/*effort*/ None);
    let offer = app.model_offer(/*fresh*/ None, /*owned*/ true).unwrap();
    assert_eq!(offer.other_effort, Some(ReasoningEffort::Low));
    set_test_model_catalog(&mut app.chat_widget, vec![model.clone()]);
    let removed = Some(ReasoningEffort::Custom("retired".into()));
    app.chat_widget.set_plan_mode_reasoning_effort(removed);
    draw(&mut app, &mut tui, width)?;
    assert!(welcome(&mut app).seen.is_none());
    quota["primary"]["usedPercent"] = 0.into();
    app.chat_widget
        .on_rate_limit_snapshot(serde_json::from_value(quota)?);
    app.agents_mut().mark_parent_owned(id);
    draw(&mut app, &mut tui, width)?;
    assert!(welcome(&mut app).seen.is_none());
    app.agents_mut().remove(id);
    tui.set_owned_screen(/*owned*/ false)?;
    app.chat_widget.apply_external_edit("Next prompt".into());
    assert!(draw(&mut app, &mut tui, width)?.contains("GPT-6.3 Astra · Available in /model"));
    assert!(welcome(&mut app).seen.is_none());
    assert!(app.can_read_terminal_after_thread_switch(&tui, &events));
    app.chat_widget.apply_external_edit(String::new());
    let inline = draw(&mut app, &mut tui, width)?;
    assert!(!app.can_read_terminal_after_thread_switch(&tui, &events));
    let hint = inline.lines().find(|s| s.contains("Try in")).unwrap();
    assert!(reserved < width && hint.chars().count() < usize::from(reserved));
    insta::assert_snapshot!(hint, @"✶ GPT-6.3 Astra · tab  Try in this thread");

    tui.set_owned_screen(/*owned*/ true)?;
    app.chat_widget.handle_paste("Next prompt".into());
    let owned = draw(&mut app, &mut tui, width)?;
    let hint = owned.lines().find(|s| s.contains("Try in")).unwrap();
    insta::assert_snapshot!(hint, @"✶ GPT-6.3 Astra · Try in this thread");
    let (_, hit) = app.presented_trial().unwrap();
    assert_eq!(usize::from(hit.x), Line::from("✶ GPT-6.3 Astra · ").width());
    let click = mouse(MouseEventKind::Down(MouseButton::Left), hit.x, hit.y);
    app.chat_widget.set_reasoning_effort(high.clone());
    // Click, then switch back at standard speed and enter Plan before the trial confirms.
    app.chat_widget.set_service_tier(priority);
    let shown = welcome(&mut app).clone();
    let before = app.chat_widget.effective_collaboration_mode();
    assert!(app.try_model_welcome(&mut tui, &mut server, &click).await);
    let accepted = crate::app::tests::next_thread_settings_updated(&mut server, id).await;
    assert_eq!(app.chat_widget.config_ref().plan_mode_reasoning_effort, low);
    let old = older.into();
    let upgrade = false;
    app.apply_local_session_model(&mut server, old, high.clone(), speed.clone(), upgrade)
        .await
        .unwrap();
    assert_eq!(welcome(&mut app).before_switch, 1);
    plan.settings.reasoning_effort.clone_from(&high);
    app.chat_widget
        .set_effective_collaboration_mode(plan.clone());
    welcome(&mut app).dismiss();
    app.enqueue_thread_notification(id, ServerNotification::ThreadSettingsUpdated(accepted))
        .await?;
    assert_eq!(app.chat_widget.effective_collaboration_mode(), plan);
    assert_eq!(app.chat_widget.configured_service_tier(), speed);
    assert!(app.chat_widget.model_welcome.is_none());

    app.chat_widget.set_effective_collaboration_mode(before);
    app.chat_widget.model_welcome = Some(shown);
    server.thread_settings_update_supported = false;
    Box::pin(app.handle_tui_event(&mut tui, &mut server, click)).await?;
    assert_eq!(app.chat_widget.current_model(), model.model);
    assert_eq!(app.chat_widget.current_reasoning_effort(), high);
    assert!(welcome(&mut app).pending.is_none());
    assert_eq!(app.config.model.as_deref(), Some(source));
    assert_eq!(app.chat_widget.composer_text_with_pending(), "Next prompt");
    assert!(draw(&mut app, &mut tui, width)?.contains("Active in this thread"));
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    let sent = draw(&mut app, &mut tui, width)?;
    assert!(sent.contains("Previous question") && !sent.contains("Active in this thread"));
    let expected = ["welcome", "resume"].map(|s| format!("{s}:{}", model.model));
    assert_eq!(app.model_offers.seen, HashSet::from(expected));
    tui.set_owned_screen(/*owned*/ false)?;
    server.shutdown().await.map_err(Into::into)
}

fn launch_models() -> Vec<ModelPreset> {
    let (target, old) = examples();
    let previous = |id: &str| ModelPreset {
        id: id.into(),
        model: id.into(),
        availability_nux: None,
        default_reasoning_effort: High,
        ..target.clone()
    };
    vec![target.clone(), previous(old), previous("gpt-6.2-sol")]
}

#[tokio::test]
async fn new_threads_follow_access_and_preserve_deliberate_choices() -> Result<()> {
    let (mut app, _events, _ops) = crate::app::tests::make_test_app_with_channels().await;
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    app.bind_test_backend(server.backend_id());
    set_chatgpt_auth(&mut app.chat_widget);
    let mut models = launch_models();
    models[0].availability_nux = None;
    set_test_model_catalog(&mut app.chat_widget, models.clone());
    server.catalogs = app.chat_widget.model_catalog().catalogs.clone();
    let saved_model = |model| serde_json::from_value(json!({"config":{"model":model},"layers":[]}));
    let mut config = app.config.clone();
    let (old, sol) = ("gpt-6.2-astra", "gpt-6.2-sol");
    for (plan, saved, model, effort) in [
        (PlanType::Plus, None, launch::ASTRA, Low),
        (PlanType::Business, None, launch::ASTRA, Low),
        (PlanType::Enterprise, None, sol, ReasoningEffort::Medium),
        (PlanType::Enterprise, Some(old), launch::ASTRA, High),
    ] {
        app.chat_widget.account_plan = Some(plan);
        let defaults = saved_model(saved)?;
        let choices =
            app.new_session_defaults(&mut config, &server, &app.local_settings, Some(&defaults));
        assert_eq!(choices.model.as_deref(), Some(model));
        assert_eq!(choices.effort, Some(json!(effort)));
    }
    let session = server.start_thread(&config).await?.session;
    assert_eq!(session.model, launch::ASTRA);
    assert_eq!(session.reasoning_effort, Some(High));
    let unchanged = |app: &App, defaults: &crate::config_update::EffectiveConfig| {
        let mut config = app.config.clone();
        app.new_session_defaults(&mut config, &server, &app.local_settings, Some(defaults));
        assert_eq!(config.model, defaults.config.model);
    };
    let mut next = models.clone();
    next[2].model = "gpt-99-test".into();
    set_test_model_catalog(&mut app.chat_widget, next);
    unchanged(&app, &saved_model(Some(old))?);
    unchanged(&app, &saved_model(None)?);
    let mut paid = models.clone();
    paid.iter_mut().for_each(|m| m.is_default = false);
    paid[2].default_service_tier = Some("priority".into());
    for marked in [false, true] {
        paid[1].is_default = marked;
        set_test_model_catalog(&mut app.chat_widget, paid.clone());
        unchanged(&app, &saved_model(None)?);
        paid.swap(0, 2);
    }
    paid[0].default_service_tier = Some("priority".into());
    config.model = None;
    config.service_tier = Some("ultrafast".into());
    let safe = |m: &[_], i: usize, p| launch::compatible(&config, &app.local_settings, m, &m[i], p);
    assert!(!safe(&paid, 0, Some(PlanType::Enterprise)));
    assert!(!safe(&paid, 2, None));
    paid[2].service_tiers.clear();
    paid[1].service_tiers[0].id = "ultrafast".into();
    assert!(safe(&paid, 2, None));
    set_test_model_catalog(&mut app.chat_widget, models.clone());
    for model in [sol, "gpt-6-luna", "gpt-6-astra-wm"] {
        unchanged(&app, &saved_model(Some(model))?);
    }
    for response in [
        json!({"layers":[{"name":{"type":"project"}, "config":{"model":old}}], "config":{"model":old}}),
        json!({"config":{"model":old}}),
        json!({"layers":[{"name":{"type":"sessionFlags"}, "config":{"model":old}}],"config":{"model":old}}),
        json!({"layers":[], "config":{"model":old, "openai_base_url":"custom"}}),
        json!({"layers":[], "config":{"model":old, "model_reasoning_effort":"unsupported"}}),
    ] {
        unchanged(&app, &serde_json::from_value(response)?);
    }
    app.config.features.disable(Feature::CliDaybreak)?;
    models[0].available_access_programs = serde_json::from_value(json!({"cyber":[DaybreakBlue]}))?;
    set_test_model_catalog(&mut app.chat_widget, models.clone());
    let saved = json!({"layers":[], "config":{"model":old, "daybreak":true}});
    unchanged(&app, &serde_json::from_value(saved)?);
    models[0].available_access_programs = None;
    models[0].show_in_picker = false;
    set_test_model_catalog(&mut app.chat_widget, models);
    unchanged(&app, &saved_model(Some(old))?);
    set_test_model_catalog(&mut app.chat_widget, launch_models());
    app.harness_overrides.model = Some(old.into());
    unchanged(&app, &saved_model(Some(old))?);
    let flags = toml::from_str("model_reasoning_effort = 'high'")?;
    config.config_layer_stack = config.config_layer_stack.with_session_config(flags)?;
    app.chat_widget.sync_plugin_mentions_config(&config);
    app.persist_default_model_selection(server.request_handle(), old.into(), Some(High))
        .await;
    app.harness_overrides.model = None;
    // A later launch has no flags or cached notices. Keep the saved opt-out.
    let view = app.thread_views.current_mut();
    view.chat_widget.sync_plugin_mentions_config(&app.config);
    app.local_settings.notices.model_migrations.clear();
    let (config, settings, _) = app.load_new_session_config(&server).await?;
    assert_eq!(config.model.as_deref(), Some(old));
    assert_eq!(settings.notices.model_migrations[old], launch::ASTRA);
    // A Cloud picker choice becomes the same local default.
    std::fs::write(app.config.codex_home.join("config.toml"), "")?;
    app.model_catalog = app.chat_widget.model_catalog();
    app.save_cloud_model_default(old, Some(High)).await.unwrap();
    let (mut config, _, _) = app.load_new_session_config(&server).await?;
    assert_eq!(config.model.as_deref(), Some(old));
    let flags = toml::from_str("features.fast_mode = false")?;
    config.config_layer_stack = config.config_layer_stack.with_session_config(flags)?;
    app.chat_widget.sync_plugin_mentions_config(&config);
    assert!(app.can_choose_launch_default(/*save*/ None));
    assert!(!app.can_choose_launch_default(Some(launch::ASTRA)));
    Ok(())
}

#[tokio::test]
async fn restored_threads_preserve_effort_and_require_enterprise_opt_in() -> Result<()> {
    let pro = check_restored_thread(PlanType::Pro).await?;
    assert_eq!(check_restored_thread(PlanType::Business).await?, pro);
    insta::assert_snapshot!(pro.0, @"• Upgraded this thread to GPT-6.3 Astra. Use /model to change it.");
    insta::assert_snapshot!(pro.1, @"✶ GPT-6.3 Astra · tab  Use and set as default");
    Ok(())
}

async fn check_restored_thread(plan: PlanType) -> Result<(String, String)> {
    let (mut app, mut events, _ops) = crate::app::tests::make_test_app_with_channels().await;
    let old = "gpt-6.2-astra";
    let config_path = app.config.codex_home.join("config.toml");
    let original = "model = 'gpt-6-luna'\nplan_mode_reasoning_effort = 'low'\n";
    std::fs::write(&config_path, original)?;
    app.config.model = Some(old.into());
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    app.bind_test_backend(server.backend_id());
    let home = &app.config.codex_home;
    let (date, time) = ("2026-01-02T00-00-00", "2026-01-02T00:00:00Z");
    let (provider, git) = (Some("openai"), None);
    let id =
        app_test_support::create_fake_rollout(home, date, time, "Hello", provider, git).unwrap();
    let id = ThreadId::from_string(&id)?;
    let restore = crate::app_server_session::ResumeModelSettings::RestoreFromThread;
    let resume = server.resume_thread(&app.local_settings, app.config.clone(), id, restore);
    let started = resume.await?;
    app.enqueue_primary_thread_session(started.session, started.turns)
        .await?;
    set_chatgpt_auth(&mut app.chat_widget);
    app.chat_widget.account_plan = Some(plan);
    app.chat_widget.set_model(old);
    app.chat_widget.set_reasoning_effort(Some(High));
    app.chat_widget.set_plan_mode_reasoning_effort(Some(Low));
    let mut models = launch_models();
    models[0].availability_nux = None;
    set_test_model_catalog(&mut app.chat_widget, models);
    app.chat_widget.model_welcome = Some(ModelWelcome::default());
    app.resume_welcome(&mut server, id).await;
    assert_eq!(app.chat_widget.current_model(), old);
    set_test_model_catalog(&mut app.chat_widget, launch_models());
    app.model_catalog = app.chat_widget.model_catalog();
    app.chat_widget.model_welcome = Some(ModelWelcome::default());
    while events.try_recv().is_ok() {}
    app.local_settings.tui.show_tooltips = false;
    app.resume_welcome(&mut server, id).await;
    let receipt = crate::app::tests::next_history_message(&mut events);
    let changed = crate::app::tests::next_thread_settings_updated(&mut server, id).await;
    let mut confirmed = changed.thread_settings;
    assert_eq!(confirmed.model, launch::ASTRA);
    assert_eq!(confirmed.effort, Some(High));
    // A filtered tier on restore must not become paid on the new model.
    assert_eq!(confirmed.service_tier.as_deref(), Some("default"));
    let state = app.chat_widget.model_welcome.as_ref().unwrap();
    assert!(state.pending.is_some());
    app.reconcile_model_trial(&mut confirmed);
    assert_eq!(confirmed.service_tier.as_deref(), Some("default"));
    assert_eq!(std::fs::read_to_string(&config_path)?, original);

    app.local_settings.tui.show_tooltips = true;
    // Reopening after a thread-only downgrade must not apply the upgrade again.
    app.chat_widget.set_model(old);
    assert!(app.model_offer(/*fresh*/ None, /*owned*/ true).is_none());
    app.chat_widget.model_welcome = Some(ModelWelcome::default());
    app.resume_welcome(&mut server, id).await;
    assert_eq!(app.chat_widget.current_model(), old);
    assert!(app.chat_widget.model_welcome.is_none());

    app.model_offers.now = Some(target::END - 1);
    app.chat_widget.account_plan = Some(PlanType::Enterprise);
    app.config.model_reasoning_effort = Some(High);
    app.on_apply_advanced_reasoning(old, ReasoningEffort::Ultra);
    app.chat_widget.model_welcome = Some(ModelWelcome::default());
    app.resume_welcome(&mut server, id).await;
    assert_eq!(app.chat_widget.current_model(), old);
    let size = Size::new(/*width*/ 80, /*height*/ 38);
    let mut tui = tui::test_support::make_test_tui_with_size(size)?;
    let frame = draw(&mut app, &mut tui, size.width)?;
    let hint = frame.lines().find(|s| s.contains("as default")).unwrap();
    let tab = TuiEvent::Key(KeyCode::Tab.into());
    let offer = |app: &App| app.model_offer(/*fresh*/ None, /*owned*/ true);
    app.config.daybreak_enabled = true;
    assert!(!offer(&app).unwrap().save_default);
    app.config.daybreak_enabled = false;
    let mut faster = launch_models();
    faster[0].is_default = true;
    faster[0].default_service_tier = Some("priority".into());
    set_test_model_catalog(&mut app.chat_widget, faster);
    assert!(!app.try_model_welcome(&mut tui, &mut server, &tab).await);
    // /agents copies the restored tier. A later launch still has no saved speed.
    app.chat_widget.set_service_tier(Some("default".into()));
    app.config.service_tier = app.chat_widget.configured_service_tier();
    assert!(!offer(&app).unwrap().save_default);
    app.config.service_tier = None;
    app.chat_widget.set_service_tier(/*service_tier*/ None);
    set_test_model_catalog(&mut app.chat_widget, launch_models());
    server.save_pinned = true;
    assert!(!app.try_model_welcome(&mut tui, &mut server, &tab).await);
    server.save_pinned = false;
    app.chat_widget.account_plan = None;
    assert!(!app.try_model_welcome(&mut tui, &mut server, &tab).await);
    app.chat_widget.account_plan = Some(PlanType::Enterprise);
    server.thread_settings_update_supported = false;
    assert!(app.try_model_welcome(&mut tui, &mut server, &tab).await);
    assert_eq!(app.chat_widget.current_model(), old);
    assert_eq!(std::fs::read_to_string(&config_path)?, original);
    server.thread_settings_update_supported = true;
    assert!(app.try_model_welcome(&mut tui, &mut server, &tab).await);
    let active = app.chat_widget.current_reasoning_effort();
    assert_eq!(active, Some(ReasoningEffort::Ultra));
    let saved: toml::Value = toml::from_str(&std::fs::read_to_string(config_path)?)?;
    assert_eq!(saved["model"].as_str(), Some(launch::ASTRA));
    assert_eq!(saved["model_reasoning_effort"].as_str(), Some("high"));
    assert_eq!(saved["plan_mode_reasoning_effort"].as_str(), Some("low"));
    // Accepting Light must also change the normal effort that Ultra preserves.
    app.chat_widget.set_reasoning_effort(Some(Low));
    app.save_launch_choice(&server, launch::ASTRA).await;
    let restored = app.on_apply_advanced_reasoning(launch::ASTRA, ReasoningEffort::Ultra);
    assert_eq!(restored, Some(Low));
    Ok((receipt, hint.to_owned()))
}
