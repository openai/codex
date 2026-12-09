//! Recognize terminals that need native scrollback over SSH, ignoring pasted replies.

/// A complete pair is required; missing or incomplete replies remain unknown.
pub(crate) fn requires_inline_screen(input: &[u8]) -> Option<bool> {
    inline_screen_for(input, std::env::var("DISPLAY").ok().as_deref())
}

fn inline_screen_for(input: &[u8], display: Option<&str>) -> Option<bool> {
    let primary = device_attributes(input, b"[?")?;
    let secondary = device_attributes(input, b"[>")?;
    Some(match (primary, secondary) {
        (b"1;2", b"1;95;0") => true, // Terminal.app
        // VTE 0.76.0 ignores OSC 52. Keep fullscreen for OpenSSH's usual
        // loopback X11 forwarding, but leave selection to VTE for a server-local :0.
        (b"61;1;21;22", b"61;7600;1") => !matches!(
            display.and_then(|value| value.rsplit_once(':')),
            Some(("localhost" | "127.0.0.1" | "[::1]" | "::1", number))
                if number.starts_with(|c: char| c.is_ascii_digit())
        ),
        _ => false,
    })
}

fn device_attributes<'a>(input: &'a [u8], prefix: &[u8]) -> Option<&'a [u8]> {
    let mut inside_paste = false;
    for sequence in input.split(|byte| *byte == b'\x1b').skip(/*n*/ 1) {
        match sequence {
            [b'[', b'2', b'0', b'0', b'~', ..] => inside_paste = true,
            [b'[', b'2', b'0', b'1', b'~', ..] => inside_paste = false,
            _ if !inside_paste => {
                if let Some(payload) = sequence.strip_prefix(prefix)
                    && let Some(end) = payload
                        .iter()
                        .take(/*n*/ 64)
                        .position(|byte| (0x40..=0x7e).contains(byte))
                    && payload[end] == b'c'
                {
                    return Some(&payload[..end]);
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
#[path = "terminal_identity_tests.rs"]
mod tests;
