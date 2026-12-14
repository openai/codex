use super::MarkdownStyles;
use crate::render::highlight::set_syntax_theme;
use crate::style::accent_color;
use pretty_assertions::assert_eq;
use ratatui::style::Modifier;
use ratatui::style::Stylize;
use ratatui::text::Line;
use ratatui::text::Span;
use ratatui::text::Text;
use std::path::Path;

use crate::markdown_render::render_markdown_lines_with_width_and_cwd;
use crate::markdown_render::render_markdown_text;
use crate::markdown_render::render_markdown_text_with_width;
use crate::markdown_render::render_markdown_text_with_width_and_cwd;
use insta::assert_debug_snapshot;
use insta::assert_snapshot;

fn render_markdown_text_for_cwd(input: &str, cwd: &Path) -> Text<'static> {
    render_markdown_text_with_width_and_cwd(input, /*width*/ None, Some(cwd))
}

fn plain_lines(text: &Text<'_>) -> Vec<String> {
    text.lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.clone())
                .collect::<String>()
        })
        .collect()
}

#[test]
fn bare_url_with_tilde_keeps_complete_hyperlink() {
    let destination = "https://www.cs.tufts.edu/~nr/cs257/archive/olin-shivers/dissertation.pdf";
    let lines = render_markdown_lines_with_width_and_cwd(
        destination,
        /*width*/ Some(80),
        /*cwd*/ None,
    );
    let rendered = lines
        .iter()
        .map(|line| {
            let text = line
                .line
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>();
            let hyperlinks = line
                .hyperlinks
                .iter()
                .map(|link| (link.columns.clone(), link.destination.as_str()))
                .collect::<Vec<_>>();
            (text, hyperlinks)
        })
        .collect::<Vec<_>>();

    assert_debug_snapshot!(rendered);
}

#[test]
fn table_url_with_tilde_keeps_complete_hyperlink() {
    let destination = "https://www.cs.tufts.edu/~nr/cs257/archive/olin-shivers/dissertation.pdf";
    let markdown = format!("| URL |\n| --- |\n| {destination} |\n");
    let lines = render_markdown_lines_with_width_and_cwd(
        &markdown,
        /*width*/ Some(32),
        /*cwd*/ None,
    );
    let destinations = lines
        .iter()
        .flat_map(|line| line.hyperlinks.iter())
        .map(|link| link.destination.as_str())
        .collect::<Vec<_>>();

    assert!(!destinations.is_empty());
    assert_eq!(destinations, vec![destination; destinations.len()]);
}

#[test]
fn links_keep_their_columns_after_styled_fragments() {
    let input = "**界** [a](https://example.com/a) _b_ [`c`](https://example.com/c) [d](https://example.com/d)\n\n[e](https://example.com/e)";
    let lines = super::render_markdown_lines_with_width_cwd_and_hidden_link_destinations(
        input,
        /*width*/ None,
        /*cwd*/ None,
        &|_| true,
    );
    let links = lines
        .iter()
        .flat_map(|line| line.hyperlinks.iter())
        .map(|link| (link.columns.clone(), link.destination.as_str()))
        .collect::<Vec<_>>();
    assert_eq!(
        links,
        vec![
            (3..4, "https://example.com/a"),
            (7..8, "https://example.com/c"),
            (9..10, "https://example.com/d"),
            (0..1, "https://example.com/e"),
        ],
    );
}

#[test]
fn merged_text_events_preserve_entity_decoding() {
    let source = "https://example.com/a&amp;b~c";
    let destination = "https://example.com/a&b~c";
    let lines = render_markdown_lines_with_width_and_cwd(
        source,
        /*width*/ Some(80),
        /*cwd*/ None,
    );
    let rendered = lines
        .iter()
        .map(|line| {
            let text = line
                .line
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>();
            let hyperlinks = line
                .hyperlinks
                .iter()
                .map(|link| (link.columns.clone(), link.destination.as_str()))
                .collect::<Vec<_>>();
            (text, hyperlinks)
        })
        .collect::<Vec<_>>();

    assert_eq!(
        rendered,
        vec![(
            destination.to_string(),
            vec![(0..destination.len(), destination)],
        )],
    );
}

#[test]
fn empty() {
    assert_eq!(render_markdown_text(""), Text::default());
}

#[test]
fn paragraph_single() {
    assert_eq!(
        render_markdown_text("Hello, world!"),
        Text::from("Hello, world!")
    );
}

#[test]
fn paragraph_soft_break() {
    assert_eq!(
        render_markdown_text("Hello\nWorld"),
        Text::from_iter(["Hello", "World"])
    );
}

#[test]
fn paragraph_multiple() {
    assert_eq!(
        render_markdown_text("Paragraph 1\n\nParagraph 2"),
        Text::from_iter(["Paragraph 1", "", "Paragraph 2"])
    );
}

#[test]
fn headings() {
    set_syntax_theme(syntect::highlighting::Theme::default());
    let md = "# Heading 1\n## Heading 2\n### Heading 3\n#### Heading 4\n##### Heading 5\n###### Heading 6\n";
    let text = render_markdown_text(md);
    let expected = Text::from_iter([
        Line::from_iter(["# ".bold().underlined(), "Heading 1".bold().underlined()]),
        Line::default(),
        Line::from_iter(["## ".bold(), "Heading 2".bold()]),
        Line::default(),
        Line::from_iter(["### ".bold().italic(), "Heading 3".bold().italic()]),
        Line::default(),
        Line::from_iter(["#### ".italic(), "Heading 4".italic()]),
        Line::default(),
        Line::from_iter(["##### ".italic(), "Heading 5".italic()]),
        Line::default(),
        Line::from_iter(["###### ".italic(), "Heading 6".italic()]),
    ]);
    assert_eq!(text, expected);
}

#[test]
fn blockquote_single() {
    set_syntax_theme(syntect::highlighting::Theme::default());
    let text = render_markdown_text("> Blockquote");
    let expected = Text::from(Line::from_iter(["> ", "Blockquote"]).green());
    assert_eq!(text, expected);
}

#[test]
fn blockquote_soft_break() {
    // Soft break via lazy continuation should render as a new line in blockquotes.
    let text = render_markdown_text("> This is a blockquote\nwith a soft break\n");
    let lines: Vec<String> = text
        .lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.clone())
                .collect::<String>()
        })
        .collect();
    assert_eq!(
        lines,
        vec![
            "> This is a blockquote".to_string(),
            "> with a soft break".to_string()
        ]
    );
}

#[test]
fn blockquote_multiple_with_break() {
    set_syntax_theme(syntect::highlighting::Theme::default());
    let text = render_markdown_text("> Blockquote 1\n\n> Blockquote 2\n");
    let expected = Text::from_iter([
        Line::from_iter(["> ", "Blockquote 1"]).green(),
        Line::default(),
        Line::from_iter(["> ", "Blockquote 2"]).green(),
    ]);
    assert_eq!(text, expected);
}

#[test]
fn blockquote_three_paragraphs_short_lines() {
    set_syntax_theme(syntect::highlighting::Theme::default());
    let md = "> one\n>\n> two\n>\n> three\n";
    let text = render_markdown_text(md);
    let expected = Text::from_iter([
        Line::from_iter(["> ", "one"]).green(),
        Line::from_iter(["> "]).green(),
        Line::from_iter(["> ", "two"]).green(),
        Line::from_iter(["> "]).green(),
        Line::from_iter(["> ", "three"]).green(),
    ]);
    assert_eq!(text, expected);
}

#[test]
fn blockquote_nested_two_levels() {
    set_syntax_theme(syntect::highlighting::Theme::default());
    let md = "> Level 1\n>> Level 2\n";
    let text = render_markdown_text(md);
    let expected = Text::from_iter([
        Line::from_iter(["> ", "Level 1"]).green(),
        Line::from_iter(["> "]).green(),
        Line::from_iter(["> ", "> ", "Level 2"]).green(),
    ]);
    assert_eq!(text, expected);
}

#[test]
fn blockquote_with_list_items() {
    set_syntax_theme(syntect::highlighting::Theme::default());
    let md = "> - item 1\n> - item 2\n";
    let text = render_markdown_text(md);
    let expected = Text::from_iter([
        Line::from_iter(["> ", "• ", "item 1"]).green(),
        Line::from_iter(["> ", "• ", "item 2"]).green(),
    ]);
    assert_eq!(text, expected);
}

#[test]
fn blockquote_with_ordered_list() {
    set_syntax_theme(syntect::highlighting::Theme::default());
    let md = "> 1. first\n> 2. second\n";
    let text = render_markdown_text(md);
    let expected = Text::from_iter([
        Line::from_iter(vec![
            Span::from("> "),
            "1. ".light_blue(),
            Span::from("first"),
        ])
        .green(),
        Line::from_iter(vec![
            Span::from("> "),
            "2. ".light_blue(),
            Span::from("second"),
        ])
        .green(),
    ]);
    assert_eq!(text, expected);
}

#[test]
fn blockquote_list_then_nested_blockquote() {
    set_syntax_theme(syntect::highlighting::Theme::default());
    let md = "> - parent\n>   > child\n";
    let text = render_markdown_text(md);
    let expected = Text::from_iter([
        Line::from_iter(["> ", "• ", "parent"]).green(),
        Line::from_iter(["> ", "  ", "> ", "child"]).green(),
    ]);
    assert_eq!(text, expected);
}

#[test]
fn list_item_with_inline_blockquote_on_same_line() {
    let md = "1. > quoted\n";
    let text = render_markdown_text(md);
    let mut lines = text.lines.iter();
    let first = lines.next().expect("one line");
    // Expect content to include the ordered marker, a space, "> ", and the text
    let s: String = first.spans.iter().map(|sp| sp.content.clone()).collect();
    assert_eq!(s, "1. > quoted");
}

#[test]
fn blockquote_surrounded_by_blank_lines() {
    let md = "foo\n\n> bar\n\nbaz\n";
    let text = render_markdown_text(md);
    let lines: Vec<String> = text
        .lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.clone())
                .collect::<String>()
        })
        .collect();
    assert_eq!(
        lines,
        vec![
            "foo".to_string(),
            "".to_string(),
            "> bar".to_string(),
            "".to_string(),
            "baz".to_string(),
        ]
    );
}

#[test]
fn blockquote_in_ordered_list_on_next_line() {
    // Blockquote begins on a new line within an ordered list item; it should
    // render inline on the same marker line.
    let md = "1.\n   > quoted\n";
    let text = render_markdown_text(md);
    let lines: Vec<String> = text
        .lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.clone())
                .collect::<String>()
        })
        .collect();
    assert_eq!(lines, vec!["1. > quoted".to_string()]);
}

#[test]
fn blockquote_in_unordered_list_on_next_line() {
    // Blockquote begins on a new line within an unordered list item; it should
    // render inline on the same marker line.
    let md = "-\n  > quoted\n";
    let text = render_markdown_text(md);
    let lines: Vec<String> = text
        .lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.clone())
                .collect::<String>()
        })
        .collect();
    assert_eq!(lines, vec!["• > quoted".to_string()]);
}

#[test]
fn blockquote_two_paragraphs_inside_ordered_list_has_blank_line() {
    // Two blockquote paragraphs inside a list item should be separated by a blank line.
    let md = "1.\n   > para 1\n   >\n   > para 2\n";
    let text = render_markdown_text(md);
    let lines: Vec<String> = text
        .lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.clone())
                .collect::<String>()
        })
        .collect();
    assert_eq!(
        lines,
        vec![
            "1. > para 1".to_string(),
            "   > ".to_string(),
            "   > para 2".to_string(),
        ],
        "expected blockquote content to stay aligned after list marker"
    );
}

#[test]
fn blockquote_inside_nested_list() {
    let md = "1. A\n    - B\n      > inner\n";
    let text = render_markdown_text(md);
    let lines: Vec<String> = text
        .lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.clone())
                .collect::<String>()
        })
        .collect();
    assert_eq!(lines, vec!["1. A", "    • B", "      > inner"]);
}

#[test]
fn list_item_text_then_blockquote() {
    let md = "1. before\n   > quoted\n";
    let text = render_markdown_text(md);
    let lines: Vec<String> = text
        .lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.clone())
                .collect::<String>()
        })
        .collect();
    assert_eq!(lines, vec!["1. before", "   > quoted"]);
}

#[test]
fn list_item_blockquote_then_text() {
    let md = "1.\n   > quoted\n   after\n";
    let text = render_markdown_text(md);
    let lines: Vec<String> = text
        .lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.clone())
                .collect::<String>()
        })
        .collect();
    assert_eq!(lines, vec!["1. > quoted", "   > after"]);
}

#[test]
fn list_item_text_blockquote_text() {
    let md = "1. before\n   > quoted\n   after\n";
    let text = render_markdown_text(md);
    let lines: Vec<String> = text
        .lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.clone())
                .collect::<String>()
        })
        .collect();
    assert_eq!(lines, vec!["1. before", "   > quoted", "   > after"]);
}

#[test]
fn blockquote_with_heading_and_paragraph() {
    let md = "> # Heading\n> paragraph text\n";
    let text = render_markdown_text(md);
    // Validate on content shape; styling is handled elsewhere
    let lines: Vec<String> = text
        .lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.clone())
                .collect::<String>()
        })
        .collect();
    assert_eq!(
        lines,
        vec![
            "> # Heading".to_string(),
            "> ".to_string(),
            "> paragraph text".to_string(),
        ]
    );
}

#[test]
fn blockquote_heading_inherits_heading_style() {
    set_syntax_theme(syntect::highlighting::Theme::default());
    let text = render_markdown_text("> # test header\n> in blockquote\n");
    assert_eq!(
        text.lines,
        [
            Line::from_iter([
                "> ".into(),
                "# ".bold().underlined(),
                "test header".bold().underlined(),
            ])
            .green(),
            Line::from_iter(["> "]).green(),
            Line::from_iter(["> ", "in blockquote"]).green(),
        ]
    );
}

#[test]
fn blockquote_with_code_block() {
    let md = "> ```\n> code\n> ```\n";
    let text = render_markdown_text(md);
    let lines: Vec<String> = text
        .lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.clone())
                .collect::<String>()
        })
        .collect();
    assert_eq!(lines, vec!["> code".to_string()]);
}

#[test]
fn blockquote_with_multiline_code_block() {
    let md = "> ```\n> first\n> second\n> ```\n";
    let text = render_markdown_text(md);
    let lines: Vec<String> = text
        .lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.clone())
                .collect::<String>()
        })
        .collect();
    assert_eq!(lines, vec!["> first", "> second"]);
}

#[test]
fn nested_blockquote_with_inline_and_fenced_code() {
    /*
    let md = \"> Nested quote with code:\n\
    > > Inner quote and `inline code`\n\
    > >\n\
    > > ```\n\
    > > # fenced code inside a quote\n\
    > > echo \"hello from a quote\"\n\
    > > ```\n";
    */
    let md = r#"> Nested quote with code:
> > Inner quote and `inline code`
> >
> > ```
> > # fenced code inside a quote
> > echo "hello from a quote"
> > ```
"#;
    let text = render_markdown_text(md);
    let lines: Vec<String> = text
        .lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.clone())
                .collect::<String>()
        })
        .collect();
    assert_eq!(
        lines,
        vec![
            "> Nested quote with code:".to_string(),
            "> ".to_string(),
            "> > Inner quote and inline code".to_string(),
            "> > ".to_string(),
            "> > # fenced code inside a quote".to_string(),
            "> > echo \"hello from a quote\"".to_string(),
        ]
    );
}

#[test]
fn list_unordered_single() {
    set_syntax_theme(syntect::highlighting::Theme::default());
    let text = render_markdown_text("- List item 1\n");
    let expected = Text::from_iter([Line::from_iter(["• ", "List item 1"])]);
    assert_eq!(text, expected);
}

#[test]
fn list_unordered_multiple() {
    set_syntax_theme(syntect::highlighting::Theme::default());
    let text = render_markdown_text("- List item 1\n- List item 2\n");
    let expected = Text::from_iter([
        Line::from_iter(["• ", "List item 1"]),
        Line::from_iter(["• ", "List item 2"]),
    ]);
    assert_eq!(text, expected);
}

#[test]
fn list_ordered() {
    let text = render_markdown_text("1. List item 1\n2. List item 2\n");
    let expected = Text::from_iter([
        Line::from_iter(["1. ".light_blue(), "List item 1".into()]),
        Line::from_iter(["2. ".light_blue(), "List item 2".into()]),
    ]);
    assert_eq!(text, expected);
}

#[test]
fn empty_list_items_keep_their_markers() {
    let rendered =
        ["8.", "-\n  -", "> -\n>   -"].map(|source| plain_lines(&render_markdown_text(source)));
    assert_debug_snapshot!("empty_list_items", rendered);
}

#[test]
fn list_nested() {
    set_syntax_theme(syntect::highlighting::Theme::default());
    let text = render_markdown_text("- List item 1\n  - Nested list item 1\n");
    let expected = Text::from_iter([
        Line::from_iter(["• ", "List item 1"]),
        Line::from_iter(["    • ", "Nested list item 1"]),
    ]);
    assert_eq!(text, expected);
}

#[test]
fn ordered_list_markers_use_terminal_palette_snapshot() {
    let text = render_markdown_text(
        "1. plain [plain](https://example.com) `code` [`code`](https://example.com)",
    );
    assert_debug_snapshot!(text);
}

#[test]
fn list_ordered_custom_start() {
    let text = render_markdown_text("3. First\n4. Second\n");
    let expected = Text::from_iter([
        Line::from_iter(["3. ".light_blue(), "First".into()]),
        Line::from_iter(["4. ".light_blue(), "Second".into()]),
    ]);
    assert_eq!(text, expected);
}

#[test]
fn nested_unordered_in_ordered() {
    set_syntax_theme(syntect::highlighting::Theme::default());
    let md = "1. Outer\n    - Inner A\n    - Inner B\n2. Next\n";
    let text = render_markdown_text(md);
    let expected = Text::from_iter([
        Line::from_iter(["1. ".light_blue(), "Outer".into()]),
        Line::from_iter(["    • ", "Inner A"]),
        Line::from_iter(["    • ", "Inner B"]),
        Line::default(),
        Line::from_iter(["2. ".light_blue(), "Next".into()]),
    ]);
    assert_eq!(text, expected);
}

#[test]
fn nested_ordered_in_unordered() {
    set_syntax_theme(syntect::highlighting::Theme::default());
    let md = "- Outer\n    1. One\n    2. Two\n- Last\n";
    let text = render_markdown_text(md);
    let expected = Text::from_iter([
        Line::from_iter(["• ", "Outer"]),
        Line::from_iter(["    1. ".light_blue(), "One".into()]),
        Line::from_iter(["    2. ".light_blue(), "Two".into()]),
        Line::default(),
        Line::from_iter(["• ", "Last"]),
    ]);
    assert_eq!(text, expected);
}

#[test]
fn loose_list_item_multiple_paragraphs() {
    let md = "1. First paragraph\n\n   Second paragraph of same item\n\n2. Next item\n";
    let text = render_markdown_text(md);
    let expected = Text::from_iter([
        Line::from_iter(["1. ".light_blue(), "First paragraph".into()]),
        Line::default(),
        Line::from_iter(["   ", "Second paragraph of same item"]),
        Line::default(),
        Line::from_iter(["2. ".light_blue(), "Next item".into()]),
    ]);
    assert_eq!(text, expected);
}

#[test]
fn tight_item_with_soft_break() {
    set_syntax_theme(syntect::highlighting::Theme::default());
    let md = "- item line1\n  item line2\n";
    let text = render_markdown_text(md);
    let expected = Text::from_iter([
        Line::from_iter(["• ", "item line1"]),
        Line::from_iter(["  ", "item line2"]),
    ]);
    assert_eq!(text, expected);
}

#[test]
fn deeply_nested_mixed_three_levels() {
    set_syntax_theme(syntect::highlighting::Theme::default());
    let md = "1. A\n    - B\n        1. C\n2. D\n";
    let text = render_markdown_text(md);
    let expected = Text::from_iter([
        Line::from_iter(["1. ".light_blue(), "A".into()]),
        Line::from_iter(["    • ", "B"]),
        Line::from_iter(["        1. ".light_blue(), "C".into()]),
        Line::default(),
        Line::from_iter(["2. ".light_blue(), "D".into()]),
    ]);
    assert_eq!(text, expected);
}

#[test]
fn loose_items_due_to_blank_line_between_items() {
    let md = "1. First\n\n2. Second\n";
    let text = render_markdown_text(md);
    let expected = Text::from_iter([
        Line::from_iter(["1. ".light_blue(), "First".into()]),
        Line::from_iter(["2. ".light_blue(), "Second".into()]),
    ]);
    assert_eq!(text, expected);
}

#[test]
fn mixed_tight_then_loose_in_one_list() {
    let md = "1. Tight\n\n2.\n   Loose\n";
    let text = render_markdown_text(md);
    let expected = Text::from_iter([
        Line::from_iter(["1. ".light_blue(), "Tight".into()]),
        Line::from_iter(["2. ".light_blue(), "Loose".into()]),
    ]);
    assert_eq!(text, expected);
}

#[test]
fn ordered_item_with_indented_continuation_is_tight() {
    let md = "1. Foo\n   Bar\n";
    let text = render_markdown_text(md);
    let expected = Text::from_iter([
        Line::from_iter(["1. ".light_blue(), "Foo".into()]),
        Line::from_iter(["   ", "Bar"]),
    ]);
    assert_eq!(text, expected);
}

#[test]
fn inline_code() {
    let text = render_markdown_text("Example of `Inline code`");
    let expected = Line::from_iter([
        "Example of ".into(),
        Span::styled("Inline code", MarkdownStyles::default().code),
    ])
    .into();
    assert_eq!(text, expected);
}

mod reply_colors {
    use super::set_syntax_theme;
    use crate::history_cell::AgentMarkdownCell;
    use crate::history_cell::HistoryCell;
    use crate::history_cell::HistoryRenderMode;
    use crate::insert_history::HistoryLineWrapPolicy;
    use crate::insert_history::wrap_history_hyperlink_lines;
    use crate::render::highlight::highlight_bash_to_lines;
    use crate::streaming::controller::StreamController;
    use crate::terminal_hyperlinks::visible_lines;
    use crate::terminal_palette::DefaultColors;
    use crate::terminal_palette::StdoutColorLevel;
    use crate::terminal_palette::indexed_color;
    use crate::terminal_palette::rgb_color;
    use crate::terminal_palette::with_test_palette_for_level;
    use crate::transcript_view::TextLayout;
    use crate::width::AmbiguousWidth;
    use pretty_assertions::assert_eq;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::style::Color;
    use ratatui::style::Style;
    use ratatui::text::Line;
    use std::sync::Arc;
    use syntect::highlighting::Color as SyntectColor;

    fn palette(bg: (u8, u8, u8)) -> DefaultColors {
        DefaultColors { bg, fg: None }
    }

    fn span_style(lines: &[Line<'_>], text: &str) -> Style {
        for line in lines {
            if let Some(span) = line.spans.iter().find(|s| s.content.contains(text)) {
                return line.style.patch(span.style);
            }
        }
        panic!("missing {text:?} in {lines:?}")
    }

    fn painted(buf: &Buffer, symbol: &str) -> Color {
        let cell = buf.content.iter().find(|c| c.symbol() == symbol).unwrap();
        cell.fg
    }

    fn set_reply_theme(code: (u8, u8, u8)) {
        use syntect::highlighting::StyleModifier;
        use syntect::highlighting::Theme;
        use syntect::highlighting::ThemeItem;

        let rgb = |(r, g, b)| SyntectColor { r, g, b, a: 255 };
        let item = |scope: &str, color| ThemeItem {
            scope: scope.parse().unwrap(),
            style: StyleModifier {
                foreground: Some(rgb(color)),
                ..StyleModifier::default()
            },
        };
        set_syntax_theme(Theme {
            scopes: vec![
                item(
                    "markup.inline.raw.string.markdown, string, entity.name.type",
                    code,
                ),
                item("markup.quote.markdown", (95, 175, 95)),
            ],
            ..Theme::default()
        });
    }

    #[test]
    fn markdown_colors_avoid_the_quote_foreground() {
        set_reply_theme((48, 136, 48));
        let mut black = palette((0, 0, 0));
        black.fg = Some((255, 255, 255));
        // On #777, black is the only fixed palette entry with 4.5:1 contrast.
        let gray = palette((119, 119, 119));
        for (colors, quote, token) in [(Some(black), 71, 35), (Some(gray), 16, 16), (None, 71, 71)]
        {
            with_test_palette_for_level(colors, StdoutColorLevel::Ansi256, || {
                let source = "> Run `make` now.\n>\n> | Field | Fruit | Phase and a long label | Color | Level | Label | Final |\n> |---|---|---|---|---|---|---|\n> | Good | Apple | Done | Blue | High | Value | Done |";
                let reply = AgentMarkdownCell::new(source.into(), &std::env::temp_dir());
                let area = Rect::new(0, 0, 36, 1);
                let lines = reply.retained_hyperlink_lines(area.width, /*detailed*/ false);
                let mut buf = Buffer::empty(area);
                TextLayout::new(lines, area.width).render(area, &mut buf, /*start_row*/ 0);
                assert_eq!(painted(&buf, "R"), indexed_color(quote));
                assert_eq!(painted(&buf, "m"), indexed_color(token));
                let rows = reply.scrollback_lines(area.width, HistoryRenderMode::Rich);
                let policy = HistoryLineWrapPolicy::PreWrap;
                let rows = wrap_history_hyperlink_lines(
                    &rows,
                    area.width.into(),
                    policy,
                    AmbiguousWidth::Narrow,
                );
                assert_eq!(rows[0].line.style.fg, None);
                let lines = visible_lines(rows);
                assert_eq!(span_style(&lines, "make").fg, Some(painted(&buf, "m")));
                if colors.is_none() {
                    assert_eq!(span_style(&lines, "Fruit").fg, Some(indexed_color(quote)));
                }
            });
        }
    }

    #[test]
    fn markdown_colors_distinguish_code_from_default_black_on_gray() {
        set_reply_theme((25, 0, 0));
        let mut colors = palette((119, 119, 119));
        colors.fg = Some((0, 0, 0));
        with_test_palette_for_level(Some(colors), StdoutColorLevel::Ansi256, || {
            let reply = AgentMarkdownCell::new("Run `make` now.".into(), &std::env::temp_dir());
            let style = span_style(&reply.display_lines(/*width*/ 80), "make");
            assert_eq!(style, Style::new().fg(indexed_color(/*index*/ 16)).bold());
        });
    }

    #[test]
    fn markdown_colors_keep_inline_code_readable_on_a_matching_background() {
        let gray = (238, 238, 238);
        set_reply_theme(gray);
        let mut colors = palette(gray);
        colors.fg = Some((0, 0, 0));
        with_test_palette_for_level(Some(colors), StdoutColorLevel::Ansi256, || {
            let reply = AgentMarkdownCell::new("Run `make` now.".into(), &std::env::temp_dir());
            let lines = reply.display_lines(/*width*/ 80);
            assert_eq!(
                span_style(&lines, "make"),
                Style::new().fg(indexed_color(/*index*/ 242))
            );
            assert_eq!(span_style(&lines, "now"), Style::default());
        });
    }

    #[test]
    fn markdown_colors_keep_inline_emphasis_across_wrapping() {
        set_reply_theme((24, 64, 24));
        with_test_palette_for_level(/*colors*/ None, StdoutColorLevel::Ansi256, || {
            let reply = AgentMarkdownCell::new("**Run** `make all`".into(), &std::env::temp_dir());
            // The reply gutter takes two columns in addition to the content width.
            let rows = [10, 24].map(|width| reply.display_lines(width + 2));
            insta::assert_debug_snapshot!(rows);
        });
    }

    #[test]
    fn markdown_colors_in_live_replies_and_history() {
        set_reply_theme((24, 64, 24));
        let source = "Before `MANUSCRIPT_DIR` and normal text after it.\n";
        let cwd = std::env::temp_dir();
        let level = StdoutColorLevel::Ansi256;
        let light = palette((141, 186, 141));
        let dark = palette((58, 58, 58));
        let mut stream = StreamController::new(Some(78), &cwd, HistoryRenderMode::Rich);
        with_test_palette_for_level(Some(light), level, || stream.push(source));
        let live = with_test_palette_for_level(Some(dark), level, || {
            stream.on_commit_tick_batch(usize::MAX).0.unwrap()
        });
        let history = AgentMarkdownCell::new(source.into(), &cwd);
        let area = Rect::new(0, 0, 80, 1);
        let (deferred, held) = with_test_palette_for_level(Some(light), level, || {
            let rows = history.scrollback_lines(area.width, HistoryRenderMode::Rich);
            let lines = history.retained_hyperlink_lines(area.width, /*detailed*/ false);
            (rows, TextLayout::new(lines, area.width))
        });
        let mut green_prose = dark;
        // Match the readable code color on the dark background (index 108).
        green_prose.fg = Some((135, 175, 135));
        let rgb = Style::new().fg(rgb_color((24, 64, 24)));
        let indexed = |index| Style::new().fg(indexed_color(index));
        for (colors, level, expected) in [
            (Some(dark), level, indexed(/*index*/ 108).bold()),
            (Some(green_prose), level, indexed(/*index*/ 107)),
            (Some(light), level, indexed(/*index*/ 237).bold()),
            (None, level, Style::new().fg(Color::Reset).bold()),
            (Some(light), StdoutColorLevel::TrueColor, rgb),
        ] {
            with_test_palette_for_level(colors, level, || {
                // Selection and Find repaint the same layout without rebuilding its source.
                let mut buf = Buffer::empty(area);
                held.render(area, &mut buf, /*start_row*/ 0);
                assert_eq!(Some(painted(&buf, "M")), expected.fg);
                let policy = HistoryLineWrapPolicy::PreWrap;
                let written = wrap_history_hyperlink_lines(
                    &deferred,
                    area.width.into(),
                    policy,
                    AmbiguousWidth::Narrow,
                );
                for lines in [
                    visible_lines(written),
                    live.display_lines(/*width*/ 80),
                    history.transcript_lines(/*width*/ 80),
                ] {
                    assert_eq!(span_style(&lines, "MANUSCRIPT_DIR"), expected);
                    assert_eq!(span_style(&lines, "normal"), Style::default());
                }
            });
        }
    }

    #[test]
    fn markdown_colors_keep_shared_styles_across_stream_ticks() {
        set_reply_theme((24, 64, 24));
        with_test_palette_for_level(/*colors*/ None, StdoutColorLevel::Ansi256, || {
            let cwd = std::env::temp_dir();
            let mut stream = StreamController::new(Some(10), &cwd, HistoryRenderMode::Rich);
            stream.push("`first` and `second` and `third` and `fourth`\n");
            let mut next_styles = || {
                let cell = stream.on_commit_tick_batch(/*max_lines*/ 1).0.unwrap();
                let rows = cell.scrollback_lines(/*width*/ 12, HistoryRenderMode::Rich);
                Arc::clone(&rows[0].source.as_ref().unwrap().styles)
            };
            assert!(Arc::ptr_eq(&next_styles(), &next_styles()));
        });
    }

    #[test]
    fn markdown_colors_skip_code_blocks_and_keep_inline_cues_after_them() {
        set_reply_theme((0, 96, 0));
        let cwd = std::env::temp_dir();
        let script = "echo 'hello'";
        let table = "| Resource `id` | State |\n| --- | --- |\n| Run `make` | Done |\nUse `build` for HTML:";
        let strong = "**".repeat(crate::markdown_copy::MAX_COPY_DEPTH);
        let reply = AgentMarkdownCell::new(
            format!(
                "```bash\n{script}\n```\n\n{table}\n\n{strong}Run `deep` and [use `local` here](./script.sh){strong}"
            ),
            &cwd,
        );
        for colors in [Some(palette((255, 255, 255))), None] {
            with_test_palette_for_level(colors, StdoutColorLevel::Ansi256, || {
                let mut stream = StreamController::new(Some(78), &cwd, HistoryRenderMode::Rich);
                stream.push("```bash\necho ready\n");
                stream.push("echo 'done'\n");
                let live = stream.on_commit_tick_batch(usize::MAX).0.unwrap();
                let bash = live.display_lines(/*width*/ 80);
                let rows = reply.transcript_lines(/*width*/ 80);
                let raw = span_style(&highlight_bash_to_lines(script), "hello");
                assert!(matches!(raw.fg, Some(Color::Rgb(..))));
                for (lines, word) in [(&bash, "done"), (&rows, "hello")] {
                    assert_eq!(span_style(lines, word), raw);
                }
                if colors.is_some() {
                    let header = span_style(&rows, "Resource").fg;
                    assert!(matches!(header, Some(Color::Indexed(_))));
                    return;
                }
                let code = Style::new().fg(Color::Reset).bold();
                assert_eq!(span_style(&rows, "make"), code);
                assert_eq!(span_style(&rows, "build"), code);
                assert_eq!(
                    span_style(&rows, "deep"),
                    Style::new().fg(Color::Reset).underlined()
                );
                assert_eq!(span_style(&rows, "local"), span_style(&rows, "deep"));
                assert_eq!(span_style(&rows, "id"), code.underlined());
            });
        }
    }
}

#[test]
fn inline_code_and_file_paths_follow_syntax_theme() {
    let markdown = "# Heading\n\n**Bold** *Italic* [Link](https://example.com)\n\n> Quote\n\n1. Ordered\n\n- Unordered\n\nUse `src/main.rs` and [](./src/lib.rs).";
    let mut rendered = Vec::new();
    for (name, background) in [
        ("catppuccin-mocha", "dark"),
        ("catppuccin-mocha", "light"),
        ("catppuccin-latte", "light"),
        ("nord", "dark"),
        ("ansi", "dark"),
        ("no-markup-color", "dark"),
    ] {
        let theme = if name == "no-markup-color" {
            syntect::highlighting::Theme::default()
        } else {
            crate::render::highlight::resolve_theme_by_name(name, /*codex_home*/ None)
                .expect("bundled theme")
        };
        let colors = if background == "light" {
            crate::terminal_probe::DefaultColors {
                fg: (30, 30, 30),
                bg: (255, 255, 255),
            }
        } else {
            crate::terminal_probe::DefaultColors {
                fg: (220, 220, 220),
                bg: (20, 20, 20),
            }
        };
        crate::terminal_palette::with_test_default_colors(colors, || {
            let styles = MarkdownStyles::for_theme(&theme);
            let code_style = styles.code;
            let parser = pulldown_cmark::Parser::new(markdown).into_offset_iter();
            let mut writer = super::Writer::new(
                markdown,
                /*wrap_width*/ Some(24),
                /*cwd*/ None,
                &|_| false,
            );
            writer.styles = styles;
            let mut parser = parser;
            writer.run(&mut parser);
            let lines = crate::terminal_hyperlinks::visible_lines(writer.text);
            let paths = lines
                .iter()
                .flat_map(|line| &line.spans)
                .filter(|span| matches!(span.content.as_ref(), "src/main.rs" | "src/lib.rs"))
                .cloned()
                .collect::<Vec<_>>();
            assert_eq!(
                paths,
                vec![
                    Span::styled("src/main.rs", code_style),
                    Span::styled("src/lib.rs", code_style),
                ],
            );
            if name == "no-markup-color" {
                assert_eq!(code_style, ratatui::style::Style::new().fg(accent_color()));
            } else {
                rendered.push((name, background, lines));
            }
        });
    }
    assert_debug_snapshot!(rendered);
}

#[test]
fn strong() {
    set_syntax_theme(syntect::highlighting::Theme::default());
    assert_eq!(
        render_markdown_text("**Strong**"),
        Text::from(Line::from("Strong".bold()))
    );
}

#[test]
fn emphasis() {
    set_syntax_theme(syntect::highlighting::Theme::default());
    assert_eq!(
        render_markdown_text("*Emphasis*"),
        Text::from(Line::from("Emphasis".italic()))
    );
}

#[test]
fn strikethrough() {
    assert_eq!(
        render_markdown_text("~~Strikethrough~~"),
        Text::from(Line::from("Strikethrough".crossed_out()))
    );
}

#[test]
fn strong_emphasis() {
    set_syntax_theme(syntect::highlighting::Theme::default());
    let text = render_markdown_text("**Strong *emphasis***");
    let expected = Text::from(Line::from_iter([
        "Strong ".bold(),
        "emphasis".bold().italic(),
    ]));
    assert_eq!(text, expected);
}

#[test]
fn link() {
    set_syntax_theme(syntect::highlighting::Theme::default());
    let text = render_markdown_text("[Link](https://example.com)");
    let expected = Text::from(Line::from_iter([
        "Link".fg(accent_color()).underlined(),
        " (".into(),
        "https://example.com".fg(accent_color()).underlined(),
        ")".into(),
    ]));
    assert_eq!(text, expected);
}

#[test]
fn web_link_labels_use_link_style_and_preserve_inline_formatting() {
    set_syntax_theme(syntect::highlighting::Theme::default());
    for (label, expected_label) in [
        ("plain", "plain".fg(accent_color()).underlined()),
        ("`code`", "code".fg(accent_color()).underlined()),
        ("**bold**", "bold".fg(accent_color()).bold().underlined()),
        (
            "*italic*",
            "italic".fg(accent_color()).italic().underlined(),
        ),
    ] {
        let text = render_markdown_text(&format!(
            "before [{label}](https://example.com) after `code`"
        ));
        let expected = Text::from(Line::from_iter([
            "before ".into(),
            expected_label,
            " (".into(),
            "https://example.com".fg(accent_color()).underlined(),
            ")".into(),
            " after ".into(),
            Span::styled("code", MarkdownStyles::default().code),
        ]));
        assert_eq!(text, expected, "label: {label}");
    }
}

#[test]
fn web_link_labels_keep_link_style_in_wrapped_prose_and_tables() {
    set_syntax_theme(syntect::highlighting::Theme::default());
    let links =
        "[plain](https://example.com) [`code`](https://example.com) [<b>](https://example.com)";
    for markdown in [
        links.to_string(),
        format!("| Links |\n| --- |\n| {links} |"),
    ] {
        for width in [32, 80] {
            let text = render_markdown_text_with_width(&markdown, Some(width));
            let labels = text
                .lines
                .iter()
                .flat_map(|line| &line.spans)
                .filter(|span| matches!(span.content.as_ref(), "plain" | "code" | "<b>"))
                .cloned()
                .collect::<Vec<_>>();
            assert_eq!(
                labels,
                vec![
                    "plain".fg(accent_color()).underlined(),
                    "code".fg(accent_color()).underlined(),
                    "<b>".fg(accent_color()).underlined()
                ]
            );
        }
    }
}

#[test]
fn web_link_labels_have_a_visible_underline_snapshot() {
    let text = render_markdown_text(
        "plain [plain](https://example.com) `code` [`code`](https://example.com) [thread](codex://threads/019e60fc-0518-7c21-9596-980fe97225ba)",
    );
    assert_debug_snapshot!(text);
}

#[test]
fn file_link_preserves_label_and_decodes_fallback_destination() {
    let text = render_markdown_text_for_cwd(
        "[/Users/example/code/codex/codex-rs/tui/src/My%20File.rs](/Users/example/code/codex/codex-rs/tui/src/My%20File.rs)",
        Path::new("/Users/example/code/codex"),
    );
    let expected = Text::from(Line::from_iter([
        "/Users/example/code/codex/codex-rs/tui/src/My%20File.rs".into(),
        " (".into(),
        Span::styled(
            "codex-rs/tui/src/My File.rs",
            MarkdownStyles::default().code,
        ),
        ")".into(),
    ]));
    assert_eq!(text, expected);
}

#[test]
fn file_link_keeps_descriptive_label_and_target() {
    let text = render_markdown_text_for_cwd(
        "Your `codex` launcher [automatically adds those overrides](/home/dev-user/code/openai/project/dotslash-gen/bin/codex:1105), even though you did not specify any.",
        Path::new("/home/dev-user/code/openai"),
    );
    let expected = Text::from(Line::from_iter([
        "Your ".into(),
        Span::styled("codex", MarkdownStyles::default().code),
        " launcher ".into(),
        "automatically adds those overrides".into(),
        " (".into(),
        Span::styled(
            "project/dotslash-gen/bin/codex:1105",
            MarkdownStyles::default().code,
        ),
        ")".into(),
        ", even though you did not specify any.".into(),
    ]));
    assert_eq!(text, expected);

    let rendered = text
        .lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert_snapshot!(rendered);
}

#[test]
fn file_link_preserves_tilde_and_absolute_destinations() {
    let markdown = "[~/notes](~/notes)\n\n\
         [/home/alice/notes](/home/alice/notes)\n\n\
         [/home/alice/notes](~/notes)\n\n\
         [~/notes](/home/alice/notes)\n\n\
         [my **notes**](~/notes#L12C3)\n\n\
         [~/project/src/lib.rs](~/project/src/lib.rs)\n\n\
         [/home/alice/project/src/lib.rs](/home/alice/project/src/lib.rs)\n\n\
         [~](/home/alice:12)";
    let text = render_markdown_text_for_cwd(markdown, Path::new("/home/alice/project"));
    assert_snapshot!(plain_lines(&text).join("\n"));
}

#[test]
fn file_link_preserves_path_labels_and_formats_destinations() {
    let markdown = r"[file:///repo/src/lib.rs](file:///repo/src/lib.rs)

[SRC\LIB.RS](/repo/src/lib.rs#L12)

[./src/lib.rs](/repo/src/lib.rs)

[file:///C:/Repo/Src/Lib.rs](C:/Repo/Src/Lib.rs)

[FILE:///C:/Repo/Src/Lib.rs](C:/Repo/Src/Lib.rs)

[file://server/share/My%20File.rs](//server/share/My%20File.rs)

[//SERVER/SHARE/My File.rs](file://server/share/My%20File.rs)

[file:///repo/My%20File.rs](/repo/My%20File.rs)

[file:///repo/percent%2520.rs](/repo/percent%2520.rs)

[percent%20.rs](/repo/percent%2520.rs)

[docs/guide.md](docs/guide.md)

[guide.md](guide.md#L12)

[first\
second](guide.md)

- # Guide
  [Map](guide.md#L2-L4) details
- # Explicit
  [`Map`](./guide.md#L2-L4) details
- # Inline
  `Map` details
- # Plain
  Map details
- # Source
  [source.rs:2-4](source.rs:2-4) notes

[A](/repo/a)[B](b)
: note

[open **My File.rs**](/repo/My%20File.rs)

[other/src/lib.rs](/repo/src/lib.rs)";
    let text = render_markdown_text_for_cwd(markdown, Path::new("/repo"));
    // UNC file-URL display currently preserves escapes on Unix but decodes them on Windows.
    // Keep that platform-dependent destination display out of this shared snapshot.
    let rendered = plain_lines(&text)
        .join("\n")
        .replace("My%20File.rs", "My File.rs");
    assert_snapshot!(rendered);
}

#[test]
fn file_link_decodes_percent_encoded_bare_path_destination() {
    let text = render_markdown_text_for_cwd(
        "[open Example Folder/Résumé/report.md](/Users/example/code/codex/Example%20Folder/R%C3%A9sum%C3%A9/report.md)",
        Path::new("/Users/example/code/codex"),
    );
    let expected = Text::from(Line::from_iter([
        "open Example Folder/Résumé/report.md".into(),
        " (".into(),
        Span::styled(
            "Example Folder/Résumé/report.md",
            MarkdownStyles::default().code,
        ),
        ")".into(),
    ]));
    assert_eq!(text, expected);
}

#[test]
fn file_link_preserves_labels_with_invalid_percent_encoding() {
    let text = render_markdown_text_for_cwd(
        "[bad%FF label](/tmp/)\n\n[bad%FF label](/)",
        Path::new("/repo"),
    );
    assert_snapshot!(plain_lines(&text).join("\n"));
}

#[test]
fn file_link_preserves_directory_labels_and_destinations() {
    let text = render_markdown_text_for_cwd(
        "[dir](./dir/)\n\n[dir/](./dir)\n\n[dir](/outside/dir/)\n\n[dir/](/outside/dir)",
        Path::new("/repo"),
    );
    assert_snapshot!(plain_lines(&text).join("\n"));
}

#[test]
fn file_link_keeps_unrelated_relative_label_with_matching_suffix() {
    let text =
        render_markdown_text_for_cwd("[other/src/lib.rs](/repo/src/lib.rs)", Path::new("/repo"));
    let expected = Text::from(Line::from_iter([
        "other/src/lib.rs".into(),
        " (".into(),
        Span::styled("src/lib.rs", MarkdownStyles::default().code),
        ")".into(),
    ]));
    assert_eq!(text, expected);
    assert_snapshot!(plain_lines(&text).join("\n"));
}

#[test]
fn file_link_preserves_the_label_and_formats_the_target_location() {
    let point = "file:///repo/src/lib.rs#L74C3";
    let range = "/repo/src/lib.rs:74:3-76:9";
    let hash_range = "file:///repo/src/lib.rs#L74C3-L76C9";
    for (label, target, location) in [
        ("lib.rs", "/repo/src/lib.rs:74", "src/lib.rs:74"),
        ("lib.rs", point, "src/lib.rs:74:3"),
        ("lib.rs#L74C3", point, "src/lib.rs:74:3"),
        ("lib.rs", range, "src/lib.rs:74:3-76:9"),
        ("lib.rs:74:3-76:9", range, "src/lib.rs:74:3-76:9"),
        ("lib.rs", hash_range, "src/lib.rs:74:3-76:9"),
        ("lib.rs#L74C3-L76C9", hash_range, "src/lib.rs:74:3-76:9"),
    ] {
        let markdown = format!("[{label}]({target})");
        let text = render_markdown_text_for_cwd(&markdown, Path::new("/repo"));
        let expected = Text::from(Line::from_iter([
            label.into(),
            " (".into(),
            Span::styled(location, MarkdownStyles::default().code),
            ")".into(),
        ]));
        assert_eq!(text, expected, "{markdown}");
    }
}

#[test]
fn file_link_keeps_absolute_paths_outside_cwd() {
    let text = render_markdown_text_for_cwd(
        "[README.md:74](/Users/example/code/codex/README.md:74)",
        Path::new("/Users/example/code/codex/codex-rs/tui"),
    );
    let expected = Text::from(Line::from_iter([
        "README.md:74".into(),
        " (".into(),
        Span::styled(
            "/Users/example/code/codex/README.md:74",
            MarkdownStyles::default().code,
        ),
        ")".into(),
    ]));
    assert_eq!(text, expected);
}

#[test]
fn file_links_preserve_foreign_windows_paths_and_anchors_snapshot() {
    let rendered = [
        ("file:///C:/repo/Quarterly%20Report.xlsx", "C:/repo"),
        (
            "file://server/share/Quarterly%20Report.xlsx",
            "//server/share",
        ),
    ]
    .map(|(destination, cwd)| {
        render_markdown_text_for_cwd(
            &format!(
                "[report]({destination}#L4C2) and [Quarterly Report.xlsx:4:2]({destination}#L4C2)"
            ),
            Path::new(cwd),
        )
        .to_string()
    })
    .join("\n");

    insta::assert_snapshot!(rendered, @r"
    report (Quarterly Report.xlsx:4:2) and Quarterly Report.xlsx:4:2
    report (Quarterly Report.xlsx:4:2) and Quarterly Report.xlsx:4:2
    ");
}

#[test]
fn multiline_file_link_label_after_styled_prefix_does_not_panic() {
    set_syntax_theme(syntect::highlighting::Theme::default());
    let text = render_markdown_text_for_cwd(
        "**bold** plain [foo\nbar](file:///Users/example/code/codex/codex-rs/tui/src/markdown_render.rs#L74C3)",
        Path::new("/Users/example/code/codex"),
    );
    let expected = Text::from(Line::from_iter([
        "bold".bold(),
        " plain ".into(),
        "foo".into(),
        " ".into(),
        "bar".into(),
        " (".into(),
        Span::styled(
            "codex-rs/tui/src/markdown_render.rs:74:3",
            MarkdownStyles::default().code,
        ),
        ")".into(),
    ]));
    assert_eq!(text, expected);
}

#[test]
fn url_link_shows_destination() {
    set_syntax_theme(syntect::highlighting::Theme::default());
    let text = render_markdown_text("[docs](https://example.com/docs)");
    let expected = Text::from(Line::from_iter([
        "docs".fg(accent_color()).underlined(),
        " (".into(),
        "https://example.com/docs".fg(accent_color()).underlined(),
        ")".into(),
    ]));
    assert_eq!(text, expected);
}

#[test]
fn markdown_render_file_link_snapshot() {
    let markdown = "[analysis.md](/tmp/codex-link-repro/analysis/021_all_experiments_best_per_group/analysis.md)\n\n\
        [**analysis** `.md`](/tmp/codex-link-repro/analysis.md:12)\n\n\
        [](/tmp/codex-link-repro/analysis.md#L12C3)\n\n\
        [   ](../analysis.md)\n\n\
        [](<file://[>)\n\n\
        [broken](<file://[>)\n\n\
        | File |\n| --- |\n| [analysis.md](/tmp/codex-link-repro/analysis.md) |\n| [](./empty.md) |";
    let text = render_markdown_text_for_cwd(markdown, Path::new("/tmp/codex-link-repro"));
    assert_snapshot!(plain_lines(&text).join("\n"));
}

#[test]
fn unordered_list_local_file_link_stays_inline_with_following_text() {
    let text = render_markdown_text_with_width_and_cwd(
        "- [binary](/Users/example/code/codex/codex-rs/README.md:93): core is the agent/business logic, tui is the terminal UI, exec is the headless automation surface, and cli is the top-level multitool binary.",
        Some(72),
        Some(Path::new("/Users/example/code/codex")),
    );
    let rendered = text
        .lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>();
    assert_eq!(
        rendered,
        vec![
            "• binary (codex-rs/README.md:93): core is the agent/business logic, tui",
            "  is the terminal UI, exec is the headless automation surface, and cli",
            "  is the top-level multitool binary.",
        ]
    );
}

#[test]
fn unordered_list_local_file_link_soft_break_before_colon_stays_inline() {
    let text = render_markdown_text_with_width_and_cwd(
        "- [binary](/Users/example/code/codex/codex-rs/README.md:93)\n  : core is the agent/business logic.",
        Some(72),
        Some(Path::new("/Users/example/code/codex")),
    );
    let rendered = text
        .lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>();
    assert_eq!(
        rendered,
        vec!["• binary (codex-rs/README.md:93): core is the agent/business logic.",]
    );
}

#[test]
fn consecutive_unordered_list_local_file_links_do_not_detach_paths() {
    let text = render_markdown_text_with_width_and_cwd(
        "- [binary](/Users/example/code/codex/codex-rs/README.md:93)\n  : cli is the top-level multitool binary.\n- [expectations](/Users/example/code/codex/codex-rs/core/README.md:1)\n  : codex-core owns the real runtime behavior.",
        Some(72),
        Some(Path::new("/Users/example/code/codex")),
    );
    let rendered = text
        .lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>();
    assert_eq!(
        rendered,
        vec![
            "• binary (codex-rs/README.md:93): cli is the top-level multitool binary.",
            "• expectations (codex-rs/core/README.md:1): codex-core owns the real",
            "  runtime behavior.",
        ]
    );
}

#[test]
fn code_block_known_lang_has_syntax_colors() {
    let text = render_markdown_text("```rust\nfn main() {}\n```\n");
    let content: Vec<String> = text
        .lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.clone())
                .collect::<String>()
        })
        .collect();
    // Content should be preserved; ignore trailing empty line from highlighting.
    let content: Vec<&str> = content
        .iter()
        .map(std::string::String::as_str)
        .filter(|s| !s.is_empty())
        .collect();
    assert_eq!(content, vec!["fn main() {}"]);

    // At least one span should have non-default style (syntax highlighting).
    let has_colored_span = text
        .lines
        .iter()
        .flat_map(|l| l.spans.iter())
        .any(|sp| sp.style.fg.is_some());
    assert!(
        has_colored_span,
        "expected syntax-highlighted spans with color"
    );
}

#[test]
fn code_block_unknown_lang_plain() {
    let text = render_markdown_text("```xyzlang\nhello world\n```\n");
    let content: Vec<String> = text
        .lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.clone())
                .collect::<String>()
        })
        .collect();
    let content: Vec<&str> = content
        .iter()
        .map(std::string::String::as_str)
        .filter(|s| !s.is_empty())
        .collect();
    assert_eq!(content, vec!["hello world"]);

    // No syntax coloring for unknown language — all spans have default style.
    let has_colored_span = text
        .lines
        .iter()
        .flat_map(|l| l.spans.iter())
        .any(|sp| sp.style.fg.is_some());
    assert!(
        !has_colored_span,
        "expected no syntax coloring for unknown lang"
    );
}

#[test]
fn code_block_no_lang_plain() {
    let text = render_markdown_text("```\nno lang specified\n```\n");
    let content: Vec<String> = text
        .lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.clone())
                .collect::<String>()
        })
        .collect();
    let content: Vec<&str> = content
        .iter()
        .map(std::string::String::as_str)
        .filter(|s| !s.is_empty())
        .collect();
    assert_eq!(content, vec!["no lang specified"]);
}

#[test]
fn code_block_multiple_lines_root() {
    let md = "```\nfirst\nsecond\n```\n";
    let text = render_markdown_text(md);
    let expected = Text::from_iter([
        Line::from_iter(["", "first"]),
        Line::from_iter(["", "second"]),
    ]);
    assert_eq!(text, expected);
}

#[test]
fn code_block_indented() {
    let md = "    function greet() {\n      console.log(\"Hi\");\n    }\n";
    let text = render_markdown_text(md);
    let expected = Text::from_iter([
        Line::from_iter(["    ", "function greet() {"]),
        Line::from_iter(["    ", "  console.log(\"Hi\");"]),
        Line::from_iter(["    ", "}"]),
    ]);
    assert_eq!(text, expected);
}

#[test]
fn horizontal_rule_renders_em_dashes() {
    let md = "Before\n\n---\n\nAfter\n";
    let text = render_markdown_text(md);
    let lines: Vec<String> = text
        .lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.clone())
                .collect::<String>()
        })
        .collect();
    assert_eq!(lines, vec!["Before", "", "———", "", "After"]);
}

#[test]
fn code_block_with_inner_triple_backticks_outer_four() {
    let md = r#"````text
Here is a code block that shows another fenced block:

```md
# Inside fence
- bullet
- `inline code`
```
````
"#;
    let text = render_markdown_text(md);
    let lines: Vec<String> = text
        .lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.clone())
                .collect::<String>()
        })
        .collect();
    // Filter empty trailing lines for stability; the code block may or may
    // not emit a trailing blank depending on the highlighting path.
    let trimmed: Vec<&str> = {
        let mut v: Vec<&str> = lines.iter().map(std::string::String::as_str).collect();
        while v.last() == Some(&"") {
            v.pop();
        }
        v
    };
    assert_eq!(
        trimmed,
        vec![
            "Here is a code block that shows another fenced block:",
            "",
            "```md",
            "# Inside fence",
            "- bullet",
            "- `inline code`",
            "```",
        ]
    );
}

#[test]
fn code_block_inside_unordered_list_item_is_indented() {
    let md = "- Item\n\n  ```\n  code line\n  ```\n";
    let text = render_markdown_text(md);
    let lines: Vec<String> = text
        .lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.clone())
                .collect::<String>()
        })
        .collect();
    assert_eq!(lines, vec!["• Item", "", "  code line"]);
}

#[test]
fn code_block_multiple_lines_inside_unordered_list() {
    let md = "- Item\n\n  ```\n  first\n  second\n  ```\n";
    let text = render_markdown_text(md);
    let lines: Vec<String> = text
        .lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.clone())
                .collect::<String>()
        })
        .collect();
    assert_eq!(lines, vec!["• Item", "", "  first", "  second"]);
}

#[test]
fn list_item_after_code_block_keeps_blank_separator() {
    let md = "1. First:\n\n   ```rust\n   fn first() {}\n   ```\n\n2. Second:\n";
    let text = render_markdown_text(md);
    let lines = plain_lines(&text);
    assert_eq!(
        lines,
        vec!["1. First:", "", "   fn first() {}", "", "2. Second:"]
    );
    assert_snapshot!(
        "list_item_after_code_block_keeps_blank_separator",
        lines.join("\n")
    );
}

#[test]
fn outer_list_item_after_nested_code_block_keeps_blank_separator() {
    let md =
        "1. First:\n   - Nested:\n\n     ```rust\n     fn first() {}\n     ```\n\n2. Second:\n";
    let text = render_markdown_text(md);
    let lines = plain_lines(&text);
    assert_eq!(
        lines,
        vec![
            "1. First:",
            "    • Nested:",
            "",
            "      fn first() {}",
            "",
            "2. Second:",
        ]
    );
}

#[test]
fn list_item_after_simple_item_stays_compact() {
    let md = "1. First\n\n2. Second\n";
    let text = render_markdown_text(md);
    assert_eq!(plain_lines(&text), vec!["1. First", "2. Second"]);
}

#[test]
fn multiline_finding_items_are_separated_snapshot() {
    let md = r#"**Findings**

1. **Correctness issue: server tool-search completions are always rejected.**

   In `next_prompt_suggestion.rs`, the output is ignored, suppressing suggestions after completed searches.

   Minimal correction: count matching outputs and suppress only missing ones.

2. **High-confidence simplification: remove the unused error channel.**

   The implementation resolves failures to `None`, so its contract can be narrower.

3. **High-confidence churn reduction: consolidate table-driven filter tests.**
"#;
    let text = render_markdown_text(md);
    assert_snapshot!(plain_lines(&text).join("\n"));
}

#[test]
fn wrapped_list_item_is_separated_from_next_sibling() {
    let md = "1. This item wraps onto another visible rendered line\n2. Next item\n";
    let text = render_markdown_text_with_width(md, Some(/*width*/ 24));
    assert_eq!(
        plain_lines(&text),
        vec![
            "1. This item wraps onto",
            "   another visible",
            "   rendered line",
            "",
            "2. Next item",
        ]
    );
}

#[test]
fn mixed_url_markdown_wraps_prose_without_splitting_words_snapshot() {
    let md = "This paragraph keeps **strikethrough** intact near a [link](https://example.com/path) while enough surrounding prose forces wrapping.";
    let text = render_markdown_text_with_width(md, Some(/*width*/ 48));
    assert_snapshot!(plain_lines(&text).join("\n"));
}

#[test]
fn markdown_render_complex_snapshot() {
    let md = r#"# H1: Markdown Streaming Test
Intro paragraph with bold **text**, italic *text*, and inline code `x=1`.
Combined bold-italic ***both*** and escaped asterisks \*literal\*.
Auto-link: <https://example.com> and reference link [ref][r1].
Link with title: [hover me](https://example.com "Example") and mailto <mailto:test@example.com>.
Image: ![alt text](https://example.com/img.png "Title")
> Blockquote level 1
>> Blockquote level 2 with `inline code`
- Unordered list item 1
  - Nested bullet with italics _inner_
- Unordered list item 2 with ~~strikethrough~~
1. Ordered item one
2. Ordered item two with sublist:
   1) Alt-numbered subitem
- [ ] Task: unchecked
- [x] Task: checked with link [home](https://example.org)
---
Table below (alignment test):
| Left | Center | Right |
|:-----|:------:|------:|
| a    |   b    |     c |
Inline HTML: <sup>sup</sup> and <sub>sub</sub>.
HTML block:
<div style="border:1px solid #ccc;padding:2px">inline block</div>
Escapes: \_underscores\_, backslash \\, ticks ``code with `backtick` inside``.
Emoji shortcodes: :sparkles: :tada: (if supported).
Hard break test (line ends with two spaces)  
Next line should be close to previous.
Footnote reference here[^1] and another[^longnote].
Horizontal rule with asterisks:
***
Fenced code block (JSON):
```json
{ "a": 1, "b": [true, false] }
```
Fenced code with tildes and triple backticks inside:
~~~markdown
To close ``` you need tildes.
~~~
Indented code block:
    for i in range(3): print(i)
Definition-like list:
Term
: Definition with `code`.
Character entities: &amp; &lt; &gt; &quot; &#39;
[^1]: This is the first footnote.
[^longnote]: A longer footnote with a link to [Rust](https://www.rust-lang.org/).
Escaped pipe in text: a \| b \| c.
URL with parentheses: [link](https://example.com/path_(with)_parens).
[r1]: https://example.com/ref "Reference link title"
"#;

    let text = render_markdown_text(md);
    // Convert to plain text lines for snapshot (ignore styles)
    let rendered = text
        .lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.clone())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");

    assert_snapshot!(rendered);
}

#[test]
fn ordered_item_with_code_block_and_nested_bullet() {
    let md = "1. **item 1**\n\n2. **item 2**\n   ```\n   code\n   ```\n   - `PROCESS_START` (a `OnceLock<Instant>`) keeps the start time for the entire process.\n";
    let text = render_markdown_text(md);
    let lines: Vec<String> = text
        .lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.clone())
                .collect::<String>()
        })
        .collect();
    assert_eq!(
        lines,
        vec![
            "1. item 1".to_string(),
            "2. item 2".to_string(),
            String::new(),
            "   code".to_string(),
            "    • PROCESS_START (a OnceLock<Instant>) keeps the start time for the entire process.".to_string(),
        ]
    );
}

#[test]
fn nested_five_levels_mixed_lists() {
    set_syntax_theme(syntect::highlighting::Theme::default());
    let md = "1. First\n   - Second level\n     1. Third level (ordered)\n        - Fourth level (bullet)\n          - Fifth level to test indent consistency\n";
    let text = render_markdown_text(md);
    let expected = Text::from_iter([
        Line::from_iter(["1. ".light_blue(), "First".into()]),
        Line::from_iter(["    • ", "Second level"]),
        Line::from_iter(["        1. ".light_blue(), "Third level (ordered)".into()]),
        Line::from_iter(["            • ", "Fourth level (bullet)"]),
        Line::from_iter([
            "                • ",
            "Fifth level to test indent consistency",
        ]),
    ]);
    assert_eq!(text, expected);
}

#[test]
fn html_inline_is_verbatim() {
    let md = "Hello <span>world</span>!";
    let text = render_markdown_text(md);
    let expected: Text = Line::from_iter(["Hello ", "<span>", "world", "</span>", "!"]).into();
    assert_eq!(text, expected);
}

#[test]
fn html_block_is_verbatim_multiline() {
    let md = "<div>\n  <span>hi</span>\n</div>\n";
    let text = render_markdown_text(md);
    let expected = Text::from_iter([
        Line::from_iter(["<div>"]),
        Line::from_iter(["  <span>hi</span>"]),
        Line::from_iter(["</div>"]),
    ]);
    assert_eq!(text, expected);
}

#[test]
fn html_in_tight_ordered_item_soft_breaks_with_space() {
    let md = "1. Foo\n   <i>Bar</i>\n";
    let text = render_markdown_text(md);
    let expected = Text::from_iter([
        Line::from_iter(["1. ".light_blue(), "Foo".into()]),
        Line::from_iter(["   ", "<i>", "Bar", "</i>"]),
    ]);
    assert_eq!(text, expected);
}

#[test]
fn html_continuation_paragraph_in_unordered_item_indented() {
    set_syntax_theme(syntect::highlighting::Theme::default());
    let md = "- Item\n\n  <em>continued</em>\n";
    let text = render_markdown_text(md);
    let expected = Text::from_iter([
        Line::from_iter(["• ", "Item"]),
        Line::default(),
        Line::from_iter(["  ", "<em>", "continued", "</em>"]),
    ]);
    assert_eq!(text, expected);
}

#[test]
fn unordered_item_continuation_paragraph_is_indented() {
    let md = "- Intro\n\n  Continuation paragraph line 1\n  Continuation paragraph line 2\n";
    let text = render_markdown_text(md);
    let lines: Vec<String> = text
        .lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.clone())
                .collect::<String>()
        })
        .collect();
    assert_eq!(
        lines,
        vec![
            "• Intro".to_string(),
            String::new(),
            "  Continuation paragraph line 1".to_string(),
            "  Continuation paragraph line 2".to_string(),
        ]
    );
}

#[test]
fn ordered_item_continuation_paragraph_is_indented() {
    let md = "1. Intro\n\n   More details about intro\n";
    let text = render_markdown_text(md);
    let expected = Text::from_iter([
        Line::from_iter(["1. ".light_blue(), "Intro".into()]),
        Line::default(),
        Line::from_iter(["   ", "More details about intro"]),
    ]);
    assert_eq!(text, expected);
}

#[test]
fn nested_item_continuation_paragraph_is_indented() {
    set_syntax_theme(syntect::highlighting::Theme::default());
    let md = "1. A\n    - B\n\n      Continuation for B\n2. C\n";
    let text = render_markdown_text(md);
    let expected = Text::from_iter([
        Line::from_iter(["1. ".light_blue(), "A".into()]),
        Line::from_iter(["    • ", "B"]),
        Line::default(),
        Line::from_iter(["      ", "Continuation for B"]),
        Line::default(),
        Line::from_iter(["2. ".light_blue(), "C".into()]),
    ]);
    assert_eq!(text, expected);
}

#[test]
fn code_block_preserves_trailing_blank_lines() {
    // A fenced code block with an intentional trailing blank line must keep it.
    let md = "```rust\nfn main() {}\n\n```\n";
    let text = render_markdown_text(md);
    let content: Vec<String> = text
        .lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.clone())
                .collect::<String>()
        })
        .collect();
    // Should have: "fn main() {}" then "" (the blank line).
    // Filter only to content lines (skip leading/trailing empty from rendering).
    assert!(
        content.iter().any(|c| c == "fn main() {}"),
        "expected code line, got {content:?}"
    );
    // The trailing blank line inside the fence should be preserved.
    let code_start = content.iter().position(|c| c == "fn main() {}").unwrap();
    assert!(
        content.len() > code_start + 1,
        "expected a line after 'fn main() {{}}' but content ends: {content:?}"
    );
    assert_eq!(
        content[code_start + 1],
        "",
        "trailing blank line inside code fence was lost: {content:?}"
    );
}

#[test]
fn table_renders_app_style_rows_with_themed_bold_header() {
    let md = "| A | B |\n|---|---|\n| 1 | 2 |\n";
    let text = render_markdown_text(md);
    let lines: Vec<String> = text
        .lines
        .iter()
        .map(|line| line.spans.iter().map(|span| span.content.clone()).collect())
        .collect();

    assert_eq!(
        lines,
        vec![
            " A      B".to_string(),
            "━━━━━  ━━━━━".to_string(),
            " 1      2".to_string(),
        ]
    );
    assert!(text.lines[0].style.add_modifier.contains(Modifier::BOLD));
    assert!(
        text.lines[0].style.fg.is_some(),
        "expected the syntax theme to provide a table header accent"
    );
    assert!(
        text.lines[1].spans[0]
            .style
            .add_modifier
            .contains(Modifier::DIM)
    );
    assert!(!text.lines[2].style.add_modifier.contains(Modifier::BOLD));
}

#[test]
fn table_alignment_respects_markers() {
    let md = "| Left | Center | Right |\n|:-----|:------:|------:|\n| a | b | c |\n";
    let text = render_markdown_text(md);
    let lines: Vec<String> = text
        .lines
        .iter()
        .map(|line| line.spans.iter().map(|span| span.content.clone()).collect())
        .collect();

    assert_eq!(lines[0], " Left    Center    Right");
    assert_eq!(lines[2], " a         b           c");
}

#[test]
fn table_separates_logical_rows_after_wrapped_content() {
    let md = "| Key | Description |\n| --- | --- |\n| -v | Enable very verbose logging output for debugging |\n| -q | Quiet output |\n";
    let text = crate::markdown_render::render_markdown_text_with_width(md, Some(30));
    let lines: Vec<String> = text
        .lines
        .iter()
        .map(|line| line.spans.iter().map(|span| span.content.clone()).collect())
        .collect();

    assert!(
        lines
            .iter()
            .any(|line| line.contains("Enable very verbose"))
            && lines.iter().any(|line| line.contains("logging output")),
        "expected wrapped row content: {lines:?}"
    );
    let separator_indices: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter_map(|(idx, line)| {
            ((line.contains('━') || line.contains('─'))
                && line.chars().all(|ch| matches!(ch, '━' | '─' | ' ')))
            .then_some(idx)
        })
        .collect();
    let wrapped_row_end = lines
        .iter()
        .position(|line| line.contains("logging output"))
        .expect("expected final wrapped line");
    assert_eq!(separator_indices.len(), 2);
    assert!(separator_indices[1] > wrapped_row_end);
    assert!(
        !lines
            .last()
            .is_some_and(|line| line.contains('━') || line.contains('─'))
    );
}

#[test]
fn table_wraps_file_paths_before_collapsing_narrative_columns_snapshot() {
    let md = r#"| Unit | Files | Adds | Removes | What It Adds |
|---|---:|---:|---:|---|
| Suggestion engine and unit coverage | [next_prompt_suggestion.rs](/Users/example/code/codex/codex-rs/core/src/next_prompt_suggestion.rs:1), [next_prompt_suggestion_tests.rs](/Users/example/code/codex/codex-rs/core/src/next_prompt_suggestion_tests.rs:1) | 704 | 0 | Sampling workflow, stable-history checks, tool-flow suppression, fast reasoning profile, filtering rules, cancellation and timeout. |
| Model instruction fragment and contextual isolation | [next_prompt_suggestion.rs](/Users/example/code/codex/codex-rs/core/src/context/next_prompt_suggestion.rs:1), [contextual_user_message_tests.rs](/Users/example/code/codex/codex-rs/core/src/context/contextual_user_message_tests.rs:1) | 54 | 0 | Synthetic suggestion prompt and an isolation test for ordinary user text. |
"#;
    let text = render_markdown_text_with_width_and_cwd(
        md,
        Some(/*width*/ 120),
        Some(Path::new("/Users/example/code/codex")),
    );

    assert_snapshot!(plain_lines(&text).join("\n"));
}

#[test]
fn table_renders_stacked_key_value_records_when_path_column_becomes_too_narrow_snapshot() {
    let md = r#"| Session | Why useful | Detected table blocks |
| --- | --- | --- |
| [2026-05-25 current gallery](/Users/felipe.coury/.codex/sessions/2026/05/25/rollout-2026-05-25T18-13-09-019e60fc-0518-7c21-9596-980fe97225ba.jsonl) | The large gallery from this thread: emojis, links, emphasis, code, alignment, paragraphs, and a 30+ row table | 7 |
| [2026-05-14 renderer testing](/Users/felipe.coury/.codex/sessions/2026/05/14/rollout-2026-05-14T12-57-18-019e2734-e500-7011-8278-975c94d06000.jsonl) | Explicit "markdown tables for testing" session with several successive assistant samples | 16 |
| [2026-05-14 five-table test](/Users/felipe.coury/.codex/sessions/2026/05/14/rollout-2026-05-14T12-27-57-019e271a-064c-78c3-a5cd-a6f20a0c1ad5.jsonl) | Explicit request for five tables containing emojis, code, italics, and varied cell content | 10 |
"#;
    let text = render_markdown_text_with_width(md, Some(/*width*/ 42));

    assert_snapshot!(plain_lines(&text).join("\n"));
}

#[test]
fn table_renders_records_when_multiple_prose_columns_are_starved_snapshot() {
    let md = r#"| Issue | Activity | Complexity | Why start |
| --- | ---: | ---: | --- |
| [#24485: newline shortcut fails in PyCharm terminal on Windows](https://github.com/openai/codex/issues/24485) | `+1` 0, substantive comments 0 | Low | New, deterministic regression range; localized composer/keymap path. |
| [#23926: Vim composer `e` stalls at word end](https://github.com/openai/codex/issues/23926) | `+1` 0, comments 0 | Low | Standing best quick win; deterministic motion bug. |
| [#23651: Zellij scrollback misses Codex transcript over SSH](https://github.com/openai/codex/issues/23651) | `+1` 3, human comments 2 | Medium | Clear regression and strong scrollback evidence. |
| [#23740: raw ANSI/control sequences in Windows Terminal](https://github.com/openai/codex/issues/23740) | `+1` 7, human comments 7 | Medium | Highest activity; established Windows rendering regression family. |
| [#24527: typing lag increases with session length](https://github.com/openai/codex/issues/24527) | `+1` 0, substantive comments 0 | Medium | New TUI-visible performance report; needs profiling before implementation. |
"#;
    let text = render_markdown_text_with_width(md, Some(/*width*/ 76));

    assert_snapshot!(plain_lines(&text).join("\n"));
}

#[test]
fn table_keeps_grid_when_only_one_compact_record_fragments_snapshot() {
    let md = r#"| Key | Date | State |
| --- | --- | --- |
| short | 2025-01-01 | Ready |
| verylongidentifier | 2025-02-02 | Ready |
| final | 2025-03-03 | Done |
"#;
    let text = render_markdown_text_with_width(md, Some(/*width*/ 40));

    assert_snapshot!(plain_lines(&text).join("\n"));
}

#[test]
fn table_renders_key_value_records_when_compact_fragmentation_is_systemic_snapshot() {
    let md = r#"| Key | Notes |
| --- | --- |
| firstlongid | A readable explanatory sentence for this row. |
| secondlongid | Another readable explanatory sentence for this row. |
| short | A final readable explanatory sentence for this row. |
"#;
    let text = render_markdown_text_with_width(md, Some(/*width*/ 17));

    assert_snapshot!(plain_lines(&text).join("\n"));
}

#[test]
fn table_renders_halfwidth_sound_marks_at_constrained_width_snapshot() {
    let md = r#"| Key | Notes |
| --- | --- |
| ｶﾞﾊﾟtail | First ｶﾞ row with an escaped \| pipe. |
| ﾊﾟｶﾞtail | Second ﾊﾟ row with an escaped \| pipe. |
| short | Final ｶﾞﾊﾟ row. |
"#;
    let grid = render_markdown_text_with_width(md, Some(/*width*/ 23));
    let records = render_markdown_text_with_width(md, Some(/*width*/ 17));

    assert_snapshot!(format!(
        "grid (23 cells):\n{}\n\nrecords (17 cells):\n{}",
        plain_lines(&grid).join("\n"),
        plain_lines(&records).join("\n")
    ));
}

#[test]
fn table_inside_blockquote_has_quote_prefix() {
    let md = "> | A | B |\n> |---|---|\n> | 1 | 2 |\n";
    let text = render_markdown_text(md);
    let lines: Vec<String> = text
        .lines
        .iter()
        .map(|line| line.spans.iter().map(|span| span.content.clone()).collect())
        .collect();

    assert!(lines.iter().all(|line| line.starts_with("> ")));
    assert!(lines.iter().any(|line| line.contains("━━━━━  ━━━━━")));
}

#[test]
fn escaped_pipes_render_in_table_cells() {
    let md = "| Col |\n| --- |\n| a \\| b |\n";
    let text = render_markdown_text(md);
    let lines: Vec<String> = text
        .lines
        .iter()
        .map(|line| line.spans.iter().map(|span| span.content.clone()).collect())
        .collect();

    assert!(lines.iter().any(|line| line.contains("a | b")));
}

#[test]
fn table_falls_back_to_key_value_records_if_grid_cannot_fit() {
    let md = "| c1 | c2 | c3 | c4 | c5 | c6 | c7 | c8 | c9 | c10 |\n|---|---|---|---|---|---|---|---|---|---|\n| 1 | 2 | 3 | 4 | 5 | 6 | 7 | 8 | 9 | 10 |\n";
    let text = crate::markdown_render::render_markdown_text_with_width(md, Some(/*width*/ 20));
    let lines: Vec<String> = text
        .lines
        .iter()
        .map(|line| line.spans.iter().map(|span| span.content.clone()).collect())
        .collect();

    assert!(lines.first().is_some_and(|line| line.contains("c1")));
    assert!(
        lines
            .iter()
            .any(|line| line.contains("c10") && line.contains("10"))
    );
    assert!(
        !lines
            .iter()
            .any(|line| line.starts_with('|') || line.contains('━') || line.contains('─'))
    );
}

#[test]
fn table_key_value_fallback_preserves_rich_values_and_themed_labels() {
    let md = "| Key | Content | Extra | More |\n|---|---|---|---|\n| item | [link](https://example.com) | **bold** | `code` |\n";
    let text = crate::markdown_render::render_markdown_text_with_width(md, Some(/*width*/ 16));
    let lines = plain_lines(&text);

    assert!(lines.iter().any(|line| line.contains("Key")));
    assert!(lines.iter().any(|line| line.contains("item")));
    assert!(lines.iter().any(|line| line.contains("link")));
    assert!(lines.iter().any(|line| line.contains("bold")));
    assert!(lines.iter().any(|line| line.contains("code")));
    assert!(
        text.lines[0]
            .spans
            .iter()
            .any(|span| span.content.contains("Key")
                && span.style.add_modifier.contains(Modifier::BOLD)
                && span.style.fg.is_some())
    );
    assert!(text.lines.iter().any(|line| {
        line.spans
            .iter()
            .any(|span| span.style.add_modifier.contains(Modifier::UNDERLINED))
    }));
}

#[test]
fn narrow_header_only_table_retains_local_file_target() {
    let rendered = render_markdown_lines_with_width_and_cwd(
        "| 👩‍💻 [Guide](./guide.md) | A | B | C | D | E |\n| --- | --- | --- | --- | --- | --- |",
        Some(32),
        /*cwd*/ None,
    );
    let first = &rendered[0];
    let text = first.line.to_string();
    assert!(text.starts_with("| 👩‍💻"), "{text}");
    let (before, _) = text.split_once("./guide.md").expect("visible file path");
    let column = crate::width::display_width(before);
    let links = first
        .hyperlinks
        .iter()
        .map(|link| {
            (
                link.columns.clone(),
                link.destination.as_str(),
                link.terminal_destination(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        links,
        vec![(column..column + "./guide.md".len(), "./guide.md", None)]
    );
}

#[test]
fn narrow_header_only_table_preserves_link_columns_and_escaped_pipes() {
    let rendered = super::render_markdown_lines_with_width_cwd_and_hidden_link_destinations(
        "| 👩**‍💻** [Docs](https://example.com) | x\\|́y | B | C | D | E |\n| --- | --- | --- | --- | --- | --- |",
        Some(/*width*/ 32),
        /*cwd*/ None,
        &|_| true,
    );
    let first = &rendered[0];
    assert!(first.line.to_string().contains("x\\|́y"));
    assert_eq!(
        first
            .hyperlinks
            .iter()
            .map(|link| (link.columns.clone(), link.destination.as_str()))
            .collect::<Vec<_>>(),
        vec![(5..9, "https://example.com")]
    );
}

#[test]
fn narrow_table_record_labels_keep_local_file_targets() {
    for (label, expected) in [("Guide", " Guide"), ("./**guide**.md", " ./guide.md")] {
        let markdown = format!(
            "| [{label}](./guide.md) | A | B | C | D | E | F | G |\n| --- | --- | --- | --- | --- | --- | --- | --- |\n| 1 | 2 | 3 | 4 | 5 | 6 | 7 | 8 |"
        );
        for width in [20, 50] {
            let rendered =
                render_markdown_lines_with_width_and_cwd(&markdown, Some(width), /*cwd*/ None);
            let first = &rendered[0];
            let text = first.line.to_string();
            assert!(text.starts_with(expected), "{text}");
            let (before, _) = text.split_once("./guide.md").expect("visible file path");
            let column = crate::width::display_width(before);
            assert_eq!(
                first
                    .hyperlinks
                    .iter()
                    .map(|link| (link.columns.clone(), link.destination.as_str()))
                    .collect::<Vec<_>>(),
                vec![(column..column + "./guide.md".len(), "./guide.md")],
            );
        }
    }
}

#[test]
fn posix_file_uri_keeps_literal_backslash_in_preview_target() {
    let rendered = render_markdown_lines_with_width_and_cwd(
        "[Guide](file:///tmp/Guide%5Cnotes.md)",
        /*width*/ None,
        /*cwd*/ None,
    );
    assert!(rendered[0].line.to_string().contains("/tmp/Guide/notes.md"));
    assert_eq!(
        rendered[0].hyperlinks[0].destination,
        r"/tmp/Guide\notes.md"
    );
}
