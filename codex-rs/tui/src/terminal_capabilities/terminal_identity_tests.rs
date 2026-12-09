//! Cover observed terminal signatures, fragmented replies, and pasted lookalikes.

use super::inline_screen_for;
use super::requires_inline_screen;
use pretty_assertions::assert_eq;

#[test]
fn distinguishes_the_native_terminal_replies() {
    for (primary, secondary, expected) in [
        ("1;2", "1;95;0", true),
        ("61;1;21;22", "61;7600;1", true),
        ("61;1;21;22", "61;7800;1", false),
        ("1;2", "61;7600;1", false),
        ("62;22;52", "1;10;0", false),
        ("64;1;2;4;6;17;18;21;22;52", "64;2500;0", false),
        ("62;52;", "1;4000;46", false),
        ("65;4;6;18;22", "1;277;0", false),
        ("6", "0;2600;1", false),
        ("1;2", "0;95;0", false),
        ("6", "1;95;0", false),
        ("1;2", "1;95;00", false),
        ("1;2", "1;95;1", false),
    ] {
        let primary = format!("\x1b[?{primary}c");
        let secondary = format!("\x1b[>{secondary}c");
        for input in [
            format!("{primary}{secondary}"),
            format!("{secondary}{primary}"),
        ] {
            assert_eq!(
                inline_screen_for(input.as_bytes(), /*display*/ None),
                Some(expected),
                "{input:?}"
            );
        }
    }
}

#[test]
fn vte_keeps_fullscreen_with_forwarded_x11() {
    let vte = b"\x1b[?61;1;21;22c\x1b[>61;7600;1c";
    for display in ["localhost:10.0", "127.0.0.1:11", "[::1]:12.0"] {
        assert_eq!(
            inline_screen_for(vte, Some(display)),
            Some(false),
            "{display}"
        );
    }
    for display in ["", ":0", "unix:0", "localhost:"] {
        assert_eq!(
            inline_screen_for(vte, Some(display)),
            Some(true),
            "{display}"
        );
    }
    let terminal_app = b"\x1b[?1;2c\x1b[>1;95;0c";
    assert_eq!(
        inline_screen_for(terminal_app, Some("localhost:10.0")),
        Some(true)
    );
}

#[test]
fn unrelated_csi_replies_cannot_consume_typed_text_as_device_attributes() {
    for reply in [b"\x1b[?7u".as_slice(), b"\x1b[>4;2m".as_slice()] {
        let mut input = reply.to_vec();
        input.extend_from_slice(b"c\x1b[>1;95;0c");
        assert_eq!(requires_inline_screen(&input), None);
        input.extend_from_slice(b"\x1b[?1;2c");
        assert_eq!(requires_inline_screen(&input), Some(true));
    }
}

#[test]
fn identity_waits_for_complete_replies_and_ignores_pasted_signatures() {
    let signature = b"\x1b[?1;2c\x1b[>1;95;0c";
    for end in 0..signature.len() {
        assert_eq!(requires_inline_screen(&signature[..end]), None);
    }
    let mut input = b"typed\x1b[200~".to_vec();
    input.extend_from_slice(signature);
    assert_eq!(requires_inline_screen(&input), None);
    input.extend_from_slice(b"\x1b[201~more typed");
    assert_eq!(requires_inline_screen(&input), None);
    input.extend_from_slice(signature);
    assert_eq!(requires_inline_screen(&input), Some(true));
}
