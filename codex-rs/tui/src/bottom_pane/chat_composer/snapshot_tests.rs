//! Snapshot coverage for draft text, plugin mentions, shortcuts, and live voice controls.

use super::tests::new_test_composer;
use super::tests::snapshot_composer_state_with_width;
use super::tests::test_plugin_summary;
use crate::bottom_pane::MentionBinding;
use crate::bottom_pane::footer::FooterMode;
use crate::key_hint;
use crate::key_hint::ShortcutHint;
use crate::keymap::RuntimeKeymap;
use crate::render::renderable::Renderable;
use codex_plugin::PluginCapabilitySummary;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyModifiers;
use pretty_assertions::assert_eq;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;

#[test]
fn painted_draft_preserves_text_cursor_and_element_styles() {
    use crate::terminal_palette::with_test_default_colors;
    use crate::terminal_probe::DefaultColors;
    use ratatui::style::Color;

    for colors in [
        DefaultColors {
            fg: (30, 30, 30),
            bg: (255, 255, 255),
        },
        DefaultColors {
            fg: (238, 238, 238),
            bg: (16, 16, 16),
        },
    ] {
        with_test_default_colors(colors, || {
            let (mut composer, _rx) = new_test_composer();
            composer.insert_str("Inspect ");
            composer.attach_image("image.png".into());
            let area = Rect::new(
                /*x*/ 0, /*y*/ 0, /*width*/ 48, /*height*/ 6,
            );
            let textarea = composer
                .layout_with_options(area, Default::default())
                .textarea;
            let before = (
                composer.draft.textarea.text().to_owned(),
                composer.cursor_pos(area),
            );
            let foreground = crate::terminal_palette::rgb_color(colors.fg);
            let background = crate::style::user_message_style().bg.unwrap();
            for (mask, first, element, element_fg) in [
                (None, "I", "[", Color::Cyan),
                (Some('*'), "*", "*", foreground),
            ] {
                let mut buffer = Buffer::empty(area);
                composer.render_with_mask(area, &mut buffer, mask);
                let draft = &buffer[(textarea.x, textarea.y)];
                let label = &buffer[(textarea.x + 8, textarea.y)];
                assert_eq!(
                    (draft.symbol(), draft.fg, draft.bg),
                    (first, foreground, background)
                );
                assert_eq!(
                    (label.symbol(), label.fg, label.bg),
                    (element, element_fg, background)
                );
                assert_eq!(
                    (
                        composer.draft.textarea.text().to_owned(),
                        composer.cursor_pos(area)
                    ),
                    before
                );
            }
        });
    }
}

#[test]
fn typing_preview_matches_settled_row_and_cursor_without_changing_draft() {
    let paint = |composer: &super::ChatComposer, width| {
        let area = Rect::new(
            /*x*/ 0,
            /*y*/ 0,
            width,
            composer.desired_height(width),
        );
        let mut buf = Buffer::empty(area);
        composer.render(area, &mut buf);
        (buf, composer.cursor_pos(area))
    };
    for (text, cursor, width, expected_preview) in [
        ("ab cd", 2, 20, true),
        // The visible URL and its hyperlink destination must change together.
        ("https://a.example.org/", 9, 48, false),
        ("https://a.example.org/", 22, 48, false),
        ("https://a.example.org/.", 23, 48, false),
        ("ab https://a.example.org/", 1, 48, true),
        (
            "first line\nalpha beta gamma 界",
            "first line\nalpha beta gamma 界".len(),
            15,
            true,
        ),
        // The next character fills the line and moves the caret to another row.
        ("abcdefg", 7, 11, false),
        // Trailing spaces wrap across rows. Adding a letter makes those spaces hang.
        ("abad        ", 12, 8, false),
    ] {
        let (mut composer, _rx) = new_test_composer();
        composer.set_text_content(text.to_string(), Vec::new(), Vec::new());
        composer.draft.textarea.set_cursor(cursor);
        let before = paint(&composer, width);
        let now = std::time::Instant::now();
        composer.handle_input_basic_with_time(KeyCode::Char('x').into(), now);
        assert!(composer.prepare_typing_preview(now));
        let early = paint(&composer, width);
        assert_eq!(
            (
                composer.draft.textarea.text(),
                composer.draft.textarea.cursor()
            ),
            (text, cursor)
        );
        composer.handle_paste_burst_flush(now + super::PasteBurst::recommended_flush_delay());
        let after = paint(&composer, width);
        assert_eq!(early, if expected_preview { after } else { before });
    }
}

#[test]
fn plugin_mention_uses_display_name_for_opaque_id() {
    snapshot_composer_state_with_width(
        "plugin_mention_uses_display_name_for_opaque_id",
        /*width*/ 100,
        /*enhanced_keys_supported*/ false,
        |composer| {
            let plugin_name = "app-6a6b12e06c5c8191ac5d5252fa5f92c8";
            composer.set_mentions_v2_enabled(/*enabled*/ true);
            composer.set_plugin_mentions(Some(vec![PluginCapabilitySummary {
                display_name: "Postman".to_string(),
                ..test_plugin_summary(plugin_name, "")
            }]));
            composer.set_text_content("@Postm".to_string(), Vec::new(), Vec::new());
            composer.handle_key_event(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));

            assert_eq!(
                composer.mention_bindings(),
                vec![MentionBinding {
                    sigil: '@',
                    mention: "Postman".to_string(),
                    path: format!("plugin://{plugin_name}@test"),
                }]
            );
        },
    );
}

#[test]
fn shortcut_footer_displays_configured_chords() {
    use codex_config::types::KeybindingSpec;
    use codex_config::types::KeybindingsSpec;
    use codex_config::types::TuiKeymap;

    let mut config = TuiKeymap::default();
    config.global.open_external_editor = Some(KeybindingsSpec::One(KeybindingSpec(
        "ctrl-g ctrl-g".to_string(),
    )));
    config.editor.insert_newline = Some(KeybindingsSpec::One(KeybindingSpec(
        "ctrl-x enter".to_string(),
    )));
    let keymap = RuntimeKeymap::from_config(&config).expect("valid composer chords");
    let (mut composer, _rx) = new_test_composer();
    composer.set_keymap_bindings(&keymap);
    composer.footer.mode = FooterMode::ShortcutOverlay(Default::default());

    let hints = composer.footer_props().key_hints;
    assert_eq!(
        hints.external_editor,
        Some(ShortcutHint::Chord {
            prefix: key_hint::ctrl(KeyCode::Char('g')),
            completion: key_hint::ctrl(KeyCode::Char('g')),
        })
    );
    assert_eq!(
        hints.insert_newline,
        Some(ShortcutHint::Chord {
            prefix: key_hint::ctrl(KeyCode::Char('x')),
            completion: key_hint::plain(KeyCode::Enter),
        })
    );

    snapshot_composer_state_with_width(
        "footer_mode_configured_key_chords",
        /*width*/ 100,
        /*enhanced_keys_supported*/ false,
        |composer| {
            composer.set_keymap_bindings(&keymap);
            composer.footer.mode = FooterMode::ShortcutOverlay(Default::default());
        },
    );
}

#[test]
fn draft_and_voice_composer_snapshots() {
    use crate::bottom_pane::voice_strip::VoiceStripPhase;
    use crate::bottom_pane::voice_strip::VoiceStripState;
    use crate::tui::FrameRequester;

    crate::terminal_palette::with_test_default_colors(
        crate::terminal_probe::DefaultColors {
            fg: (230, 216, 255),
            bg: (36, 27, 53),
        },
        || {
            for voice_active in [false, true] {
                let (mut composer, _rx) = new_test_composer();
                if voice_active {
                    composer.set_voice_strip(
                        Some(VoiceStripState {
                            mute_hint: None,
                            phase: VoiceStripPhase::Active,
                            microphone_live: true,
                            microphone_muted: false,
                            microphone_history: vec![0, 37, 73, 110, 146, 255],
                            speaker_history: vec![255, 146, 110, 73, 37, 0],
                            activity: "listening",
                            animations: false,
                            progress: true,
                        }),
                        FrameRequester::test_dummy(),
                    );
                } else {
                    composer.set_text_content(
                        "Explore the night sky".to_string(),
                        Vec::new(),
                        Vec::new(),
                    );
                }
                let width = 60;
                let area = Rect::new(
                    /*x*/ 0,
                    /*y*/ 0,
                    width,
                    composer.desired_height(width),
                );
                let mut buffer = Buffer::empty(area);
                composer.render(area, &mut buffer);
                let rows = buffer
                    .content
                    .chunks(usize::from(width))
                    .map(|row| {
                        row.iter()
                            .map(ratatui::buffer::Cell::symbol)
                            .collect::<String>()
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let name = if voice_active {
                    "voice_composer"
                } else {
                    "draft_composer"
                };
                insta::assert_snapshot!(name, rows);
            }
        },
    );
}
