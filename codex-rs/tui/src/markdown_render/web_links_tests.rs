use super::WebLinkDisplay;
use crate::markdown_render::MarkdownStyles;
use crate::markdown_render::render_markdown_lines_with_width_cwd_and_hidden_link_destinations;
use crate::markdown_render::render_streaming_markdown_lines_with_width_and_cwd;
use crate::style::accent_color;
use crate::terminal_capabilities::web_link_display;
use crate::terminal_hyperlinks::HyperlinkLine;
use crate::terminal_hyperlinks::TerminalHyperlink;
use crate::terminal_hyperlinks::visible_lines;
use codex_terminal_detection::Multiplexer;
use codex_terminal_detection::TerminalInfo;
use codex_terminal_detection::TerminalName;
use insta::assert_debug_snapshot;
use pretty_assertions::assert_eq;
use ratatui::style::Style;
use ratatui::style::Stylize;
use ratatui::text::Line;
use ratatui::text::Span;
use ratatui::text::Text;
use std::collections::BTreeSet;

#[test]
fn bare_urls_are_styled_without_coloring_surrounding_prose() {
    let text = Text::from(visible_lines(render(
        "界 (https://example.com/a); https://example.com/b! **https://example.com/c**",
        /*width*/ 100,
        WebLinkDisplay::LabelOnly,
    )));
    assert_eq!(
        text,
        Text::from(Line::from(vec![
            "界 (".into(),
            Span::styled("https://example.com/a", MarkdownStyles::default().link),
            "); ".into(),
            Span::styled("https://example.com/b", MarkdownStyles::default().link),
            "! ".into(),
            Span::styled("https://example.com/c", MarkdownStyles::default().link).bold(),
        ])),
    );
    assert_debug_snapshot!(text);
}

#[test]
fn bare_link_styling_preserves_tabs_and_unicode() {
    let line = super::style_bare_links(
        "界\t(https://example.com). لا src/a.ts:2-3".bold(),
        Style::new().fg(accent_color()).underlined(),
        &|_| true,
        "",
    );
    assert_eq!(
        line.line,
        Line::from(vec![
            "界\t(".bold(),
            "https://example.com".bold().fg(accent_color()).underlined(),
            "). لا ".bold(),
            "src/a.ts:2-3".bold().fg(accent_color()).underlined(),
        ]),
    );
}

#[test]
fn bare_urls_keep_link_style_when_wrapped_in_tables() {
    let text = crate::terminal_palette::with_test_palette(/*colors*/ None, || {
        Text::from(visible_lines(render(
            "| Resource |\n| --- |\n| https://example.com/docs |",
            /*width*/ 20,
            WebLinkDisplay::LabelOnly,
        )))
    });
    assert_debug_snapshot!(text);
}

fn terminal(name: TerminalName) -> TerminalInfo {
    TerminalInfo {
        backend: None,
        name,
        term_program: None,
        version: None,
        term: None,
        multiplexer: None,
    }
}

fn render(markdown: &str, width: usize, display: WebLinkDisplay) -> Vec<HyperlinkLine> {
    render_markdown_lines_with_width_cwd_and_hidden_link_destinations(
        markdown,
        Some(width),
        /*cwd*/ None,
        &|destination| display.hide_destination(destination),
    )
}

#[test]
fn supporting_terminals_render_only_the_styled_label_and_keep_its_target() {
    for name in [
        TerminalName::Ghostty,
        TerminalName::Iterm2,
        TerminalName::WezTerm,
        TerminalName::Rex,
        TerminalName::Orca,
        TerminalName::Kitty,
        TerminalName::VsCode,
        TerminalName::Alacritty,
        TerminalName::WindowsTerminal,
        TerminalName::Konsole,
        TerminalName::GnomeTerminal,
        TerminalName::Vte,
    ] {
        let display = web_link_display(&terminal(name), /*term*/ None);
        for (markdown, label) in [
            (
                "[label](https://example.com)",
                Span::styled("label", MarkdownStyles::default().link),
            ),
            (
                "[`label`](https://example.com)",
                Span::styled("label", MarkdownStyles::default().link),
            ),
            (
                "[**label**](https://example.com)",
                Span::styled("label", MarkdownStyles::default().link).bold(),
            ),
            (
                "[*label*](https://example.com)",
                Span::styled("label", MarkdownStyles::default().link).italic(),
            ),
            (
                "[<b>](https://example.com)",
                Span::styled("<b>", MarkdownStyles::default().link),
            ),
            (
                "[https://example.com](https://example.com)",
                Span::styled("https://example.com", MarkdownStyles::default().link),
            ),
        ] {
            let label_width = label.width();
            assert_eq!(
                render(markdown, /*width*/ 80, display),
                vec![HyperlinkLine {
                    source: None,
                    line: Line::from(label),
                    hyperlinks: vec![TerminalHyperlink::web(
                        0..label_width,
                        "https://example.com".into(),
                    )],
                }],
                "terminal: {name:?}"
            );
        }
    }
}

#[test]
fn unknown_terminals_and_multiplexers_keep_visible_destinations() {
    let mut tmux = terminal(TerminalName::Orca);
    tmux.multiplexer = Some(Multiplexer::Tmux { version: None });
    let mut zellij = terminal(TerminalName::Ghostty);
    zellij.multiplexer = Some(Multiplexer::Zellij { version: None });
    let markdown = "[label](https://example.com)";
    let expected = render(markdown, /*width*/ 80, WebLinkDisplay::WithDestination);
    for (terminal, term) in [
        (terminal(TerminalName::Unknown), None),
        (terminal(TerminalName::AppleTerminal), None),
        (terminal(TerminalName::Dumb), None),
        (tmux, None),
        (zellij, None),
        (terminal(TerminalName::Ghostty), Some("screen-256color")),
        (terminal(TerminalName::Ghostty), Some("tmux-256color")),
        (terminal(TerminalName::Ghostty), Some("dumb")),
    ] {
        assert_eq!(
            render(
                markdown,
                /*width*/ 80,
                web_link_display(&terminal, term),
            ),
            expected,
        );
    }
}

#[test]
fn label_only_policy_keeps_non_web_links_and_literal_urls_unchanged() {
    let markdown = "[file](./src/main.rs) [mail](mailto:a@example.com)\n\nhttps://example.com\n\n`https://example.com/code`";
    assert_eq!(
        render(markdown, /*width*/ 80, WebLinkDisplay::LabelOnly),
        render(markdown, /*width*/ 80, WebLinkDisplay::WithDestination),
    );
}

#[test]
fn empty_web_link_labels_keep_a_visible_destination() {
    for markdown in [
        "[](https://example.com)",
        "[ ](https://example.com)",
        "[\u{200d}](https://example.com)",
    ] {
        assert_eq!(
            render(markdown, /*width*/ 80, WebLinkDisplay::LabelOnly),
            render(markdown, /*width*/ 80, WebLinkDisplay::WithDestination),
        );
    }
}

#[test]
fn empty_reader_local_links_keep_a_visible_destination() {
    for markdown in [
        "[](empty.md)",
        "[](./empty.md)",
        "[](src/empty.md#L42)",
        "[ ](./empty.md)",
        "[\u{200d}](./empty.md)",
    ] {
        let lines = render_markdown_lines_with_width_cwd_and_hidden_link_destinations(
            markdown,
            Some(80),
            /*cwd*/ None,
            &crate::markdown_render::hide_reader_link_destination,
        );
        assert!(
            lines
                .iter()
                .any(|line| line.line.to_string().contains("empty.md"))
        );
        assert!(
            lines
                .iter()
                .flat_map(|line| &line.hyperlinks)
                .any(|link| link.destination.contains("empty.md"))
        );
    }
}

#[test]
fn label_only_web_links_keep_targets_after_prose_and_table_wrapping() {
    let links = "[plain label](https://example.com/plain) [`code label`](https://example.com/code) [<b>](https://example.com/html)";
    for markdown in [
        links.to_string(),
        format!("| Links |\n| --- |\n| {links} |"),
    ] {
        for width in [12, 40] {
            let lines = render(&markdown, width, WebLinkDisplay::LabelOnly);
            let targets = lines
                .iter()
                .flat_map(|line| &line.hyperlinks)
                .map(|link| link.destination.as_str())
                .collect::<BTreeSet<_>>();
            assert_eq!(
                targets,
                BTreeSet::from([
                    "https://example.com/plain",
                    "https://example.com/code",
                    "https://example.com/html",
                ]),
            );
            assert!(
                lines
                    .iter()
                    .all(|line| !line.line.to_string().contains("https://"))
            );
        }
    }
}

#[test]
fn streaming_and_full_render_agree_with_label_only_links() {
    let markdown = "See [**label**](https://example.com) and src/f.ts:42-44.\n\n| Resource |\n| --- |\n| [`code`](https://example.com/code) |\n| [source](./src/f.ts#L42-L44) |\n\nTrailing text.";
    let hide_destination = &|_: &str| true;
    for width in [12, 40] {
        for end in 1..=markdown.len() {
            let prefix = &markdown[..end];
            let streamed = render_streaming_markdown_lines_with_width_and_cwd(
                prefix,
                Some(width),
                /*cwd*/ None,
                hide_destination,
                crate::markdown_render::ListSpacing::AfterMultiline,
            );
            let full = render_markdown_lines_with_width_cwd_and_hidden_link_destinations(
                prefix,
                Some(width),
                /*cwd*/ None,
                hide_destination,
            );
            assert_eq!(streamed.lines, full);
        }
    }
}

#[test]
fn label_only_and_fallback_presentations_snapshot() {
    let markdown = "plain [plain](https://example.com) `code` [`code`](https://example.com)\n\n| Resource |\n| --- |\n| [docs](https://example.com/docs) |";
    let presentations = [TerminalName::Orca, TerminalName::Unknown].map(|name| {
        let display = web_link_display(&terminal(name), /*term*/ None);
        Text::from(visible_lines(render(markdown, /*width*/ 40, display)))
    });
    assert_debug_snapshot!(presentations);
}
