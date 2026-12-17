#![cfg(test)]

//! Collapsed tool summaries retain just the final label in chronological order.

use super::*;
use crate::history_cell::PlainHistoryCell;
use pretty_assertions::assert_eq;

#[test]
fn tool_group_keeps_only_the_last_label_from_the_newest_cell() {
    let older = PlainHistoryCell::new(Vec::new()).with_tool_label("Ran # older".into());
    let cells: &[Arc<dyn HistoryCell>] = &[Arc::new(older)];
    for (latest, summary) in [
        ("Searching for a\nb", "3 tool calls · Searching for a …"),
        ("", "3 tool calls · "),
    ] {
        let mut details = TurnDetails::default();
        details.live.0 = vec!["Read file".into(), latest.into()];
        details.index_turn(cells, /*latest*/ true, /*snapshot*/ None);
        let Some(TurnRow::Tools(group)) = &details.rows[0].row else {
            panic!("expected a summary for the three calls");
        };
        assert_eq!(group.label(), summary);
        assert_eq!(group.last_call.as_deref(), Some(latest));
    }
}
