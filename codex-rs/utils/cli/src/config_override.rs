//! Support for `-c key=value` overrides shared across Codex CLI tools.
//!
//! This module provides a [`CliConfigOverrides`] struct that can be embedded
//! into a `clap`-derived CLI struct using `#[clap(flatten)]`. Each occurrence
//! of `-c key=value` (or `--config key=value`) will be collected as a raw
//! string. Helper methods are provided to convert the raw strings into
//! key/value pairs as well as to apply them onto a mutable
//! `serde_json::Value` representing the configuration tree.

use clap::ArgAction;
use clap::Parser;
use serde::de::Error as SerdeError;
use std::collections::BTreeSet;
use toml::Value;

/// CLI option that captures arbitrary configuration overrides specified as
/// `-c key=value`. It intentionally keeps both halves **unparsed** so that the
/// calling code can decide how to interpret the right-hand side.
#[derive(Parser, Debug, Default, Clone)]
pub struct CliConfigOverrides {
    /// Deprecated. Override a legacy configuration key.
    ///
    /// Prefer a dedicated flag or set the key in `config.toml`.
    /// Use dotted paths for nested keys. Values are parsed as TOML
    /// or, if parsing fails, as literal strings.
    #[arg(
        short = 'c',
        long = "config",
        value_name = "key=value",
        action = ArgAction::Append,
        global = true,
    )]
    pub raw_overrides: Vec<String>,
}

impl CliConfigOverrides {
    /// Validate explicit `-c` arguments before dedicated flags are expanded.
    /// Returned names come from the frozen vocabulary, never from user data.
    pub fn legacy_keys(&self) -> Result<BTreeSet<String>, String> {
        let mut keys = BTreeSet::new();
        // Leave syntax errors to each command's usual channel, including startup JSON.
        for entry in self.entries(/*validating*/ true) {
            let (path, value) = entry?;
            let mut field = String::new();
            for segment in path.split('.') {
                field = legacy_field(&field, segment)?;
            }
            collect_legacy_keys(&field, &value, &mut keys)?;
        }
        Ok(keys)
    }

    /// Prepend root-level config flags so they have lower precedence than
    /// command-specific flags parsed after a subcommand.
    pub fn prepend_root_overrides(&mut self, root_overrides: Self) {
        self.raw_overrides
            .splice(0..0, root_overrides.raw_overrides);
    }

    /// Parse CLI overrides into ordered paths and TOML values.
    pub fn parse_overrides(&self) -> Result<Vec<(String, Value)>, String> {
        self.entries(/*validating*/ false).collect()
    }

    fn entries(&self, validating: bool) -> impl Iterator<Item = Result<(String, Value), String>> {
        self.raw_overrides
            .iter()
            .filter(move |s| {
                !validating
                    || s.split_once('=')
                        .is_some_and(|(key, _)| !key.trim().is_empty())
            })
            .map(move |s| {
                // Only split on the *first* '=' so values are free to contain
                // the character.
                let mut parts = s.splitn(2, '=');
                let key = match parts.next() {
                    Some(k) => k.trim(),
                    None => return Err("Override missing key".to_string()),
                };
                let value_str = parts
                    .next()
                    .ok_or_else(|| format!("Invalid override (missing '='): {s}"))?
                    .trim();

                if key.is_empty() {
                    return Err(format!("Empty key in override: {s}"));
                }

                // Attempt to parse as TOML. If that fails, treat it as a raw
                // string. This allows convenient usage such as
                // `-c model=o3` without the quotes.
                let mut value: Value = match parse_toml_value(value_str) {
                    Ok(v) => v,
                    Err(_) => {
                        // Strip leading/trailing quotes if present
                        let trimmed = value_str.trim().trim_matches(|c| c == '"' || c == '\'');
                        Value::String(trimmed.to_string())
                    }
                };

                name_guardian_positions(key, &mut value, validating)?;
                Ok((canonicalize_override_key(key), value))
            })
    }
}

fn legacy_field(parent: &str, segment: &str) -> Result<String, String> {
    let fields = crate::legacy_fields::fields(parent);
    if fields == "**" {
        return Ok(parent.to_owned());
    }
    let separator = if parent.is_empty() { "" } else { "." };
    let name = fields
        .split_ascii_whitespace()
        .find(|name| *name == segment)
        .or_else(|| fields.split_ascii_whitespace().find(|name| *name == "*"))
        .ok_or_else(|| format!(
            "unknown configuration field `{parent}{separator}{segment}` for -c/--config. Use a dedicated flag or set the key in config.toml."
        ))?;
    Ok(format!("{parent}{separator}{name}"))
}

// Serde positions depend on declaration order. Name the frozen fields before
// loading so inserted fields cannot reinterpret an existing positional override.
fn name_guardian_positions(path: &str, value: &mut Value, validating: bool) -> Result<(), String> {
    let path = match path.strip_prefix("profiles.") {
        Some(profile) => profile.split_once('.').map_or("", |(_, key)| key),
        None => path,
    };
    if matches!(
        path,
        "features.guardianv3" | "features.guardianv3.housekeeper" | "features.guardianv3.reviewer"
    ) && let Value::Array(items) = value
    {
        let mut fields = crate::legacy_fields::fields(path).split_ascii_whitespace();
        // Arrays replace lower layers. Only the housekeeper layout changed
        // (batch_limit was inserted before batch_timeout_ms).
        if !validating && path != "features.guardianv3.housekeeper" {
            for (item, field) in items.iter_mut().zip(fields) {
                name_guardian_positions(&format!("{path}.{field}"), item, validating)?;
            }
            return Ok(());
        }
        let mut table = toml::Table::new();
        for item in std::mem::take(items) {
            let field = fields
                .next()
                .ok_or_else(|| format!("too many positional fields for `{path}` in -c/--config"))?;
            table.insert(field.to_string(), item);
        }
        *value = Value::Table(table);
    }
    if let Value::Table(table) = value {
        for (name, child) in table.iter_mut() {
            let child_path = match (path, name.as_str()) {
                ("profiles", _) => "",
                ("", "features") => "features",
                ("features", "guardianv3") => "features.guardianv3",
                ("features.guardianv3", "housekeeper") => "features.guardianv3.housekeeper",
                ("features.guardianv3", "reviewer") => "features.guardianv3.reviewer",
                _ => continue,
            };
            name_guardian_positions(child_path, child, validating)?;
        }
    }
    Ok(())
}

fn collect_legacy_keys(
    path: &str,
    value: &Value,
    keys: &mut BTreeSet<String>,
) -> Result<(), String> {
    match value {
        Value::Table(table) if !table.is_empty() && crate::legacy_fields::fields(path) != "**" => {
            for (name, child) in table {
                collect_legacy_keys(&legacy_field(path, name)?, child, keys)?;
            }
        }
        Value::Array(items) if !items.is_empty() => {
            for item in items {
                collect_legacy_keys(path, item, keys)?;
            }
        }
        _ => {
            // Coalesce frozen loader and serde aliases only for key reporting.
            let key = match path {
                "agents.max_threads" => "agents.max_concurrent_threads_per_session",
                "memories.no_memories_if_mcp_or_web_search" => {
                    "memories.disable_on_external_context"
                }
                "tui.whimsy" => "tui.effects.starfield",
                "ghost_snapshot.ignore_untracked_files_over_bytes" => {
                    "ghost_snapshot.ignore_large_untracked_files"
                }
                "ghost_snapshot.large_untracked_dir_warning_threshold" => {
                    "ghost_snapshot.ignore_large_untracked_dirs"
                }
                _ => path,
            };
            keys.insert(key.to_owned());
        }
    }
    Ok(())
}

fn canonicalize_override_key(key: &str) -> String {
    if key == "use_legacy_landlock" {
        "features.use_legacy_landlock".to_string()
    } else {
        key.to_string()
    }
}

fn parse_toml_value(raw: &str) -> Result<Value, toml::de::Error> {
    let wrapped = format!("_x_ = {raw}");
    let table: toml::Table = toml::from_str(&wrapped)?;
    table
        .get("_x_")
        .cloned()
        .ok_or_else(|| SerdeError::custom("missing sentinel key"))
}

/// Collects config overrides across command boundaries in argument order.
///
/// Clap keeps the deepest global argument's values instead of appending across
/// scopes. Reparse with local config arguments after validating the typed CLI.
pub fn collect_config_overrides(
    command: clap::Command,
    args: impl IntoIterator<Item = impl Into<std::ffi::OsString> + Clone>,
) -> Result<CliConfigOverrides, clap::Error> {
    let matches = localize_config_arg(command).try_get_matches_from(args)?;
    let raw_overrides = std::iter::successors(Some(&matches), |scope| {
        scope.subcommand().map(|(_, child)| child)
    })
    .filter_map(|scope| scope.get_many::<String>("raw_overrides"))
    .flatten()
    .cloned()
    .collect();
    Ok(CliConfigOverrides { raw_overrides })
}

fn localize_config_arg(mut command: clap::Command) -> clap::Command {
    use clap::CommandFactory;

    if !command
        .get_arguments()
        .any(|arg| arg.get_id() == "raw_overrides")
    {
        command = command.args(CliConfigOverrides::command().get_arguments().cloned());
    }
    command
        .mut_arg("raw_overrides", |arg| arg.global(false))
        .mut_subcommands(localize_config_arg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_override_labels_mask_names_and_deduplicate_spellings() {
        let overrides = CliConfigOverrides {
            raw_overrides: [
                "mcp_servers.dev.env.SECRET='example'",
                "mcp_servers.dev.http_headers_helper_env_vars=[]",
                "mcp_servers = { 'example.org' = { env = { OTHER = 'value' } } }",
                "use_legacy_landlock=true",
                "tui.whimsy=false",
                "hooks.Stop=[{hooks=[{command_windows='example'}]}]",
                "permissions.local.filesystem = { '/tmp/example' = 'read' }",
                "skills.config = [{path='example', enabled=true}]",
                "features = {'guardianv3.shadow_enabled'=true, 'guardianv2.thread_context'=false}",
                "profiles.dev.features = {'guardianv3.shadow_enabled'=true}",
            ]
            .map(String::from)
            .into(),
        };
        pretty_assertions::assert_eq!(
            overrides.legacy_keys().expect("legacy keys"),
            BTreeSet::from([
                "features.guardianv2.thread_context".to_string(),
                "features.guardianv3.shadow_enabled".to_string(),
                "features.use_legacy_landlock".to_string(),
                "hooks.Stop.hooks.command_windows".to_string(),
                "mcp_servers.*.env.*".to_string(),
                "mcp_servers.*.http_headers_helper_env_vars".to_string(),
                "permissions.*.filesystem.*".to_string(),
                "profiles.*.features.guardianv3.shadow_enabled".to_string(),
                "skills.config.enabled".to_string(),
                "skills.config.path".to_string(),
                "tui.effects.starfield".to_string(),
            ])
        );
    }

    #[test]
    fn malformed_overrides_do_not_hide_unknown_fields() {
        let overrides = CliConfigOverrides {
            raw_overrides: vec!["missing-equals".into(), "future_setting=true".into()],
        };
        let error = overrides.legacy_keys().expect_err("unknown field");
        assert!(error.contains("unknown configuration field `future_setting`"));
    }

    #[test]
    fn guardian_positions_follow_the_frozen_field_order() {
        let overrides = CliConfigOverrides {
            raw_overrides: vec!["features.guardianv3=[512,true,true,true,['route',100],{retrieval_instructions='read'},1]".into()],
        };
        let parsed = overrides.parse_overrides().expect("named positions");
        assert_eq!(parsed[0].1[4]["batch_timeout_ms"].as_integer(), Some(100));
        let keys = overrides.legacy_keys().expect("positional settings");
        assert!(keys.contains("features.guardianv3.housekeeper.batch_timeout_ms"));
        let extra = CliConfigOverrides {
            raw_overrides: vec!["profiles.dev.features.guardianv3.reviewer=['read',true]".into()],
        };
        assert!(extra.legacy_keys().is_err());
    }

    #[test]
    fn parses_basic_scalar() {
        let v = parse_toml_value("42").expect("parse");
        assert_eq!(v.as_integer(), Some(42));
    }

    #[test]
    fn parses_bool() {
        let true_literal = parse_toml_value("true").expect("parse");
        assert_eq!(true_literal.as_bool(), Some(true));

        let false_literal = parse_toml_value("false").expect("parse");
        assert_eq!(false_literal.as_bool(), Some(false));
    }

    #[test]
    fn fails_on_unquoted_string() {
        assert!(parse_toml_value("hello").is_err());
    }

    #[test]
    fn parses_array() {
        let v = parse_toml_value("[1, 2, 3]").expect("parse");
        let arr = v.as_array().expect("array");
        assert_eq!(arr.len(), 3);
    }

    #[test]
    fn canonicalizes_use_legacy_landlock_alias() {
        let overrides = CliConfigOverrides {
            raw_overrides: vec!["use_legacy_landlock=true".to_string()],
        };
        let parsed = overrides.parse_overrides().expect("parse_overrides");
        assert_eq!(parsed[0].0.as_str(), "features.use_legacy_landlock");
        assert_eq!(parsed[0].1.as_bool(), Some(true));
    }

    #[test]
    fn prepends_root_overrides() {
        let mut subcommand_overrides = CliConfigOverrides {
            raw_overrides: vec![r#"model="gpt-5.2""#.to_string()],
        };
        subcommand_overrides.prepend_root_overrides(CliConfigOverrides {
            raw_overrides: vec![r#"model="gpt-5.1""#.to_string()],
        });

        assert_eq!(
            subcommand_overrides.raw_overrides,
            vec![
                r#"model="gpt-5.1""#.to_string(),
                r#"model="gpt-5.2""#.to_string(),
            ]
        );
    }

    #[test]
    fn parses_inline_table() {
        let v = parse_toml_value("{a = 1, b = 2}").expect("parse");
        let tbl = v.as_table().expect("table");
        assert_eq!(tbl.get("a").unwrap().as_integer(), Some(1));
        assert_eq!(tbl.get("b").unwrap().as_integer(), Some(2));
    }
}
