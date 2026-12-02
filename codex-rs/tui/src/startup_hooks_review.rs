//! Startup hook consent using the shared picker while retaining explicit trust confirmation.

use color_eyre::eyre::Result;
use crossterm::event::KeyEventKind;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Stylize;
use ratatui::text::Line;
use ratatui::widgets::Clear;
use ratatui::widgets::Paragraph;
use ratatui::widgets::WidgetRef;
use ratatui::widgets::Wrap;
use tokio::sync::mpsc::unbounded_channel;
use tokio_stream::StreamExt;

use crate::app_event::AppEvent;
use crate::app_event_sender::AppEventSender;
use crate::app_server_session::AppServerSession;
use crate::bottom_pane::BottomPaneView;
use crate::bottom_pane::ListSelectionView;
use crate::bottom_pane::SelectionItem;
use crate::bottom_pane::SelectionViewParams;
use crate::config_update::format_config_error;
use crate::hooks_rpc::HookTrustUpdate;
use crate::hooks_rpc::HooksListTarget;
use crate::hooks_rpc::fetch_hooks_list;
use crate::hooks_rpc::hook_needs_review;
use crate::hooks_rpc::write_hook_trusts;
use crate::keymap::ListAction;
use crate::keymap::RuntimeKeymap;
use crate::local_settings::LocalSettings;
use crate::render::renderable::ColumnRenderable;
use crate::render::renderable::Renderable;
use crate::terminal_program_status::StartupDialog;
use crate::tui::Tui;
use crate::tui::TuiEvent;
use codex_app_server_client::AppServerRequestHandle;
use codex_app_server_protocol::HooksListEntry;
use std::path::PathBuf;

pub(crate) enum StartupHooksReviewOutcome {
    Continue,
    OpenHooksBrowser(HooksListEntry),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StartupHooksReviewSelection {
    ReviewHooks,
    TrustAllAndContinue,
    ContinueWithoutTrusting,
}

pub(crate) async fn load_startup_hooks_review_entry(
    request_handle: AppServerRequestHandle,
    cwd: PathBuf,
) -> HooksListEntry {
    match fetch_hooks_list(request_handle, &HooksListTarget::Cwd(cwd.clone())).await {
        Ok(entry) => entry,
        Err(err) => {
            tracing::warn!("failed to load startup hook review state: {err:#}");
            HooksListEntry {
                cwd,
                hooks: Vec::new(),
                warnings: Vec::new(),
                errors: Vec::new(),
            }
        }
    }
}

pub(crate) async fn maybe_run_startup_hooks_review(
    app_server: &mut AppServerSession,
    tui: &mut Tui,
    local_settings: &LocalSettings,
    bypass_hook_trust: bool,
    entry: HooksListEntry,
) -> Result<StartupHooksReviewOutcome> {
    if !review_is_needed(bypass_hook_trust, &entry) {
        return Ok(StartupHooksReviewOutcome::Continue);
    }

    run_startup_hooks_review_app(app_server, tui, local_settings, entry).await
}

async fn run_startup_hooks_review_app(
    app_server: &mut AppServerSession,
    tui: &mut Tui,
    local_settings: &LocalSettings,
    entry: HooksListEntry,
) -> Result<StartupHooksReviewOutcome> {
    let keymap = RuntimeKeymap::from_config(&local_settings.tui.keymap)
        .map_err(|err| color_eyre::eyre::eyre!(err))?;
    let (tx_raw, _rx) = unbounded_channel::<AppEvent>();
    let app_event_tx = AppEventSender::new(tx_raw);
    let mut trust_all_error = None;
    let mut view = selection_view(
        &entry,
        trust_all_error.as_deref(),
        /*trusting_all*/ false,
        app_event_tx.clone(),
        &keymap,
    );
    let mut chord_matcher = crate::keymap::KeyChordMatcher::default();
    draw_view(tui, &view, &chord_matcher, &keymap)?;

    tui.discard_pending_input_before_interactive_screen()?;
    let mut tui_events = tui.input_stream();

    loop {
        tui_events.dialog_status.set(Some(StartupDialog::Hooks));
        let Some(event) = tui_events.next().await else {
            return Ok(StartupHooksReviewOutcome::Continue);
        };
        tui.screen_size_for_event(&event)?;
        if tui.dismiss_shortcut_on_input(&event, &mut chord_matcher) {
            continue;
        }
        match event {
            TuiEvent::Key(key_event) => {
                handle_review_key(&mut view, &mut chord_matcher, &keymap, key_event);
                let Some(selection) = selected_choice(&mut view) else {
                    draw_view(tui, &view, &chord_matcher, &keymap)?;
                    continue;
                };
                tui_events.dialog_status.clear();
                match selection {
                    StartupHooksReviewSelection::ReviewHooks => {
                        return Ok(StartupHooksReviewOutcome::OpenHooksBrowser(entry));
                    }
                    StartupHooksReviewSelection::ContinueWithoutTrusting => {
                        return Ok(StartupHooksReviewOutcome::Continue);
                    }
                    StartupHooksReviewSelection::TrustAllAndContinue => {
                        view = selection_view(
                            &entry,
                            trust_all_error.as_deref(),
                            /*trusting_all*/ true,
                            app_event_tx.clone(),
                            &keymap,
                        );
                        draw_view(tui, &view, &chord_matcher, &keymap)?;
                        let result = write_hook_trusts(
                            app_server.request_handle(),
                            entry
                                .hooks
                                .iter()
                                .filter(|hook| hook_needs_review(hook))
                                .map(|hook| HookTrustUpdate {
                                    key: hook.key.clone(),
                                    current_hash: hook.current_hash.clone(),
                                })
                                .collect(),
                        )
                        .await
                        .map(|_| ())
                        .map_err(|err| {
                            format!("Failed to trust hooks: {}", format_config_error(&err))
                        });
                        match result {
                            Ok(()) => return Ok(StartupHooksReviewOutcome::Continue),
                            Err(err) => {
                                trust_all_error = Some(err);
                                view = selection_view(
                                    &entry,
                                    trust_all_error.as_deref(),
                                    /*trusting_all*/ false,
                                    app_event_tx.clone(),
                                    &keymap,
                                );
                                draw_view(tui, &view, &chord_matcher, &keymap)?;
                            }
                        }
                    }
                }
            }
            TuiEvent::Paste(_) | TuiEvent::FocusLost | TuiEvent::Mouse(_) => {}
            TuiEvent::Draw | TuiEvent::Resume | TuiEvent::Resize(_) | TuiEvent::FocusGained => {
                draw_view(tui, &view, &chord_matcher, &keymap)?;
            }
        }
    }
}

/// Trust confirmation reserves physical Ctrl+C before configurable list bindings.
fn handle_review_key(
    view: &mut ListSelectionView,
    chord_matcher: &mut crate::keymap::KeyChordMatcher,
    keymap: &RuntimeKeymap,
    key_event: crossterm::event::KeyEvent,
) {
    let physical = crate::key_hint::base_layout_shortcut(key_event).unwrap_or(key_event);
    if matches!(physical.kind, KeyEventKind::Press | KeyEventKind::Repeat)
        && matches!(physical.code, crossterm::event::KeyCode::Char(c) if c.eq_ignore_ascii_case(&'c'))
        && physical.modifiers == crossterm::event::KeyModifiers::CONTROL
    {
        chord_matcher.cancel();
        view.on_ctrl_c();
        return;
    }
    let contexts = crate::keymap::KeymapContextSet::new(crate::keymap::KeymapContext::List);
    let key_event = keymap.resolve_layout(key_event, chord_matcher, || contexts);
    let key_event = match chord_matcher.advance(key_event, &keymap.chords, contexts) {
        crate::keymap::KeyChordMatch::PassThrough => key_event,
        crate::keymap::KeyChordMatch::Completed(dispatch_event) => dispatch_event,
        crate::keymap::KeyChordMatch::Pending(_)
        | crate::keymap::KeyChordMatch::Cancelled
        | crate::keymap::KeyChordMatch::Ignored => return,
    };
    if matches!(key_event.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
        view.handle_key_event(key_event);
    }
}

fn selected_choice(view: &mut ListSelectionView) -> Option<StartupHooksReviewSelection> {
    if !view.is_complete() {
        return None;
    }
    match view.take_last_selected_index() {
        Some(0) => Some(StartupHooksReviewSelection::ReviewHooks),
        Some(1) => Some(StartupHooksReviewSelection::TrustAllAndContinue),
        Some(2) | None => Some(StartupHooksReviewSelection::ContinueWithoutTrusting),
        Some(_) => None,
    }
}

fn selection_view(
    entry: &HooksListEntry,
    trust_all_error: Option<&str>,
    trusting_all: bool,
    app_event_tx: AppEventSender,
    keymap: &RuntimeKeymap,
) -> ListSelectionView {
    ListSelectionView::new(
        selection_view_params(entry, trust_all_error, trusting_all, keymap),
        app_event_tx,
        keymap.list.clone(),
    )
}

#[allow(clippy::disallowed_methods)]
fn selection_view_params(
    entry: &HooksListEntry,
    trust_all_error: Option<&str>,
    trusting_all: bool,
    keymap: &RuntimeKeymap,
) -> SelectionViewParams {
    let count = review_needed_count(entry);
    let count_line = match count {
        1 => "1 hook is new or changed.".to_string(),
        count => format!("{count} hooks are new or changed."),
    };
    let mut header = ColumnRenderable::new();
    header.push(Line::from("Hooks need review".bold()));
    header.push(Paragraph::new(Line::from(count_line).yellow()).wrap(Wrap { trim: false }));
    header.push(
        Paragraph::new(Line::from(
            "Hooks can run outside the sandbox after you trust them.".dim(),
        ))
        .wrap(Wrap { trim: false }),
    );
    if let Some(error) = trust_all_error {
        header.push(Paragraph::new(Line::from(error.to_string()).red()).wrap(Wrap { trim: false }));
    } else if trusting_all {
        header.push(Line::from("Trusting hooks...".dim()));
    }

    let mut hints = Vec::new();
    if !trusting_all {
        for (action, label) in [
            (ListAction::Accept, "confirm"),
            (ListAction::Cancel, "skip"),
        ] {
            if let Some(hint) = keymap.list.primary_hint(action) {
                if !hints.is_empty() {
                    hints.push(" · ".dim());
                }
                hints.extend(hint.spans());
                hints.push(format!(" {label}").dim());
            }
        }
    }

    SelectionViewParams {
        footer_hint: Some(hints.into()),
        items: vec![
            selection_item("Review hooks", trusting_all),
            SelectionItem {
                require_explicit_confirmation: true,
                ..selection_item("Trust all and continue", trusting_all)
            },
            selection_item("Continue without trusting (hooks won't run)", trusting_all),
        ],
        header: Box::new(header),
        ..SelectionViewParams::picker()
    }
}

fn review_needed_count(entry: &HooksListEntry) -> usize {
    entry
        .hooks
        .iter()
        .filter(|hook| hook_needs_review(hook))
        .count()
}

fn review_is_needed(bypass_hook_trust: bool, entry: &HooksListEntry) -> bool {
    !bypass_hook_trust && review_needed_count(entry) > 0
}

fn selection_item(name: &str, is_disabled: bool) -> SelectionItem {
    SelectionItem {
        name: name.to_string(),
        dismiss_on_select: true,
        is_disabled,
        ..Default::default()
    }
}

fn draw_view(
    tui: &mut Tui,
    view: &ListSelectionView,
    matcher: &crate::keymap::KeyChordMatcher,
    keymap: &RuntimeKeymap,
) -> Result<()> {
    let hud = matcher.guide(&keymap.chords, &tui.frame_requester());
    tui.draw_with_shortcut_hud(u16::MAX, hud, |frame| {
        let area = frame.area();
        frame.render_widget_ref(&Clear, area);
        let view_area = Rect::new(
            area.x,
            area.y,
            area.width,
            view.desired_height(area.width).min(area.height),
        );
        frame.render_widget_ref(&StandaloneSelectionView { view }, view_area);
    })?;
    Ok(())
}

struct StandaloneSelectionView<'a> {
    view: &'a ListSelectionView,
}

impl WidgetRef for &StandaloneSelectionView<'_> {
    fn render_ref(&self, area: Rect, buf: &mut Buffer) {
        self.view.render(area, buf);
    }
}

#[cfg(test)]
#[path = "startup_hooks_review_layout_tests.rs"]
mod layout_tests;

#[cfg(test)]
mod tests {
    use super::StartupHooksReviewSelection;
    use super::review_is_needed;
    use super::selected_choice;
    use super::selection_view;
    use crate::app_event::AppEvent;
    use crate::app_event_sender::AppEventSender;
    use crate::bottom_pane::BottomPaneView;
    use crate::keymap::RuntimeKeymap;
    use crate::render::renderable::Renderable;
    use crate::test_support::PathBufExt;
    use crate::test_support::test_path_buf;
    use codex_app_server_protocol::HookEventName;
    use codex_app_server_protocol::HookHandlerMetadata;
    use codex_app_server_protocol::HookMetadata;
    use codex_app_server_protocol::HookSource;
    use codex_app_server_protocol::HookTrustStatus;
    use codex_app_server_protocol::HooksListEntry;
    use crossterm::event::KeyCode;
    use crossterm::event::KeyEvent;
    use crossterm::event::KeyModifiers;
    use insta::assert_snapshot;
    use pretty_assertions::assert_eq;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use tokio::sync::mpsc::unbounded_channel;

    fn hook(key: &str, trust_status: HookTrustStatus) -> HookMetadata {
        HookMetadata {
            key: key.to_string(),
            event_name: HookEventName::PreToolUse,
            handler: HookHandlerMetadata::Command {
                command: "/tmp/hook.sh".to_string(),
                r#async: false,
            },
            is_managed: false,
            matcher: Some("Bash".to_string()),
            timeout_sec: 30,
            status_message: None,
            additional_context_limit: None,
            source_path: test_path_buf("/tmp/hooks.json").abs(),
            source: HookSource::User,
            plugin_id: None,
            environment_id: None,
            display_order: 0,
            enabled: false,
            current_hash: format!("sha256:{key}"),
            trust_status,
        }
    }

    pub(super) fn entry() -> HooksListEntry {
        HooksListEntry {
            cwd: test_path_buf("/tmp"),
            hooks: vec![
                hook("path:new", HookTrustStatus::Untrusted),
                hook("path:changed", HookTrustStatus::Modified),
            ],
            warnings: Vec::new(),
            errors: Vec::new(),
        }
    }

    fn render_lines(view: &crate::bottom_pane::ListSelectionView, width: u16) -> String {
        let height = view.desired_height(width);
        let area = Rect::new(0, 0, width, height);
        let mut buf = Buffer::empty(area);
        view.render(area, &mut buf);

        (0..area.height)
            .map(|row| {
                let rendered = (0..area.width)
                    .map(|col| {
                        let symbol = buf[(area.x + col, area.y + row)].symbol();
                        if symbol.is_empty() {
                            " ".to_string()
                        } else {
                            symbol.to_string()
                        }
                    })
                    .collect::<String>();
                rendered.trim_end().to_string()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn bypass_hook_trust_suppresses_startup_review() {
        assert!(!review_is_needed(/*bypass_hook_trust*/ true, &entry()));
    }

    #[test]
    fn untrusted_hooks_need_review_without_bypass() {
        assert!(review_is_needed(/*bypass_hook_trust*/ false, &entry()));
    }

    #[test]
    fn fragmented_terminal_response_cannot_grant_startup_hook_trust() {
        let (tx_raw, _rx) = unbounded_channel::<AppEvent>();
        let keymap = RuntimeKeymap::defaults();
        let mut view = selection_view(
            &entry(),
            /*trust_all_error*/ None,
            /*trusting_all*/ false,
            AppEventSender::new(tx_raw),
            &keymap,
        );

        // A delayed OSC reply can lose its escape prefix in the protected-screen input drain.
        for character in "20;rgb:2222/ffff/ffff".chars() {
            view.handle_key_event(KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE));
            assert_ne!(
                selected_choice(&mut view),
                Some(StartupHooksReviewSelection::TrustAllAndContinue)
            );
        }

        assert_eq!(view.selected_index(), Some(1));
        view.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            selected_choice(&mut view),
            Some(StartupHooksReviewSelection::TrustAllAndContinue)
        );
    }

    #[test]
    fn non_trust_startup_hook_shortcuts_remain_immediate() {
        let keymap = RuntimeKeymap::defaults();
        for (shortcut, expected) in [
            ('1', StartupHooksReviewSelection::ReviewHooks),
            ('3', StartupHooksReviewSelection::ContinueWithoutTrusting),
        ] {
            let (tx_raw, _rx) = unbounded_channel::<AppEvent>();
            let mut view = selection_view(
                &entry(),
                /*trust_all_error*/ None,
                /*trusting_all*/ false,
                AppEventSender::new(tx_raw),
                &keymap,
            );

            view.handle_key_event(KeyEvent::new(KeyCode::Char(shortcut), KeyModifiers::NONE));
            assert_eq!(selected_choice(&mut view), Some(expected));
        }
    }

    #[test]
    fn renders_prompt() {
        let (tx_raw, _rx) = unbounded_channel::<AppEvent>();
        let keymap = RuntimeKeymap::defaults();
        let view = selection_view(
            &entry(),
            /*trust_all_error*/ None,
            /*trusting_all*/ false,
            AppEventSender::new(tx_raw),
            &keymap,
        );

        assert_snapshot!(
            "startup_hooks_review_prompt",
            render_lines(&view, /*width*/ 40)
        );
    }

    #[test]
    fn renders_prompt_with_trust_error() {
        let (tx_raw, _rx) = unbounded_channel::<AppEvent>();
        let keymap = RuntimeKeymap::defaults();
        let view = selection_view(
            &entry(),
            Some(
                "Failed to trust hooks: config/batchWrite failed in TUI: Invalid configuration: features.fast_mode=true is not supported; allowed set [fast_mode=false]",
            ),
            /*trusting_all*/ false,
            AppEventSender::new(tx_raw),
            &keymap,
        );

        assert_snapshot!(
            "startup_hooks_review_prompt_with_trust_error",
            render_lines(&view, /*width*/ 62)
        );
    }

    #[test]
    fn picker_progress_blocks_selection() {
        let (tx_raw, _rx) = unbounded_channel::<AppEvent>();
        let mut view = selection_view(
            &entry(),
            /*trust_all_error*/ None,
            /*trusting_all*/ true,
            AppEventSender::new(tx_raw),
            &RuntimeKeymap::defaults(),
        );
        view.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(selected_choice(&mut view), None);
        assert_snapshot!(
            "startup_hooks_picker_progress_40",
            render_lines(&view, /*width*/ 40)
        );
    }
}
