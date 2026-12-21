//! Options resolved once for a directly launched app server. Clients that
//! share a server configure these settings in its config file.

use crate::CliConfigOverrides;
use crate::OverrideUsage;
use std::io::Write;
use toml::Value;

#[derive(clap::Args, Debug, Default, PartialEq)]
pub struct ServerStartupOptions {
    /// Select where this server stores primary Codex account credentials.
    ///
    /// Managed storage requirements take precedence, including for ephemeral storage.
    /// In local development builds, auto uses file storage.
    #[arg(long, value_name = "STORE", value_parser = credential_stores())]
    auth_credentials_store: Option<String>,

    /// Select a built-in or locally configured model provider at server startup.
    ///
    /// A provider required by managed policy takes precedence.
    #[arg(long, value_name = "ID", value_parser = clap::builder::NonEmptyStringValueParser::new())]
    model_provider: Option<String>,

    /// Load the model catalog from a JSON file.
    ///
    /// Relative paths resolve from the server's launch directory.
    /// Keep the file available while the server is running.
    #[arg(long, value_name = "PATH", value_hint = clap::ValueHint::FilePath, value_parser = startup_path)]
    model_catalog_file: Option<String>,

    /// Select a login method, subject to managed login restrictions.
    ///
    /// This server ignores saved credentials that use a different method.
    #[arg(long, value_name = "METHOD", value_parser = ["chatgpt", "api"])]
    forced_login_method: Option<String>,

    /// Directory for this server's SQLite logs.
    #[arg(long, value_name = "DIR", value_hint = clap::ValueHint::DirPath, value_parser = startup_path)]
    log_dir: Option<String>,
}

fn is_local_dev_build() -> bool {
    env!("CARGO_PKG_VERSION") == "0.0.0"
}

// Core redirects keyring storage to a file in development builds. Only offer
// an explicit keyring selection when the server can honor it.
fn credential_stores() -> clap::builder::PossibleValuesParser {
    if is_local_dev_build() {
        clap::builder::PossibleValuesParser::new(["file", "auto", "ephemeral"])
    } else {
        clap::builder::PossibleValuesParser::new(["file", "keyring", "auto", "ephemeral"])
    }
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
            (
                "model_catalog_json",
                "--model-catalog-file <PATH> to select a catalog from the launch directory. \
                 For a trusted project's threads, set model_catalog_json in its .codex/config.toml \
                 instead (paths are relative to .codex). By default, model/list uses the launch catalog",
                self.model_catalog_file.map(Value::String),
            ),
            (
                "model_provider",
                "--model-provider <ID>",
                self.model_provider.map(Value::String),
            ),
            (
                "cli_auth_credentials_store",
                if is_local_dev_build() {
                    "--auth-credentials-store <STORE>. In this development build, \
                     --auth-credentials-store file preserves the file fallback for keyring"
                } else {
                    "--auth-credentials-store <STORE>"
                },
                self.auth_credentials_store.map(Value::String),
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

const PATH_KEYS: [&str; 2] = ["log_dir", "model_catalog_json"];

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
        let paths = PATH_KEYS
            .into_iter()
            .filter(|key| self.contains(key))
            .collect::<Vec<_>>()
            .join(" and ");
        if !paths.is_empty() {
            hint.push_str(&format!(
                " Use an absolute path for {paths}. Relative paths start in the folder containing config.toml."
            ));
        }
        Some(hint)
    }

    pub fn warn_about_server_options(&self) {
        for (key, _, _) in ServerStartupOptions::default().options() {
            if self.contains(key) {
                let path_hint = if PATH_KEYS.contains(&key) {
                    " Use an absolute path to keep the same location. Relative paths resolve from the directory containing config.toml."
                } else {
                    ""
                };
                let config_hint = if key == "model_catalog_json" {
                    "config.toml. A trusted project's catalog takes precedence over --profile NAME. \
                     To override that catalog, keep using -c for now."
                } else {
                    "config.toml on the client or server that uses it. Restart a shared server \
                     after changing its startup settings. For a separate local launch, use a \
                     named profile (--profile NAME)."
                };
                let _ = writeln!(
                    std::io::stderr(),
                    "Warning: -c/--config for {key} is deprecated. Set {key} in {config_hint}{path_hint}"
                );
            }
        }
    }
}
