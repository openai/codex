#![cfg(test)]

//! TUI settings and defaults as parsed from config.toml.

use crate::config_toml::ConfigToml;
use crate::types::AltScreenMode;
use crate::types::ModelAvailabilityNuxConfig;
use crate::types::NotificationCondition;
use crate::types::NotificationMethod;
use crate::types::Notifications;
use crate::types::ResumeCwdMode;
use crate::types::SessionPickerViewMode;
use crate::types::Tui;
use crate::types::TuiKeymap;
use crate::types::TuiNotificationSettings;
use crate::types::TuiPetAnchor;
use pretty_assertions::assert_eq;
use std::collections::BTreeMap;
use std::collections::HashMap;

#[test]
fn config_toml_deserializes_model_availability_nux() {
    let toml = r#"
[tui.model_availability_nux]
"gpt-foo" = 2
"gpt-bar" = 4
"#;
    let cfg: ConfigToml =
        toml::from_str(toml).expect("TOML deserialization should succeed for TUI NUX");

    assert_eq!(
        cfg.tui
            .expect("tui config should deserialize")
            .model_availability_nux,
        ModelAvailabilityNuxConfig {
            shown_count: HashMap::from([("gpt-bar".to_string(), 4), ("gpt-foo".to_string(), 2)]),
        }
    );
}

#[test]
fn config_toml_deserializes_status_line_use_colors_disabled() {
    let toml = r#"
[tui]
status_line_use_colors = false
"#;
    let cfg: ConfigToml =
        toml::from_str(toml).expect("TOML deserialization should succeed for TUI config");

    assert!(
        !cfg.tui
            .expect("tui config should deserialize")
            .status_line_use_colors
    );
}

#[test]
fn config_toml_deserializes_terminal_resize_reflow_config() {
    let toml = r#"
[tui]
terminal_resize_reflow_max_rows = 9000
"#;
    let cfg: ConfigToml =
        toml::from_str(toml).expect("TOML deserialization should succeed for resize reflow config");

    assert_eq!(
        cfg.tui
            .expect("tui config should deserialize")
            .terminal_resize_reflow_max_rows,
        Some(9000)
    );
}

#[test]
fn test_tui_vim_mode_default_true() {
    let toml = r#"
        [tui]
        vim_mode_default = true
    "#;
    let parsed: ConfigToml = toml::from_str(toml).expect("deserialize vim_mode_default=true");
    assert!(
        parsed
            .tui
            .expect("config should include tui section")
            .vim_mode_default
    );
}

#[test]
fn tui_theme_deserializes_from_toml() {
    let cfg = r#"
[tui]
theme = "dracula"
"#;
    let parsed = toml::from_str::<ConfigToml>(cfg).expect("TOML deserialization should succeed");
    assert_eq!(
        parsed.tui.as_ref().and_then(|t| t.theme.as_deref()),
        Some("dracula"),
    );
}

#[test]
fn tui_session_picker_view_deserializes_from_toml() {
    let cfg = r#"
[tui]
session_picker_view = "dense"
"#;
    let parsed = toml::from_str::<ConfigToml>(cfg).expect("TOML deserialization should succeed");
    assert_eq!(
        parsed.tui.as_ref().and_then(|t| t.session_picker_view),
        Some(SessionPickerViewMode::Dense),
    );
}

#[test]
fn tui_resume_cwd_deserializes_from_toml() {
    let cfg = r#"
[tui]
resume_cwd = "current"
"#;
    let parsed = toml::from_str::<ConfigToml>(cfg).expect("TOML deserialization should succeed");
    assert_eq!(
        parsed.tui.as_ref().and_then(|t| t.resume_cwd),
        Some(ResumeCwdMode::Current),
    );
}

#[test]
fn tui_pet_deserializes_from_toml() {
    let cfg = r#"
[tui]
pet = "chefito"
"#;
    let parsed = toml::from_str::<ConfigToml>(cfg).expect("TOML deserialization should succeed");
    assert_eq!(
        parsed.tui.as_ref().and_then(|t| t.pet.as_deref()),
        Some("chefito"),
    );
}

#[test]
fn tui_pet_anchor_deserializes_from_toml() {
    let cfg = r#"
[tui]
pet_anchor = "screen-bottom"
"#;
    let parsed = toml::from_str::<ConfigToml>(cfg).expect("TOML deserialization should succeed");
    assert_eq!(
        parsed.tui.as_ref().map(|t| t.pet_anchor),
        Some(TuiPetAnchor::ScreenBottom),
    );
}

#[test]
fn tui_pet_anchor_rejects_unknown_value() {
    let cfg = r#"
[tui]
pet_anchor = "bottom"
"#;
    let err = toml::from_str::<ConfigToml>(cfg).expect_err("reject unknown pet anchor");
    let err = err.to_string();
    assert!(
        err.contains("unknown variant `bottom`")
            && err.contains("composer")
            && err.contains("screen-bottom"),
        "unexpected error: {err}"
    );
}

#[test]
fn tui_config_missing_notifications_field_defaults_to_enabled() {
    let cfg = r#"
[tui]
"#;

    let parsed =
        toml::from_str::<ConfigToml>(cfg).expect("TUI config without notifications should succeed");
    let tui = parsed.tui.expect("config should include tui section");

    assert_eq!(
        tui,
        Tui {
            default_hosts: Default::default(),
            default_cloud_environments: Default::default(),
            notification_settings: TuiNotificationSettings::default(),
            animations: true,
            screen_reader_detection_done: None,
            effects: Default::default(),
            rendering: Default::default(),
            show_tooltips: true,
            show_server_version_notice: true,
            auto_recap: true,
            disable_paste_burst: None,
            vim_mode_default: false,
            question_esc_back: true,
            raw_output_mode: false,
            fullscreen_transcript: true,
            collapse_turn_details: true,
            max_conversation_width: None,
            sidebar_width_percent: None,
            mouse_scroll_speed: None,
            copy_on_select: Default::default(),
            copy_on_select_clear_selection: false,
            right_click_paste: Default::default(),
            alternate_screen: AltScreenMode::Auto,
            status_line: None,
            status_line_provider: None,
            status_line_use_colors: true,
            terminal_title: None,
            theme: None,
            pet: None,
            pet_anchor: TuiPetAnchor::Composer,
            session_picker_view: None,
            agents_overview_grouping: Default::default(),
            resume_cwd: None,
            keymap: TuiKeymap::default(),
            quick_dials: BTreeMap::new(),
            model_availability_nux: ModelAvailabilityNuxConfig::default(),
            terminal_resize_reflow_max_rows: None,
        }
    );
}

fn notification_settings(toml: &str) -> TuiNotificationSettings {
    toml::from_str::<ConfigToml>(toml)
        .expect("valid config")
        .tui
        .expect("tui section")
        .notification_settings
}

#[test]
fn test_tui_notifications_true() {
    let settings = notification_settings("[tui]\nnotifications = true");
    assert_eq!(settings.notifications, Notifications::Enabled(true));
}

#[test]
fn test_tui_notifications_custom_array() {
    let settings = notification_settings("[tui]\nnotifications = ['foo']");
    assert_eq!(
        settings.notifications,
        Notifications::Custom(vec!["foo".to_string()])
    );
}

#[test]
fn test_tui_notification_method() {
    let settings = notification_settings("[tui]\nnotification_method = 'bel'");
    assert_eq!(settings.method, NotificationMethod::Bel);
}

#[test]
fn test_tui_notification_condition_defaults_to_unfocused() {
    let settings = notification_settings("[tui]");
    assert_eq!(settings.condition, NotificationCondition::Unfocused);
}

#[test]
fn test_tui_notification_condition_always() {
    let settings = notification_settings("[tui]\nnotification_condition = 'always'");
    assert_eq!(settings.condition, NotificationCondition::Always);
}

#[test]
fn test_tui_notification_condition_rejects_unknown_value() {
    let toml = "[tui]\nnotification_condition = 'background'";
    let err = toml::from_str::<ConfigToml>(toml).expect_err("reject unknown condition");
    let err = err.to_string();
    assert!(
        err.contains("unknown variant `background`")
            && err.contains("unfocused")
            && err.contains("always"),
        "unexpected error: {err}"
    );
}
