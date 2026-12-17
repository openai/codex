//! Options resolved once for a directly launched app server. Clients that
//! share a server configure these settings in its config file.

use crate::CliConfigOverrides;
use crate::OverrideUsage;
use std::io::Write;
use toml::Value;

#[derive(clap::Args, Debug, Default, PartialEq)]
pub struct ServerStartupOptions {
    /// Select a login method, subject to managed login restrictions.
    ///
    /// This server ignores saved credentials that use a different method.
    #[arg(long, value_name = "METHOD", value_parser = ["chatgpt", "api"])]
    forced_login_method: Option<String>,

    /// Directory for this server's SQLite logs.
    #[arg(long, value_name = "DIR", value_hint = clap::ValueHint::DirPath, value_parser = startup_path)]
    log_dir: Option<String>,
}

// Resolve once, before the server handles requests with different working directories.
fn startup_path(value: &str) -> Result<String, String> {
    // Let the config loader expand paths relative to the user's home.
    if std::path::Path::new(value).starts_with("~") {
        return Ok(value.to_string());
    }
    std::path::absolute(value)
        .map_err(|err| err.to_string())?
        .into_os_string()
        .into_string()
        .map_err(|_| "expected a UTF-8 path".to_string())
}

impl ServerStartupOptions {
    pub fn log_dir_requested(&self) -> bool {
        self.log_dir.is_some()
    }

    fn options(self) -> impl IntoIterator<Item = (&'static str, &'static str, Option<Value>)> {
        [
            (
                "log_dir",
                "--log-dir <DIR>",
                self.log_dir.map(Value::String),
            ),
            (
                "forced_login_method",
                "--forced-login-method <METHOD>",
                self.forced_login_method.map(Value::String),
            ),
        ]
    }

    /// Apply options after explicit config overrides and return migration messages
    /// for the server to log once its tracing subscriber is ready.
    pub fn apply(self, overrides: &mut CliConfigOverrides) -> Vec<String> {
        let mut warnings = Vec::new();
        for (key, flag, value) in self.options() {
            if overrides.raw_overrides.iter().any(|raw| {
                raw.split_once('=')
                    .is_some_and(|(name, _)| name.trim() == key)
            }) {
                warnings.push(format!("-c/--config for {key} is deprecated. Use {flag}."));
            }
            if let Some(value) = value {
                overrides.raw_overrides.push(format!("{key}={value}"));
            }
        }
        warnings
    }
}

impl OverrideUsage {
    /// Group explicit overrides being migrated into one client-local launch notice.
    pub fn tui_migration_hint(&self) -> Option<String> {
        let server_keys = ServerStartupOptions::default()
            .options()
            .into_iter()
            .map(|(key, _, _)| key);
        let keys = crate::ConversationFlag::KEYS
            .iter()
            .copied()
            .chain(server_keys)
            .filter(|key| self.contains(key))
            .collect::<Vec<_>>();
        if keys.is_empty() {
            return None;
        }
        let mut hint = format!("-c/--config is deprecated for {}.", keys.join(", "));
        if self.contains("model") {
            hint.push_str(" Use --model <MODEL> for new conversations.");
        }
        if keys != ["model"] {
            hint.push_str(" Save defaults in config.toml.");
        }
        if self.contains("log_dir") {
            hint.push_str(" Use an absolute path for log_dir. Relative paths start in the folder containing config.toml.");
        }
        Some(hint)
    }

    pub fn warn_about_server_options(&self) {
        for (key, _, _) in ServerStartupOptions::default().options() {
            if self.contains(key) {
                let path_hint = if key == "log_dir" {
                    " Use an absolute path to keep the same location. Relative paths resolve from the directory containing config.toml."
                } else {
                    ""
                };
                let _ = writeln!(
                    std::io::stderr(),
                    "Warning: -c/--config for {key} is deprecated. Set {key} in config.toml.{path_hint}"
                );
            }
        }
    }
}
