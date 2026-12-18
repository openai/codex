//! One readable block for collapsed questions. Keep TeX as source and never
//! lay out tables, highlight code, or resolve link destinations.

use super::*;
use crate::history_cell::sanitize_user_text;

pub(crate) fn question_preview(input: &str) -> Line<'static> {
    // A single grapheme can contain thousands of combining marks.
    let end = input.floor_char_boundary(2048);
    let mut more = end < input.len();
    let text = sanitize_user_text(input[..end].into());
    let mut source = text.trim_start_matches('\n');
    // Let the parser distinguish pipe prose from a table, but never give
    // the table parser body rows to expand to the width of a wide header.
    if let Some((head, _)) = source.split_once('\n')
        && head.contains('|')
    {
        let prefix = source.split_inclusive('\n').take(2).collect::<String>();
        let mut parser = Parser::new_ext(&prefix, Options::ENABLE_TABLES);
        if matches!(parser.next(), Some(Event::Start(Tag::Table(_)))) {
            source = head.trim().trim_matches('|').trim();
            more = true;
        }
    }
    let options = Options::ENABLE_STRIKETHROUGH;
    let math = math::MathMarkdown::parse(
        source, options, /*width*/ None, /*render_math*/ false,
    );
    let events = Parser::new_ext(&math.markdown, options).into_offset_iter();
    let mut code = false;
    let mut styles = Vec::new();
    let mut style = Style::default();
    let mut line = Line::default();
    for (event, range) in math.events(events) {
        match event {
            Event::Start(tag) => {
                styles.push(style);
                match tag {
                    Tag::Strong => style = style.bold(),
                    Tag::Emphasis => style = style.italic(),
                    Tag::Strikethrough => style = style.crossed_out(),
                    Tag::CodeBlock(_) => code = true,
                    Tag::BlockQuote => line.push_span("> "),
                    Tag::List(Some(n)) => line.push_span(format!("{n}. ")),
                    _ => {}
                }
            }
            Event::End(tag) => {
                code = false;
                style = styles.pop().unwrap_or_default();
                if !line.spans.is_empty()
                    && (styles.is_empty() || matches!(tag, TagEnd::Paragraph | TagEnd::Item))
                {
                    more |= !source[range.end..].trim().is_empty();
                    break;
                }
            }
            Event::Code(code) => {
                line.push_span(Span::styled(code.into_string(), style.underlined()))
            }
            Event::Text(value) if code => {
                if let Some(first) = value.lines().find(|row| !row.trim().is_empty()) {
                    line.push_span(Span::styled(first.to_owned(), style.underlined()));
                    more = true;
                    break;
                }
            }
            Event::Text(value) | Event::Html(value) | Event::InlineHtml(value) => {
                // A link cut inside its target becomes literal Markdown. Stop at
                // the closing bracket, keeping the label and no part of the URL.
                if more && source[range.start..].starts_with("](") {
                    if let Some(open) = line.spans.iter().rposition(|span| span.content == "[") {
                        line.spans.remove(open);
                    }
                    break;
                }
                let value = sanitize_user_text(value.as_ref().into());
                line.push_span(Span::styled(value.replace('\n', " "), style));
            }
            Event::SoftBreak | Event::HardBreak => line.push_span(" "),
            Event::Rule | Event::FootnoteReference(_) | Event::TaskListMarker(_) => {}
        }
    }
    if more || line.spans.is_empty() {
        line.push_span("…");
    }
    line
}
