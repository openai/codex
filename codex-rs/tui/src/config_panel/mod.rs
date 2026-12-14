//! Catalog of TUI configuration editors and directly editable preferences shown by `/config`.
//!
//! This module defines the stable grouping, copy, search terms, and displayed values. Rendering
//! and interaction live in later modules so they can consume one ordered catalog.

mod input;
mod render;
mod toggle;
pub(crate) use render::EFFECTS_VIEW_ID;
pub(crate) use render::copy_on_select;
pub(crate) use render::effects;
pub(crate) use render::effects_with_toggle_states;
pub(crate) use render::mouse_scroll_speed;
pub(crate) use render::notification_condition;
pub(crate) use render::reasoning_summary;
pub(crate) use render::resume_directory;
pub(crate) use render::right_click_paste;
pub(crate) use render::session_picker_layout;
pub(crate) use toggle::ConfigPreference;
pub(crate) use toggle::ConfigToggle;

#[cfg(test)]
#[path = "config_panel_tests.rs"]
mod tests;

use crate::app_event_sender::AppEventSender;
use crate::bottom_pane::ListSelectionView;
use crate::key_hint::KeyBinding;
use crate::keymap::ListKeymap;
use codex_config::types::CopyOnSelect;
use codex_config::types::NotificationCondition;
use codex_config::types::Notifications;
use codex_config::types::RightClickPaste;
use codex_config::types::Tui;
use codex_protocol::config_types::ReasoningSummary;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Instant;

const RIGHT_CLICK_PASTE_DESCRIPTION: &str = "Paste when nothing is selected, with Auto following platform defaults and On also enabling macOS";

pub(crate) struct ConfigPanelUpdate {
    pub(crate) tui: Tui,
    pub(crate) keymap: ListKeymap,
    pub(crate) status: ConfigPanelStatus,
    pub(crate) notice: Option<String>,
}

#[derive(Default)]
struct PickerState {
    tab: Option<String>,
    selected: Option<usize>,
    query: Option<String>,
    notice: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConfigEditor {
    Theme,
    Effects,
    StatusLine,
    TerminalTitle,
    Keyboard,
    ModelProviders,
    ReasoningSummary,
    MouseScrollSpeed,
    SessionPickerLayout,
    ResumeDirectory,
    CopyOnSelect,
    RightClickPaste,
    NotificationCondition,
}

#[derive(Clone, Copy)]
pub(crate) enum ResumeCurrentAvailability {
    Available,
    RequiresCwdOverride,
}

fn reasoning_summary_label(summary: Option<ReasoningSummary>) -> &'static str {
    match summary {
        None => "Auto (default)",
        Some(ReasoningSummary::Auto) => "Auto",
        Some(ReasoningSummary::Concise) => "Concise",
        Some(ReasoningSummary::Detailed) => "Detailed",
        Some(ReasoningSummary::None) => "None",
    }
}

/// Effective state the panel cannot derive from the `Tui` preferences alone.
#[derive(Clone, Copy)]
pub(crate) struct ConfigPanelStatus {
    pub(crate) transcript_mode: crate::transcript_mode::TranscriptMode,
    pub(crate) workspace_enabled: bool,
    pub(crate) copy_on_select: bool,
    pub(crate) right_click_paste: Result<bool, &'static str>,
    pub(crate) custom_notification_filters: bool,
    pub(crate) reasoning_summary: Result<Option<ReasoningSummary>, &'static str>,
}

/// State shared by the panel that queued an editor and the event that will open it.
#[derive(Clone, Debug)]
pub(crate) struct ConfigEditorHandoff {
    pub(crate) editor: ConfigEditor,
    pub(crate) activation_key: KeyBinding,
    activation: Arc<Mutex<ConfigEditorActivation>>,
}

#[derive(Debug)]
struct ConfigEditorActivation {
    active: bool,
    last_seen_at: Instant,
}

impl ConfigEditorHandoff {
    pub(crate) fn new(editor: ConfigEditor, activation_key: KeyBinding) -> Self {
        Self {
            editor,
            activation_key,
            activation: Arc::new(Mutex::new(ConfigEditorActivation {
                active: true,
                last_seen_at: Instant::now(),
            })),
        }
    }

    pub(crate) fn mark_activation_seen(&self) {
        self.mark_activation_seen_at(Instant::now());
    }

    fn mark_activation_seen_at(&self, seen_at: Instant) {
        let mut activation = self
            .activation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if activation.active {
            activation.last_seen_at = activation.last_seen_at.max(seen_at);
        }
    }

    pub(crate) fn mark_activation_inactive(&self) {
        self.activation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active = false;
    }

    pub(crate) fn active_at(&self) -> Option<Instant> {
        let activation = self
            .activation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        activation.active.then_some(activation.last_seen_at)
    }
}

impl ConfigEditor {
    fn value(self, tui: &Tui, status: ConfigPanelStatus) -> ConfigSettingValue {
        let label = match self {
            Self::ModelProviders => "Choose".to_string(),
            Self::ReasoningSummary => match status.reasoning_summary {
                Ok(summary) => reasoning_summary_label(summary).into(),
                Err(reason) => return ConfigSettingValue::Unavailable { reason },
            },
            Self::Theme => tui.theme.clone().unwrap_or_else(|| "Automatic".to_string()),
            Self::MouseScrollSpeed => format!("{}×", tui.mouse_scroll_speed.unwrap_or(1.0)),
            Self::SessionPickerLayout => match tui.session_picker_view.unwrap_or_default() {
                codex_config::types::SessionPickerViewMode::Comfortable => "Comfortable",
                codex_config::types::SessionPickerViewMode::Dense => "Dense",
            }
            .to_string(),
            Self::ResumeDirectory => match tui.resume_cwd {
                None => "Ask",
                Some(codex_config::types::ResumeCwdMode::Current) => "Current directory",
                Some(codex_config::types::ResumeCwdMode::Session) => "Session directory",
            }
            .to_string(),
            Self::CopyOnSelect => match tui.copy_on_select {
                CopyOnSelect::Auto => format!(
                    "Auto · {}",
                    if status.copy_on_select { "On" } else { "Off" }
                ),
                CopyOnSelect::Always => "On".to_string(),
                CopyOnSelect::Never => "Off".to_string(),
            },
            Self::RightClickPaste => {
                let preference = match tui.right_click_paste {
                    RightClickPaste::Auto => "Auto",
                    RightClickPaste::On => "On",
                    RightClickPaste::Off => "Off",
                };
                match status.right_click_paste {
                    Ok(enabled) if tui.right_click_paste == RightClickPaste::Auto => {
                        format!("Auto · {}", if enabled { "On" } else { "Off" })
                    }
                    Ok(_) => preference.to_string(),
                    Err(_) => format!("{preference} · Unavailable"),
                }
            }
            Self::NotificationCondition => match tui.notification_settings.condition {
                NotificationCondition::Unfocused => "Unfocused",
                NotificationCondition::Always => "Always",
            }
            .to_string(),
            Self::Effects | Self::StatusLine | Self::TerminalTitle | Self::Keyboard => {
                "Configure".to_string()
            }
        };
        ConfigSettingValue::Editor {
            label,
            editor: self,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConfigSection {
    Appearance,
    Notifications,
    Input,
    Sessions,
    TextSelection,
}

impl ConfigSection {
    const ALL: [Self; 5] = [
        Self::Appearance,
        Self::Notifications,
        Self::Input,
        Self::Sessions,
        Self::TextSelection,
    ];

    fn title(self) -> &'static str {
        match self {
            Self::Appearance => "Appearance",
            Self::Notifications => "Notifications",
            Self::Input => "Input",
            Self::Sessions => "Sessions",
            Self::TextSelection => "Text selection",
        }
    }
}

struct ConfigSetting {
    section: ConfigSection,
    label: &'static str,
    description: &'static str,
    keywords: &'static str,
    value: ConfigSettingValue,
}

enum ConfigSettingValue {
    Toggle {
        setting: ConfigToggle,
        enabled: bool,
    },
    Editor {
        label: String,
        editor: ConfigEditor,
    },
    DependentToggle {
        setting: ConfigToggle,
        enabled: bool,
        dependency_met: bool,
        unavailable_reason: &'static str,
    },
    NotificationTest,
    Unavailable {
        reason: &'static str,
    },
}

impl ConfigSettingValue {
    fn label(&self) -> String {
        match self {
            Self::Toggle { enabled, .. }
            | Self::DependentToggle {
                enabled,
                dependency_met: true,
                ..
            } => if *enabled { "[x] On" } else { "[ ] Off" }.to_string(),
            Self::Editor { label, .. } => format!("{label} ›"),
            Self::NotificationTest => "Send in 5s".to_string(),
            Self::DependentToggle {
                dependency_met: false,
                ..
            }
            | Self::Unavailable { .. } => "Unavailable".to_string(),
        }
    }
}

fn settings(tui: &Tui, status: ConfigPanelStatus) -> Vec<ConfigSetting> {
    let notifications_enabled = !matches!(
        tui.notification_settings.notifications,
        Notifications::Enabled(false)
    );
    let mut settings = vec![
        ConfigSetting {
            section: ConfigSection::Appearance,
            label: "Theme",
            description: "Choose a syntax color palette with a live preview",
            keywords: "colors dark light palette",
            value: ConfigEditor::Theme.value(tui, status),
        },
        ConfigSetting {
            section: ConfigSection::Appearance,
            label: "Effects",
            description: "Configure animations and composer effects",
            keywords: "animations motion accessibility spinner starfield stars composer stars",
            value: ConfigEditor::Effects.value(tui, status),
        },
        ConfigSetting {
            section: ConfigSection::Appearance,
            label: "Tips",
            description: "Show helpful shortcuts and suggestions",
            keywords: "welcome hints tooltips",
            value: ConfigSettingValue::Toggle {
                setting: ConfigToggle::Tips,
                enabled: ConfigToggle::Tips.enabled(tui),
            },
        },
        ConfigSetting {
            section: ConfigSection::Appearance,
            label: "Status line colors",
            description: "Use theme colors for the model, branch, and other status line details",
            keywords: "statusline footer colour",
            value: ConfigSettingValue::Toggle {
                setting: ConfigToggle::StatusLineColors,
                enabled: ConfigToggle::StatusLineColors.enabled(tui),
            },
        },
        ConfigSetting {
            section: ConfigSection::Appearance,
            label: "Status line display",
            description: "Choose and reorder the information below the composer",
            keywords: "statusline footer model branch context",
            value: ConfigEditor::StatusLine.value(tui, status),
        },
        ConfigSetting {
            section: ConfigSection::Appearance,
            label: "Terminal title display",
            description: "Choose and reorder the information in your terminal tab or window title",
            keywords: "title tab window name",
            value: ConfigEditor::TerminalTitle.value(tui, status),
        },
        ConfigSetting {
            section: ConfigSection::Notifications,
            label: "Notifications",
            description: "Let your terminal notify you when a turn finishes or approval is needed",
            keywords: "alerts bell completion approval",
            value: if status.custom_notification_filters {
                ConfigSettingValue::Unavailable {
                    reason: "Event-specific notifications are configured in config.toml",
                }
            } else {
                ConfigSettingValue::Toggle {
                    setting: ConfigToggle::Notifications,
                    enabled: notifications_enabled,
                }
            },
        },
        ConfigSetting {
            section: ConfigSection::Notifications,
            label: "Notify when",
            description: "Notify only while you are away or while this terminal is focused too",
            keywords: "focus alerts background always unfocused",
            value: if notifications_enabled {
                ConfigEditor::NotificationCondition.value(tui, status)
            } else {
                ConfigSettingValue::Unavailable {
                    reason: "Turn on notifications to choose when they appear",
                }
            },
        },
        ConfigSetting {
            section: ConfigSection::Notifications,
            label: "Test notification",
            description: "Send in 5 seconds so you can switch apps before the notification appears",
            keywords: "alerts bell sound test",
            value: ConfigSettingValue::NotificationTest,
        },
        ConfigSetting {
            section: ConfigSection::Input,
            label: "Keyboard shortcuts",
            description: "Browse actions and remap their keys",
            keywords: "keymap bindings hotkeys",
            value: ConfigEditor::Keyboard.value(tui, status),
        },
        ConfigSetting {
            section: ConfigSection::Input,
            label: "Start in Vim mode",
            description: "Start new composers in Vim mode and use /vim for the current composer",
            keywords: "editor modal normal",
            value: ConfigSettingValue::Toggle {
                setting: ConfigToggle::StartInVimMode,
                enabled: ConfigToggle::StartInVimMode.enabled(tui),
            },
        },
        ConfigSetting {
            section: ConfigSection::Input,
            label: "Paste detection",
            description: "Recognize pasted-text bursts and keep multiline input together",
            keywords: "burst clipboard multiline",
            value: ConfigSettingValue::Toggle {
                setting: ConfigToggle::PasteDetection,
                enabled: ConfigToggle::PasteDetection.enabled(tui),
            },
        },
        ConfigSetting {
            section: ConfigSection::Input,
            label: "Mouse scroll speed",
            description: "Adjust how far the fullscreen transcript scrolls with the mouse wheel",
            keywords: "wheel scrolling speed multiplier trackpad",
            value: ConfigEditor::MouseScrollSpeed.value(tui, status),
        },
        ConfigSetting {
            section: ConfigSection::Sessions,
            label: "Automatic recaps",
            description: "Prepare recaps while the terminal is unfocused",
            keywords: "summary background",
            value: ConfigSettingValue::Toggle {
                setting: ConfigToggle::AutomaticRecaps,
                enabled: ConfigToggle::AutomaticRecaps.enabled(tui),
            },
        },
        ConfigSetting {
            section: ConfigSection::Sessions,
            label: "Session picker layout",
            description: "Choose tighter rows or a roomier list when resuming and forking conversations",
            keywords: "dense comfortable spacing resume fork",
            value: ConfigEditor::SessionPickerLayout.value(tui, status),
        },
        ConfigSetting {
            section: ConfigSection::Sessions,
            label: "Resume directory",
            description: "Choose which working directory to use when the current directory and saved session differ",
            keywords: "cwd folder path fork ask",
            value: ConfigEditor::ResumeDirectory.value(tui, status),
        },
        ConfigSetting {
            section: ConfigSection::Sessions,
            label: "Model providers",
            description: "Choose the default provider for new chats on the connected server",
            keywords: "provider gateway endpoint model default",
            value: ConfigEditor::ModelProviders.value(tui, status),
        },
        ConfigSetting {
            section: ConfigSection::Sessions,
            label: "Reasoning summary",
            description: "Choose the reasoning summary style for new chats on the connected server",
            keywords: "model thinking concise detailed none auto",
            value: ConfigEditor::ReasoningSummary.value(tui, status),
        },
        ConfigSetting {
            section: ConfigSection::TextSelection,
            label: "Copy on select",
            description: "Copy transcript, footer, and composer selections on release; Auto follows terminal defaults",
            keywords: "clipboard mouse selection automatic drag",
            value: ConfigEditor::CopyOnSelect.value(tui, status),
        },
        ConfigSetting {
            section: ConfigSection::TextSelection,
            label: "Deselect after copy",
            description: "Remove read-only transcript and footer highlights after automatic copy succeeds",
            keywords: "clipboard deselect clear highlight automatic mouse selection",
            value: ConfigSettingValue::DependentToggle {
                setting: ConfigToggle::CopyOnSelectClearSelection,
                enabled: ConfigToggle::CopyOnSelectClearSelection.enabled(tui),
                dependency_met: status.copy_on_select,
                unavailable_reason: "Turn on Copy on select to deselect after copying",
            },
        },
        ConfigSetting {
            section: ConfigSection::TextSelection,
            label: "Right-click paste",
            description: status
                .right_click_paste
                .err()
                .unwrap_or(RIGHT_CLICK_PASTE_DESCRIPTION),
            keywords: "clipboard mouse paste automatic",
            value: ConfigEditor::RightClickPaste.value(tui, status),
        },
    ];
    if status.transcript_mode.is_owned() {
        settings.push(ConfigSetting {
            section: ConfigSection::Sessions,
            label: "Collapse turn details",
            description: "Summarize tool calls in the conversation",
            keywords: "collapse_turn_details fullscreen transcript expand history",
            value: ConfigSettingValue::Toggle {
                setting: ConfigToggle::CollapseTurnDetails,
                enabled: ConfigToggle::CollapseTurnDetails.enabled(tui),
            },
        });
    }
    if status.workspace_enabled {
        settings.push(ConfigSetting {
            section: ConfigSection::Sessions,
            label: "Auto-close Command Center",
            description: "Close the sidebar after you switch chats in /agents",
            keywords: "close_command_center_on_chat_switch agents sidebar auto close task",
            value: ConfigSettingValue::Toggle {
                setting: ConfigToggle::AutoCloseCommandCenter,
                enabled: ConfigToggle::AutoCloseCommandCenter.enabled(tui),
            },
        });
    }
    settings
}

pub(crate) struct ConfigPanel {
    settings: Vec<ConfigSetting>,
    picker: ListSelectionView,
    saving: bool,
    editor_opening: Option<ConfigEditorHandoff>,
    app_event_tx: AppEventSender,
}

impl ConfigPanel {
    pub(crate) fn new(
        tui: &Tui,
        app_event_tx: AppEventSender,
        keymap: ListKeymap,
        status: ConfigPanelStatus,
    ) -> Self {
        let settings = settings(tui, status);
        let picker = render::picker(
            &settings,
            app_event_tx.clone(),
            keymap,
            PickerState::default(),
        );
        Self {
            settings,
            picker,
            saving: false,
            editor_opening: None,
            app_event_tx,
        }
    }
}
