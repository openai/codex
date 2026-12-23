use super::super::TextArea;
use super::VimAction;
use crate::keymap::KeyChordMatch;
use crate::keymap::KeyChordMatcher;
use crate::keymap::RuntimeKeymap;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyModifiers;
use pretty_assertions::assert_eq;

fn vim_textarea(text: &str, cursor: usize) -> TextArea {
    let mut textarea = TextArea::new();
    textarea.insert_str(text);
    textarea.set_cursor(cursor);
    textarea.set_vim_enabled(/*enabled*/ true);
    textarea.enable_vim_search();
    textarea
}

fn keys(textarea: &mut TextArea, keys: &str) {
    let keymap = RuntimeKeymap::defaults();
    let mut matcher = KeyChordMatcher::default();
    for key in keys.chars() {
        let code = match key {
            '\n' => KeyCode::Enter,
            '\x1b' => KeyCode::Esc,
            ch => KeyCode::Char(ch),
        };
        let event = KeyEvent::new(code, KeyModifiers::NONE);
        match matcher.advance(event, &keymap.chords, textarea.keymap_contexts()) {
            KeyChordMatch::PassThrough => textarea.input(event),
            KeyChordMatch::Completed(event) => textarea.input(event),
            KeyChordMatch::Pending(_) | KeyChordMatch::Cancelled | KeyChordMatch::Ignored => {}
        }
    }
}

fn escape(textarea: &mut TextArea) {
    textarea.input(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
}

#[test]
fn counted_motions_and_multiplied_operators() {
    let four_words = "one two three four";
    for (input, command, expected, cursor, mode, killed) in [
        ("abc", "02x", "c", 0, "Normal", "ab"),
        ("abcde", "2x.", "e", 0, "Normal", "cd"),
        ("a1! Bz", "5~", "A1! bz", 5, "Normal", ""),
        ("12aBc", "2~.", "12Abc", 4, "Normal", ""),
        ("abcdefghijkl", "2~3..", "ABCDEFGHijkl", 8, "Normal", ""),
        ("a", "i~\x1b", "~a", 0, "Normal", ""),
        ("aBहि\nnext", "9~", "Abहि\nnext", 2, "Normal", ""),
        ("abc\n\nabc", "~j2.G0.", "Abc\n\nAbc", 6, "Normal", ""),
        ("a\r\nb", "3~", "A\r\nb", 0, "Normal", ""),
        ("\nnext", "~", "\nnext", 0, "Normal", ""),
        ("हि👩‍💻éßZ", "4~", "हि👩‍💻ÉẞZ", "हि👩‍💻Éẞ".len(), "Normal", ""),
        ("ᾀᾈᾳᾼﬃz", "5~", "ᾈᾀᾼᾳﬃz", "ᾈᾀᾼᾳﬃ".len(), "Normal", ""),
        ("ᾐᾠῃῳz", "2~.", "ᾘᾨῌῼz", "ᾘᾨῌῼ".len(), "Normal", ""),
        ("a👩‍💻\nb", "9x", "\nb", 0, "Normal", "a👩‍💻"),
        ("", "2s", "", 0, "Insert", ""),
        ("abc", "2s", "c", 0, "Insert", "ab"),
        ("ab\ncd\nef", "2D", "\nef", 0, "Normal", "ab\ncd"),
        ("ab\ncd\nef", "l2C", "a\nef", 1, "Insert", "b\ncd"),
        ("abc", "c2h", "abc", 0, "Normal", ""),
        ("abc", "c2j", "abc", 0, "Normal", ""),
        (four_words, "3w2b", four_words, 4, "Normal", ""),
        (four_words, "3e", four_words, 12, "Normal", ""),
        ("a b\nc", "2dw", "\nc", 0, "Normal", "a b"),
        ("a b  \n c", "2yw", "a b  \n c", 0, "Normal", "a b  "),
        ("a\nb c", "d2w", "c", 0, "Normal", "a\nb "),
        (four_words, "3dw", "four", 0, "Normal", "one two three "),
        (four_words, "d3w", "four", 0, "Normal", "one two three "),
        (
            "one two three four five six seven",
            "2d3w",
            "seven",
            0,
            "Normal",
            "one two three four five six ",
        ),
        (four_words, "2cw", " three four", 0, "Insert", "one two"),
        (
            "one two three",
            "2ye",
            "one two three",
            0,
            "Normal",
            "one two",
        ),
        ("a\nb\nc\nd", "2d2d", "", 0, "Normal", "a\nb\nc\nd"),
        ("a\nb\nc", "2cc", "\nc", 0, "Insert", "a\nb\n"),
        ("a\n", "1ccX", "X\n", 1, "Insert", "a"),
        ("a\n", "2ccX", "X", 1, "Insert", "a\n\n"),
        ("a\nb\n", "c2jX", "X", 1, "Insert", "a\nb\n\n"),
        ("a\nb\n", "2jc2kX", "X", 1, "Insert", "a\nb\n\n"),
        ("a\nb\n", "jc2kX", "X\n", 1, "Insert", "a\nb\n"),
        ("a\nb\nc\n", "c2jX", "X\n", 1, "Insert", "a\nb\nc\n"),
        ("a\nb\nc", "2yy", "a\nb\nc", 0, "Normal", "a\nb\n"),
        ("a\nb\nc\nd", "d2j", "d", 0, "Normal", "a\nb\nc\n"),
        ("", "2cc", "", 0, "Insert", ""),
        ("", "2cw", "", 0, "Insert", ""),
        ("", "2c$", "", 0, "Insert", ""),
        ("a\n", "2$2cw", "a\n", 2, "Insert", ""),
        ("a\n", "2$2c$", "a\n", 2, "Insert", ""),
        ("abc\n\ntail", "ld2$", "a\ntail", 1, "Normal", "bc\n"),
        ("abc\ndef\ntail", "ld2$", "a\ntail", 1, "Normal", "bc\ndef"),
        ("a\n\nb", "2ddp", "b\na\n", 2, "Normal", "a\n\n"),
        ("a\n\n", "2ddp", "a\n", 0, "Normal", "a\n\n"),
        ("a\n\nb", "2ccX\x1bp", "X\na\n\nb", 2, "Normal", "a\n\n"),
        ("a\n", "2$", "a\n", 2, "Normal", ""),
        ("abcdef", "3ld2h", "adef", 1, "Normal", "bc"),
        ("a👩‍💻b", "d2l", "b", 0, "Normal", "a👩‍💻"),
    ] {
        let mut textarea = vim_textarea(input, /*cursor*/ 0);
        keys(&mut textarea, command);
        assert_eq!(
            (
                textarea.text(),
                textarea.cursor(),
                textarea.vim_mode_label(),
                textarea.kill_buffer.as_str()
            ),
            (expected, cursor, Some(mode), killed),
            "{command}"
        );
        assert!(!textarea.is_vim_operator_pending());
    }
    let mut textarea = vim_textarea("1\n2\n3\n4\n5\n6\n7\n8\n9\n10", /*cursor*/ 0);
    keys(&mut textarea, "9dd");
    assert_eq!(
        (textarea.text(), textarea.kill_buffer.as_str()),
        ("10", "1\n2\n3\n4\n5\n6\n7\n8\n9\n")
    );
}

#[tokio::test(start_paused = true)]
async fn bare_count_expires_from_last_digit() {
    let mut textarea = vim_textarea("one two three", /*cursor*/ 0);
    keys(&mut textarea, "2");
    tokio::time::advance(std::time::Duration::from_secs(9)).await;
    keys(&mut textarea, "0");
    tokio::time::advance(std::time::Duration::from_secs(9)).await;
    assert!(textarea.is_vim_operator_pending());
    tokio::time::advance(std::time::Duration::from_secs(1)).await;
    assert!(!textarea.is_vim_operator_pending());
    keys(&mut textarea, "dw");
    assert_eq!(textarea.text(), "two three");
}

#[test]
fn counts_reset_and_keep_zero_and_literal_digits() {
    let mut textarea = vim_textarea("abcdefghijklmnop", /*cursor*/ 0);
    keys(&mut textarea, "10l");
    assert_eq!(textarea.cursor(), 10);
    keys(&mut textarea, "0");
    assert_eq!(textarea.cursor(), 0);
    keys(&mut textarea, "9\x1bl2zl");
    assert_eq!(textarea.cursor(), 2);
    keys(&mut textarea, "3");
    textarea.set_text_clearing_elements("abc");
    textarea.set_cursor(/*pos*/ 0);
    keys(&mut textarea, "lr3i42\x1b");
    assert_eq!(textarea.text(), "a423c");
    keys(
        &mut textarea,
        "99999999999999999999999999999999999999999999l",
    );
    assert_eq!(textarea.cursor(), 4);
    keys(
        &mut textarea,
        "99999999999999999999999999999999999999999999dd",
    );
    assert_eq!(textarea.text(), "");
    let text = format!("{}👩‍💻", "a".repeat(10_000));
    let mut textarea = vim_textarea(&text, /*cursor*/ 0);
    keys(&mut textarea, "99999l");
    assert_eq!(textarea.cursor(), 999);
    keys(&mut textarea, "99999h");
    assert_eq!(textarea.cursor(), 0);
    keys(&mut textarea, "d99999l");
    assert_eq!(
        (textarea.text(), textarea.kill_buffer.as_str()),
        (&text[999..], &text[..999])
    );
    for (command, count) in [
        ("998l", 998),
        ("999l", 999),
        ("1000l", 999),
        ("99d99l", 999),
    ] {
        let mut textarea = vim_textarea(&text, /*cursor*/ 0);
        keys(&mut textarea, command);
        assert_eq!(
            if command.contains('d') {
                textarea.kill_buffer.len()
            } else {
                textarea.cursor()
            },
            count
        );
    }
    textarea.set_cursor(textarea.text().len());
    keys(&mut textarea, "99999l");
    assert!(textarea.text().is_char_boundary(textarea.cursor()));
}

#[test]
fn counted_edits_repeat_semantically_after_remapping() {
    let mut textarea = vim_textarea("one two three four five six", /*cursor*/ 0);
    let mut keymap = RuntimeKeymap::defaults();
    keymap.vim_operator.motion_word_forward = vec![crate::key_hint::plain(KeyCode::Char('z'))];
    textarea.set_keymap_bindings(&keymap);
    keys(&mut textarea, "d2z");
    assert_eq!(textarea.text(), "three four five six");
    keys(&mut textarea, ".");
    assert_eq!(textarea.text(), "five six");
}

#[test]
fn replace_character_preserves_normal_mode_and_grapheme_boundaries() {
    let mut textarea = vim_textarea("a👩‍💻c", /*cursor*/ 1);
    keys(&mut textarea, "rZ");
    assert_eq!(textarea.text(), "aZc");
    assert_eq!(textarea.cursor(), 1);
    assert_eq!(textarea.vim_mode_label(), Some("Normal"));

    keys(&mut textarea, "r");
    assert_eq!(
        textarea.keymap_context(),
        crate::keymap::KeymapContext::Editor
    );
    escape(&mut textarea);
    assert_eq!(textarea.text(), "aZc");

    keys(&mut textarea, "r\n");
    assert_eq!(textarea.text(), "a\nc");
    assert_eq!(textarea.cursor(), 2);

    #[cfg(windows)]
    {
        keys(&mut textarea, "r");
        textarea.input(KeyEvent::new(
            KeyCode::Char('@'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        ));
        assert_eq!(textarea.text(), "a\n@");
    }
}

#[test]
fn replace_mode_overwrites_graphemes_and_appends_at_line_end() {
    let mut textarea = vim_textarea("a👩‍💻c\nnext", /*cursor*/ 1);
    keys(&mut textarea, "RXY!");
    assert_eq!(textarea.text(), "aXY!\nnext");
    assert_eq!(textarea.vim_mode_label(), Some("Replace"));
    assert_eq!(
        textarea.keymap_context(),
        crate::keymap::KeymapContext::Editor
    );

    escape(&mut textarea);
    assert_eq!(
        (textarea.vim_mode_label(), textarea.cursor()),
        (Some("Normal"), 3)
    );

    let mut textarea = vim_textarea("abc", /*cursor*/ 0);
    keys(&mut textarea, "R\nX");
    assert_eq!(textarea.text(), "\nXbc");

    let mut textarea = vim_textarea("abc def", /*cursor*/ 0);
    keys(&mut textarea, "R/?nN");
    assert_eq!(textarea.text(), "/?nNdef");
    escape(&mut textarea);
    keys(&mut textarea, "/def\n");
    assert_eq!(textarea.cursor(), 4);
}

#[test]
fn replace_mode_uses_configured_binding_and_respects_unbinding() {
    let mut textarea = vim_textarea("abc", /*cursor*/ 0);
    let mut keymap = crate::keymap::RuntimeKeymap::defaults();
    std::sync::Arc::make_mut(&mut keymap.vim_normal).enter_replace_mode =
        vec![crate::key_hint::plain(KeyCode::F(2))];
    textarea.set_keymap_bindings(&keymap);
    assert!(std::sync::Arc::ptr_eq(
        &textarea.keymap.vim_normal,
        &keymap.vim_normal,
    ));

    keys(&mut textarea, "R");
    assert_eq!(textarea.vim_mode_label(), Some("Normal"));

    textarea.input(KeyEvent::new(KeyCode::F(2), KeyModifiers::NONE));
    keys(&mut textarea, "X");
    assert_eq!(textarea.text(), "Xbc");

    escape(&mut textarea);
    std::sync::Arc::make_mut(&mut keymap.vim_normal)
        .enter_replace_mode
        .clear();
    assert_eq!(
        textarea.keymap.vim_normal.enter_replace_mode,
        vec![crate::key_hint::plain(KeyCode::F(2))]
    );
    textarea.set_keymap_bindings(&keymap);
    textarea.input(KeyEvent::new(KeyCode::F(2), KeyModifiers::NONE));
    assert_eq!(textarea.vim_mode_label(), Some("Normal"));
}

#[test]
fn replace_mode_backspace_restores_original_text() {
    let mut textarea = vim_textarea("a👩‍💻", /*cursor*/ 0);
    keys(&mut textarea, "RXYZ");
    assert_eq!(textarea.text(), "XYZ");

    let backspace = KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE);
    for expected in ["XY", "X👩‍💻", "a👩‍💻", "a👩‍💻"] {
        textarea.input(backspace);
        assert_eq!(textarea.text(), expected);
    }
    assert_eq!(textarea.cursor(), 0);

    let mut textarea = vim_textarea("abcd", /*cursor*/ 0);
    keys(&mut textarea, "RXY");
    textarea.input(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
    textarea.input(backspace);
    assert_eq!(textarea.text(), "Ycd");

    let mut textarea = vim_textarea("abé", /*cursor*/ 0);
    keys(&mut textarea, "RXY");
    textarea.input(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
    textarea.input(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
    textarea.input(backspace);
    assert_eq!(textarea.text(), "");
    assert_eq!(textarea.vim_mode_label(), Some("Replace"));
}

#[test]
fn replace_mode_preserves_atomic_attachments() {
    for (cursor, command, edited) in [
        (0, "RXY", "X<image><paste>Y"),
        (1, "RX", "a<image><paste>X"),
    ] {
        let mut textarea = vim_textarea("ab", /*cursor*/ 1);
        textarea.insert_element("<image>");
        textarea.insert_element("<paste>");
        textarea.set_cursor(cursor);
        let elements = textarea.text_element_snapshots();
        keys(&mut textarea, command);
        assert_eq!(textarea.text(), edited);
        assert_eq!(textarea.text_element_snapshots(), elements);
        assert!(!textarea.retract_paste_burst(/*start*/ 0));
        for _ in command.chars().skip(/*n*/ 1) {
            textarea.input(KeyEvent::from(KeyCode::Backspace));
        }
        assert_eq!(
            (
                textarea.text(),
                textarea.cursor(),
                textarea.text_element_snapshots(),
            ),
            ("a<image><paste>b", cursor, elements)
        );
        textarea.input(KeyEvent::from(KeyCode::Backspace));
        assert_eq!(
            textarea.text(),
            if cursor == 0 {
                "a<image><paste>b"
            } else {
                "<image><paste>b"
            }
        );
        assert_eq!(textarea.element_payloads(), vec!["<image>", "<paste>"]);
    }
}

#[test]
fn replace_mode_replays_with_dot() {
    let mut textarea = vim_textarea("abc def", /*cursor*/ 0);
    keys(&mut textarea, "Rx\u{301}");
    escape(&mut textarea);
    assert_eq!(textarea.text(), "x\u{301}c def");

    keys(&mut textarea, "w.");
    assert_eq!(textarea.text(), "x\u{301}c x\u{301}f");
    assert_eq!(textarea.vim_mode_label(), Some("Normal"));

    let mut textarea = vim_textarea("abc def", /*cursor*/ 0);
    keys(&mut textarea, "RXY");
    textarea.input(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
    escape(&mut textarea);
    assert_eq!(textarea.text(), "Xbc def");

    keys(&mut textarea, "w.");
    assert_eq!(textarea.text(), "Xbc Xef");
    assert_eq!(textarea.vim_mode_label(), Some("Normal"));
}

#[test]
fn replace_mode_overwrites_explicit_paste() {
    let mut textarea = vim_textarea("abcdef", /*cursor*/ 1);
    keys(&mut textarea, "R");
    textarea.insert_str("XYZ");
    assert_eq!(textarea.text(), "aXYZef");
    escape(&mut textarea);

    keys(&mut textarea, "0.");
    assert_eq!(textarea.text(), "XYZZef");
}

#[test]
fn repeat_replays_delete_replace_and_complete_change() {
    let mut textarea = vim_textarea("alpha beta gamma", /*cursor*/ 0);
    keys(&mut textarea, "dw.");
    assert_eq!(textarea.text(), "gamma");

    let mut textarea = vim_textarea("abc", /*cursor*/ 0);
    keys(&mut textarea, "rXl.");
    assert_eq!(textarea.text(), "XXc");

    let mut textarea = vim_textarea("one two three", /*cursor*/ 0);
    keys(&mut textarea, "cwX");
    escape(&mut textarea);
    keys(&mut textarea, "w.");
    assert_eq!(textarea.text(), "X X three");
    assert_eq!(textarea.vim_mode_label(), Some("Normal"));
}

#[test]
fn repeat_records_pasted_insertions_and_survives_keymap_changes() {
    let mut textarea = vim_textarea("", /*cursor*/ 0);
    keys(&mut textarea, "i");
    textarea.insert_str("foo");
    escape(&mut textarea);
    keys(&mut textarea, ".");
    assert_eq!(textarea.text(), "fofooo");

    let mut textarea = vim_textarea("one two three", /*cursor*/ 0);
    keys(&mut textarea, "dw");
    let mut keymap = crate::keymap::RuntimeKeymap::defaults();
    std::sync::Arc::make_mut(&mut keymap.vim_normal).start_delete_operator =
        vec![crate::key_hint::plain(KeyCode::Char('z'))];
    textarea.set_keymap_bindings(&keymap);
    keys(&mut textarea, ".");
    assert_eq!(textarea.text(), "three");
}

#[test]
fn repeat_aborts_when_change_motion_cannot_start() {
    let mut textarea = vim_textarea("one\ntwo\nthree", /*cursor*/ 0);
    keys(&mut textarea, "cjfoo");
    escape(&mut textarea);
    keys(&mut textarea, "j");
    let original = (textarea.text().to_owned(), textarea.cursor());

    keys(&mut textarea, ".");

    assert_eq!(
        (textarea.text(), textarea.cursor()),
        (original.0.as_str(), original.1)
    );
    assert_eq!(textarea.vim_mode_label(), Some("Normal"));
}

#[test]
fn repeat_distinguishes_insert_mode_deletions_from_noops() {
    let mut textarea = vim_textarea("abcd", /*cursor*/ 3);
    keys(&mut textarea, "i");
    textarea.input(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
    escape(&mut textarea);
    keys(&mut textarea, "l.");
    assert_eq!(textarea.text(), "ad");

    let mut textarea = vim_textarea("abc", /*cursor*/ 0);
    keys(&mut textarea, "xi");
    textarea.input(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
    escape(&mut textarea);
    keys(&mut textarea, ".");
    assert_eq!(textarea.text(), "c");

    let mut textarea = vim_textarea("one two", /*cursor*/ 0);
    keys(&mut textarea, "i");
    textarea.input(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
    keys(&mut textarea, "X");
    escape(&mut textarea);
    keys(&mut textarea, "w.");
    assert_eq!(textarea.text(), "Xone Xtwo");
}

#[test]
fn repeat_omits_ineffective_deletions_before_inserted_text() {
    for (action, cursor, repeat_cursor, expected) in [
        (VimAction::DeleteBackward, 0, 5, "Xone Xtwo\n"),
        (VimAction::DeleteBackwardWord, 0, 5, "Xone Xtwo\n"),
        (VimAction::KillLineStart, 0, 5, "Xone Xtwo\n"),
        (VimAction::DeleteForward, 8, 4, "one Xtwo\nX"),
        (VimAction::DeleteForwardWord, 8, 4, "one Xtwo\nX"),
        (VimAction::KillLineEnd, 8, 4, "one Xtwo\nX"),
        (VimAction::KillLine, 8, 4, "one Xtwo\nX"),
    ] {
        let mut textarea = vim_textarea("one two\n", cursor);
        keys(&mut textarea, "i");
        textarea.apply_vim_insert_action(action.clone());
        keys(&mut textarea, "X");
        escape(&mut textarea);
        textarea.set_cursor(repeat_cursor);

        keys(&mut textarea, ".");

        assert_eq!(textarea.text(), expected, "{action:?}");
    }
}

#[test]
fn repeat_replays_resolved_insert_actions_after_editor_keymap_changes() {
    let mut textarea = vim_textarea("abc", /*cursor*/ 0);
    keys(&mut textarea, "ix");
    textarea.input(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
    keys(&mut textarea, "y");
    escape(&mut textarea);

    let mut keymap = crate::keymap::RuntimeKeymap::defaults();
    std::sync::Arc::make_mut(&mut keymap.editor).move_left =
        vec![crate::key_hint::plain(KeyCode::Char('z'))];
    textarea.set_keymap_bindings(&keymap);
    keys(&mut textarea, ".");

    assert_eq!(textarea.text(), "yxyxabc");
}

#[test]
fn repeat_replays_literal_tab_insertions() {
    let mut textarea = vim_textarea("", /*cursor*/ 0);
    keys(&mut textarea, "i");
    textarea.insert_str("\t");
    escape(&mut textarea);

    keys(&mut textarea, ".");

    assert_eq!(textarea.text(), "\t\t");
}

#[test]
fn repeat_replays_literal_newlines_with_custom_editor_bindings() {
    let mut textarea = vim_textarea("", /*cursor*/ 0);
    std::sync::Arc::make_mut(&mut textarea.keymap.editor).insert_newline =
        vec![crate::key_hint::plain(KeyCode::Char('n'))];
    keys(&mut textarea, "i");
    textarea.insert_str("\n");
    escape(&mut textarea);

    keys(&mut textarea, ".");

    assert_eq!(textarea.text(), "\n\n");
}

#[test]
fn repeat_uses_configured_binding_and_supports_unbinding() {
    let mut textarea = vim_textarea("one two three", /*cursor*/ 0);
    let mut keymap = crate::keymap::RuntimeKeymap::defaults();
    std::sync::Arc::make_mut(&mut keymap.vim_normal).repeat_last_change =
        vec![crate::key_hint::plain(KeyCode::Char('z'))];
    textarea.set_keymap_bindings(&keymap);

    keys(&mut textarea, "dwz");
    assert_eq!(textarea.text(), "three");

    std::sync::Arc::make_mut(&mut keymap.vim_normal)
        .repeat_last_change
        .clear();
    textarea.set_keymap_bindings(&keymap);
    keys(&mut textarea, "z");
    assert_eq!(textarea.text(), "three");
}

#[test]
fn replacing_the_buffer_discards_incomplete_dot_repeat_history() {
    let mut textarea = vim_textarea("", /*cursor*/ 0);
    keys(&mut textarea, "iold");
    textarea.set_text_clearing_elements("");
    textarea.enter_vim_normal_mode();

    keys(&mut textarea, "iX");
    escape(&mut textarea);
    keys(&mut textarea, ".");

    assert_eq!(textarea.text(), "XX");
}

#[test]
fn replace_character_uses_configured_binding_and_supports_unbinding() {
    let mut textarea = vim_textarea("abc", /*cursor*/ 0);
    let mut keymap = crate::keymap::RuntimeKeymap::defaults();
    std::sync::Arc::make_mut(&mut keymap.vim_normal).replace_char =
        vec![crate::key_hint::plain(KeyCode::Char('z'))];
    textarea.set_keymap_bindings(&keymap);

    keys(&mut textarea, "zQ");
    assert_eq!(textarea.text(), "Qbc");

    std::sync::Arc::make_mut(&mut keymap.vim_normal)
        .replace_char
        .clear();
    textarea.set_keymap_bindings(&keymap);
    keys(&mut textarea, "zR");
    assert_eq!(textarea.text(), "Qbc");
}

#[test]
fn change_accepts_word_line_and_repeated_operator_motions() {
    let mut textarea = vim_textarea("hello world\nnext", /*cursor*/ 0);
    keys(&mut textarea, "cw");
    assert_eq!(textarea.text(), " world\nnext");
    assert_eq!(textarea.vim_mode_label(), Some("Insert"));

    let mut textarea = vim_textarea("hello world\nnext", /*cursor*/ 1);
    keys(&mut textarea, "c$");
    assert_eq!(textarea.text(), "h\nnext");
    assert_eq!(textarea.vim_mode_label(), Some("Insert"));

    let mut textarea = vim_textarea("first\nsecond\nthird", /*cursor*/ 8);
    keys(&mut textarea, "cc");
    assert_eq!(textarea.text(), "first\n\nthird");
    assert_eq!(textarea.cursor(), "first\n".len());
    keys(&mut textarea, "X");
    escape(&mut textarea);
    keys(&mut textarea, "p");
    assert_eq!(textarea.text(), "first\nX\nsecond\nthird");

    for (text, cursor, command, expected) in [
        ("a b", 0, "cw", " b"),
        ("\nnext", 0, "cw", "\nnext"),
        ("one\ntwo\nthree", 0, "cj", "\nthree"),
        ("one\ntwo\nthree", 8, "ck", "one\n"),
        ("one\ntwo\n", 8, "ck", "one\n"),
        ("\nnext", 0, "c$", "\nnext"),
    ] {
        let mut textarea = vim_textarea(text, cursor);
        keys(&mut textarea, command);
        assert_eq!(textarea.text(), expected);
        assert_eq!(textarea.vim_mode_label(), Some("Insert"));
    }
    for (cursor, command) in [(0, "ck"), (4, "cj")] {
        let mut textarea = vim_textarea("one\ntwo", cursor);
        keys(&mut textarea, command);
        assert_eq!(
            (textarea.text(), textarea.vim_mode_label()),
            ("one\ntwo", Some("Normal"))
        );
    }

    let mut textarea = vim_textarea("hello world", /*cursor*/ 0);
    textarea.keymap.vim_operator.motion_word_forward =
        vec![crate::key_hint::plain(KeyCode::Char('c'))];
    keys(&mut textarea, "cc");
    assert_eq!(textarea.text(), " world");
}

#[test]
fn character_find_is_line_local_and_works_as_operator_motion() {
    let mut textarea = vim_textarea("alpha beta\nbeta", /*cursor*/ 0);
    keys(&mut textarea, "fb");
    assert_eq!(textarea.cursor(), "alpha ".len());
    keys(&mut textarea, "Fa");
    assert_eq!(textarea.cursor(), "alpha".len() - 1);
    keys(&mut textarea, "fz");
    assert_eq!(textarea.cursor(), "alpha".len() - 1);

    for (motion, cursor, destination, range) in [
        ("fr", 0, 3, 0..4),
        ("tr", 0, 2, 0..3),
        ("Fb", 3, 1, 1..3),
        ("Tb", 3, 2, 2..3),
    ] {
        let text = "abcrdef";
        let mut textarea = vim_textarea(text, cursor);
        keys(&mut textarea, motion);
        assert_eq!((textarea.text(), textarea.cursor()), (text, destination));
        for operator in ['c', 'd', 'y'] {
            let mut textarea = vim_textarea(text, cursor);
            keys(&mut textarea, &format!("{operator}{motion}"));
            let expected = if operator == 'y' {
                text.to_owned()
            } else {
                format!("{}{}", &text[..range.start], &text[range.end..])
            };
            let mode = if operator == 'c' { "Insert" } else { "Normal" };
            assert_eq!(
                (
                    textarea.text(),
                    textarea.cursor(),
                    textarea.vim_mode_label(),
                    textarea.kill_buffer.as_str()
                ),
                (
                    expected.as_str(),
                    range.start,
                    Some(mode),
                    &text[range.clone()]
                ),
                "{operator}{motion}",
            );
        }
    }

    let mut textarea = vim_textarea("\nabc", /*cursor*/ 0);
    keys(&mut textarea, "fx");
    assert_eq!(textarea.text(), "\nabc");
    assert_eq!(textarea.cursor(), 0);
}

#[test]
fn find_and_till_handle_missing_cancelled_and_adjacent_targets() {
    for motion in ['f', 'F', 't', 'T'] {
        for operator in ["", "c", "d", "y"] {
            let mut textarea = vim_textarea("abc\nz", /*cursor*/ 1);
            keys(&mut textarea, &format!("{operator}{motion}z"));
            assert_eq!(
                (
                    textarea.text(),
                    textarea.cursor(),
                    textarea.vim_mode_label()
                ),
                ("abc\nz", 1, Some("Normal"))
            );
            keys(&mut textarea, &format!("{operator}{motion}"));
            escape(&mut textarea);
            assert!(!textarea.is_vim_operator_pending());
        }
    }
    for (cursor, command, expected) in [(0, "ctb", "bc"), (2, "cTb", "abc")] {
        let mut textarea = vim_textarea("abc", cursor);
        keys(&mut textarea, command);
        assert_eq!(
            (textarea.text(), textarea.vim_mode_label()),
            (expected, Some("Insert"))
        );
    }
}

#[test]
fn dot_repeat_replays_character_find_and_buffer_jump_operators() {
    let mut textarea = vim_textarea("one:two:three", /*cursor*/ 0);
    keys(&mut textarea, "df:.");
    assert_eq!(textarea.text(), "three");

    for (cursor, command, repeat, expected) in [
        (0, "cfrX", "w.", "X X"),
        (0, "ctrX", "w.", "Xr Xr"),
        (3, "cFbX", concat!("w", "lll."), "aXr aXr"),
        (3, "cTbX", concat!("w", "lll."), "abXr abXr"),
    ] {
        let mut textarea = vim_textarea("abcr abcr", cursor);
        keys(&mut textarea, command);
        escape(&mut textarea);
        keys(&mut textarea, repeat);
        assert_eq!(
            (textarea.text(), textarea.vim_mode_label()),
            (expected, Some("Normal"))
        );
    }

    let mut textarea = vim_textarea("one\ntwo\nthree\nfour\nfive", "one\n".len());
    keys(&mut textarea, "dggj.");
    assert_eq!(textarea.text(), "five");
}

#[test]
fn character_find_never_splits_extended_graphemes() {
    let mut textarea = vim_textarea("a👩‍💻z", /*cursor*/ 0);
    keys(&mut textarea, "f💻");
    assert_eq!(textarea.cursor(), 0);
    keys(&mut textarea, "f👩rX");
    assert_eq!(textarea.text(), "aXz");
    for (text, command, expected, cursor) in [
        ("a👩‍💻r", "tr", "a👩‍💻r", 1),
        ("aहिr", "tr", "aहिr", 1),
        ("aहिr", "dfह", "r", 0),
    ] {
        let mut textarea = vim_textarea(text, /*cursor*/ 0);
        keys(&mut textarea, command);
        assert_eq!((textarea.text(), textarea.cursor()), (expected, cursor));
    }
    let mut textarea = vim_textarea("a", /*cursor*/ 0);
    textarea.set_cursor(/*pos*/ 1);
    textarea.insert_element("[image]");
    textarea.insert_str("r");
    textarea.set_cursor(/*pos*/ 0);
    keys(&mut textarea, "t]");
    assert_eq!(textarea.cursor(), 0);
    keys(&mut textarea, "tr");
    assert_eq!(textarea.cursor(), 1);
    textarea.set_cursor(/*pos*/ 0);
    keys(&mut textarea, "ctr");
    assert_eq!((textarea.text(), textarea.elements.len()), ("r", 0));

    let prefix = "earlier line\na";
    for (command, cursor) in [("Fa", prefix.len() - 1), ("Ta", prefix.len())] {
        let mut textarea = vim_textarea(prefix, /*cursor*/ 0);
        textarea.set_cursor(prefix.len());
        textarea.insert_element("[aaaa]");
        textarea.insert_str("z");
        textarea.set_cursor(textarea.text().len() - 1);
        keys(&mut textarea, command);
        assert_eq!(
            (textarea.text(), textarea.cursor()),
            ("earlier line\na[aaaa]z", cursor)
        );
    }
}

#[test]
fn character_find_and_operator_motion_use_configured_bindings() {
    let mut keymap = crate::keymap::RuntimeKeymap::defaults();
    std::sync::Arc::make_mut(&mut keymap.vim_normal).find_forward =
        vec![crate::key_hint::plain(KeyCode::Char('z'))];
    keymap.vim_operator.motion_find_forward = vec![crate::key_hint::plain(KeyCode::Char('z'))];
    std::sync::Arc::make_mut(&mut keymap.vim_normal).till_forward =
        vec![crate::key_hint::plain(KeyCode::Char('q'))];
    keymap.vim_operator.motion_till_forward = vec![crate::key_hint::plain(KeyCode::Char('q'))];
    for (motion, cursor, expected) in [("zb", 6, "eta gamma"), ("qb", 5, "beta gamma")] {
        let mut textarea = vim_textarea("alpha beta gamma", /*cursor*/ 0);
        textarea.set_keymap_bindings(&keymap);
        keys(&mut textarea, motion);
        assert_eq!(textarea.cursor(), cursor);
        textarea.set_cursor(/*pos*/ 0);
        keys(&mut textarea, &format!("d{motion}"));
        assert_eq!(textarea.text(), expected);
    }
}

#[test]
fn uppercase_commands_accept_shift_only_terminal_events() {
    let mut textarea = vim_textarea("alpha\nbeta", /*cursor*/ 0);
    textarea.input(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::SHIFT));
    assert_eq!(textarea.cursor(), "alpha\n".len());

    textarea.set_cursor("alpha\nbe".len());
    textarea.input(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::SHIFT));
    keys(&mut textarea, "b");
    assert_eq!(textarea.cursor(), "alpha\n".len());
    textarea.set_cursor("alpha\nbe".len());
    textarea.input(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::SHIFT));
    keys(&mut textarea, "b");
    assert_eq!(textarea.cursor(), "alpha\nb".len());
}

#[test]
fn buffer_jumps_target_first_non_blank_and_support_operators() {
    let mut textarea = vim_textarea("  first\n  second\n  third", /*cursor*/ 2);
    keys(&mut textarea, "G");
    assert_eq!(textarea.cursor(), "  first\n  second\n  ".len());
    keys(&mut textarea, "gg");
    assert_eq!(textarea.cursor(), 2);

    let mut textarea = vim_textarea("first\nsecond\nthird", "first\n".len());
    keys(&mut textarea, "dG");
    assert_eq!(textarea.text(), "first\n");

    let mut textarea = vim_textarea("first\nsecond\nthird", "first\n".len());
    keys(&mut textarea, "dgg");
    assert_eq!(textarea.text(), "third");

    let mut textarea = vim_textarea("one\ntwo\nthree\nfour", "one\n".len());
    keys(&mut textarea, "dggp");
    assert_eq!(textarea.text(), "three\none\ntwo\nfour");

    let mut textarea = vim_textarea("one\ntwo\nthree", "one\n".len());
    keys(&mut textarea, "yGp");
    assert_eq!(textarea.text(), "one\ntwo\ntwo\nthree\nthree");

    let mut textarea = vim_textarea("one\ntwo\nthree", "one\n".len());
    keys(&mut textarea, "cG");
    assert_eq!(textarea.vim_mode_label(), Some("Insert"));
}

#[test]
fn pending_replacement_owns_escape_before_turn_interruption() {
    let mut textarea = vim_textarea("alpha", /*cursor*/ 0);
    let escape = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    assert!(!textarea.should_handle_vim_insert_escape(escape));

    keys(&mut textarea, "r");
    assert!(textarea.should_handle_vim_insert_escape(escape));
    textarea.input(escape);
    assert!(!textarea.should_handle_vim_insert_escape(escape));
    assert_eq!(textarea.text(), "alpha");
}

#[test]
fn editor_commands_have_visual_snapshot_coverage() {
    let mut textarea = vim_textarea("alpha beta\ngamma delta", /*cursor*/ 0);
    let mut states = Vec::new();
    for command in ["rZ", "~", "cw"] {
        keys(&mut textarea, command);
        states.push(format!(
            "{command}: {}\n{}^",
            textarea.text().replace('\n', "\\n"),
            " ".repeat(command.len() + 2 + textarea.cursor())
        ));
    }
    insta::assert_snapshot!(states.join("\n\n"), @r###"
    rZ: Zlpha beta\ngamma delta
        ^

    ~: zlpha beta\ngamma delta
        ^

    cw: z beta\ngamma delta
         ^
    "###);
}

#[test]
fn dot_repeat_has_visual_snapshot_coverage() {
    let mut textarea = vim_textarea("alpha beta\ngamma delta", /*cursor*/ 0);
    let mut states = Vec::new();
    for command in ["dw", "."] {
        keys(&mut textarea, command);
        states.push(format!(
            "{command}: {}\n{}^",
            textarea.text().replace('\n', "\\n"),
            " ".repeat(textarea.cursor())
        ));
    }
    insta::assert_snapshot!(states.join("\n\n"), @r###"
    dw: beta\ngamma delta
    ^

    .: gamma delta
    ^
    "###);
}

#[test]
fn find_and_navigation_have_visual_snapshot_coverage() {
    let mut textarea = vim_textarea("alpha beta\ngamma delta", /*cursor*/ 0);
    let mut states = Vec::new();
    for command in ["tb", "fb", "Ta", "Fa", "G", "gg"] {
        keys(&mut textarea, command);
        states.push(format!(
            "{command}: {}\n{}^",
            textarea.text().replace('\n', "\\n"),
            " ".repeat(textarea.cursor())
        ));
    }
    insta::assert_snapshot!(states.join("\n\n"), @r###"
    tb: alpha beta\ngamma delta
         ^

    fb: alpha beta\ngamma delta
          ^

    Ta: alpha beta\ngamma delta
         ^

    Fa: alpha beta\ngamma delta
        ^

    G: alpha beta\ngamma delta
               ^

    gg: alpha beta\ngamma delta
    ^
    "###);
}

#[test]
fn search_motions_compose_with_operators_and_repeat() {
    for (commands, text, cursor, mode) in [
        ("/b\n", "a b c b d b", 2, "Normal"),
        ("/b\nn", "a b c b d b", 6, "Normal"),
        ("/b\nnN", "a b c b d b", 2, "Normal"),
        ("/b\nnnn", "a b c b d b", 2, "Normal"),
        ("?b\n", "a b c b d b", 10, "Normal"),
        ("?b\nn", "a b c b d b", 6, "Normal"),
        ("?b\nN", "a b c b d b", 2, "Normal"),
        ("d/b\n", "b c b d b", 0, "Normal"),
        ("c/b\n", "b c b d b", 0, "Insert"),
        ("y/b\np", "aa  b c b d b", 3, "Normal"),
        ("/b\ndn", "a b d b", 2, "Normal"),
        ("?b\ndN", "a b", 2, "Normal"),
        ("?b\nd?b\n", "a b c b", 6, "Normal"),
        ("?b\ny?b\n", "a b c b d b", 6, "Normal"),
        ("d/missing\n", "a b c b d b", 0, "Normal"),
        ("/b\nc?missing\x1bn", "a b c b d b", 6, "Normal"),
        ("c/b\nX\x1bl.", "XXb d b", 1, "Normal"),
    ] {
        let mut area = vim_textarea("a b c b d b", /*cursor*/ 0);
        keys(&mut area, commands);
        assert_eq!(
            (area.text(), area.cursor(), area.vim_mode_label()),
            (text, cursor, Some(mode)),
            "{commands:?}"
        );
    }
    for (cursor, commands, expected) in [
        (1, "d/xyz\n", "a\nxyz"),
        (0, "d/xyz\n", "xyz"),
        (0, "c/xyz\nQ\x1b", "Q\nxyz"),
        (1, "c/xyz\nQ\x1b", "aQ\nxyz"),
        (0, "y/xyz\np", "abc\nabc\nxyz"),
    ] {
        let mut area = vim_textarea("abc\nxyz", cursor);
        keys(&mut area, commands);
        assert_eq!(area.text(), expected, "{commands:?}");
    }
}

#[test]
fn search_and_toggle_case_preserve_elements_and_graphemes() {
    let mut area = vim_textarea("é e\u{301}\n", /*cursor*/ 0);
    area.insert_element("[photo.png]");
    keys(&mut area, "/photo\n");
    assert_eq!(area.cursor(), "[photo.png]".len());
    keys(&mut area, "/\u{301}\n");
    assert_eq!(area.cursor(), "[photo.png]".len());
    keys(&mut area, "/e\u{301}\n");
    assert_eq!(area.cursor(), "[photo.png]é ".len());
    let elements = area.text_element_snapshots();
    keys(&mut area, "04");
    area.input(KeyEvent::new(KeyCode::Char('~'), KeyModifiers::SHIFT));
    assert_eq!(area.text(), "[photo.png]É E\u{301}\n");
    assert_eq!(area.text_element_snapshots(), elements);
}

#[test]
fn yank_capture_debug_redacts_register_contents() {
    let mut textarea = vim_textarea("private-register-marker", /*cursor*/ 0);
    keys(&mut textarea, "y$");
    let action = VimAction::Yank(std::sync::Arc::new(textarea.register_snapshot()));
    assert!(!format!("{action:?}").contains("private-register-marker"));
}

#[test]
fn linewise_delete_put_restores_a_single_line() {
    for text in ["testing", "testing   ", "👩‍💻 café"] {
        let mut textarea = vim_textarea(text, /*cursor*/ 0);
        keys(&mut textarea, "ddp");
        assert_eq!((textarea.text(), textarea.cursor()), (text, 0));
    }
}

#[test]
fn linewise_put_only_fills_completely_empty_drafts() {
    for (destination, cursor, expected, expected_cursor) in [
        ("", 0, "saved", 0),
        (" ", 0, " \nsaved", 2),
        ("\n", 0, "\nsaved\n", 1),
        ("left\n\nright", 5, "left\n\nsaved\nright", 6),
    ] {
        let mut textarea = vim_textarea("saved\nother", /*cursor*/ 0);
        keys(&mut textarea, "yy");
        textarea.set_text_clearing_elements(destination);
        textarea.set_cursor(cursor);
        keys(&mut textarea, "p");
        assert_eq!(
            (textarea.text(), textarea.cursor()),
            (expected, expected_cursor)
        );
    }
}

#[test]
fn paste_before_respects_register_kind_and_cursor_boundaries() {
    for (source, yank, destination, cursor, expected, expected_cursor) in [
        ("xy", "y$", "abc", 1, "axybc", 2),
        ("e\u{301}", "y$", "abc", 0, "e\u{301}abc", 0),
        ("xy\nzz!", "2yy", "abc", 1, "xy\nzz!\nabc", 0),
        ("  thing", "yy", "abc", 1, "  thing\nabc", 2),
        ("\téclair", "yy", "abc", 1, "\téclair\nabc", 1),
        ("  thing", "yy", "", 0, "  thing", 2),
        ("   ", "yy", "abc", 1, "   \nabc", 2),
        ("\nother", "yy", "abc", 1, "\nabc", 0),
        ("saved\nother", "yy", "", 0, "saved", 0),
        ("saved\nother", "yy", " ", 0, "saved\n ", 0),
        ("saved\nother", "yy", "\n", 0, "saved\n\n", 0),
        ("saved", "yy", "first\nlast", 7, "first\nsaved\nlast", 6),
        (
            "saved\nother",
            "yy",
            "left\n\nright",
            5,
            "left\nsaved\n\nright",
            5,
        ),
    ] {
        let mut textarea = vim_textarea(source, /*cursor*/ 0);
        keys(&mut textarea, yank);
        textarea.set_text_clearing_elements(destination);
        textarea.set_cursor(cursor);
        keys(&mut textarea, "P");
        assert_eq!(
            (textarea.text(), textarea.cursor()),
            (expected, expected_cursor)
        );
    }
    let mut textarea = vim_textarea("xy\nzz!", /*cursor*/ 0);
    keys(&mut textarea, "y/!\n");
    textarea.set_text_clearing_elements("abc");
    textarea.set_cursor(/*pos*/ 1);
    keys(&mut textarea, "P");
    assert_eq!((textarea.text(), textarea.cursor()), ("axy\nzzbc", 1));
}

#[test]
fn linewise_paste_before_places_following_delete_on_first_non_blank() {
    let mut textarea = vim_textarea("  thing", /*cursor*/ 0);
    keys(&mut textarea, "yyPx");
    assert_eq!((textarea.text(), textarea.cursor()), ("  hing\n  thing", 2));

    let mut textarea = vim_textarea("  ", /*cursor*/ 2);
    textarea.insert_element("<image>");
    textarea.set_cursor(/*pos*/ 0);
    keys(&mut textarea, "yyPx");
    assert_eq!(
        (textarea.text(), textarea.element_payloads()),
        ("  \n  <image>", vec!["<image>".to_owned()])
    );
}

#[test]
fn linewise_paste_before_renders_cursor_after_indentation() {
    use super::super::TextAreaState;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::layout::Rect;
    use ratatui::widgets::StatefulWidgetRef;

    let mut textarea = vim_textarea("  thing", /*cursor*/ 0);
    keys(&mut textarea, "yy");
    textarea.set_text_clearing_elements("abc");
    keys(&mut textarea, "P");
    let area = Rect::new(0, 0, /*width*/ 8, /*height*/ 2);
    let mut terminal = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
    let mut state = TextAreaState::default();
    terminal
        .draw(|frame| {
            StatefulWidgetRef::render_ref(
                &(&textarea),
                frame.area(),
                frame.buffer_mut(),
                &mut state,
            );
        })
        .unwrap();
    insta::assert_snapshot!(
        format!("cursor: {:?}\n{}", textarea.cursor_pos(area), terminal.backend()),
        @r###"
    cursor: Some((2, 0))
    "  thing "
    "abc     "
    "###
    );
}

#[test]
fn backward_delete_and_substitute_line_reuse_counted_semantic_edits() {
    for (text, cursor, command, expected, expected_cursor) in [
        ("abc\ndef", 4, "X", "abc\ndef", 4),
        ("abc\ndef", 4, "dh", "abc\ndef", 4),
        ("abc\ndef", 5, "9X", "abc\nef", 4),
        ("a👩‍💻b", "a👩‍💻".len(), "X", "ab", 1),
        ("abc\ndef", 1, "Snew\x1b", "new\ndef", 2),
        ("abc\ndef\nghi", 1, "2Snew\x1b", "new\nghi", 2),
        ("abc\ndef", 1, "Xj0.", "bc\ndef", 3),
        ("abc\ndef", 1, "Snew\x1bj.", "new\nnew", 6),
    ] {
        let mut textarea = vim_textarea(text, cursor);
        keys(&mut textarea, command);
        assert_eq!(
            (textarea.text(), textarea.cursor()),
            (expected, expected_cursor),
            "{command}"
        );
    }
}

#[test]
fn paste_before_and_uppercase_aliases_support_remapping_and_unbinding() {
    let mut textarea = vim_textarea("abc", /*cursor*/ 1);
    let mut keymap = RuntimeKeymap::defaults();
    std::sync::Arc::make_mut(&mut keymap.vim_normal).paste_before =
        vec![crate::key_hint::plain(KeyCode::Char('z'))];
    std::sync::Arc::make_mut(&mut keymap.vim_normal).delete_char_backward =
        vec![crate::key_hint::plain(KeyCode::Char('q'))];
    std::sync::Arc::make_mut(&mut keymap.vim_normal).substitute_line =
        vec![crate::key_hint::plain(KeyCode::Char('v'))];
    textarea.set_keymap_bindings(&keymap);
    keys(&mut textarea, "qz");
    assert_eq!((textarea.text(), textarea.cursor()), ("abc", 0));
    keys(&mut textarea, "vnew\x1b");
    assert_eq!(textarea.text(), "new");
    std::sync::Arc::make_mut(&mut keymap.vim_normal)
        .paste_before
        .clear();
    std::sync::Arc::make_mut(&mut keymap.vim_normal)
        .delete_char_backward
        .clear();
    std::sync::Arc::make_mut(&mut keymap.vim_normal)
        .substitute_line
        .clear();
    textarea.set_keymap_bindings(&keymap);
    keys(&mut textarea, "zqvPXS");
    assert_eq!((textarea.text(), textarea.cursor()), ("new", 2));
}

#[test]
fn linewise_register_preserves_selected_final_empty_lines() {
    for (source, cursor, command, register) in [
        ("a\n", 0, "yy", "a\n"),
        ("a\n", 0, "yyGdd", "a\n"),
        ("a\n", 0, "yyGyj", "a\n"),
        ("a\n", 0, "dd2cc\x1b", "a\n"),
        ("a\n", 0, "2yy", "a\n\n"),
        ("a\n", 0, "2dd", "a\n\n"),
        ("a\n", 0, "2cc\x1b", "a\n\n"),
        ("a\n", 0, "yj", "a\n\n"),
        ("a\n", 0, "dj", "a\n\n"),
        ("a\n", 0, "cj\x1b", "a\n\n"),
        ("a\n", 2, "yk", "a\n\n"),
        ("a\n", 2, "ygg", "a\n\n"),
        ("a\n", 0, "yG", "a\n\n"),
        ("a\n", 2, "yy", "\n"),
        ("", 0, "yy", "\n"),
        ("a\n\n", 0, "2yy", "a\n\n"),
        ("a\n\n", 0, "3yy", "a\n\n\n"),
    ] {
        for (destination, paste, expected) in [
            ("", "p", register.strip_suffix('\n').unwrap().to_owned()),
            ("", "P", register.strip_suffix('\n').unwrap().to_owned()),
            (
                "z",
                "p",
                format!("z\n{}", register.strip_suffix('\n').unwrap()),
            ),
            ("z", "P", format!("{register}z")),
            ("z\nlast", "p", format!("z\n{register}last")),
        ] {
            let mut textarea = vim_textarea(source, cursor);
            keys(&mut textarea, command);
            assert_eq!(textarea.kill_buffer, register, "{source:?} {command}");
            textarea.set_text_clearing_elements(destination);
            textarea.set_cursor(/*pos*/ 0);
            keys(&mut textarea, paste);
            assert_eq!(textarea.text(), expected, "{source:?} {command} {paste}");
        }
    }
}

#[test]
fn linewise_final_empty_capture_keeps_rich_ranges_and_clears_empty_register() {
    let mut textarea = vim_textarea("", /*cursor*/ 0);
    textarea.insert_element("<image>");
    textarea.insert_str("\n");
    textarea.set_cursor(/*pos*/ 0);
    keys(&mut textarea, "2yy");
    assert_eq!(textarea.kill_buffer, "<image>\n\n");
    textarea.set_text_clearing_elements("z");
    keys(&mut textarea, "p");
    assert_eq!(
        (textarea.text(), textarea.element_payloads()),
        ("z\n<image>\n", vec!["<image>".to_owned()])
    );
    textarea.set_cursor(textarea.text().len());
    keys(&mut textarea, "yy");
    assert_eq!(textarea.kill_buffer, "\n");
    assert!(textarea.register_elements.elements.is_empty());
}

#[test]
fn linewise_paste_renders_selected_final_empty_line() {
    use super::super::TextAreaState;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::layout::Rect;
    use ratatui::widgets::StatefulWidgetRef;

    let mut textarea = vim_textarea("a\n", /*cursor*/ 0);
    keys(&mut textarea, "2yyP");
    let area = Rect::new(0, 0, /*width*/ 3, /*height*/ 4);
    let mut terminal = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
    let mut state = TextAreaState::default();
    terminal
        .draw(|frame| {
            StatefulWidgetRef::render_ref(
                &(&textarea),
                frame.area(),
                frame.buffer_mut(),
                &mut state,
            );
        })
        .unwrap();
    insta::assert_snapshot!(terminal.backend(), @r###"
    "a  "
    "   "
    "a  "
    "   "
    "###);
}
