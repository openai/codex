//! Client-owned preferences and persistence paths, independent of active server settings.
//!
//! Startup and reloads read preferences from the client configuration layers.
//! Server thread responses must never refresh these values; live preference changes belong here.
//! Audio preferences exclude project layers so thread cwd cannot route local capture.
//! Effective animations also respect the TUI host's launch-time accessibility preference.
//! The selected transcript ownership and alternate-screen restrictions survive local reloads.

use crate::legacy_core::config::Config;
use crate::legacy_core::config::ConfigTomlLoadResult;
use crate::legacy_core::config::TerminalResizeReflowConfig;
use crate::legacy_core::config::TerminalResizeReflowMaxRows;
use crate::transcript_mode::TranscriptMode;
use codex_config::ConfigLayerStack;
use codex_config::types::CopyOnSelect;
use codex_config::types::History;
use codex_config::types::Notice;
use codex_config::types::Tui;
use codex_features::Feature;
use codex_utils_absolute_path::AbsolutePathBuf;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct LocalSettings {
    pub(crate) prefer_search_mcp: bool,
    pub(crate) audio: Result<codex_config::config_toml::RealtimeAudioToml, String>,
    pub(crate) tui: Tui,
    pub(crate) transcript_mode: TranscriptMode,
    pub(crate) history: History,
    pub(crate) log_dir: Option<AbsolutePathBuf>,
    pub(crate) notices: Notice,
    pub(crate) custom_notification_filters: bool,
    pub(crate) codex_home: AbsolutePathBuf,
    respect_system_proxy: bool,
    system_proxy_fallback: bool,
    psp: bool,
    pub(crate) check_for_update_on_startup: bool,
    pub(crate) user_config_path: AbsolutePathBuf,
}

// Only read the flags used by this client. Administrator pins override user choices.
pub(crate) fn client_features(bootstrap: &ConfigTomlLoadResult) -> impl Fn(Feature) -> bool + '_ {
    let layers = &bootstrap.config_layer_stack;
    let configured = bootstrap
        .config_toml
        .features
        .as_ref()
        .map(codex_features::FeaturesToml::entries)
        .unwrap_or_default();
    let required = layers.requirements().feature_requirements.as_ref();
    move |feature| {
        layers.feature_policy().allows(feature)
            && required
                .and_then(|pin| pin.value.entries.get(feature.key()))
                .or_else(|| configured.get(feature.key()))
                .copied()
                .unwrap_or_else(|| feature.default_enabled())
    }
}

impl LocalSettings {
    pub(crate) fn http_client_factory(
        &self,
        policy: &codex_http_client::NetworkPolicy,
    ) -> codex_http_client::HttpClientFactory {
        use codex_http_client::OutboundProxyPolicy;
        let proxy = if self.respect_system_proxy {
            OutboundProxyPolicy::RespectSystemProxy
        } else {
            OutboundProxyPolicy::ReqwestDefault
        };
        let mut http =
            codex_http_client::HttpClientFactory::new(proxy).with_network_policy(policy.clone());
        if !self.respect_system_proxy && self.system_proxy_fallback {
            http = http.with_system_proxy_fallback();
        }
        if self.psp {
            http = http.with_chatgpt_cookies([http::HeaderValue::from_static("oai-chat-psp=true")]);
        }
        http
    }

    pub(crate) fn conversation_width(&self, available_width: u16) -> u16 {
        self.tui
            .max_conversation_width
            .map_or(available_width, |max_width| available_width.min(max_width))
    }

    pub(crate) fn log_root(&self) -> std::path::PathBuf {
        self.log_dir.as_ref().map_or_else(
            || self.codex_home.join("log").to_path_buf(),
            AbsolutePathBuf::to_path_buf,
        )
    }

    pub(crate) fn workspace_enabled(&self, config: &Config) -> bool {
        self.transcript_mode.is_owned()
            && config
                .features
                .enabled(codex_features::Feature::TuiWorkspace)
    }

    /// Read client preferences without resolving model providers or execution permissions.
    pub(crate) fn from_bootstrap(
        bootstrap: &ConfigTomlLoadResult,
        codex_home: AbsolutePathBuf,
        system_motion: crate::motion::MotionMode,
    ) -> Result<Self, toml::de::Error> {
        let config = &bootstrap.config_toml;
        let layers = &bootstrap.config_layer_stack;
        let mut tui = match &config.tui {
            Some(tui) => tui.clone(),
            None => toml::Value::Table(Default::default()).try_into()?,
        };
        tui.disable_paste_burst = Some(
            tui.disable_paste_burst
                .or(config.disable_paste_burst)
                .unwrap_or(false),
        );
        tui.session_picker_view = Some(tui.session_picker_view.unwrap_or_default());
        tui.screen_reader_detection_done = None;
        let enabled = client_features(bootstrap);
        let mut settings = Self {
            respect_system_proxy: enabled(Feature::RespectSystemProxy),
            system_proxy_fallback: enabled(Feature::SystemProxyFallback),
            psp: enabled(Feature::Psp),
            prefer_search_mcp: enabled(Feature::PreferSearchMcp),
            audio: Ok(Default::default()),
            transcript_mode: TranscriptMode::resolve(
                tui.fullscreen_transcript,
                tui.alternate_screen != codex_config::types::AltScreenMode::Never,
            ),
            tui,
            history: config.history.clone().unwrap_or_default(),
            log_dir: bootstrap
                .config_layer_stack
                .requirements()
                .log_dir
                .as_ref()
                .map(|required| required.value.clone())
                .or_else(|| config.log_dir.clone()),
            notices: config.notice.clone().unwrap_or_default(),
            custom_notification_filters: custom_notification_filters(layers),
            check_for_update_on_startup: layers
                .requirements()
                .check_for_update_on_startup
                .as_ref()
                .map(|required| required.value)
                .or(config.check_for_update_on_startup)
                .unwrap_or(true),
            user_config_path: layers
                .get_user_config_file()
                .cloned()
                .unwrap_or_else(|| codex_home.join("config.toml")),
            codex_home,
        };
        settings.apply_host_preferences(
            layers,
            system_motion,
            crate::screen_reader::animation_default(),
        );
        Ok(settings)
    }

    /// Build client preferences from configuration layers already in memory.
    pub(crate) fn from_layers(
        codex_home: &AbsolutePathBuf,
        layers: &ConfigLayerStack,
    ) -> std::io::Result<Self> {
        let bootstrap = ConfigTomlLoadResult {
            config_toml: crate::legacy_core::config::deserialize_config_toml_with_base(
                layers.effective_config(),
                codex_home.as_path(),
            )?,
            config_layer_stack: layers.clone(),
        };
        Self::from_bootstrap(&bootstrap, codex_home.clone(), crate::system_motion::mode())
            .map_err(std::io::Error::other)
    }

    fn apply_host_preferences(
        &mut self,
        layers: &ConfigLayerStack,
        system_motion: crate::motion::MotionMode,
        screen_reader_default: crate::motion::MotionMode,
    ) {
        self.tui.default_hosts = layers
            .effective_user_config()
            .and_then(|config| {
                config
                    .get("tui")
                    .and_then(|tui| tui.get("default_hosts"))
                    .and_then(|value| value.clone().try_into().ok())
            })
            .unwrap_or_default();
        self.tui.default_cloud_environments = layers
            .effective_user_config()
            .and_then(|config| {
                config
                    .get("tui")
                    .and_then(|tui| tui.get("default_cloud_environments"))
                    .and_then(|value| value.clone().try_into().ok())
            })
            .unwrap_or_default();
        if screen_reader_default == crate::motion::MotionMode::Reduced {
            // Consult the current layers so preferences edited after startup still win.
            self.tui.animations &= layers
                .effective_config()
                .get("tui")
                .and_then(|tui| tui.get("animations"))
                .is_some();
        }
        self.tui.animations &= system_motion == crate::motion::MotionMode::Animated;
        self.audio = host_settings(layers, "audio")
            .try_into()
            .map_err(|error: toml::de::Error| format!("Invalid machine audio settings: {error}"));
    }
}

fn host_settings(layers: &ConfigLayerStack, key: &str) -> toml::Value {
    let mut settings = toml::Value::Table(Default::default());
    for layer in layers.layers_low_to_high() {
        if !matches!(layer.name, codex_config::ConfigLayerSource::Project { .. })
            && let Some(value) = layer.config.get(key)
        {
            codex_config::merge_toml_values(&mut settings, value);
        }
    }
    settings
}

/// TUI consent lasts for the process. A repository cannot opt the user in or out.
pub(crate) fn launch_analytics_enabled(layers: &ConfigLayerStack) -> std::io::Result<Option<bool>> {
    let settings: codex_config::types::AnalyticsConfigToml = host_settings(layers, "analytics")
        .try_into()
        .map_err(std::io::Error::other)?;
    Ok(settings.enabled)
}

fn custom_notification_filters(layers: &ConfigLayerStack) -> bool {
    layers.effective_user_config().is_some_and(|config| {
        config
            .get("tui")
            .and_then(|tui| tui.get("notifications"))
            .is_some_and(toml::Value::is_array)
    })
}

impl LocalSettings {
    /// Adopt the screen selected before first paint, including command-line restrictions.
    pub(crate) fn for_tui(mut self, tui: &crate::tui::Tui) -> Self {
        self.transcript_mode = tui.transcript_mode();
        if !tui.is_alt_screen_enabled() {
            self.tui.alternate_screen = codex_config::types::AltScreenMode::Never;
        } else if self.tui.alternate_screen == codex_config::types::AltScreenMode::Never {
            self.tui.alternate_screen = codex_config::types::AltScreenMode::Auto;
        }
        self
    }

    /// Refresh editable preferences without changing this launch's terminal ownership.
    pub(crate) fn reloaded(&self, layers: &ConfigLayerStack) -> std::io::Result<Self> {
        Ok(self.preserve_live_settings(Self::from_layers(&self.codex_home, layers)?))
    }

    pub(crate) fn preserve_live_settings(&self, mut settings: Self) -> Self {
        settings.transcript_mode = self.transcript_mode;
        settings.tui.alternate_screen = self.tui.alternate_screen;
        // Generic reloads do not update these values in the live UI. The config panel updates
        // both copies when the user changes one.
        settings.tui.animations = self.tui.animations;
        settings.tui.auto_recap = self.tui.auto_recap;
        settings.tui.effects.starfield = self.tui.effects.starfield;
        settings.tui.disable_paste_burst = self.tui.disable_paste_burst;
        settings.tui.show_tooltips = self.tui.show_tooltips;
        settings
    }

    /// Copy on release unless the default copy shortcut reaches the application.
    pub(crate) fn copy_on_select(&self) -> bool {
        self.copy_on_select_with(crate::terminal_capabilities::forwards_copy_shortcut())
    }

    fn copy_on_select_with(&self, forwards_copy_shortcut: bool) -> bool {
        match self.tui.copy_on_select {
            CopyOnSelect::Always => true,
            CopyOnSelect::Never => false,
            CopyOnSelect::Auto => !forwards_copy_shortcut,
        }
    }

    pub(crate) fn terminal_resize_reflow(&self) -> TerminalResizeReflowConfig {
        TerminalResizeReflowConfig {
            max_rows: match self.tui.terminal_resize_reflow_max_rows {
                None => TerminalResizeReflowMaxRows::Auto,
                Some(0) => TerminalResizeReflowMaxRows::Disabled,
                Some(rows) => TerminalResizeReflowMaxRows::Limit(rows),
            },
        }
    }
}

#[cfg(test)]
#[path = "local_settings_tests.rs"]
mod tests;
