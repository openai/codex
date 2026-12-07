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
    // URL parsing drops literal tabs and line breaks. Escape them before setting
    // the path, along with literal percent signs and backslashes in filenames.
    let mut path = String::new();
    for segment in normalized_segments {
        path.push('/');
        for ch in segment.chars() {
            match ch {
                '\t' => path.push_str("%09"),
                '\n' => path.push_str("%0A"),
                '\r' => path.push_str("%0D"),
                '%' => path.push_str("%25"),
                '\\' => path.push_str("%5C"),
                _ => path.push(ch),
            }
        }
    }
    url.set_path(&path);
    PathUri::try_from(url).ok()
}
