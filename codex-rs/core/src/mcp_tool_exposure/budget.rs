//! Native tool search budgets ranked matches before grouping them by namespace.

use std::collections::HashSet;

use codex_tools::IndirectNamespacePrefixes;
use codex_tools::LoadableToolSpec;
use codex_tools::ToolSearchEntry;
use codex_utils_string::serialized_json_bytes;

use super::MAX_AGENT_PLUGIN_MCP_TOTAL_BYTES;
use crate::tools::router::ToolRouter;

#[derive(Default)]
pub(crate) struct AgentPluginSearchBudget {
    bytes: usize,
    namespaces: HashSet<String>,
}

impl AgentPluginSearchBudget {
    pub(crate) fn select(
        &mut self,
        entry: &ToolSearchEntry,
        router: &ToolRouter,
        prefixes: &IndirectNamespacePrefixes<'_>,
    ) -> Option<LoadableToolSpec> {
        // MCP handlers advertise exactly one tool per entry. A dynamic tool can
        // share its namespace, so check the registered tool before coalescing.
        let plugin = entry.tool_names().next().is_some_and(|name| {
            router
                .registered_tool(&name)
                .is_some_and(|tool| tool.runtime.agent_plugin_spec_bytes().is_some())
        });
        if plugin && self.bytes == MAX_AGENT_PLUGIN_MCP_TOTAL_BYTES {
            return None;
        }
        let mut spec = entry.to_loadable_spec();
        let LoadableToolSpec::Namespace(ns) = &spec else {
            return Some(spec);
        };
        if self.namespaces.contains(&ns.name) {
            // Coalescing adds only a comma and a tool to the existing namespace.
            if plugin {
                self.charge(
                    serialized_json_bytes(ns.tools.first()?)
                        .ok()?
                        .saturating_add(1),
                )?;
            }
        } else {
            // The first accepted result supplies the header, even if it's a client tool.
            let name = ns.name.clone();
            prefixes.apply_search(std::slice::from_mut(&mut spec));
            if plugin {
                self.charge(serialized_json_bytes(&spec).ok()?)?;
            }
            self.namespaces.insert(name);
        }
        Some(spec)
    }

    fn charge(&mut self, bytes: usize) -> Option<()> {
        if bytes > MAX_AGENT_PLUGIN_MCP_TOTAL_BYTES - self.bytes {
            return None;
        }
        self.bytes += bytes;
        Some(())
    }
}

#[cfg(test)]
#[path = "budget_tests.rs"]
mod tests;
