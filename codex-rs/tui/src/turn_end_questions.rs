//! Interpret top-level question containers in assistant Markdown.
//!
//! Only remove the markers if every question is complete and valid. Keep authored
//! prompt Markdown and source order so replies can identify the original question.

use crate::assistant_directives::QuoteEscaping;
use crate::assistant_directives::is_name_byte;
use crate::assistant_directives::parse_assistant_directive;
use itertools::Itertools;
use pulldown_cmark::BrokenLink;
use pulldown_cmark::Event;
use pulldown_cmark::Options;
use pulldown_cmark::Parser;
use pulldown_cmark::RefDefs;
use pulldown_cmark::Tag;
use pulldown_cmark::TagEnd;
use std::ops::Range;

const MARKER: &str = ":::question_for_user";

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TurnEndQuestion {
    /// Byte range of the complete question in the visible Markdown.
    pub(crate) visible_range: Range<usize>,
    pub(crate) prompt: String,
    pub(crate) description: Option<String>,
    pub(crate) options: Vec<TurnEndOption>,
    /// Desktop numbers choices starting at one.
    pub(crate) recommended_option_number: Option<usize>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TurnEndOption {
    pub(crate) label: String,
    pub(crate) body: Option<String>,
}

/// Recognize unsupported labels and malformed attributes too. Skipping them would
/// assign the wrong ordinal to every later question.
fn container_name(line: &str) -> Option<&str> {
    let header = line.strip_prefix(":::")?;
    if !header.as_bytes().first()?.is_ascii_alphabetic() {
        return None;
    }
    let length = header.bytes().take_while(|b| is_name_byte(*b)).count();
    let (name, suffix) = header.split_at(length);
    // A file citation is a leaf directive even with three colons.
    if name == "codex-file-citation" {
        return None;
    }
    let suffix = suffix.trim_start();
    (name == "question_for_user"
        || suffix.is_empty()
        || (suffix.starts_with(['{', '[']) && suffix.ends_with(['}', ']'])))
    .then_some(name)
}

/// Yield question markers in source order, including the whole line's byte range.
/// Keep invalid openers within a question so the entire batch can be rejected.
pub(crate) fn container_markers(
    markdown: &str,
) -> impl Iterator<Item = (Range<usize>, &str)> + Clone {
    let options = Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES;
    let mut nested = Vec::new();
    let mut protected = Vec::new();
    let literals =
        crate::markdown_render::literal_ranges(markdown, options, |tag, range| match tag {
            Tag::Item | Tag::BlockQuote => nested.push(range),
            Tag::Emphasis | Tag::Strong | Tag::Strikethrough | Tag::Table(_) => {
                protected.push(range)
            }
            _ => {}
        });
    let displays = crate::markdown_render::question_math_ranges(markdown, options);
    let mut literals = literals
        .into_iter()
        .merge_by(protected, |a, b| a.start <= b.start)
        .merge_by(displays, |a, b| a.start <= b.start)
        .peekable();
    let mut nested = nested.into_iter().peekable();
    let (mut nested_end, mut nested_indent) = (0, 0);
    let mut depth = 0;
    let mut in_question = false;
    let mut end = 0;
    markdown.split_inclusive('\n').filter_map(move |line| {
        let start = end;
        end += line.len();
        let marker = line.trim();
        if !marker.starts_with(":::") {
            return None;
        }
        let indent = line.len() - line.trim_start().len();
        if indent > 3 || !line[..indent].trim_matches(' ').is_empty() {
            return None;
        }
        let at = start + indent;
        while literals.next_if(|range| range.end <= at).is_some() {}
        while let Some(range) = nested.next_if(|range| range.start <= at) {
            if range.end > nested_end {
                nested_end = range.end;
                nested_indent = content_indent(markdown[range].lines().next()?).unwrap_or(1);
            }
        }
        // A closer aligned with list content is part of the example or option.
        // Only an outdented closer can end the item's lazy continuation.
        if literals.peek().is_some_and(|range| range.contains(&at))
            || (at < nested_end && (marker != ":::" || indent >= nested_indent))
        {
            return None;
        }
        if marker == ":::" {
            if depth > 0 || in_question {
                nested_end = 0;
            }
            if depth > 0 {
                depth -= 1;
                return None;
            }
            if !in_question {
                return None;
            }
            in_question = false;
        } else {
            let partial = end == markdown.len() && MARKER.starts_with(marker);
            let question = partial || container_name(marker)? == "question_for_user";
            if depth > 0 || (!in_question && !question) {
                depth += 1;
                return None;
            }
            in_question = true;
        }
        Some((start..end, marker))
    })
}

pub(crate) fn extract(markdown: &mut String) -> Vec<TurnEndQuestion> {
    if !markdown.contains(MARKER) {
        return Vec::new();
    }

    let mut visible = String::new();
    let mut copied = 0;
    let mut questions = Vec::new();
    let mut reference_source = String::new();
    let mut markers = container_markers(markdown);
    if markdown.contains("]:") {
        // The visible document separates questions from prose with blank lines.
        // Otherwise a definition just after ::: can continue the last list item.
        let mut start = 0;
        for (line, _) in markers.clone() {
            reference_source.push_str(&markdown[start..line.start]);
            reference_source.push('\n');
            start = line.end;
        }
        reference_source.push_str(&markdown[start..]);
    }
    let source = Parser::new(&reference_source);
    let references = source.reference_definitions();
    while let Some((opening, header)) = markers.next() {
        let Some((closing, ":::")) = markers.next() else {
            return Vec::new();
        };
        let body = &markdown[opening.end..closing.start];
        visible.push_str(&markdown[copied..opening.start]);
        if !visible.is_empty() && !visible.ends_with("\n\n") {
            visible.push('\n');
        }
        let Some(question) = parse_body(header, body, references, &mut visible) else {
            return Vec::new();
        };
        if markdown[closing.clone()].ends_with('\n') {
            visible.push_str("\n\n");
        }
        copied = closing.end;
        questions.push(question);
    }
    drop(markers);
    if questions.is_empty() {
        return Vec::new();
    }
    visible.push_str(&markdown[copied..]);
    *markdown = visible;
    questions
}

fn parse_body(
    header: &str,
    body: &str,
    references: &RefDefs<'_>,
    visible: &mut String,
) -> Option<TurnEndQuestion> {
    let mut recommended_option_number = None;
    if header != MARKER {
        let directive = parse_assistant_directive(header, QuoteEscaping::Backslash)?;
        if directive.raw != header {
            return None;
        }
        if let Some(number) = directive.attributes.get("recommend") {
            recommended_option_number = Some(number.parse::<usize>().ok()?);
        }
    }

    let mut description = None;
    let mut options = Vec::new();
    let mut saw_list = false;
    // Collect the plain answer from the body parser, not by parsing each line
    // again. The first Markdown break separates the label from its detail.
    let mut item = None::<String>;
    let mut link_end = 0;
    // A question can refer to links defined in the surrounding message.
    let resolve = |link: BrokenLink<'_>| {
        let def = references.get(&link.reference)?;
        Some((
            def.dest.clone(),
            def.title.clone().unwrap_or_else(|| "".into()),
        ))
    };
    let parser = Parser::new_with_broken_link_callback(
        body,
        Options::ENABLE_TASKLISTS | Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH,
        references.iter().next().map(|_| resolve),
    );
    if parser.reference_definitions().iter().next().is_some() {
        return None;
    }
    let mut events = parser.into_offset_iter();
    let (event, range) = events.next()?;
    let block = body[range.clone()].trim_end();
    let title = range.start..range.start + block.len();
    let prompt = match event {
        Event::Start(Tag::Paragraph) => block,
        Event::Start(Tag::Heading { .. }) => match block.rsplit_once('\n') {
            Some((text, _underline)) => text,
            None => {
                let text = block.trim_start_matches('#');
                let base = text.trim_end_matches('#');
                if base.ends_with(' ') || base.trim().is_empty() {
                    base
                } else {
                    text
                }
            }
        },
        _ => return None,
    }
    .trim();
    for (event, range) in events {
        match event {
            Event::Start(Tag::Paragraph) if item.is_some() => {}
            Event::Start(Tag::Paragraph) if !saw_list && description.is_none() => {
                description = Some(body[range].trim().to_owned());
            }
            Event::Start(Tag::List(Some(1))) if !saw_list => saw_list = true,
            Event::Start(Tag::Item) => {
                check_indent(&body[range])?;
                item = Some(String::new());
            }
            Event::End(TagEnd::Item) => {
                let text = item.take()?;
                let (label, detail) = text.trim_end().split_once('\n').unwrap_or((&text, ""));
                let label = label.trim();
                if label.is_empty() {
                    return None;
                }
                let detail = detail.lines().map(str::trim).join(" ");
                options.push(TurnEndOption {
                    label: label.to_owned(),
                    body: (!detail.is_empty()).then_some(detail),
                });
            }
            Event::Text(text) | Event::Code(text) if item.is_some() => {
                item.as_mut()?.push_str(&text)
            }
            Event::SoftBreak | Event::HardBreak | Event::End(TagEnd::Paragraph)
                if item.is_some() =>
            {
                // A link's wrapped text belongs together, even across source lines.
                item.as_mut()?
                    .push(if range.end < link_end { ' ' } else { '\n' });
            }
            Event::Start(Tag::Link { .. } | Tag::Image { .. }) => {
                link_end = link_end.max(range.end);
            }
            Event::Start(Tag::Emphasis | Tag::Strong | Tag::Strikethrough) => {}
            Event::Start(_) | Event::Rule | Event::TaskListMarker(_) => return None,
            _ => {}
        }
    }
    if prompt.is_empty()
        || !options.iter().map(|option| &option.label).all_unique()
        || recommended_option_number.is_some_and(|number| !(1..=options.len()).contains(&number))
    {
        return None;
    }

    let rest = body[title.end..].trim_end_matches(['\n', '\r']);
    visible.push_str(&body[..title.start]);
    let title_start = visible.len();
    let heading = &body[title] != prompt;
    if heading
        && !matches!(
            Parser::new(prompt).next(),
            Some(Event::Start(Tag::Paragraph))
        )
    {
        // Preserve literal heading text like “> Why?” and “1. Why?” as a paragraph.
        let (digits, suffix) =
            prompt.split_at(prompt.bytes().take_while(u8::is_ascii_digit).count());
        visible.push_str(digits);
        visible.push('\\');
        visible.push_str(suffix);
    } else {
        visible.push_str(prompt);
    }
    // Keep a heading and its description in separate paragraphs.
    if heading && !rest.is_empty() && !rest.starts_with("\n\n") {
        visible.push('\n');
    }
    visible.push_str(rest);
    Some(TurnEndQuestion {
        visible_range: title_start..visible.len(),
        prompt: prompt.to_owned(),
        description,
        options,
        recommended_option_number,
    })
}

/// Continuation lines align with the content after a Markdown list marker.
fn content_indent(first: &str) -> Option<usize> {
    let (_, content) = first.trim_start().split_once([' ', '\t'])?;
    let content = content.trim_start();
    (!content.is_empty()).then(|| columns(&first[..first.len() - content.len()]))
}

fn check_indent(item: &str) -> Option<()> {
    let mut lines = item.trim_end().lines();
    let indent = content_indent(lines.next()?)?;
    for line in lines.skip_while(|line| line.trim().is_empty()) {
        let text = line.trim_start();
        if text.is_empty() || columns(&line[..line.len() - text.len()]) < indent {
            return None;
        }
    }
    Some(())
}

fn columns(indent: &str) -> usize {
    indent
        .chars()
        .fold(0, |n, ch| if ch == '\t' { n + 4 - n % 4 } else { n + 1 })
}

#[cfg(test)]
#[path = "turn_end_questions_tests.rs"]
mod tests;
