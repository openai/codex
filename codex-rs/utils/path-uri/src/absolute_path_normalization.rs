use crate::PathConvention;
use crate::PathUri;
use url::Url;

pub(super) fn path_uri_from_segments<'a>(
    convention: PathConvention,
    host: Option<&str>,
    segments: impl Iterator<Item = &'a str>,
) -> Option<PathUri> {
    let mut url = Url::parse("file:///").ok()?;
    if let Some(host) = host {
        url.set_host(Some(host)).ok()?;
    }
    let (mut normalized_segments, _, trailing) =
        normalize_segments(convention, std::iter::empty(), segments);
    if trailing
        || (convention == PathConvention::Windows
            && host.is_none()
            && normalized_segments.len() == 1)
    {
        normalized_segments.push("");
    }
    let mut path = String::new();
    for segment in normalized_segments {
        let first = path.is_empty();
        append_segment(&mut path, segment, first);
    }
    url.set_path(&path);
    PathUri::try_from(url).ok()
}

/// Apply native parent components without crossing the drive or first UNC share.
/// Return the components, the retained prefix length and whether the input ended in a separator.
pub(super) fn normalize_segments<'a>(
    convention: PathConvention,
    base: impl Iterator<Item = &'a str>,
    segments: impl Iterator<Item = &'a str>,
) -> (Vec<&'a str>, usize, bool) {
    let mut parts: Vec<_> = base.collect();
    let anchor = usize::from(convention == PathConvention::Windows);
    let mut retained = parts.len();
    let mut trailing = false;
    for part in segments {
        trailing = part.is_empty();
        match part {
            "" | "." => {}
            ".." => {
                if parts.len() > anchor {
                    parts.pop();
                    while parts.last() == Some(&"") {
                        parts.pop();
                    }
                    retained = retained.min(parts.len());
                }
            }
            name => parts.push(name),
        }
    }
    (parts, retained, trailing)
}

pub(super) fn append_segment(path: &mut String, segment: impl AsRef<[u8]>, first: bool) {
    let segment = segment.as_ref();
    let drive_pipe = first && super::starts_with_drive_pipe(segment);
    path.push('/');
    // A file URL can strip controls or turn a leading C| into a drive.
    for &byte in segment {
        match byte {
            0..=b' ' | b'%' | b'?' | b'#' | b'\\' | 0x7f..=0xff => {
                urlencoding::Encoded::new([byte]).append_to(path);
            }
            b'|' if drive_pipe => path.push_str("%7C"),
            _ => path.push(char::from(byte)),
        }
    }
}
