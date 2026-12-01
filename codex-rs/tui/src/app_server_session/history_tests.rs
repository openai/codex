use super::HistoryHydrationScope;
use super::HistoryLoadBudget;
use super::advancing_cursor;
use crate::local_settings::LocalSettings;
use crate::transcript_mode::TranscriptMode;
use pretty_assertions::assert_eq;
use std::collections::HashSet;

#[test]
fn advancing_cursor_rejects_repeated_cursors() {
    let mut seen_cursors = HashSet::new();
    assert_eq!(
        advancing_cursor(
            /*current*/ None,
            Some("first".to_string()),
            &mut seen_cursors,
        ),
        Some("first".to_string())
    );
    assert_eq!(
        advancing_cursor(Some("first"), Some("second".to_string()), &mut seen_cursors,),
        Some("second".to_string())
    );
    assert_eq!(
        advancing_cursor(Some("second"), Some("first".to_string()), &mut seen_cursors,),
        None
    );
    assert_eq!(
        advancing_cursor(Some("second"), /*next*/ None, &mut seen_cursors),
        None
    );
}

#[test]
fn owned_initial_history_stops_after_viewport_or_scan_budget() {
    let home = codex_utils_absolute_path::AbsolutePathBuf::current_dir().unwrap();
    let mut local_settings = LocalSettings::from_layers(&home, &Default::default()).unwrap();
    local_settings.transcript_mode = TranscriptMode::Owned;
    local_settings.tui.terminal_resize_reflow_max_rows = Some(0);
    let budget = HistoryLoadBudget::new(
        HistoryHydrationScope::Initial,
        Some(&local_settings),
        /*terminal_height*/ 10,
    );

    assert_eq!(
        [
            budget.next_page_size(/*rendered_rows*/ 0, /*scanned_items*/ 0),
            budget.next_page_size(/*rendered_rows*/ 29, /*scanned_items*/ 10),
            budget.next_page_size(/*rendered_rows*/ 30, /*scanned_items*/ 11),
            budget.next_page_size(/*rendered_rows*/ 0, /*scanned_items*/ 399),
            budget.next_page_size(/*rendered_rows*/ 0, /*scanned_items*/ 400),
        ],
        [Some(30), Some(100), None, Some(1), None],
    );

    // Recovery remains bounded even when terminal scrollback is unlimited.
    local_settings.transcript_mode = TranscriptMode::Terminal;
    let recovery = HistoryLoadBudget::new(
        HistoryHydrationScope::CloudRecovery(None),
        Some(&local_settings),
        /*terminal_height*/ 10,
    );
    assert_eq!((recovery.rows, recovery.items), (budget.rows, budget.items));

    let complete = HistoryLoadBudget::new(
        HistoryHydrationScope::Complete,
        /*local_settings*/ None,
        /*terminal_height*/ 10,
    );
    assert_eq!(
        complete.next_page_size(/*rendered_rows*/ 10_000, /*scanned_items*/ 10_000),
        Some(100),
    );

    let without_settings = HistoryLoadBudget::new(
        HistoryHydrationScope::Initial,
        /*local_settings*/ None,
        /*terminal_height*/ 10,
    );
    assert_eq!(
        without_settings.items,
        Some(super::HISTORY_ITEM_PAGE_LIMIT as usize)
    );
}
