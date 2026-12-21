//! Show the attempted path even when its tab label is truncated.
use crate::app_server_session::fs::ManualOpen;
use crate::app_server_session::fs::PreviewUnavailable;
use crate::style;
use crate::style::StatusTone;
use codex_app_server_client::TypedRequestError;
use codex_utils_path_uri::PathUri;
use color_eyre::Report;
use ratatui::style::Styled;

use ratatui::style::Stylize;
use ratatui::text::Line;
use ratatui::text::Span;

fn describe_error(error: &Report) -> (Span<'static>, String) {
    if let Some(reason) = error.downcast_ref::<ManualOpen>() {
        return (
            reason.to_string().set_style(style::secondary_text_style()),
            "In the sidebar, press Enter to open live.".to_owned(),
        );
    }
    if let Some(unavailable) = error.downcast_ref::<PreviewUnavailable>() {
        let heading = match unavailable {
            PreviewUnavailable::InvalidUtf8 | PreviewUnavailable::Binary => {
                "No preview available for this file".to_owned()
            }
            PreviewUnavailable::Windows => "Preview unavailable on Windows".to_owned(),
            reason => reason.to_string(),
        };
        return (
            heading.set_style(style::secondary_text_style()),
            String::new(),
        );
    }
    if let Some(error) = error.downcast_ref::<std::io::Error>()
        && error.kind() == std::io::ErrorKind::PermissionDenied
    {
        return (
            "Permission denied".set_style(style::status_style(StatusTone::Failure)),
            "Check your read access, then reopen the link.".to_owned(),
        );
    }
    #[cfg(windows)]
    if let Some(reason) =
        error.downcast_ref::<crate::app_server_session::fs::windows_preview::PreviewError>()
    {
        return (
            reason.to_string().set_style(style::secondary_text_style()),
            String::new(),
        );
    }
    // The server sends the OS message, but uses the same RPC code for unrelated failures.
    // Only classify errors for the previewed path.
    let failure = style::status_style(StatusTone::Failure);
    match error.downcast_ref::<TypedRequestError>() {
        Some(TypedRequestError::Server { method, source })
            if matches!(method.as_str(), "fs/readFile" | "fs/getMetadata") =>
        {
            let message = source.message.as_str();
            match message
                .split_once(" (os error ")
                .map_or(message, |(reason, _)| reason)
            {
                "No such file or directory"
                | "The system cannot find the file specified."
                | "The system cannot find the path specified." => (
                    "File not found"
                        .set_style(style::warning_notice_style())
                        .bold(),
                    "This file may have moved since the link was added.".to_owned(),
                ),
                "Permission denied" | "Operation not permitted" | "Access is denied." => (
                    "Permission denied".set_style(failure),
                    "Check your read access, then reopen the link.".to_owned(),
                ),
                reason if reason.starts_with("file is too large to read:") => (
                    "File too large to preview".set_style(failure),
                    message.to_owned(),
                ),
                _ => ("Could not open file".set_style(failure), message.to_owned()),
            }
        }
        _ => (
            "Could not open file".set_style(failure),
            format!("{error:#}"),
        ),
    }
}

pub(super) fn lines(path: &PathUri, error: &Report, width: u16) -> Vec<Line<'static>> {
    let (heading, hint) = describe_error(error);
    let width = usize::from(width);
    let mut lines = crate::wrapping::word_wrap_lines([Line::from(heading)], width);
    lines.push(Line::default());
    let full_path = path.inferred_native_path_string();
    let basename = path.basename();
    // Split the displayed path, so the directory keeps the owning host's separators.
    let (directory, filename) = basename
        .as_deref()
        .and_then(|name| full_path.strip_suffix(name).map(|prefix| (prefix, name)))
        .unwrap_or(("", &full_path));
    let options =
        textwrap::Options::new(width).word_splitter(textwrap::WordSplitter::NoHyphenation);
    lines.extend(
        textwrap::wrap(filename, &options)
            .into_iter()
            .map(|part| Line::from(part.into_owned()).bold()),
    );
    if !directory.is_empty() {
        let directory_options = options.word_separator(textwrap::WordSeparator::Custom(|s| {
            Box::new(
                s.split_inclusive(['/', '\\'])
                    .map(textwrap::core::Word::from),
            )
        }));
        for part in textwrap::wrap(&format!("in {directory}"), directory_options) {
            lines.push(Line::from(part.into_owned()).set_style(style::secondary_text_style()));
        }
    }
    if !hint.is_empty() {
        lines.push(Line::default());
        lines.extend(
            textwrap::wrap(&hint, width)
                .into_iter()
                .map(|line| Line::from(line.into_owned())),
        );
    }
    lines
}
