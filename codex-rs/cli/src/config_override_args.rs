//! Collect explicit config arguments in order before expanding root launch flags.

use crate::MultitoolCli;
use crate::Subcommand;
use clap::CommandFactory;
use clap::FromArgMatches;
use codex_app_server::AppServerTransport;
use codex_utils_cli::CliConfigOverrides;
use codex_utils_cli::collect_config_overrides;
use std::ffi::OsString;

pub(super) fn try_parse_from(
    args: impl IntoIterator<Item = impl Into<OsString>>,
) -> Result<MultitoolCli, clap::Error> {
    let args: Vec<OsString> = args.into_iter().map(Into::into).collect();
    let mut command = MultitoolCli::command();
    // A retired command can otherwise become a prompt, even in `cloud exec work`.
    // Let clap distinguish root prompts from option values and subcommand arguments.
    for (index, arg) in args
        .iter()
        .enumerate()
        .skip(1)
        .take_while(|(_, arg)| *arg != "--")
    {
        if let Some(name @ ("cloud" | "cloud-tasks" | "apply" | "a")) = arg.to_str()
            && let Ok(prefix) = command.clone().try_get_matches_from(&args[..=index])
            && prefix.subcommand().is_none()
            && prefix
                .get_one::<String>("prompt")
                .is_some_and(|prompt| prompt == name)
        {
            return Err(command.error(
                clap::error::ErrorKind::InvalidSubcommand,
                format!("unrecognized subcommand '{name}'"),
            ));
        }
    }
    let mut matches = command.try_get_matches_from_mut(&args)?;
    crate::queue_cmd::validate_options(&command, &matches)?;
    if supplied(&matches, "approvals_reviewer") && supplied(&matches, "auto_review") {
        return Err(command.error(
            clap::error::ErrorKind::ArgumentConflict,
            "--approvals-reviewer cannot be combined with --approve-for-me",
        ));
    }
    let mut cli = MultitoolCli::from_arg_matches_mut(&mut matches)
        .map_err(|error| error.format(&mut command))?;
    if cli.subcommand.is_none() || cli.config_overrides.raw_overrides.is_empty() {
        return Ok(cli);
    }

    // Keep child copies unchanged: dispatch merges apply them after feature overrides.
    cli.config_overrides = collect_config_overrides(MultitoolCli::command(), args)?;
    Ok(cli)
}

pub(super) fn validate_server_overrides(
    server: &crate::AppServerCommand,
    overrides: &CliConfigOverrides,
) -> Result<(), String> {
    // Older launchers replay saved toggles on the default control socket.
    // They may omit both --managed-daemon and --analytics-default-enabled.
    if !overrides.raw_overrides.is_empty()
        && server.subcommand.is_none()
        && matches!(server.listen, AppServerTransport::UnixSocket { .. })
        && AppServerTransport::from_listen_url("unix://")
            .is_ok_and(|daemon| server.listen == daemon)
    {
        let saved_toggle = regex_lite::Regex::new(r"\Afeatures(?:\.[a-z0-9_-]+)+=(?:true|false)\z")
            .map_err(|error| error.to_string())?;
        if overrides
            .raw_overrides
            .iter()
            .all(|entry| saved_toggle.is_match(entry))
        {
            return Ok(());
        }
    }
    overrides.legacy_keys().map(|_| ())
}

// Shared launch options can be supplied on either side of a subcommand.
fn supplied(scope: &clap::ArgMatches, id: &str) -> bool {
    (scope.ids().any(|arg| arg.as_str() == id)
        && scope.value_source(id) == Some(clap::parser::ValueSource::CommandLine))
        || scope
            .subcommand()
            .is_some_and(|(_, child)| supplied(child, id))
}

/// Before expansion, the root contains every explicit `-c` exactly once.
/// Child copies still participate in command-specific precedence during dispatch.
pub(super) fn expand_flags(cli: &mut MultitoolCli) -> anyhow::Result<()> {
    cli.config_overrides
        .raw_overrides
        .extend(cli.feature_toggles.to_overrides()?);
    if let Some(Subcommand::Exec(exec)) = &mut cli.subcommand {
        exec.root_auto_review = cli.interactive.auto_review;
    }
    if !matches!(
        cli.subcommand,
        None | Some(Subcommand::Agents(_) | Subcommand::Resume(_) | Subcommand::Fork(_))
    ) {
        cli.interactive
            .shared
            .take_auto_review_config_overrides(&mut cli.config_overrides);
    }
    Ok(())
}

#[cfg(test)]
#[path = "config_override_args_tests.rs"]
mod tests;
