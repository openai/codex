#![cfg(test)]

use super::*;
use crate::key_hint::alt as alt_binding;
use pretty_assertions::assert_eq;

fn proposal(
    mut question: ToolRequestUserInputQuestion,
    lines: usize,
    keymap: RuntimeKeymap,
) -> RequestUserInputOverlay {
    question.question = (1..=lines)
        .map(|n| format!("+ proposed line {n:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    let (tx, _rx) = test_sender();
    RequestUserInputOverlay::new_with_keymap(
        request_event("turn-1", vec![question]),
        tx,
        /*has_input_focus*/ true,
        /*enhanced_keys_supported*/ false,
        /*disable_paste_burst*/ true,
        keymap,
    )
}

fn freeform(lines: usize, keymap: RuntimeKeymap) -> RequestUserInputOverlay {
    proposal(question_without_options("q1", "Proposal"), lines, keymap)
}

fn choices(lines: usize) -> RequestUserInputOverlay {
    proposal(
        question_with_options("q1", "Proposal"),
        lines,
        RuntimeKeymap::defaults(),
    )
}

fn terminal(overlay: &RequestUserInputOverlay) -> Rect {
    let width = 86;
    Rect::new(0, 0, width, overlay.desired_height(width))
}

fn alt(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::ALT)
}

fn screen_text(overlay: &RequestUserInputOverlay, area: Rect) -> String {
    render_snapshot(overlay, area)
        .lines()
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn long_question_can_be_read_and_answered_in_a_short_terminal() {
    for mut overlay in [
        freeform(/*lines*/ 80, RuntimeKeymap::defaults()),
        choices(/*lines*/ 80),
    ] {
        let has_options = overlay.has_options();
        let area = terminal(&overlay);
        assert!(area.height < 30);
        if has_options {
            overlay.handle_key_event(KeyEvent::from(KeyCode::Tab));
        }
        let snapshot = screen_text(&overlay, area);
        if has_options {
            insta::assert_snapshot!(snapshot, @"

            Question 1/1 (1 unanswered) · page 1/14 (⌥pgup/⌥pgdn)
            + proposed line 01
            + proposed line 02
            + proposed line 03
            + proposed line 04
            + proposed line 05
            + proposed line 06

            › 1. Option 1  First choice.
              2. Option 2  Second choice.
              3. Option 3  Third choice.

            › Add notes

            tab or esc to clear notes | enter to submit answer
            ");
        } else {
            insta::assert_snapshot!(snapshot, @"

            Question 1/1 (1 unanswered) · page 1/10 (⌥pgup/⌥pgdn)
            + proposed line 01
            + proposed line 02
            + proposed line 03
            + proposed line 04
            + proposed line 05
            + proposed line 06
            + proposed line 07
            + proposed line 08

            › Type your answer (optional)

            enter to submit answer | esc to interrupt
            ");
        }
        overlay.handle_key_event(KeyEvent::from(KeyCode::Char('y')));
        assert!(overlay.cursor_pos(area).is_some());
        let mut screen = render_snapshot(&overlay, area);
        while !screen.contains("proposed line 80") {
            overlay.handle_key_event(alt(KeyCode::PageDown));
            let next = render_snapshot(&overlay, area);
            assert_ne!(screen, next);
            screen = next;
        }
        assert!(screen.contains("enter to submit answer"));
        overlay.handle_key_event(alt(KeyCode::PageUp));
        assert!(!render_snapshot(&overlay, area).contains("proposed line 80"));
        assert_eq!(overlay.composer.current_text(), "y");
        overlay.handle_key_event(KeyEvent::from(KeyCode::Enter));
        assert!(overlay.done);
    }
}

#[test]
fn narrow_question_keeps_page_count_and_paging_hint() {
    let mut overlay = freeform(/*lines*/ 80, RuntimeKeymap::defaults());
    let width = 40;
    let area = Rect::new(0, 0, width, overlay.desired_height(width));
    render_snapshot(&overlay, area);
    overlay.handle_key_event(alt(KeyCode::PageDown));
    insta::assert_snapshot!(screen_text(&overlay, area), @"

    page 2/10 · Q1/1
    + proposed line 09
    + proposed line 10
    + proposed line 11
    + proposed line 12
    + proposed line 13
    + proposed line 14
    + proposed line 15
    + proposed line 16

    › Type your answer (optional)

    ⌥pgup/⌥pgdn to page
    enter to submit answer
    esc to interrupt
    ");

    overlay.request.is_blocking = false;
    let now = Instant::now();
    overlay.request_started_at = now - AUTO_RESOLUTION_HIDDEN_GRACE;
    let screen = render_snapshot_at(&overlay, area, now);
    assert!(screen.contains("page 2/10 · auto-resolves in 1m 00s"));
    assert!(screen.contains("⌥pgup/⌥pgdn to page"));
}

#[test]
fn paging_yields_to_custom_submit_and_displays_the_fallback() {
    let mut keymap = RuntimeKeymap::defaults();
    let submit = alt(KeyCode::PageDown);
    keymap.composer.submit = vec![KeyBinding::from_event(submit)];
    let mut overlay = freeform(/*lines*/ 80, keymap);
    let area = terminal(&overlay);
    let screen = render_snapshot(&overlay, area);
    assert!(screen.contains("⌃pgup/⌃pgdn"));
    assert!(screen.contains("⌥pgdn to submit answer"));
    overlay.handle_key_event(KeyEvent::new(KeyCode::PageDown, KeyModifiers::CONTROL));
    assert!(render_snapshot(&overlay, area).contains("page 2/10"));
    overlay.handle_key_event(KeyEvent::from(KeyCode::Char('y')));
    overlay.handle_key_event(submit);
    assert!(overlay.done);
}

#[test]
fn resizing_keeps_the_first_visible_line_and_uses_the_new_page_size() {
    let mut overlay = freeform(/*lines*/ 80, RuntimeKeymap::defaults());
    let mut area = terminal(&overlay);
    render_snapshot(&overlay, area);
    let next = alt(KeyCode::PageDown);
    for _ in 0..4 {
        overlay.handle_key_event(next);
    }
    assert!(render_snapshot(&overlay, area).contains("proposed line 33"));
    area.height -= 4;
    let screen = render_snapshot(&overlay, area);
    assert!(screen.contains("page 9/20"));
    assert!(screen.contains("proposed line 33"));
    overlay.handle_key_event(next);
    assert!(render_snapshot(&overlay, area).contains("proposed line 37"));
    area.height += 4;
    assert!(render_snapshot(&overlay, area).contains("proposed line 37"));
    overlay.handle_key_event(next);
    assert!(render_snapshot(&overlay, area).contains("proposed line 41"));
}

#[test]
fn opening_notes_keeps_the_first_visible_line() {
    let mut overlay = choices(/*lines*/ 80);
    let area = terminal(&overlay);
    render_snapshot(&overlay, area);
    overlay.handle_key_event(alt(KeyCode::PageDown));
    overlay.handle_key_event(alt(KeyCode::PageDown));
    assert!(render_snapshot(&overlay, area).contains("proposed line 17"));
    overlay.handle_key_event(KeyEvent::from(KeyCode::Tab));
    let screen = render_snapshot(&overlay, area);
    assert!(screen.contains("Add notes"));
    assert!(screen.contains("proposed line 17"));
    assert!(!screen.contains("proposed line 16"));
}

#[test]
fn eight_lines_fit_with_options_and_notes_at_desired_height() {
    let mut overlay = choices(/*lines*/ 8);
    overlay.handle_key_event(KeyEvent::from(KeyCode::Tab));
    let area = terminal(&overlay);
    let screen = render_snapshot(&overlay, area);
    assert!(screen.contains("proposed line 08"));
    assert!(screen.contains("Add notes"));
    assert!(!screen.contains("page 1/"));
}

#[test]
fn short_terminal_keeps_typed_notes_and_cursor_visible() {
    let mut overlay = choices(/*lines*/ 80);
    let area = Rect::new(0, 0, 40, 11);
    overlay.handle_key_event(KeyEvent::from(KeyCode::Tab));
    for ch in "Keep the tests".chars() {
        overlay.handle_key_event(KeyEvent::from(KeyCode::Char(ch)));
    }
    let screen = render_snapshot(&overlay, area);
    let (x, y) = overlay.cursor_pos(area).expect("notes cursor");
    let row = screen.lines().nth(usize::from(y)).expect("visible row");
    let before_cursor: String = row.chars().take(usize::from(x)).collect();
    assert!(before_cursor.ends_with("Keep the tests"));
    assert!(screen.contains("Option 1"));
    assert!(screen.contains("page 1/80"));
}

#[test]
fn rewrapping_keeps_the_same_source_text_at_the_top() {
    let mut overlay = freeform(/*lines*/ 1, RuntimeKeymap::defaults());
    let paragraph = (0..240)
        .map(|i| format!("word{i:03}"))
        .collect::<Vec<_>>()
        .join(" ");
    overlay.request.questions[0].question = format!("Intro\n{paragraph}");
    let mut area = terminal(&overlay);
    render_snapshot(&overlay, area);
    overlay.handle_key_event(alt(KeyCode::PageDown));
    let first_row = |area| {
        let screen = render_snapshot(&overlay, area);
        let row = screen
            .lines()
            .find(|row| row.contains("word"))
            .expect("first row");
        row.trim().to_owned()
    };
    let original = first_row(area);
    let word = original.split_whitespace().next().expect("first word");
    for width in [40, 113, 54, 86] {
        area.width = width;
        assert!(first_row(area).contains(word));
    }
    assert_eq!(first_row(area), original);
}

fn occupied_page_up_keymap() -> RuntimeKeymap {
    let mut keymap = RuntimeKeymap::defaults();
    let modifiers = [
        KeyModifiers::ALT,
        KeyModifiers::CONTROL,
        KeyModifiers::ALT | KeyModifiers::SHIFT,
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        KeyModifiers::CONTROL | KeyModifiers::ALT,
    ];
    keymap
        .list
        .page_up
        .extend(modifiers.map(|m| KeyBinding::new(KeyCode::PageUp, m)));
    keymap
}

#[test]
fn occupied_page_up_variants_use_home_and_end_or_independent_keys() {
    let mut keymap = occupied_page_up_keymap();
    for down in [KeyCode::End, KeyCode::PageDown] {
        if down == KeyCode::PageDown {
            keymap.list.jump_bottom.push(alt_binding(KeyCode::End));
        }
        let mut overlay = freeform(/*lines*/ 80, keymap.clone());
        let area = terminal(&overlay);
        let up = alt(KeyCode::Home);
        let next = alt(down);
        let home = alt_binding(KeyCode::Home).display_label();
        let hint = format!("{home}/{}", alt_binding(down).display_label());
        assert!(render_snapshot(&overlay, area).contains(&hint));
        overlay.handle_key_event(next);
        assert!(render_snapshot(&overlay, area).contains("page 2/10"));
        overlay.handle_key_event(up);
        assert!(render_snapshot(&overlay, area).contains("page 1/10"));
    }
}

#[test]
fn one_available_direction_can_cycle_through_the_whole_question() {
    let mut keymap = occupied_page_up_keymap();
    keymap.list.jump_top.push(alt_binding(KeyCode::Home));
    let mut overlay = freeform(/*lines*/ 10, keymap);
    let area = terminal(&overlay);
    let next = alt(KeyCode::PageDown);
    assert!(render_snapshot(&overlay, area).contains("page 1/2 (⌥pgdn)"));
    overlay.handle_key_event(next);
    assert!(render_snapshot(&overlay, area).contains("proposed line 10"));
    overlay.handle_key_event(next);
    assert!(render_snapshot(&overlay, area).contains("proposed line 01"));
}
