//! Requested defaults for a new local exec thread.

use crate::cli::Cli;
use codex_utils_cli::ConversationFlag;

#[derive(Debug, Default, clap::Args)]
pub(crate) struct ExecLaunchFlags {
    /// Enable subagent tools by default for a new local thread.
    ///
    /// With models that use the legacy tool selection, features.multi_agent=false
    /// can keep the tools disabled.
    #[arg(long, overrides_with_all = ["subagents", "no_subagents"])]
    subagents: bool,

    /// Disable subagent tools by default for a new local thread.
    ///
    /// The thread can retain this choice on resume and fork. Enabling
    /// features.multi_agent_v2 takes precedence over this preference.
    #[arg(long, overrides_with_all = ["subagents", "no_subagents"])]
    no_subagents: bool,
}

impl Cli {
    pub(crate) fn apply_launch_flags(&mut self) -> anyhow::Result<()> {
        let requested = self.launch_flags.subagents || self.launch_flags.no_subagents;
        if self.command.is_some() || self.remote.is_some() || self.cloud.enabled {
            anyhow::ensure!(
                !requested,
                "--subagents and --no-subagents require a fresh local exec prompt"
            );
            return Ok(());
        }
        ConversationFlag::SUBAGENTS.apply(
            &self.shared.override_usage,
            &mut self.config_overrides,
            requested.then_some(self.launch_flags.subagents.into()),
        );
        Ok(())
    }
}
