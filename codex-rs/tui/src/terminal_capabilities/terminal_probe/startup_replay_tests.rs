#![cfg(test)]

use super::MAX_REPLAYED_OSC_BYTES;
use super::parse_startup_input;
#[cfg(unix)]
use super::pending_color_replies;
use pretty_assertions::assert_eq;

fn startup_replay_input(input: &[u8]) -> Vec<u8> {
    parse_startup_input(
        input, /*probe_kitty_graphics*/ false, /*probe_bidi*/ false,
    )
    .replay
}

#[test]
fn startup_replay_bounds_oversized_osc_without_exposing_its_payload() {
    let mut input = b"typed\x1b]10;".to_vec();
    input.extend(std::iter::repeat_n(b'x', MAX_REPLAYED_OSC_BYTES));
    input.extend_from_slice(b"1\r");

    assert_eq!(
        startup_replay_input(&input),
        input[..b"typed".len() + MAX_REPLAYED_OSC_BYTES]
    );

    input.push(b'\x07');
    input.extend_from_slice(b"suffix");
    assert_eq!(startup_replay_input(&input), b"typedsuffix");
    assert_eq!(
        startup_replay_input(b"typed\x1b]10;partial\x1b"),
        b"typed\x1b]10;partial\x1b"
    );
}

#[test]
fn startup_replay_preserves_osc_looking_bracketed_paste() {
    let mut input = b"prefix\x1b[200~\x1b]10;".to_vec();
    input.extend(std::iter::repeat_n(b'x', 2_048));
    input.extend_from_slice(b"\x1b[201~suffix");

    assert_eq!(startup_replay_input(&input), input);
}

#[test]
fn startup_replay_omits_terminal_color_replies_interleaved_with_bracketed_paste() {
    let input = b"prefix\x1b[200~hello\x1b]10;rgb:eeee/eeee/eeee\x07 \
        \x1b]11;rgb:1111/1111/1111\x1b\\world\x1b[201~suffix";

    let parsed = parse_startup_input(
        input, /*probe_kitty_graphics*/ false, /*probe_bidi*/ false,
    );
    assert_eq!(parsed.replay, b"prefix\x1b[200~hello world\x1b[201~suffix");
    assert!(!parsed.pending_color_replies.foreground);
    assert!(!parsed.pending_color_replies.background);

    let unfinished_paste = b"\x1b[200~hello\x1b]10;rgb:eeee/eeee/eeee\x07 world";
    let parsed = parse_startup_input(
        unfinished_paste,
        /*probe_kitty_graphics*/ false,
        /*probe_bidi*/ false,
    );
    assert_eq!(parsed.replay, b"\x1b[200~hello world");
    assert!(!parsed.pending_color_replies.foreground);
    assert!(parsed.pending_color_replies.background);

    let unrelated_osc = b"\x1b[200~\x1b]52;preserve me\x07\x1b[201~";
    let parsed = parse_startup_input(
        unrelated_osc,
        /*probe_kitty_graphics*/ false,
        /*probe_bidi*/ false,
    );
    assert_eq!(parsed.replay, unrelated_osc);
    assert!(parsed.pending_color_replies.foreground);
    assert!(parsed.pending_color_replies.background);

    let response_after_paste = b"\x1b[200~\x1b]10;unfinished\x1b[201~suffix\x07";
    assert_eq!(
        startup_replay_input(response_after_paste),
        response_after_paste
    );
}

#[test]
fn herdr_graphics_reply_selects_previews_without_replaying_the_response_as_keys() {
    let paste = b"\x1b[200~\x1b_Gi=31;OK\x1b\\\x1b[201~";
    for (reply, expected) in [
        (b"\x1b_Gi=31;OK\x1b\\".as_slice(), true),
        (b"\x1b_Gi=31;EINVAL: unsupported\x1b\\", false),
        (b"", false),
    ] {
        let input = [paste.as_slice(), reply, b"typed"].concat();
        let parsed = parse_startup_input(
            &input, /*probe_kitty_graphics*/ true, /*probe_bidi*/ false,
        );
        assert_eq!(
            (parsed.replay, parsed.kitty_graphics, parsed.implicit_bidi),
            ([paste.as_slice(), b"typed"].concat(), expected, None)
        );
    }
}

#[test]
fn bidi_replies_interleaved_with_paste_are_consumed_only_when_queried() {
    for (mode, implicit) in [
        (0, None),
        (1, Some(true)),
        (2, Some(false)),
        (3, Some(true)),
        (4, Some(false)),
    ] {
        let input = format!("typed\x1b[200~a\x1b[8;{mode}$yb\x1b[201~").into_bytes();
        let parsed = parse_startup_input(
            &input, /*probe_kitty_graphics*/ false, /*probe_bidi*/ true,
        );
        assert_eq!(
            (parsed.replay, parsed.kitty_graphics, parsed.implicit_bidi),
            (b"typed\x1b[200~ab\x1b[201~".to_vec(), false, implicit)
        );
        assert_eq!(startup_replay_input(&input), input);
    }
}

#[cfg(unix)]
#[test]
fn pending_color_tracks_each_complete_slot_without_requiring_rgb() {
    let pending = pending_color_replies(b"\x1b]10;unsupported\x07\x1b]11;");
    assert!(!pending.foreground);
    assert!(pending.background);
    let pending = pending_color_replies(b"\x1b]11;unsupported\x1b\\");
    assert!(pending.foreground);
    assert!(!pending.background);
}

#[cfg(unix)]
#[test]
fn pending_color_interrupted_reply_does_not_consume_the_next_frame() {
    let pending = pending_color_replies(b"\x1b]10;partial\x1b]11;unsupported\x07");
    assert!(pending.foreground);
    assert!(!pending.background);
    let pending = pending_color_replies(b"\x1b]10;partial\x1b[200~\x1b]11;text\x07\x1b[201~");
    assert!(pending.foreground);
    assert!(pending.background);
}

#[cfg(unix)]
#[test]
fn pending_color_paste_and_interrupted_replies_stay_pending() {
    for input in [
        b"\x1b[200~\x1b]10;rgb:1111/2222/3333\x07\x1b]11;x\x07\x1b[201~".as_slice(),
        b"\x1b]10;rgb:1111\x1bX",
    ] {
        let pending = pending_color_replies(input);
        assert!(pending.foreground);
        assert!(pending.background);
    }
}
