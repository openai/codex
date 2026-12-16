//! Conversation settings shared by the headless exec and review commands.

use crate::Cli;
use codex_config::TomlValue;
use codex_protocol::openai_models::ReasoningEffort;
use codex_utils_cli::ConversationFlag;

#[derive(clap::Args, Debug, Default)]
pub struct ConversationOptions {
    /// Reasoning effort for the conversation (for example, high). Cloud saves it on the thread.
    #[arg(long, value_name = "LEVEL", global = true)]
    pub(crate) effort: Option<ReasoningEffort>,
}

impl Cli {
    pub(crate) fn apply_conversation_options(&mut self) -> anyhow::Result<()> {
        if self.cloud.enabled {
            // Cloud drops unknown levels. `disabled` is the only custom level it recognizes.
            anyhow::ensure!(
                !matches!(&self.conversation.effort, Some(ReasoningEffort::Custom(s)) if s != "disabled"),
                "Unsupported --effort level for --cloud. Try low, medium, or high."
            );
            return Ok(());
        }
        let flag = ConversationFlag::EFFORT;
        if self.conversation.effort.is_some() {
            // Remote exec validates each value, so replace even shadowed legacy entries.
            self.config_overrides.raw_overrides.retain(|s| {
                s.split_once('=')
                    .is_none_or(|(key, _)| key.trim() != flag.key)
            });
        }
        flag.apply(
            &self.shared.override_usage,
            &mut self.config_overrides,
            self.conversation
                .effort
                .as_ref()
                .map(|effort| TomlValue::String(effort.to_string())),
        );
        Ok(())
    }
}
