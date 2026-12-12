//! Split older items at turn boundaries so each terminal row is rendered on its owning page.
//! Item IDs are unique only within their turn.

use codex_app_server_protocol::ThreadItemPayload;
use codex_app_server_protocol::Turn;
use codex_app_server_protocol::TurnItemsView;
use codex_app_server_protocol::TurnStatus;
use std::collections::HashMap;

pub(super) fn group_turn_items<'a>(
    items: &[(String, ThreadItemPayload)],
    turns: &'a [Turn],
) -> Vec<(std::ops::Range<usize>, Option<&'a Turn>)> {
    let offsets: HashMap<_, _> = items
        .iter()
        .enumerate()
        .map(|(i, (turn_id, item))| ((turn_id.as_str(), item.id()), i + 1))
        .collect();
    let first = turns
        .iter()
        .find_map(|turn| turn.items.first().map(|item| (turn.id.as_str(), item.id())));
    // An empty last page can also reveal leading itemless notices.
    let leading = items.is_empty() || first.is_some_and(|key| offsets.get(&key) == Some(&1));
    let mut end = leading.then_some(0);
    let mut start = 0;
    let mut groups = Vec::new();
    for turn in turns {
        if let Some(last) = turn.items.last() {
            end = offsets.get(&(turn.id.as_str(), last.id())).copied();
        } else if !matches!(turn.status, TurnStatus::Interrupted | TurnStatus::Failed)
            || turn.items_view == TurnItemsView::NotLoaded
        {
            continue;
        }
        if let Some(end) = end.filter(|end| *end >= start) {
            groups.push((start..end, Some(turn)));
            start = end;
        }
    }
    if start < items.len() {
        groups.push((start..items.len(), None));
    }
    groups
}

#[cfg(test)]
#[path = "history_completion_tests.rs"]
mod tests;
