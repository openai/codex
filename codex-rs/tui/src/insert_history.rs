//! Inserts finalized history rows into terminal scrollback.
//!
//! Codex uses the terminal scrollback itself for finalized chat history, so inserting a history
//! cell is an escape-sequence operation rather than a normal ratatui render. Untrusted content
//! follows ratatui’s control-character filtering before semantic hyperlinks add trusted escapes.

use std::fmt;
use std::io;
use std::io::Write;

use crate::custom_terminal::ModifierDiff;
use crate::render::line_utils::line_to_static;
use crate::terminal_hyperlinks::HyperlinkLine;
use crate::terminal_hyperlinks::decorate_spans;
use crate::terminal_hyperlinks::plain_hyperlink_lines;
use crate::terminal_hyperlinks::remap_source_wrapped_line;
use crate::terminal_hyperlinks::remap_wrapped_line;
use crate::terminal_hyperlinks::with_detected_web_links;
use crate::width::AmbiguousWidth;
use crate::width::physical_row_count;
use crate::wrapping::RtOptions;
use crate::wrapping::adaptive_wrap_line;
use crate::wrapping::adaptive_wrap_line_to_width;
use crate::wrapping::adaptive_wrap_line_with_source;
use crate::wrapping::line_contains_url_like;
use crate::wrapping::line_has_mixed_url_and_non_url_tokens;
use crate::wrapping::split_line_at;
use crossterm::Command;
use crossterm::cursor::MoveDown;
use crossterm::cursor::MoveTo;
use crossterm::cursor::MoveToColumn;
use crossterm::cursor::RestorePosition;
use crossterm::cursor::SavePosition;
use crossterm::queue;
use crossterm::style::Color as CColor;
use crossterm::style::Colors;
use crossterm::style::Print;
use crossterm::style::SetAttribute;
use crossterm::style::SetBackgroundColor;
use crossterm::style::SetColors;
use crossterm::style::SetForegroundColor;
use crossterm::terminal::Clear;
use crossterm::terminal::ClearType;
use ratatui::backend::IntoCrossterm;
use ratatui::layout::Size;
use ratatui::prelude::Backend;
use ratatui::style::Color;
use ratatui::style::Modifier;
use ratatui::text::Line;
use ratatui::text::Span;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryLineWrapPolicy {
    PreWrap,
    PreWrapAtWidth(u16),
    Terminal,
}

/// Selects the terminal escape strategy used when writing history above the viewport.
///
/// Full-screen insertion preserves terminal-native scrollback when partial scroll regions are
/// unreliable and keeps terminal-managed soft wrapping intact for Zellij.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InsertHistoryMode {
    Standard,
    FullScreen,
}

/// Insert `lines` above the viewport using the terminal's backend writer
/// (avoids direct stdout references).
pub fn insert_history_lines<B>(
    terminal: &mut crate::custom_terminal::Terminal<B>,
    lines: Vec<Line>,
) -> io::Result<()>
where
    B: Backend<Error = io::Error> + Write,
{
    insert_history_lines_with_wrap_policy(terminal, lines, HistoryLineWrapPolicy::PreWrap)
}

pub fn insert_history_lines_with_wrap_policy<B>(
    terminal: &mut crate::custom_terminal::Terminal<B>,
    lines: Vec<Line>,
    wrap_policy: HistoryLineWrapPolicy,
) -> io::Result<()>
where
    B: Backend<Error = io::Error> + Write,
{
    insert_history_lines_with_mode_and_wrap_policy(
        terminal,
        lines,
        InsertHistoryMode::Standard,
        wrap_policy,
    )
}

pub(crate) fn insert_history_lines_with_mode_and_wrap_policy<B>(
    terminal: &mut crate::custom_terminal::Terminal<B>,
    lines: Vec<Line>,
    mode: InsertHistoryMode,
    wrap_policy: HistoryLineWrapPolicy,
) -> io::Result<()>
where
    B: Backend<Error = io::Error> + Write,
{
    let screen_size = terminal.last_known_screen_size;
    insert_history_hyperlink_lines_with_mode_and_wrap_policy(
        terminal,
        &plain_hyperlink_lines(lines.iter().map(line_to_static).collect()),
        mode,
        wrap_policy,
        screen_size,
    )
}

pub(crate) fn insert_history_hyperlink_lines_with_mode_and_wrap_policy<B>(
    terminal: &mut crate::custom_terminal::Terminal<B>,
    lines: &[HyperlinkLine],
    mode: InsertHistoryMode,
    wrap_policy: HistoryLineWrapPolicy,
    screen_size: Size,
) -> io::Result<()>
where
    B: Backend<Error = io::Error> + Write,
{
    let mut area = terminal.viewport_area;
    let mut should_update_area = false;
    let last_cursor_pos = terminal.last_known_cursor_pos;

    // Pre-wrap lines for terminal scrollback. Three paths:
    //
    // - URL-only-ish lines are kept intact (no hard newlines inserted) so that
    //   terminal emulators can match them as clickable links. The
    //   terminal will character-wrap these lines at the viewport
    //   boundary.
    // - Mixed lines (URL + non-URL prose) are adaptively wrapped so
    //   non-URL text still wraps naturally while URL tokens remain
    //   unsplit.
    // - Non-URL lines also flow through adaptive wrapping; behavior is
    //   equivalent to standard wrapping when no URL is present.
    let wrap_width = area.width.max(1) as usize;
    let ambiguous_width = terminal.ambiguous_width;
    let mut wrapped = wrap_history_hyperlink_lines(lines, wrap_width, wrap_policy, ambiguous_width);
    if terminal.bidi_layout {
        crate::terminal_hyperlinks::bidi::paint_rows(&mut wrapped, wrap_width);
    }
    // Mirroring can change the width of a glyph. Reserve space for the rows we actually write.
    let wrapped_lines = wrapped
        .iter()
        .map(|row| physical_row_count(&row.line, wrap_width, ambiguous_width))
        .sum::<usize>() as u16;
    match mode {
        InsertHistoryMode::FullScreen => {
            // The existing viewport is immediately replaced in the same draw pass. Clear it
            // before terminal scrolling can move composer contents into scrollback.
            terminal.clear_after_position(area.as_position())?;
            write_buffered(terminal.backend_mut(), |writer| {
                queue!(writer, MoveTo(/*x*/ 0, area.top()))?;
                for (index, line) in wrapped.iter().enumerate() {
                    if index > 0 {
                        queue!(writer, Print("\r\n"))?;
                    }
                    write_history_line(writer, line, wrap_width, ambiguous_width)?;
                }

                // Writing raw source text through the terminal preserves its soft-wrap metadata.
                // Advance through empty rows for the viewport so history ends immediately above the
                // composer even when a replay batch is taller than the visible history region.
                for _ in 0..area.height {
                    queue!(writer, Print("\r\n"), Clear(ClearType::UntilNewLine))?;
                }
                queue!(writer, MoveTo(last_cursor_pos.x, last_cursor_pos.y))
            })?;

            let viewport_top = area
                .top()
                .saturating_add(wrapped_lines)
                .min(screen_size.height.saturating_sub(area.height));
            if area.y != viewport_top {
                area.y = viewport_top;
                should_update_area = true;
            }
        }
        InsertHistoryMode::Standard => {
            let writer = terminal.backend_mut();
            let cursor_top = if area.bottom() < screen_size.height {
                // If the viewport is not at the bottom of the screen, scroll it down to make room.
                // Don't scroll it past the bottom of the screen.
                let scroll_amount = wrapped_lines.min(screen_size.height - area.bottom());

                let top_1based = area.top() + 1;
                queue!(writer, SetScrollRegion(top_1based..screen_size.height))?;
                queue!(writer, MoveTo(/*x*/ 0, area.top()))?;
                for _ in 0..scroll_amount {
                    queue!(writer, Print("\x1bM"))?;
                }
                queue!(writer, ResetScrollRegion)?;

                let cursor_top = area.top().saturating_sub(1);
                area.y += scroll_amount;
                should_update_area = true;
                cursor_top
            } else {
                area.top().saturating_sub(1)
            };

            // Limit the scroll region to the lines from the top of the screen to the
            // top of the viewport. With this in place, when we add lines inside this
            // area, only the lines in this area will be scrolled. We place the cursor
            // at the end of the scroll region, and add lines starting there.
            //
            // ┌─Screen───────────────────────┐
            // │┌╌Scroll region╌╌╌╌╌╌╌╌╌╌╌╌╌╌┐│
            // │┆                            ┆│
            // │┆                            ┆│
            // │┆                            ┆│
            // │█╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌┘│
            // │╭─Viewport───────────────────╮│
            // ││                            ││
            // │╰────────────────────────────╯│
            // └──────────────────────────────┘
            queue!(writer, SetScrollRegion(1..area.top()))?;

            // NB: we are using MoveTo instead of set_cursor_position here to avoid messing with the
            // terminal's last_known_cursor_position, which hopefully will still be accurate after we
            // fetch/restore the cursor position. insert_history_lines should be cursor-position-neutral :)
            queue!(writer, MoveTo(/*x*/ 0, cursor_top))?;

            write_buffered(writer, |writer| {
                for line in &wrapped {
                    queue!(writer, Print("\r\n"))?;
                    write_history_line(writer, line, wrap_width, ambiguous_width)?;
                }

                queue!(
                    writer,
                    ResetScrollRegion,
                    MoveTo(last_cursor_pos.x, last_cursor_pos.y)
                )
            })?;
        }
    }

    if should_update_area {
        terminal.set_viewport_area(area);
    }
    if wrapped_lines > 0 {
        terminal.note_history_rows_inserted(wrapped_lines);
    }

    Ok(())
}

/// Coalesce newlines before they reach line-buffered stdout without buffering the entire replay.
fn write_buffered<W: Write>(
    backend: &mut W,
    write: impl FnOnce(&mut io::BufWriter<&mut W>) -> io::Result<()>,
) -> io::Result<()> {
    let mut writer = io::BufWriter::new(backend);
    let result = write(&mut writer);
    // Disarm BufWriter's drop-time retry on error. On success, drain without flushing stdout.
    let (backend, remaining) = writer.into_parts();
    result?;
    backend.write_all(&remaining.map_err(io::Error::other)?)
}

pub(crate) fn wrap_history_hyperlink_lines(
    lines: &[HyperlinkLine],
    wrap_width: usize,
    wrap_policy: HistoryLineWrapPolicy,
    ambiguous_width: AmbiguousWidth,
) -> Vec<HyperlinkLine> {
    let mut wrapped = Vec::new();
    let cap = match wrap_policy {
        HistoryLineWrapPolicy::PreWrapAtWidth(width) if usize::from(width) < wrap_width => {
            Some(usize::from(width))
        }
        _ => None,
    };
    for line in lines {
        if wrap_policy == HistoryLineWrapPolicy::Terminal
            || (cap.is_none()
                && line_contains_url_like(&line.line)
                && !line_has_mixed_url_and_non_url_tokens(&line.line))
        {
            wrapped.push(line.clone());
            continue;
        }

        // A prompt was already laid out with a gutter and right margin. If measured cells
        // force a second wrap, keep its marker out of the body and repeat the original indent.
        let source = line
            .source
            .as_ref()
            .filter(|_| ambiguous_width == AmbiguousWidth::Wide);
        let reserve = source.map_or(0, |source| usize::from(source.right_reserve));
        let width = cap.unwrap_or(wrap_width).saturating_sub(reserve).max(1);
        if (cap.is_some() || source.is_some()) && ambiguous_width.line_width(&line.line) <= width {
            wrapped.push(line.clone());
            continue;
        }
        let indent = source
            .map(|source| source.continuation_indent.clone())
            .filter(|indent| !indent.spans.is_empty())
            .unwrap_or_else(|| leading_whitespace_prefix(&line.line));
        let mut options = RtOptions {
            ambiguous_width,
            ..RtOptions::new(width)
        };
        if (cap.is_none() && source.is_none()) || ambiguous_width.line_width(&indent) < width {
            options = options.subsequent_indent(indent);
        }
        let prefix = source.map_or(0, |source| source.prefix_bytes);
        if prefix == 0 && cap.is_none() {
            wrapped.extend(remap_wrapped_line(
                line,
                adaptive_wrap_line(&line.line, options)
                    .into_iter()
                    .map(|line| line_to_static(&line))
                    .collect(),
            ));
            continue;
        }

        let body;
        let content = if prefix == 0 {
            &line.line
        } else {
            let (marker, rest) = split_line_at(&line.line, prefix);
            options = options.initial_indent(marker);
            body = rest;
            &body
        };
        let mut rows = if cap.is_some() {
            adaptive_wrap_line_to_width(content, options)
        } else {
            adaptive_wrap_line_with_source(content, options)
        };
        if prefix != 0 {
            for row in &mut rows {
                row.range.start += prefix;
                row.range.end += prefix;
            }
        }
        if cap.is_some() {
            let source = with_detected_web_links(line, /*truncated*/ false);
            wrapped.extend(remap_source_wrapped_line(&source, rows));
        } else {
            wrapped.extend(remap_source_wrapped_line(line, rows));
        }
    }
    // Deferred rows still have their original theme colors. Resolve them
    // against the current background before bidi projection drops the source.
    for row in &mut wrapped {
        crate::style::ReplyColors::paint(row, /*scrollback*/ true);
    }
    wrapped
}

pub(crate) fn leading_whitespace_prefix(line: &Line<'_>) -> Line<'static> {
    let mut spans = Vec::new();
    for span in &line.spans {
        let prefix_end = span
            .content
            .char_indices()
            .find_map(|(idx, ch)| (!ch.is_whitespace()).then_some(idx))
            .unwrap_or(span.content.len());
        if prefix_end > 0 {
            spans.push(Span::styled(
                span.content[..prefix_end].to_string(),
                span.style,
            ));
        }
        if prefix_end < span.content.len() {
            break;
        }
    }
    Line::from(spans).style(line.style)
}

/// Render a single wrapped history line: clear continuation rows for wide lines,
/// set foreground/background colors, and write styled spans. Caller is responsible
/// for cursor positioning and any leading `\r\n`.
fn write_history_line<W: Write>(
    writer: &mut W,
    line: &HyperlinkLine,
    wrap_width: usize,
    ambiguous_width: AmbiguousWidth,
) -> io::Result<()> {
    let physical_rows = physical_row_count(&line.line, wrap_width, ambiguous_width) as u16;
    if physical_rows > 1 {
        queue!(writer, SavePosition)?;
        for _ in 1..physical_rows {
            queue!(writer, MoveDown(1), MoveToColumn(0))?;
            queue!(writer, Clear(ClearType::UntilNewLine))?;
        }
        queue!(writer, RestorePosition)?;
    }
    queue!(
        writer,
        SetColors(Colors::new(
            line.line
                .style
                .fg
                .map(IntoCrossterm::into_crossterm)
                .unwrap_or(CColor::Reset),
            line.line
                .style
                .bg
                .map(IntoCrossterm::into_crossterm)
                .unwrap_or(CColor::Reset)
        ))
    )?;
    queue!(writer, Clear(ClearType::UntilNewLine))?;
    // Merge line-level style into each span so that ANSI colors reflect
    // line styles (e.g., blockquotes with green fg).
    let merged_spans: Vec<Span> = line
        .line
        .spans
        .iter()
        .map(|s| Span {
            style: s.style.patch(line.line.style),
            content: s.content.clone(),
        })
        .collect();
    let merged_line = HyperlinkLine {
        source: None,
        line: Line::from(merged_spans),
        hyperlinks: line.hyperlinks.clone(),
    };
    let decorated = decorate_spans(&merged_line);
    write_spans(writer, decorated.iter())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetScrollRegion(pub std::ops::Range<u16>);

impl Command for SetScrollRegion {
    fn write_ansi(&self, f: &mut impl fmt::Write) -> fmt::Result {
        write!(f, "\x1b[{};{}r", self.0.start, self.0.end)
    }

    #[cfg(windows)]
    fn execute_winapi(&self) -> std::io::Result<()> {
        panic!("tried to execute SetScrollRegion command using WinAPI, use ANSI instead");
    }

    #[cfg(windows)]
    fn is_ansi_code_supported(&self) -> bool {
        // TODO(nornagon): is this supported on Windows?
        true
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResetScrollRegion;

impl Command for ResetScrollRegion {
    fn write_ansi(&self, f: &mut impl fmt::Write) -> fmt::Result {
        write!(f, "\x1b[r")
    }

    #[cfg(windows)]
    fn execute_winapi(&self) -> std::io::Result<()> {
        panic!("tried to execute ResetScrollRegion command using WinAPI, use ANSI instead");
    }

    #[cfg(windows)]
    fn is_ansi_code_supported(&self) -> bool {
        // TODO(nornagon): is this supported on Windows?
        true
    }
}

fn write_spans<'a, I>(mut writer: &mut impl Write, content: I) -> io::Result<()>
where
    I: IntoIterator<Item = &'a Span<'a>>,
{
    let mut fg = Color::Reset;
    let mut bg = Color::Reset;
    let mut last_modifier = Modifier::empty();
    for span in content {
        let mut modifier = Modifier::empty();
        modifier.insert(span.style.add_modifier);
        modifier.remove(span.style.sub_modifier);
        if modifier != last_modifier {
            let diff = ModifierDiff {
                from: last_modifier,
                to: modifier,
            };
            diff.queue(&mut writer)?;
            last_modifier = modifier;
        }
        let next_fg = span.style.fg.unwrap_or(Color::Reset);
        let next_bg = span.style.bg.unwrap_or(Color::Reset);
        if next_fg != fg || next_bg != bg {
            queue!(
                writer,
                SetColors(Colors::new(
                    next_fg.into_crossterm(),
                    next_bg.into_crossterm()
                ))
            )?;
            fg = next_fg;
            bg = next_bg;
        }

        queue!(writer, Print(&span.content))?;
    }

    queue!(
        writer,
        SetForegroundColor(CColor::Reset),
        SetBackgroundColor(CColor::Reset),
        SetAttribute(crossterm::style::Attribute::Reset),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::markdown_render::render_markdown_text;
    use crate::test_backend::VT100Backend;
    use crate::width::AmbiguousWidth::Narrow;
    use crate::width::AmbiguousWidth::Wide;
    use ratatui::layout::Rect;
    use ratatui::style::Color;

    fn history_text(
        text: &str,
        width: usize,
        policy: HistoryLineWrapPolicy,
        mode: AmbiguousWidth,
    ) -> Vec<String> {
        let source = [HyperlinkLine::new(Line::from(text.to_owned()))];
        let rows = wrap_history_hyperlink_lines(&source, width, policy, mode);
        rows.iter().map(|row| row.line.to_string()).collect()
    }

    #[test]
    fn measured_history_preserves_word_boundaries() {
        for (text, expected) in [
            ("abc café", ["abc", "café"]),
            ("café-bar", ["café-", "bar"]),
        ] {
            for policy in [
                HistoryLineWrapPolicy::PreWrap,
                HistoryLineWrapPolicy::PreWrapAtWidth(8),
            ] {
                let width = if policy == HistoryLineWrapPolicy::PreWrap {
                    8
                } else {
                    12
                };
                assert_eq!(history_text(text, width, policy, Wide), expected);
                assert_eq!(history_text(text, width, policy, Narrow), [text]);
            }
        }
    }

    #[test]
    fn measured_prompt_rewrap_keeps_the_gutter_and_right_margin() {
        use crate::history_cell::HistoryCell;
        use crate::history_cell::new_user_prompt;
        use crate::terminal_hyperlinks::TerminalHyperlink;

        let prompt = new_user_prompt("①".repeat(77), vec![], vec![], vec![]);
        let mut lines = prompt.display_hyperlink_lines(/*width*/ 80);
        let target = "https://example.test/link";
        // The link straddles the first wrap. Link columns refer to the original line.
        lines[1].hyperlinks.push(TerminalHyperlink::web(
            /*columns*/ 39..41,
            target.to_string(),
        ));
        for (width, policy) in [
            (80, HistoryLineWrapPolicy::PreWrap),
            (120, HistoryLineWrapPolicy::PreWrapAtWidth(80)),
        ] {
            let rows = wrap_history_hyperlink_lines(&lines, width, policy, Wide);
            let full = "①".repeat(38);
            assert_eq!(
                rows.iter()
                    .map(|row| row.line.to_string())
                    .collect::<Vec<_>>(),
                ["", &format!("› {full}"), &format!("  {full}"), "  ①", ""]
            );
            let body = rows
                .iter()
                .filter_map(|row| row.source.as_ref())
                .map(|source| &source.text[source.range.clone()])
                .collect::<String>();
            assert_eq!(body, "①".repeat(77));
            assert_eq!(
                rows.iter()
                    .flat_map(|row| &row.hyperlinks)
                    .map(|link| (link.columns.clone(), link.destination.as_str()))
                    .collect::<Vec<_>>(),
                [(39..40, target), (2..3, target)]
            );
            assert_eq!(
                wrap_history_hyperlink_lines(&lines, width, policy, Narrow).len(),
                3
            );
        }
    }

    #[test]
    fn mirrored_wide_symbol_reserves_the_painted_history_rows() {
        use crate::history_cell::AgentMarkdownCell;
        use crate::history_cell::HistoryCell;

        let reply = AgentMarkdownCell::new("א≅אאא".into(), std::path::Path::new("."));
        let lines = reply.display_hyperlink_lines(/*width*/ 8);
        for (bidi, mode, expected) in [(false, Wide, 1), (true, Narrow, 1), (true, Wide, 2)] {
            let backend = VT100Backend::new(/*width*/ 8, /*height*/ 6);
            let mut term = crate::custom_terminal::Terminal::with_options(backend).unwrap();
            term.bidi_layout = bidi;
            term.ambiguous_width = mode;
            term.set_viewport_area(Rect::new(0, 0, /*width*/ 8, /*height*/ 1));
            let size = term.last_known_screen_size;
            insert_history_hyperlink_lines_with_mode_and_wrap_policy(
                &mut term,
                &lines,
                InsertHistoryMode::FullScreen,
                HistoryLineWrapPolicy::PreWrap,
                size,
            )
            .unwrap();
            assert_eq!(term.viewport_area.y, expected);
        }
    }

    #[test]
    fn native_history_keeps_words_intact_at_the_terminal_width() {
        use super::HistoryLineWrapPolicy::PreWrap;
        use super::HistoryLineWrapPolicy::PreWrapAtWidth;
        use super::HistoryLineWrapPolicy::Terminal;

        let word = "a".repeat(76);
        let text = format!("①① {word}");
        let url = format!("https://example.test/{}", "①".repeat(40));
        let render =
            |input: &str, policy, mode| history_text(input, /*width*/ 80, policy, mode).join("\n");

        assert_eq!(render(&text, Terminal, Wide), text);
        for policy in [
            PreWrap,
            PreWrapAtWidth(79),
            PreWrapAtWidth(80),
            PreWrapAtWidth(81),
        ] {
            assert_eq!(render(&text, policy, Narrow), text);
            assert_eq!(render(&text, policy, Wide), format!("①①\n{word}"));
        }
        for policy in [PreWrap, PreWrapAtWidth(80), PreWrapAtWidth(81)] {
            assert_eq!(render(&url, policy, Wide), url);
        }
    }

    #[test]
    fn capped_history_measures_ambiguous_cells_before_splitting() {
        let cap = HistoryLineWrapPolicy::PreWrapAtWidth(80);
        let digits = |count, mode| history_text(&"①".repeat(count), /*width*/ 120, cap, mode);
        assert_eq!(digits(50, Narrow), ["①".repeat(50)]);
        assert_eq!(digits(50, Wide), ["①".repeat(40), "①".repeat(10)]);
        assert_eq!(digits(81, Narrow), ["①".repeat(80), "①".to_string()]);
        assert_eq!(
            digits(81, Wide),
            ["①".repeat(40), "①".repeat(40), "①".to_string()]
        );

        // A URL is normally indivisible. The cap must also measure its hard-wrap fallback.
        let prefix = "https://example.test/";
        let url = format!("{prefix}{}", "①".repeat(40));
        assert_eq!(
            history_text(&url, /*width*/ 120, cap, Wide),
            [format!("{prefix}{}", "①".repeat(29)), "①".repeat(11)]
        );
    }

    #[test]
    fn capped_history_preserves_style_and_links_across_wide_rows() {
        use crate::terminal_hyperlinks::TerminalHyperlink;
        use ratatui::style::Stylize;

        let mut mixed = HyperlinkLine::new(Line::from(vec![Span::raw("  "), "A①②③④⑤B".red()]));
        let target = "https://example.test/report";
        mixed.hyperlinks.push(TerminalHyperlink::web(
            /*columns*/ 2..9,
            target.to_string(),
        ));
        let rows = wrap_history_hyperlink_lines(
            &[mixed],
            /*wrap_width*/ 120,
            HistoryLineWrapPolicy::PreWrapAtWidth(7),
            Wide,
        );
        assert_eq!(
            rows.iter()
                .map(|row| row.line.to_string())
                .collect::<Vec<_>>(),
            ["  A①②", "  ③④", "  ⑤B"]
        );
        for row in rows {
            assert_eq!(row.line.spans.last().unwrap().style.fg, Some(Color::Red));
            let mut bytes = Vec::new();
            write_history_line(&mut bytes, &row, /*wrap_width*/ 120, Wide).unwrap();
            assert!(String::from_utf8(bytes).unwrap().contains(target));
        }
    }

    #[test]
    fn native_history_respects_width_cap_on_a_wider_terminal() {
        let long_url = format!("https://example.com/{}", "a".repeat(86));
        let source = [HyperlinkLine::new(Line::from(long_url))];
        let uncapped = wrap_history_hyperlink_lines(
            &source,
            /*wrap_width*/ 160,
            HistoryLineWrapPolicy::PreWrap,
            Narrow,
        );
        assert_eq!(uncapped, source);
        let capped = wrap_history_hyperlink_lines(
            &source,
            /*wrap_width*/ 160,
            HistoryLineWrapPolicy::PreWrapAtWidth(80),
            Narrow,
        );
        assert!(capped.len() > 1);
        assert!(capped.iter().all(|line| line.width() <= 80));
        assert_eq!(
            capped
                .iter()
                .map(|line| line.line.to_string())
                .collect::<String>(),
            source[0].line.to_string()
        );
        let narrow = wrap_history_hyperlink_lines(
            &source,
            /*wrap_width*/ 60,
            HistoryLineWrapPolicy::PreWrapAtWidth(80),
            Narrow,
        );
        let default_narrow = wrap_history_hyperlink_lines(
            &source,
            /*wrap_width*/ 60,
            HistoryLineWrapPolicy::PreWrap,
            Narrow,
        );
        assert_eq!(narrow, default_narrow);
    }

    #[test]
    fn capped_history_keeps_a_fitting_hyphenated_url_intact() {
        let url = "https://example.test/alpha-bravo";
        let source = HyperlinkLine::new(Line::from(format!("report: {url}")));
        let rows = wrap_history_hyperlink_lines(
            &[source],
            /*wrap_width*/ 120,
            HistoryLineWrapPolicy::PreWrapAtWidth(36),
            Narrow,
        );
        pretty_assertions::assert_eq!(
            rows.iter()
                .map(|row| row.line.to_string())
                .collect::<Vec<_>>(),
            ["report:", url]
        );
    }

    #[test]
    fn capped_history_writes_full_targets_on_every_styled_url_fragment() {
        use crate::terminal_hyperlinks::TerminalHyperlink;
        use ratatui::style::Stylize;

        let url = "https://example.test/reports/alpha-bravo-charlie-delta-echo-foxtrot-golf";
        let mut source = HyperlinkLine::new(Line::from(vec![
            Span::raw("  │ "),
            (&url[..12]).red(),
            (&url[12..]).blue(),
        ]));
        let sgr = regex_lite::Regex::new(r"\x1b\[[0-9;]*m").unwrap();
        for target in [url, "https://other.test/explicit"] {
            if target != url {
                source.hyperlinks.push(TerminalHyperlink::web(
                    /*columns*/ 4..4 + url.len(),
                    target.to_string(),
                ));
            }
            let rows = wrap_history_hyperlink_lines(
                std::slice::from_ref(&source),
                /*wrap_width*/ 120,
                HistoryLineWrapPolicy::PreWrapAtWidth(32),
                Narrow,
            );
            let open = format!("\x1b]8;;{target}\x07");
            let mut fragments = Vec::new();
            for row in rows {
                assert!(row.width() <= 32);
                let mut bytes = Vec::new();
                write_history_line(&mut bytes, &row, /*wrap_width*/ 120, Narrow).unwrap();
                let output = String::from_utf8(bytes).unwrap();
                let linked = output
                    .split(&open)
                    .skip(1)
                    .map(|part| {
                        part.split_once("\x1b]8;;\x07")
                            .expect("link closes on same row")
                            .0
                    })
                    .collect::<String>();
                if !linked.is_empty() {
                    fragments.push(sgr.replace_all(&linked, "").into_owned());
                }
            }
            assert!(fragments.len() > 1);
            pretty_assertions::assert_eq!(fragments.concat(), url);
        }
    }

    #[test]
    fn long_history_batches_newlines_and_restores_the_cursor() {
        let width = 20;
        let height = 8;
        for mode in [InsertHistoryMode::Standard, InsertHistoryMode::FullScreen] {
            let backend = VT100Backend::new(width, height);
            let mut term = crate::custom_terminal::Terminal::with_options(backend).unwrap();
            term.set_viewport_area(Rect::new(0, height - 2, width, 2));
            term.set_cursor_position((3, height - 1)).unwrap();
            let cursor = term.backend().vt100().screen().cursor_position();
            let lines = (0..500).map(|i| Line::from(format!("row {i}"))).collect();
            insert_history_lines_with_mode_and_wrap_policy(
                &mut term,
                lines,
                mode,
                HistoryLineWrapPolicy::PreWrap,
            )
            .unwrap();

            let screen = term.backend().vt100().screen();
            pretty_assertions::assert_eq!(screen.cursor_position(), cursor);
            pretty_assertions::assert_eq!(screen.rows(0, width).nth(5).unwrap(), "row 499");
            let writes = term.backend().newline_writes;
            assert!(
                writes < 50,
                "{mode:?} sent 500 rows in {writes} newline writes"
            );
        }
    }

    #[test]
    fn writes_bold_then_regular_spans() {
        use ratatui::style::Stylize;

        let spans = ["A".bold(), "B".into()];

        let mut actual: Vec<u8> = Vec::new();
        write_spans(&mut actual, spans.iter()).unwrap();

        let mut expected: Vec<u8> = Vec::new();
        queue!(
            expected,
            SetAttribute(crossterm::style::Attribute::Bold),
            Print("A"),
            SetAttribute(crossterm::style::Attribute::NormalIntensity),
            Print("B"),
            SetForegroundColor(CColor::Reset),
            SetBackgroundColor(CColor::Reset),
            SetAttribute(crossterm::style::Attribute::Reset),
        )
        .unwrap();

        assert_eq!(
            String::from_utf8(actual).unwrap(),
            String::from_utf8(expected).unwrap()
        );
    }

    #[test]
    fn writes_semantic_web_link_without_emitting_untrusted_controls() {
        use pretty_assertions::assert_eq;

        let destination = "https://example.com/long/path";
        for linked in [false, true] {
            let mut line = crate::terminal_hyperlinks::annotate_web_urls_in_line(Line::from(vec![
                "\x1b[2J\x1b]52;c;Y2xpcA==\x07\u{009d}hidden\u{009c}\r\n\t ".into(),
                destination.into(),
            ]));
            let mut safe = crate::terminal_hyperlinks::annotate_web_urls_in_line(Line::from(vec![
                "[2J]52;c;Y2xpcA==hidden ".into(),
                destination.into(),
            ]));
            if !linked {
                line.hyperlinks.clear();
                safe.hyperlinks.clear();
            }
            let original = line.clone();
            let mut actual = Vec::new();
            let mut expected = Vec::new();
            write_history_line(&mut actual, &line, /*wrap_width*/ 80, Narrow).unwrap();
            write_history_line(&mut expected, &safe, /*wrap_width*/ 80, Narrow).unwrap();
            assert_eq!(actual, expected);
            assert_eq!(line, original);
            let output = String::from_utf8(actual).unwrap();
            assert_eq!(
                output.contains(&format!(
                    "\x1b]8;;{destination}\x07{destination}\x1b]8;;\x07"
                )),
                linked,
            );
        }
    }

    #[test]
    fn markdown_link_label_survives_history_wrapping() {
        use pretty_assertions::assert_eq;

        let destination = "https://developers.openai.com/";
        let markdown = "Instead of a Markdown-labeled link. That is the most reliably clickable form. Official OpenAI documentation does not appear to document this exact terminal-link behavior; this is an inference from how terminal hyperlink rendering works. [OpenAI Developers](https://developers.openai.com/)";
        for label in ["OpenAI Developers", "`OpenAI Developers`"] {
            for markdown in [
                markdown.replace("[OpenAI Developers]", &format!("[{label}]")),
                format!("| Link |\n| --- |\n| [{label}]({destination}) |"),
            ] {
                for width in [32, 80, 200] {
                    let lines = crate::markdown::render_markdown_agent_with_links_and_cwd(
                        &markdown,
                        Some(width),
                        /*cwd*/ None,
                    );
                    let lines = crate::terminal_hyperlinks::prefix_hyperlink_lines(
                        lines,
                        "  ".into(),
                        "  ".into(),
                    );
                    let wrapped = wrap_history_hyperlink_lines(
                        &lines,
                        width + 2,
                        HistoryLineWrapPolicy::PreWrap,
                        Narrow,
                    );
                    let mut actual = Vec::new();
                    for line in &wrapped {
                        write_history_line(&mut actual, line, width + 2, Narrow)
                            .expect("write history line");
                    }
                    let output = String::from_utf8(actual).expect("UTF-8 terminal output");
                    let open = format!("\x1b]8;;{destination}\x07");
                    let linked_text = output
                        .split(&open)
                        .skip(1)
                        .map(|part| part.split("\x1b]8;;\x07").next().unwrap())
                        .collect::<String>();
                    assert_eq!(
                        linked_text.replace(' ', ""),
                        format!("OpenAIDevelopers{destination}"),
                        "label {label}, width {width}: {wrapped:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn vt100_blockquote_line_emits_green_fg() {
        // Set up a small off-screen terminal
        let width: u16 = 40;
        let height: u16 = 10;
        let backend = VT100Backend::new(width, height);
        let mut term = crate::custom_terminal::Terminal::with_options(backend).expect("terminal");
        // Place viewport on the last line so history inserts scroll upward
        let viewport = Rect::new(0, height - 1, width, 1);
        term.set_viewport_area(viewport);

        // Build a blockquote-like line: apply line-level green style and prefix "> "
        let mut line: Line<'static> = Line::from(vec!["> ".into(), "Hello world".into()]);
        line = line.style(Color::Green);
        insert_history_lines(&mut term, vec![line])
            .expect("Failed to insert history lines in test");

        let mut saw_colored = false;
        'outer: for row in 0..height {
            for col in 0..width {
                if let Some(cell) = term.backend().vt100().screen().cell(row, col)
                    && cell.has_contents()
                    && cell.fgcolor() != vt100::Color::Default
                {
                    saw_colored = true;
                    break 'outer;
                }
            }
        }
        assert!(
            saw_colored,
            "expected at least one colored cell in vt100 output"
        );
    }

    #[test]
    fn vt100_blockquote_wrap_preserves_color_on_all_wrapped_lines() {
        // Force wrapping by using a narrow viewport width and a long blockquote line.
        let width: u16 = 20;
        let height: u16 = 8;
        let backend = VT100Backend::new(width, height);
        let mut term = crate::custom_terminal::Terminal::with_options(backend).expect("terminal");
        // Viewport is the last line so history goes directly above it.
        let viewport = Rect::new(0, height - 1, width, 1);
        term.set_viewport_area(viewport);

        // Create a long blockquote with a distinct prefix and enough text to wrap.
        let mut line: Line<'static> = Line::from(vec![
            "> ".into(),
            "This is a long quoted line that should wrap".into(),
        ]);
        line = line.style(Color::Green);

        insert_history_lines(&mut term, vec![line])
            .expect("Failed to insert history lines in test");

        // Parse and inspect the final screen buffer.
        let screen = term.backend().vt100().screen();

        // Collect rows that are non-empty; these should correspond to our wrapped lines.
        let mut non_empty_rows: Vec<u16> = Vec::new();
        for row in 0..height {
            let mut any = false;
            for col in 0..width {
                if let Some(cell) = screen.cell(row, col)
                    && cell.has_contents()
                    && cell.contents() != "\0"
                    && cell.contents() != " "
                {
                    any = true;
                    break;
                }
            }
            if any {
                non_empty_rows.push(row);
            }
        }

        // Expect at least two rows due to wrapping.
        assert!(
            non_empty_rows.len() >= 2,
            "expected wrapped output to span >=2 rows, got {non_empty_rows:?}",
        );

        // For each non-empty row, ensure all non-space cells are using a non-default fg color.
        for row in non_empty_rows {
            for col in 0..width {
                if let Some(cell) = screen.cell(row, col) {
                    let contents = cell.contents();
                    if !contents.is_empty() && contents != " " {
                        assert!(
                            cell.fgcolor() != vt100::Color::Default,
                            "expected non-default fg on row {row} col {col}, got {:?}",
                            cell.fgcolor()
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn vt100_colored_prefix_then_plain_text_resets_color() {
        let width: u16 = 40;
        let height: u16 = 6;
        let backend = VT100Backend::new(width, height);
        let mut term = crate::custom_terminal::Terminal::with_options(backend).expect("terminal");
        let viewport = Rect::new(0, height - 1, width, 1);
        term.set_viewport_area(viewport);

        // First span colored, rest plain.
        let line: Line<'static> = Line::from(vec![
            Span::styled("1. ", ratatui::style::Style::default().fg(Color::LightBlue)),
            Span::raw("Hello world"),
        ]);

        insert_history_lines(&mut term, vec![line])
            .expect("Failed to insert history lines in test");

        let screen = term.backend().vt100().screen();

        // Find the first non-empty row; verify first three cells are colored, following cells default.
        'rows: for row in 0..height {
            let mut has_text = false;
            for col in 0..width {
                if let Some(cell) = screen.cell(row, col)
                    && cell.has_contents()
                    && cell.contents() != " "
                {
                    has_text = true;
                    break;
                }
            }
            if !has_text {
                continue;
            }

            // Expect "1. Hello world" starting at col 0.
            for col in 0..3 {
                let cell = screen.cell(row, col).unwrap();
                assert!(
                    cell.fgcolor() != vt100::Color::Default,
                    "expected colored prefix at col {col}, got {:?}",
                    cell.fgcolor()
                );
            }
            for col in 3..(3 + "Hello world".len() as u16) {
                let cell = screen.cell(row, col).unwrap();
                assert_eq!(
                    cell.fgcolor(),
                    vt100::Color::Default,
                    "expected default color for plain text at col {col}, got {:?}",
                    cell.fgcolor()
                );
            }
            break 'rows;
        }
    }

    #[test]
    fn vt100_deep_nested_mixed_list_third_level_marker_is_colored() {
        // Markdown with five levels (ordered → unordered → ordered → unordered → unordered).
        let md = "1. First\n   - Second level\n     1. Third level (ordered)\n        - Fourth level (bullet)\n          - Fifth level to test indent consistency\n";
        let text = crate::terminal_palette::with_test_default_colors(
            crate::terminal_probe::DefaultColors {
                fg: (240, 240, 240),
                bg: (24, 24, 24),
            },
            || render_markdown_text(md),
        );
        let lines: Vec<Line<'static>> = text.lines.clone();

        let width: u16 = 60;
        let height: u16 = 12;
        let backend = VT100Backend::new(width, height);
        let mut term = crate::custom_terminal::Terminal::with_options(backend).expect("terminal");
        let viewport = ratatui::layout::Rect::new(0, height - 1, width, 1);
        term.set_viewport_area(viewport);

        insert_history_lines(&mut term, lines).expect("Failed to insert history lines in test");

        let screen = term.backend().vt100().screen();

        // Reconstruct screen rows as strings to locate the 3rd level line.
        let rows: Vec<String> = screen.rows(0, width).collect();

        let needle = "1. Third level (ordered)";
        let row_idx = rows
            .iter()
            .position(|r| r.contains(needle))
            .unwrap_or_else(|| {
                panic!("expected to find row containing {needle:?}, have rows: {rows:?}")
            });
        let col_start = rows[row_idx].find(needle).unwrap() as u16; // column where '1' starts

        // Verify that the numeric marker ("1.") at the third level is colored
        // (non-default fg) and the content after the following space resets to default.
        for c in [col_start, col_start + 1] {
            let cell = screen.cell(row_idx as u16, c).unwrap();
            assert!(
                cell.fgcolor() != vt100::Color::Default,
                "expected colored 3rd-level marker at row {row_idx} col {c}, got {:?}",
                cell.fgcolor()
            );
        }
        let content_col = col_start + 3; // skip '1', '.', and the space
        if let Some(cell) = screen.cell(row_idx as u16, content_col) {
            assert_eq!(
                cell.fgcolor(),
                vt100::Color::Default,
                "expected default color for 3rd-level content at row {row_idx} col {content_col}, got {:?}",
                cell.fgcolor()
            );
        }
    }

    #[test]
    fn vt100_prefixed_url_keeps_prefix_and_url_on_same_row() {
        let width: u16 = 48;
        let height: u16 = 8;
        let backend = VT100Backend::new(width, height);
        let mut term = crate::custom_terminal::Terminal::with_options(backend).expect("terminal");
        let viewport = Rect::new(0, height - 1, width, 1);
        term.set_viewport_area(viewport);

        let url = "http://a-long-url.com/this/that/blablablab/new.aspx/many_people_like_how";
        let line: Line<'static> = Line::from(vec!["  │ ".into(), url.into()]);

        insert_history_lines(&mut term, vec![line]).expect("insert history");

        let rows: Vec<String> = term.backend().vt100().screen().rows(0, width).collect();

        assert!(
            rows.iter().any(|r| r.contains("│ http://a-long-url.com")),
            "expected prefix and URL on same row, rows: {rows:?}"
        );
        assert!(
            !rows.iter().any(|r| r.trim_end() == "│"),
            "unexpected orphan prefix row, rows: {rows:?}"
        );
    }

    #[test]
    fn vt100_prefixed_url_like_without_scheme_keeps_prefix_and_token_on_same_row() {
        let width: u16 = 48;
        let height: u16 = 8;
        let backend = VT100Backend::new(width, height);
        let mut term = crate::custom_terminal::Terminal::with_options(backend).expect("terminal");
        let viewport = Rect::new(0, height - 1, width, 1);
        term.set_viewport_area(viewport);

        let url_like =
            "example.test/api/v1/projects/alpha-team/releases/2026-02-17/builds/1234567890";
        let line: Line<'static> = Line::from(vec!["  │ ".into(), url_like.into()]);

        insert_history_lines(&mut term, vec![line]).expect("insert history");

        let rows: Vec<String> = term.backend().vt100().screen().rows(0, width).collect();

        assert!(
            rows.iter()
                .any(|r| r.contains("│ example.test/api/v1/projects")),
            "expected prefix and URL-like token on same row, rows: {rows:?}"
        );
        assert!(
            !rows.iter().any(|r| r.trim_end() == "│"),
            "unexpected orphan prefix row, rows: {rows:?}"
        );
    }

    #[test]
    fn vt100_spoken_prompt_keeps_its_marker_color_without_a_terminal_palette() {
        use crate::history_cell::HistoryCell;
        use crate::history_cell::new_spoken_user_prompt;

        crate::terminal_palette::with_test_default_colors(
            /*colors*/ None::<crate::terminal_probe::DefaultColors>,
            || {
                let width = 30;
                let lines = new_spoken_user_prompt("hello from voice".into())
                    .display_hyperlink_lines(width);
                let mut snapshots = Vec::new();
                for policy in [
                    HistoryLineWrapPolicy::PreWrap,
                    HistoryLineWrapPolicy::Terminal,
                ] {
                    let mut backend = VT100Backend::new(width, /*height*/ 1);
                    let wrapped = wrap_history_hyperlink_lines(
                        &lines[1..2],
                        usize::from(width),
                        policy,
                        Narrow,
                    );
                    write_history_line(&mut backend, &wrapped[0], usize::from(width), Narrow)
                        .expect("write spoken prompt");
                    let screen = backend.vt100().screen();
                    let marker = screen.cell(/*row*/ 0, /*col*/ 0).unwrap();
                    let text = screen.cell(/*row*/ 0, /*col*/ 2).unwrap();
                    let margin = screen.cell(/*row*/ 0, width - 1).unwrap();
                    snapshots.push(format!(
                        "{policy:?}: {}\nmarker: {:?}, text: {:?}, background: {:?}",
                        screen.rows(/*start*/ 0, width).next().unwrap().trim_end(),
                        marker.fgcolor(),
                        text.fgcolor(),
                        margin.bgcolor(),
                    ));
                }
                insta::assert_snapshot!(snapshots.join("\n"), @"
                PreWrap: › hello from voice
                marker: Idx(1), text: Rgb(238, 238, 238), background: Rgb(68, 68, 68)
                Terminal: › hello from voice
                marker: Idx(1), text: Rgb(238, 238, 238), background: Rgb(68, 68, 68)
                ");
            },
        );
    }

    #[test]
    fn vt100_preserves_bold_at_the_start_of_a_typed_prompt() {
        use crate::history_cell::HistoryCell;
        use crate::history_cell::new_user_prompt;

        let width = 30;
        let lines = new_user_prompt("**Bold** plain".into(), vec![], vec![], vec![])
            .display_hyperlink_lines(width);
        let row = lines
            .iter()
            .find(|line| line.line.to_string().starts_with("› "))
            .expect("prompt row");
        let mut backend = VT100Backend::new(width, /*height*/ 1);
        write_history_line(&mut backend, row, usize::from(width), Narrow).unwrap();

        let screen = backend.vt100().screen();
        let row = screen.rows(/*start*/ 0, width).next().unwrap();
        let marker = screen.cell(/*row*/ 0, /*col*/ 0).unwrap();
        let first = screen.cell(/*row*/ 0, /*col*/ 2).unwrap();
        let plain = screen.cell(/*row*/ 0, /*col*/ 7).unwrap();
        let snapshot = format!(
            "{}\nmarker dim: {}, first word bold: {}, trailing word bold: {}",
            row.trim_end(),
            marker.dim(),
            first.bold(),
            plain.bold(),
        );
        insta::assert_snapshot!(snapshot, @"
        › Bold plain
        marker dim: true, first word bold: true, trailing word bold: false
        ");
    }

    #[test]
    fn vt100_prompt_keeps_text_element_accent_with_known_or_missing_palette() {
        use crate::history_cell::HistoryCell;
        use crate::history_cell::new_user_prompt;
        use codex_protocol::user_input::TextElement;

        for colors in [
            None,
            Some(crate::terminal_probe::DefaultColors {
                fg: (30, 30, 30),
                bg: (255, 255, 255),
            }),
            Some(crate::terminal_probe::DefaultColors {
                fg: (238, 238, 238),
                bg: (16, 16, 16),
            }),
        ] {
            crate::terminal_palette::with_test_default_colors(colors, || {
                let message = "[Image #1] details";
                let element = TextElement::new((0..10).into(), Some("[Image #1]".into()));
                let lines = new_user_prompt(message.into(), vec![element], vec![], vec![])
                    .display_hyperlink_lines(/*width*/ 30);
                for policy in [
                    HistoryLineWrapPolicy::PreWrap,
                    HistoryLineWrapPolicy::Terminal,
                ] {
                    let rows = wrap_history_hyperlink_lines(
                        &lines[1..2],
                        /*wrap_width*/ 30,
                        policy,
                        Narrow,
                    );
                    let mut backend = VT100Backend::new(/*width*/ 30, /*height*/ 1);
                    write_history_line(&mut backend, &rows[0], /*wrap_width*/ 30, Narrow).unwrap();
                    let screen = backend.vt100().screen();
                    let element = screen.cell(/*row*/ 0, /*col*/ 2).unwrap();
                    let plain = screen.cell(/*row*/ 0, /*col*/ 13).unwrap();
                    assert_ne!(element.fgcolor(), plain.fgcolor());
                    assert_eq!(element.bgcolor(), plain.bgcolor());
                }
            });
        }
    }

    #[test]
    fn vt100_async_reply_keeps_inline_code_color_with_known_or_missing_palette() {
        use crate::async_question_reply::AsyncQuestionReply;
        use crate::history_cell::HistoryCell;
        use crate::history_cell::new_user_prompt;

        for colors in [
            None,
            Some(crate::terminal_probe::DefaultColors {
                fg: (30, 30, 30),
                bg: (255, 255, 255),
            }),
            Some(crate::terminal_probe::DefaultColors {
                fg: (238, 238, 238),
                bg: (16, 16, 16),
            }),
        ] {
            crate::terminal_palette::with_test_default_colors(colors, || {
                let answer = "Use `main`";
                let reply = AsyncQuestionReply {
                    question_item_id: "ask".into(),
                    question: "Which branch?".into(),
                    answer: answer.into(),
                };
                let lines = new_user_prompt(answer.into(), vec![], vec![], vec![])
                    .with_async_replies(vec![reply], std::path::Path::new("."))
                    .display_hyperlink_lines(/*width*/ 30);
                let row = lines
                    .iter()
                    .find(|row| row.line.to_string().contains("Use main"))
                    .unwrap();
                let mut backend = VT100Backend::new(/*width*/ 30, /*height*/ 1);
                write_history_line(&mut backend, row, /*wrap_width*/ 30, Narrow).unwrap();
                let screen = backend.vt100().screen();
                let plain = screen.cell(/*row*/ 0, /*col*/ 2).unwrap();
                let code = screen.cell(/*row*/ 0, /*col*/ 6).unwrap();
                let (r, g, b) = colors.map_or((238, 238, 238), |colors| colors.fg);
                assert_eq!(plain.fgcolor(), vt100::Color::Rgb(r, g, b));
                assert_ne!(code.fgcolor(), plain.fgcolor());
            });
        }
    }

    #[test]
    fn rtl_transcript_stream_matches_finalized_scrollback() {
        use crate::history_cell::AgentMarkdownCell;
        use crate::history_cell::HistoryCell;
        use crate::history_cell::HistoryRenderMode;
        use crate::history_cell::StreamingAgentTailCell;
        use crate::history_cell::new_user_prompt;
        use crate::streaming::controller::StreamController;
        use crate::terminal_hyperlinks::bidi;
        use pretty_assertions::assert_eq;
        let cwd = std::path::Path::new(".");
        let width = 48;
        let mut stream =
            StreamController::new(Some(usize::from(width) - 2), cwd, HistoryRenderMode::Rich);
        stream.push("افتح `--file.rs` ثم ش");
        stream.push("غل Codex 123 (مَرْحَبًا)");
        let live_last_line = |stream: &StreamController| {
            let preview = stream.current_tail_lines();
            let tail = StreamingAgentTailCell::new(preview, stream.tail_starts_stream());
            let mut live = tail.display_hyperlink_lines(width);
            bidi::paint_rows(&mut live, width.into());
            live.last().unwrap().line.to_string()
        };
        let live_paragraph = live_last_line(&stream);
        stream.push("\n\n### اكتب شرح Google Gemini هنا");
        let live_heading = live_last_line(&stream);
        stream.push("\n\nاللون: `#145C43` أخضر");
        let live_color = live_last_line(&stream);
        stream.push("\n\n1. «غيّر اللون إلى `#145C43`. حافظ على النص»");
        let live_item = live_last_line(&stream);
        let (committed, source) = stream.finalize();
        let finalized = AgentMarkdownCell::new(source.unwrap(), cwd);
        let question = "مرحبا https://example.org/?a=1&b=2#help";
        let prompt = new_user_prompt(question.into(), vec![], vec![], vec![]);
        let mut lines = prompt.display_hyperlink_lines(width);
        lines.extend(committed.unwrap().display_hyperlink_lines(width));
        lines.extend(finalized.display_hyperlink_lines(width));
        let backend = VT100Backend::new(width, /*height*/ 20);
        let mut term = crate::custom_terminal::Terminal::with_options(backend).unwrap();
        term.bidi_layout = true;
        term.set_viewport_area(Rect::new(
            /*x*/ 0, /*y*/ 19, width, /*height*/ 1,
        ));
        let size = term.last_known_screen_size;
        insert_history_hyperlink_lines_with_mode_and_wrap_policy(
            &mut term,
            &lines,
            InsertHistoryMode::Standard,
            HistoryLineWrapPolicy::PreWrap,
            size,
        )
        .unwrap();
        let rows = term
            .backend()
            .vt100()
            .screen()
            .rows(/*start*/ 0, width)
            .filter(|row| !row.trim().is_empty())
            .collect::<Vec<_>>();
        assert_eq!(rows.len(), 9);
        assert_eq!(rows[1..5], rows[5..]);
        assert_eq!(
            [live_paragraph, live_heading, live_color, live_item],
            rows[1..5]
        );
        insta::assert_snapshot!(rows[..5].join("\n"));
    }

    #[test]
    fn vt100_user_message_url_wrap_preserves_gutter_and_background() {
        use crate::history_cell::HistoryCell;
        use crate::history_cell::UserHistoryCell;

        let width = 36;
        let height = 12;
        let backend = VT100Backend::new(width, height);
        let mut term = crate::custom_terminal::Terminal::with_options(backend).expect("terminal");
        term.set_viewport_area(Rect::new(
            /*x*/ 0,
            /*y*/ height - 1,
            /*width*/ width,
            /*height*/ 1,
        ));

        let url = "https://example.test/forwarded/threads/10930?page=1&queue=customer_support_unprocessed&forwardedScope=all";
        let cell = UserHistoryCell {
            presentation: Default::default(),
            message: url.to_string(),
            text_elements: Vec::new(),
            local_image_paths: Vec::new(),
            remote_image_urls: Vec::new(),
        };
        let lines = cell
            .display_hyperlink_lines(width)
            .into_iter()
            .map(|line| line.style(ratatui::style::Style::default().bg(Color::Blue)))
            .collect::<Vec<_>>();

        let screen_size = term.last_known_screen_size;
        insert_history_hyperlink_lines_with_mode_and_wrap_policy(
            &mut term,
            &lines,
            InsertHistoryMode::Standard,
            HistoryLineWrapPolicy::PreWrap,
            screen_size,
        )
        .expect("insert wrapped user message");

        let screen = term.backend().vt100().screen();
        let rows = screen.rows(/*start*/ 0, width).collect::<Vec<_>>();
        let message_rows = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| !row.trim().is_empty())
            .collect::<Vec<_>>();

        assert!(message_rows.len() > 1, "expected wrapped URL: {rows:?}");
        assert!(
            message_rows[0].1.starts_with("› "),
            "the first user-message row must retain its prompt: {rows:?}"
        );
        assert!(
            message_rows
                .iter()
                .skip(/*n*/ 1)
                .all(|(_, row)| row.starts_with("  ")),
            "all wrapped URL rows must preserve the message gutter: {rows:?}"
        );
        assert_eq!(
            message_rows
                .iter()
                .enumerate()
                .map(|(index, (_, row))| {
                    if index == 0 {
                        row.strip_prefix("› ").unwrap().trim()
                    } else {
                        row.trim()
                    }
                })
                .collect::<String>(),
            url
        );
        for (row, _) in message_rows {
            assert_ne!(
                screen.cell(row as u16, /*col*/ 0).unwrap().bgcolor(),
                vt100::Color::Default,
                "wrapped user-message gutter lost its background on row {row}"
            );
            assert_ne!(
                screen
                    .cell(row as u16, /*col*/ width - 1)
                    .unwrap()
                    .bgcolor(),
                vt100::Color::Default,
                "wrapped user-message row lost its background after the URL on row {row}"
            );
        }
    }

    #[test]
    fn vt100_prefixed_mixed_url_line_wraps_suffix_words_together() {
        let width: u16 = 24;
        let height: u16 = 10;
        let backend = VT100Backend::new(width, height);
        let mut term = crate::custom_terminal::Terminal::with_options(backend).expect("terminal");
        let viewport = Rect::new(0, height - 1, width, 1);
        term.set_viewport_area(viewport);

        let url = "https://example.test/path/abcdef12345";
        let line: Line<'static> = Line::from(vec![
            "  │ ".into(),
            "see ".into(),
            url.into(),
            " tail words".into(),
        ]);

        insert_history_lines(&mut term, vec![line]).expect("insert mixed history");

        let rows: Vec<String> = term.backend().vt100().screen().rows(0, width).collect();
        assert!(
            rows.iter().any(|r| r.contains("│ see")),
            "expected prefixed prose before URL, rows: {rows:?}"
        );
        assert!(
            rows.iter().any(|r| r.contains("tail words")),
            "expected suffix words to wrap as a phrase, rows: {rows:?}"
        );
    }

    #[test]
    fn vt100_prefixed_mixed_url_line_preserves_prefix_on_wrapped_rows() {
        let width: u16 = 24;
        let height: u16 = 10;
        let backend = VT100Backend::new(width, height);
        let mut term = crate::custom_terminal::Terminal::with_options(backend).expect("terminal");
        let viewport = Rect::new(
            /*x*/ 0,
            /*y*/ height - 1,
            /*width*/ width,
            /*height*/ 1,
        );
        term.set_viewport_area(viewport);

        let line: Line<'static> = Line::from(vec![
            "  ".into(),
            "see https://example.com and enough trailing prose to force another wrapped row".into(),
        ]);

        insert_history_lines(&mut term, vec![line]).expect("insert mixed history");

        let rows: Vec<String> = term.backend().vt100().screen().rows(0, width).collect();
        let continuation_row = rows
            .iter()
            .find(|row| row.contains("prose to force another"))
            .unwrap_or_else(|| panic!("expected continuation row in screen rows: {rows:?}"));

        assert!(
            continuation_row.starts_with("  "),
            "expected wrapped continuation row to keep the original prefix, rows: {rows:?}"
        );
    }

    #[test]
    fn vt100_prefixed_non_url_line_preserves_prefix_on_wrapped_rows() {
        let width: u16 = 32;
        let height: u16 = 10;
        let backend = VT100Backend::new(width, height);
        let mut term = crate::custom_terminal::Terminal::with_options(backend).expect("terminal");
        let viewport = Rect::new(
            /*x*/ 0,
            /*y*/ height - 1,
            /*width*/ width,
            /*height*/ 1,
        );
        term.set_viewport_area(viewport);

        let line = Line::from(
            "      dog while this deliberately long string tests code block scrolling versus soft wrapping",
        );

        insert_history_lines(&mut term, vec![line]).expect("insert prefixed history");

        let rows: Vec<String> = term.backend().vt100().screen().rows(0, width).collect();
        let continuation_row = rows
            .iter()
            .find(|row| row.contains("tests code block scrolling"))
            .unwrap_or_else(|| panic!("expected continuation row in screen rows: {rows:?}"));

        assert!(
            continuation_row.starts_with("      "),
            "expected wrapped continuation row to keep the original prefix, rows: {rows:?}"
        );
    }

    #[test]
    fn vt100_terminal_wrap_policy_does_not_pre_wrap_long_paragraph() {
        let width: u16 = 20;
        let height: u16 = 8;
        let backend = VT100Backend::new(width, height);
        let mut term = crate::custom_terminal::Terminal::with_options(backend).expect("terminal");
        let viewport = Rect::new(0, height - 1, width, 1);
        term.set_viewport_area(viewport);

        let line = Line::from("alpha beta gamma delta epsilon zeta");

        insert_history_lines_with_wrap_policy(
            &mut term,
            vec![line],
            HistoryLineWrapPolicy::Terminal,
        )
        .expect("insert raw history");

        let rows: Vec<String> = term.backend().vt100().screen().rows(0, width).collect();
        assert!(
            rows.iter()
                .any(|row| row.trim_end() == "alpha beta gamma del"),
            "expected terminal soft-wrap instead of Codex word pre-wrap, rows: {rows:?}"
        );
    }

    #[test]
    fn vt100_zellij_raw_insert_keeps_soft_wrapped_tail_above_viewport() {
        let width: u16 = 20;
        let height: u16 = 8;
        let backend = VT100Backend::new(width, height);
        let mut term = crate::custom_terminal::Terminal::with_options(backend).expect("terminal");
        let viewport = Rect::new(
            /*x*/ 0,
            /*y*/ height - 2,
            /*width*/ width,
            /*height*/ 2,
        );
        term.set_viewport_area(viewport);

        let line = Line::from("raw-start-aaaaaaaaaaaaaaaaaaaaaaaa-tail-must-remain");
        insert_history_lines_with_mode_and_wrap_policy(
            &mut term,
            vec![line],
            InsertHistoryMode::FullScreen,
            HistoryLineWrapPolicy::Terminal,
        )
        .expect("insert Zellij raw history");

        let rows: Vec<String> = term.backend().vt100().screen().rows(0, width).collect();
        insta::assert_snapshot!("zellij_raw_terminal_wrap_above_viewport", rows.join("\n"));
        let history_rows = rows[..usize::from(term.viewport_area.y)]
            .iter()
            .map(|row| row.trim_end())
            .collect::<String>();
        let viewport_rows = rows[usize::from(term.viewport_area.y)..].join("\n");
        assert!(
            history_rows.contains("tail-must-remain"),
            "expected wrapped raw tail above the viewport, rows: {rows:?}"
        );
        assert!(
            !viewport_rows.contains("tail-must-remain"),
            "raw tail must not be written through the viewport, rows: {rows:?}"
        );
    }

    #[test]
    fn vt100_zellij_raw_replay_keeps_overflowing_soft_wrapped_tail_above_viewport() {
        let width: u16 = 20;
        let height: u16 = 8;
        let backend = VT100Backend::new(width, height);
        let mut term = crate::custom_terminal::Terminal::with_options(backend).expect("terminal");
        term.set_viewport_area(Rect::new(
            /*x*/ 0, /*y*/ 0, /*width*/ width, /*height*/ 2,
        ));

        let line = Line::from(format!("raw-start-{}tail-must-remain", "a".repeat(130)));
        insert_history_lines_with_mode_and_wrap_policy(
            &mut term,
            vec![line],
            InsertHistoryMode::FullScreen,
            HistoryLineWrapPolicy::Terminal,
        )
        .expect("replay Zellij raw history");

        let rows: Vec<String> = term.backend().vt100().screen().rows(0, width).collect();
        insta::assert_snapshot!(
            "zellij_raw_terminal_wrap_overflow_above_viewport",
            rows.join("\n")
        );
        let history_rows = rows[..usize::from(term.viewport_area.y)]
            .iter()
            .map(|row| row.trim_end())
            .collect::<String>();
        let viewport_rows = rows[usize::from(term.viewport_area.y)..].join("\n");
        assert!(
            history_rows.contains("tail-must-remain"),
            "expected overflowing raw tail above the viewport, rows: {rows:?}"
        );
        assert!(
            !viewport_rows.contains("tail-must-remain"),
            "overflowing raw tail must not be written through the viewport, rows: {rows:?}"
        );
    }

    #[test]
    fn vt100_unwrapped_url_like_clears_continuation_rows() {
        let width: u16 = 20;
        let height: u16 = 10;
        let backend = VT100Backend::new(width, height);
        let mut term = crate::custom_terminal::Terminal::with_options(backend).expect("terminal");
        let viewport = Rect::new(0, height - 1, width, 1);
        term.set_viewport_area(viewport);

        let filler_line: Line<'static> = Line::from(vec![
            "  │ ".into(),
            "XXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXX".into(),
        ]);
        insert_history_lines(&mut term, vec![filler_line]).expect("insert filler history");

        let url_like = "example.test/api/v1/short";
        let url_line: Line<'static> = Line::from(vec!["  │ ".into(), url_like.into()]);
        insert_history_lines(&mut term, vec![url_line]).expect("insert url-like history");

        let rows: Vec<String> = term.backend().vt100().screen().rows(0, width).collect();
        let first_row = rows
            .iter()
            .position(|row| row.contains("│ example.test/api"))
            .unwrap_or_else(|| panic!("expected url-like first row in screen rows: {rows:?}"));
        assert!(
            first_row + 1 < rows.len(),
            "expected a continuation row for wrapped URL-like line, rows: {rows:?}"
        );
        let continuation_row = rows[first_row + 1].trim_end();

        assert!(
            continuation_row.contains("/v1/short") || continuation_row.contains("short"),
            "expected continuation row to contain wrapped URL-like tail, got: {continuation_row:?}"
        );
        assert!(
            !continuation_row.contains('X'),
            "expected continuation row to be cleared before writing wrapped URL-like content, got: {continuation_row:?}"
        );
    }

    #[test]
    fn vt100_long_unwrapped_url_preserves_adjacent_history() {
        let width: u16 = 20;
        let height: u16 = 8;
        let backend = VT100Backend::new(width, height);
        let mut term = crate::custom_terminal::Terminal::with_options(backend).expect("terminal");
        term.set_viewport_area(Rect::new(0, 0, width, 1));

        let prompt = "Write a long URL as output for testing";
        insert_history_lines(&mut term, vec![Line::from(prompt)]).expect("insert prompt line");

        // The first 界 cannot fit in the last column, so the final x needs a third row.
        let long_url = "https://test.org/界界界界界界界界界界x";
        let url_line: Line<'static> = Line::from(vec!["• ".into(), long_url.into()]);
        insert_history_lines(&mut term, vec![url_line]).expect("insert long url line");

        let rows: Vec<String> = term
            .backend()
            .vt100()
            .screen()
            .rows(0, width)
            .take(usize::from(term.viewport_area.y))
            .collect();
        insta::assert_snapshot!(rows.join("\n"), @r"
        Write a long URL as
        output for testing
        • https://test.org/
        界界界界界界界界界界
        x
        ");
    }
}
