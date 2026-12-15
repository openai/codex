//! Counts explicit legacy overrides once per launch, using only names from the frozen schema.

use crate::CliConfigOverrides;
use std::collections::BTreeSet;

#[derive(Debug, Default, Clone)]
pub struct OverrideUsage {
    keys: BTreeSet<String>,
    explicit_entries: usize,
}

impl OverrideUsage {
    pub fn capture(overrides: &CliConfigOverrides) -> Result<Self, String> {
        Ok(Self {
            keys: overrides.legacy_keys()?,
            explicit_entries: overrides.raw_overrides.len(),
        })
    }

    /// Whether an explicit override matched this key in the frozen schema.
    pub fn contains(&self, key: &str) -> bool {
        self.keys.contains(key)
    }

    /// Dispatch prepends explicit root entries before expanding dedicated flags.
    pub fn explicit_entries(&self) -> usize {
        self.explicit_entries
    }

    pub fn record(
        &self,
        analytics_enabled: Option<bool>,
        command: &'static str,
        sole_exclusion: &'static str,
        mut counter: impl FnMut(&str, &[(&str, &str)]),
    ) {
        if analytics_enabled == Some(false) || self.keys.is_empty() {
            return;
        }
        let tags = [
            ("command", command),
            ("sole_daemon_exclusion", sole_exclusion),
            (
                "keys",
                if self.keys.len() == 1 {
                    "single"
                } else {
                    "multiple"
                },
            ),
        ];
        counter("codex.cli.config_override.launch", &tags);
        for key in &self.keys {
            // OTel tag values do not accept the schema wildcard.
            let key = key.replace('*', "_");
            counter(
                "codex.cli.config_override.key",
                &[tags[0], tags[1], tags[2], ("key", &key)],
            );
        }
    }
}

#[cfg(test)]
#[path = "override_usage_tests.rs"]
mod tests;
