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
    let anchor_depth = usize::from(convention == PathConvention::Windows);
    let mut depth = 0;
    let mut normalized_segments = Vec::new();
    let mut has_trailing_separator = false;
    for segment in segments {
        match segment {
            "" => has_trailing_separator = true,
            "." => has_trailing_separator = false,
            ".." => {
                has_trailing_separator = false;
                if depth > anchor_depth {
                    normalized_segments.pop();
                    depth -= 1;
                }
            }
            segment => {
                normalized_segments.push(segment);
                depth += 1;
                has_trailing_separator = false;
            }
        }
    }
    if has_trailing_separator
        || (convention == PathConvention::Windows && host.is_none() && depth == anchor_depth)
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
