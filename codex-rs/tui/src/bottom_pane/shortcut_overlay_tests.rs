#![cfg(test)]

use super::ModifierLayers;
use super::ShortcutGuideKeys;
use super::ShortcutView;
use super::lines;
use crate::bottom_pane::footer::FooterKeyHints;
use crate::bottom_pane::footer::FooterMode;
use crate::bottom_pane::footer::FooterProps;
use crate::bottom_pane::footer::footer_height;
use crate::bottom_pane::footer::render_footer_from_props;
use crate::key_hint;
use crate::key_hint::ShortcutHint;
use crate::ui_consts::FOOTER_INDENT_COLS;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyEventKind;
use crossterm::event::KeyModifiers;
use crossterm::event::ModifierKeyCode;
use pretty_assertions::assert_eq;
use ratatui::Terminal;
use ratatui::backend::TestBackend;

fn props() -> FooterProps {
    FooterProps {
        mode: FooterMode::ShortcutOverlay(Default::default()),
        supports_modifier_key_reporting: true,
        esc_backtrack_hint: false,
        is_task_running: true,
        queue_submissions: false,
        collaboration_modes_enabled: true,
        quit_shortcut_key: key_hint::ctrl(KeyCode::Char('c')),
        status_line_value: None,
        status_line_enabled: false,
        key_hints: FooterKeyHints {
            agents: Some(key_hint::plain(KeyCode::Left).into()),
            ..FooterKeyHints::default_bindings()
        },
        active_agent_label: None,
    }
}

fn snapshot(name: &str, width: u16, height: Option<u16>, props: &FooterProps) {
    let inner_width = width - FOOTER_INDENT_COLS as u16;
    let measured_lines = lines(props, inner_width);
    assert!(
        measured_lines
            .iter()
            .all(|line| line.width() <= usize::from(inner_width))
    );
    let measured_height = footer_height(props, width);
    assert_eq!(usize::from(measured_height), measured_lines.len());
    let height = height.unwrap_or(measured_height);
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal
        .draw(|frame| {
            render_footer_from_props(
                frame.area(),
                frame.buffer_mut(),
                props,
                /*collaboration_mode_indicator*/ None,
                /*show_cycle_hint*/ false,
                /*show_shortcuts_hint*/ false,
                /*show_queue_hint*/ false,
            );
        })
        .unwrap();
    let painted_height = terminal
        .backend()
        .buffer()
        .content
        .chunks(usize::from(width))
        .rposition(|row| row.iter().any(|cell| cell.symbol() != " "))
        .map_or(/*default*/ 0, |row| row + 1);
    assert_eq!(painted_height, usize::from(height));
    insta::assert_snapshot!(name, terminal.backend());
}

#[test]
fn shortcut_overlay_uses_runtime_bindings_and_wsl_paste() {
    let mut props = props();
    props.is_task_running = false;
    let paste = key_hint::alt(KeyCode::Char('v'));
    let config = toml::from_str(r#"pager.mark_markdown = "alt-v""#).unwrap();
    let keymap = crate::keymap::RuntimeKeymap::from_config(&config).unwrap();
    props.key_hints.shortcut_guide = ShortcutGuideKeys::from_keymap(&keymap, paste);
    props.esc_backtrack_hint = true;
    props.key_hints.external_editor = Some(ShortcutHint::Chord {
        prefix: key_hint::ctrl(KeyCode::Char('x')),
        completion: key_hint::ctrl(KeyCode::Char('e')),
    });
    props.key_hints.toggle_shortcuts = Some(ShortcutHint::Chord {
        prefix: key_hint::ctrl(KeyCode::Char('x')),
        completion: key_hint::plain(KeyCode::Char('h')),
    });
    props.key_hints.insert_newline = Some(key_hint::shift(KeyCode::Enter).into());
    props.key_hints.focus_activity = Some(key_hint::ctrl(KeyCode::Char('5')).into());
    props.key_hints.history_search = None;
    props.key_hints.reasoning_down = None;
    snapshot(
        "shortcut_overlay_customized_wsl",
        /*width*/ 68,
        /*height*/ None,
        &props,
    );
    let mut view = ShortcutView::Keyboard(ModifierLayers::default());
    assert!(view.handle_key(
        KeyEvent::new(
            KeyCode::Modifier(ModifierKeyCode::LeftControl),
            KeyModifiers::CONTROL,
        ),
        &props,
    ));
    props.mode = FooterMode::ShortcutOverlay(view);
    snapshot(
        "shortcut_keyboard_remapped_chord",
        /*width*/ 80,
        /*height*/ None,
        &props,
    );
    props.mode = FooterMode::ShortcutOverlay(ShortcutView::List);
    for queue in ["alt-v", "alt-v q"] {
        let config = toml::from_str(&format!(r#"composer.queue = "{queue}""#)).unwrap();
        let keymap = crate::keymap::RuntimeKeymap::from_config(&config).unwrap();
        let hint = keymap
            .primary_hint(crate::keymap::KeymapContext::Composer, "queue")
            .unwrap();
        props.key_hints.queue = Some(hint);
        props.key_hints.shortcut_guide = ShortcutGuideKeys::from_keymap(&keymap, paste);
        let guide = ratatui::text::Text::from(lines(&props, /*width*/ 80)).to_string();
        assert!(
            guide
                .lines()
                .any(|row| row.contains(&hint.display_label()) && row.contains("Send message"))
        );
        assert!(!guide.contains("Paste image"));
    }

    let config = toml::from_str(
        r#"
        global.copy = "alt-v"
        pager.mark_markdown = "ctrl-v"
        "#,
    )
    .unwrap();
    let keymap = crate::keymap::RuntimeKeymap::from_config(&config).unwrap();
    props.key_hints.shortcut_guide = ShortcutGuideKeys::from_keymap(&keymap, paste);
    let guide = ratatui::text::Text::from(lines(&props, /*width*/ 80)).to_string();
    assert!(!guide.contains("Paste image"));
    let ctrl_v = key_hint::ctrl(KeyCode::Char('v'));
    assert_eq!(
        ShortcutGuideKeys::from_keymap(&keymap, ctrl_v).paste_image,
        Some(ctrl_v.into())
    );
}

#[test]
fn shortcut_overlay_leaves_remapped_tab_and_function_keys_available() {
    let config = toml::from_str(
        r#"
        global.open_transcript = "tab"
        vim_search.forward = "f1"
        composer.queue = []
        "#,
    )
    .unwrap();
    let keymap = crate::keymap::RuntimeKeymap::from_config(&config).unwrap();
    let mut props = props();
    props.key_hints.shortcut_guide =
        ShortcutGuideKeys::from_keymap(&keymap, key_hint::ctrl(KeyCode::Char('v')));
    let mut view = ShortcutView::List;

    let keys = props.key_hints.shortcut_guide;
    assert_eq!(keys.view, Some(KeyCode::F(5)));
    assert_ne!(keys.view, keys.layer);
    assert!(!view.handle_key(KeyCode::Tab.into(), &props));
    assert!(!view.handle_key(KeyCode::F(1).into(), &props));
    assert!(!view.handle_key(keys.layer.unwrap().into(), &props));
    assert!(view.handle_key(KeyCode::F(5).into(), &props));
    assert_eq!(view, ShortcutView::Keyboard(ModifierLayers::default()));
    assert!(view.handle_key(keys.layer.unwrap().into(), &props));
    assert_eq!(
        view,
        ShortcutView::Keyboard(ModifierLayers {
            selected: KeyModifiers::SHIFT,
            ..ModifierLayers::default()
        })
    );
    assert!(view.handle_key(KeyCode::F(5).into(), &props));
    assert_eq!(view, ShortcutView::List);
}

#[test]
fn shortcut_overlay_keyboard_follows_held_modifiers() {
    let mut props = props();
    let mut view = ShortcutView::List;
    let ctrl = KeyEvent::new(
        KeyCode::Modifier(ModifierKeyCode::LeftControl),
        KeyModifiers::CONTROL,
    );
    assert!(!view.handle_key(ctrl, &props));
    assert!(view.handle_key(KeyCode::Tab.into(), &props));
    props.mode = FooterMode::ShortcutOverlay(view);
    snapshot(
        "shortcut_keyboard_base",
        /*width*/ 80,
        /*height*/ None,
        &props,
    );
    props.supports_modifier_key_reporting = false;
    snapshot(
        "shortcut_keyboard_no_modifier_reporting",
        /*width*/ 80,
        /*height*/ None,
        &props,
    );
    props.supports_modifier_key_reporting = true;
    snapshot(
        "shortcut_keyboard_roomy",
        /*width*/ 96,
        /*height*/ None,
        &props,
    );

    let layers = |view| match view {
        ShortcutView::Keyboard(layers) => layers,
        ShortcutView::List => panic!("expected keyboard view"),
    };
    let ctrl =
        |key, kind| KeyEvent::new_with_kind(KeyCode::Modifier(key), KeyModifiers::CONTROL, kind);
    let mut press = ctrl(ModifierKeyCode::LeftControl, KeyEventKind::Press);
    press.modifiers |= KeyModifiers::SHIFT;
    assert!(view.handle_key(press, &props));
    assert_eq!(layers(view).active(), press.modifiers);
    for (key, kind) in [
        (ModifierKeyCode::RightControl, KeyEventKind::Press),
        (ModifierKeyCode::LeftControl, KeyEventKind::Release),
    ] {
        assert!(view.handle_key(ctrl(key, kind), &props));
    }
    props.mode = FooterMode::ShortcutOverlay(view);
    snapshot(
        "shortcut_keyboard_ctrl",
        /*width*/ 80,
        /*height*/ None,
        &props,
    );

    assert!(view.handle_key(
        ctrl(ModifierKeyCode::RightControl, KeyEventKind::Release),
        &props,
    ));
    assert_eq!(layers(view), ModifierLayers::default());
    let layer_key = props.key_hints.shortcut_guide.layer.unwrap();
    assert!(view.handle_key(layer_key.into(), &props));
    assert_eq!(layers(view).active(), KeyModifiers::SHIFT);
    props.mode = FooterMode::ShortcutOverlay(view);
    snapshot(
        "shortcut_keyboard_shift",
        /*width*/ 80,
        /*height*/ None,
        &props,
    );

    assert!(view.handle_key(
        KeyEvent::new(
            KeyCode::Modifier(ModifierKeyCode::LeftSuper),
            KeyModifiers::SHIFT | KeyModifiers::CONTROL | KeyModifiers::SUPER,
        ),
        &props,
    ));
    props.mode = FooterMode::ShortcutOverlay(view);
    snapshot(
        "shortcut_keyboard_no_bindings",
        /*width*/ 80,
        /*height*/ None,
        &props,
    );
    props.mode = FooterMode::ShortcutOverlay(ShortcutView::Keyboard(ModifierLayers::default()));
    for width in [91, 92] {
        let rendered = super::guide_lines(&props, width, /*height*/ 18);
        let text = ratatui::text::Text::from(rendered.clone()).to_string();
        assert!(rendered.len() <= 18);
        assert!(text.contains("Esc") && text.contains("F1: Change"));
    }
    assert_eq!(
        super::guide_lines(&props, /*width*/ 92, /*height*/ 18),
        super::guide_lines(&props, /*width*/ 91, /*height*/ 18),
    );
    assert_ne!(
        super::guide_lines(&props, /*width*/ 92, /*height*/ usize::MAX),
        super::guide_lines(&props, /*width*/ 92, /*height*/ 18),
    );
    for (width, height) in [(68, usize::MAX), (80, 12)] {
        let fallback =
            ratatui::text::Text::from(super::guide_lines(&props, width, height)).to_string();
        assert!(fallback.contains("Paste image") && fallback.contains("Change mode"));
    }
}

#[test]
fn shortcut_keyboard_fallback_keeps_modifier_navigation_visible() {
    let mut props = props();
    let prefix = key_hint::ctrl(KeyCode::Char('8'));
    props.key_hints.external_editor = Some(ShortcutHint::Chord {
        prefix,
        completion: key_hint::plain(KeyCode::Char('e')),
    });
    props.key_hints.history_search = Some(ShortcutHint::Chord {
        prefix,
        completion: key_hint::plain(KeyCode::Char('r')),
    });
    let mut view = ShortcutView::Keyboard(ModifierLayers {
        selected: KeyModifiers::CONTROL,
        ..ModifierLayers::default()
    });
    props.mode = FooterMode::ShortcutOverlay(view);
    let text = ratatui::text::Text::from(lines(&props, /*width*/ 78)).to_string();
    assert!(text.contains("Keyboard unavailable"));
    assert!(text.contains("Modifiers: Ctrl · F1: Change"));
    assert!(view.handle_key(KeyCode::F(1).into(), &props));
    props.mode = FooterMode::ShortcutOverlay(view);
    let text = ratatui::text::Text::from(lines(&props, /*width*/ 78)).to_string();
    assert!(!text.contains("Modifiers: Ctrl ·"));
}

#[test]
fn shortcut_keyboard_adapts_to_probed_and_unknown_terminal_colors() {
    let mut props = props();
    props.mode = FooterMode::ShortcutOverlay(ShortcutView::Keyboard(ModifierLayers::default()));
    for colors in [
        Some(crate::terminal_probe::DefaultColors {
            fg: (230, 230, 230),
            bg: (20, 20, 20),
        }),
        Some(crate::terminal_probe::DefaultColors {
            fg: (20, 20, 20),
            bg: (245, 245, 245),
        }),
        None,
    ] {
        crate::terminal_palette::with_test_default_colors(colors, || {
            let rendered = lines(&props, /*width*/ 78);
            let panel = rendered[2].style.bg;
            let cap = rendered
                .iter()
                .flat_map(|line| &line.spans)
                .find(|span| span.content.trim() == "Q")
                .unwrap()
                .style;
            let bound = rendered
                .iter()
                .flat_map(|line| &line.spans)
                .find(|span| span.content.trim() == "Esc")
                .unwrap()
                .style;
            if colors.is_some() {
                assert_ne!(panel, cap.bg);
                assert_ne!(cap.bg, bound.bg);
                assert_ne!(panel, bound.bg);
            } else {
                assert_eq!(panel, Some(ratatui::style::Color::Reset));
                assert_eq!(cap.bg, panel);
                assert_ne!(cap, bound);
            }
        });
    }
}

#[test]
fn shortcut_keyboard_keeps_diagram_for_keys_outside_us_layout() {
    let mut props = props();
    props.key_hints.agents = Some(key_hint::plain(KeyCode::F(13)).into());
    props.key_hints.show_transcript = Some(key_hint::plain(KeyCode::Char('é')).into());
    let mut view = ShortcutView::List;
    assert!(view.handle_key(KeyCode::Tab.into(), &props));
    props.mode = FooterMode::ShortcutOverlay(view);
    snapshot(
        "shortcut_keyboard_off_diagram_keys",
        /*width*/ 80,
        /*height*/ None,
        &props,
    );

    // Keep the diagram within its original height on an 80-column terminal.
    assert_eq!(
        super::guide_lines(&props, /*width*/ 78, /*height*/ 17),
        lines(&props, /*width*/ 78),
    );

    // Switching back keeps off-diagram bindings discoverable with their actions.
    assert!(view.handle_key(KeyCode::Tab.into(), &props));
    props.mode = FooterMode::ShortcutOverlay(view);
    let list = ratatui::text::Text::from(lines(&props, /*width*/ 80)).to_string();
    assert!(
        list.lines()
            .any(|row| row.contains("f13") && row.contains("Agents"))
    );
    assert!(
        list.lines()
            .any(|row| row.contains('é') && row.contains("Open transcript"))
    );
}

#[test]
fn shortcut_overlay_clipping_preserves_customization_in_small_areas() {
    snapshot(
        "shortcut_overlay_customize_only",
        /*width*/ 28,
        /*height*/ Some(1),
        &props(),
    );
}
