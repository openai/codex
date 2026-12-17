//! Register each migrating key once. Only headless commands that can use a flag apply it.

use crate::CliConfigOverrides;
use crate::OverrideUsage;
use std::io::Write;
use toml::Value;

#[derive(PartialEq, Eq)]
#[non_exhaustive]
pub struct ConversationFlag {
    pub key: &'static str,
    pub usage: &'static str,
    pub advice: &'static str,
}

// Bare keys get TUI guidance even before a headless flag exists.
macro_rules! conversation_flags {
    ($($key:literal $(=> $name:ident($usage:literal))?),* $(,)?) => {
        pub(crate) const KEYS: &[&str] = &[$($key),*];
        $($(pub const $name: Self = Self { key: $key, usage: $usage, advice: "" };)?)*
    };
}

impl ConversationFlag {
    conversation_flags! {
        "agents.enabled" => SUBAGENTS("--subagents or --no-subagents"),
        "approvals_reviewer" => APPROVALS_REVIEWER("--approvals-reviewer <VALUE>"),
        "memories.use_memories" => READ_MEMORIES("--read-memories or --no-read-memories"),
        "model",
        "model_reasoning_effort" => EFFORT("--effort <LEVEL>"),
        "model_reasoning_summary" => REASONING_SUMMARY("--reasoning-summary <VALUE>"),
        "model_verbosity" => VERBOSITY("--verbosity <VALUE>"),
        "service_tier" => SERVICE_TIER("--service-tier <TIER>"),
        "web_search" => WEB_SEARCH("--web-search <MODE>"),
    }

    /// Call in supported contexts even when only the legacy override was supplied.
    pub fn apply(self, used: &OverrideUsage, cli: &mut CliConfigOverrides, value: Option<Value>) {
        let key = self.key;
        let value = self.select(used, value);
        if let Some(value) = value {
            cli.raw_overrides.push(format!("{key}={value}"));
        }
    }

    /// Resolve a typed preference without turning it into a config override.
    pub fn select<T>(self, used: &OverrideUsage, selected: Option<T>) -> Option<T> {
        let Self { key, usage, advice } = self;
        if used.contains(key) {
            let _ = writeln!(
                std::io::stderr(),
                "Warning: -c/--config for {key} is deprecated. Use {usage}{advice}."
            );
        }
        selected
    }
}
