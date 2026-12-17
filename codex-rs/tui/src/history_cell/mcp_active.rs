//! Keep concurrent MCP requests in the live tail until their results can be
//! committed to terminal history in start order.

use super::*;

use std::sync::Arc;
use std::sync::RwLock;
use std::sync::RwLockReadGuard;
use std::sync::RwLockWriteGuard;

/// Another item can move a running group into retained history. Share the same
/// rows with the widget until their terminal events arrive.
#[derive(Clone, Debug, Default)]
pub(crate) struct ActiveMcpCalls(Arc<RwLock<Vec<McpToolCallCell>>>);

impl ActiveMcpCalls {
    fn calls(&self) -> RwLockReadGuard<'_, Vec<McpToolCallCell>> {
        self.0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn calls_mut(&self) -> RwLockWriteGuard<'_, Vec<McpToolCallCell>> {
        self.0
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn start(&self, call: McpToolCallCell) {
        self.calls_mut().push(call);
    }

    pub(crate) fn update_progress(&self, id: &str, message: String) -> bool {
        self.calls_mut()
            .iter_mut()
            .find(|call| call.call_id() == id)
            .is_some_and(|call| call.update_progress(message))
    }

    pub(crate) fn complete(
        &self,
        id: &str,
        duration: Duration,
        result: Result<codex_protocol::mcp::CallToolResult, String>,
    ) {
        if let Some(call) = self
            .calls_mut()
            .iter_mut()
            .find(|call| call.call_id() == id)
        {
            call.complete(duration, result);
        }
    }

    pub(crate) fn mark_failed(&self, id: &str) {
        if let Some(call) = self
            .calls_mut()
            .iter_mut()
            .find(|call| call.call_id() == id && call.result.is_none())
        {
            call.mark_failed();
        }
    }

    pub(crate) fn freeze_snapshot(&self) {
        for call in self.calls_mut().iter_mut() {
            call.freeze_snapshot();
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.calls().is_empty()
    }

    pub(crate) fn take_completed(&self) -> Vec<McpToolCallCell> {
        let mut calls = self.calls_mut();
        let ready = calls
            .iter()
            .take_while(|call| call.result.is_some())
            .count();
        calls.drain(..ready).collect()
    }
}

impl HistoryCell for ActiveMcpCalls {
    fn is_pending_tool(&self) -> bool {
        self.calls()
            .iter()
            .any(|call| call.result.is_none() && !call.frozen)
    }

    fn has_stable_transcript_height(&self) -> bool {
        false
    }

    fn tool_call_labels(&self) -> Vec<String> {
        self.calls()
            .iter()
            .flat_map(HistoryCell::tool_call_labels)
            .collect()
    }

    fn activity_ids(&self) -> Vec<String> {
        self.calls()
            .iter()
            .flat_map(HistoryCell::activity_ids)
            .collect()
    }

    fn display_lines(&self, width: u16) -> Vec<Line<'static>> {
        visible_lines(self.display_hyperlink_lines(width))
    }

    fn display_hyperlink_lines(&self, width: u16) -> Vec<HyperlinkLine> {
        self.calls()
            .iter()
            .flat_map(|call| call.display_hyperlink_lines(width))
            .collect()
    }

    fn compact_hyperlink_lines(&self, width: u16) -> Vec<HyperlinkLine> {
        self.calls()
            .iter()
            .flat_map(|call| call.compact_hyperlink_lines(width))
            .collect()
    }

    fn transcript_lines(&self, width: u16) -> Vec<Line<'static>> {
        visible_lines(self.transcript_hyperlink_lines(width))
    }

    fn transcript_hyperlink_lines(&self, width: u16) -> Vec<HyperlinkLine> {
        self.calls()
            .iter()
            .flat_map(|call| call.transcript_hyperlink_lines(width))
            .collect()
    }

    fn raw_lines(&self) -> Vec<Line<'static>> {
        self.calls()
            .iter()
            .flat_map(HistoryCell::raw_lines)
            .collect()
    }

    fn transcript_animation_tick(&self) -> Option<u64> {
        self.calls()
            .iter()
            .filter_map(HistoryCell::transcript_animation_tick)
            .max()
    }
}
