//! Preflight for file links, not a restriction on which paths a URI can name.
//! Check the target's convention even when the reader runs on a different OS.

use crate::PathUri;
use crate::PathUriParseError;
use crate::PathUriParseError::InvalidReference;

// A Windows open can contact a device or IPC endpoint before we can inspect the handle.
pub(super) fn check_file_access(uri: &PathUri) -> Result<(), PathUriParseError> {
    if uri.is_opaque() {
        return Err(InvalidReference("expected a Windows file path"));
    }
    let path = urlencoding::decode(uri.encoded_path())
        .map_err(|_| InvalidReference("expected a UTF-8 Windows path"))?;
    let mut names = path[1..].split('/');
    let root = names.next().unwrap_or_default();
    let last = names.clone().next_back().unwrap_or_default();
    if let Some(host) = uri.0.host_str() {
        let invalid = |s: &str| s.trim_end_matches([' ', '.']).is_empty() || invalid_chars(s);
        if [host, root].into_iter().any(invalid) || matches_any(root, &["pipe", "mailslot", "IPC$"])
        {
            return Err(InvalidReference("invalid UNC server or share"));
        }
    } else if is_windows_device_name(last) {
        return Err(InvalidReference("invalid Windows filename"));
    }
    if last.ends_with(' ') || names.any(|s| s.ends_with('.') || invalid_chars(s)) {
        return Err(InvalidReference("invalid Windows filename"));
    }
    Ok(())
}

fn invalid_chars(name: &str) -> bool {
    name.bytes()
        .any(|b| matches!(b, 0..=31 | b'<' | b'>' | b':' | b'"' | b'|' | b'?' | b'*'))
}

fn matches_any(name: &str, choices: &[&str]) -> bool {
    choices.iter().any(|s| name.eq_ignore_ascii_case(s))
}

/// Win32 checks for DOS devices only in the final component of a drive path.
/// NUL can be a parent directory, or an ordinary file on a share.
pub fn is_windows_device_name(name: &str) -> bool {
    let base = name.split('.').next().unwrap_or_default();
    let stem = base.trim_end_matches(' ');
    let port = stem.strip_suffix(|c| matches!(c, '1'..='9' | '¹' | '²' | '³'));
    matches_any(stem, &["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"])
        || port.is_some_and(|prefix| matches_any(prefix, &["COM", "LPT"]))
}
