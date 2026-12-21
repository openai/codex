//! Shared tool-mention syntax and history encoding. Callers decide which linked paths to accept.

use std::borrow::Cow;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::ops::Range;

use codex_app_server_protocol::ByteRange;
use codex_app_server_protocol::TextElement as AppServerTextElement;
use codex_core_plugins::remote::is_cloud_skill_uri;
use codex_core_plugins::remote::is_valid_remote_plugin_id;
use codex_plugin::PluginId;
use pulldown_cmark::Event;
use pulldown_cmark::LinkType;
use pulldown_cmark::Parser;
use pulldown_cmark::Tag;

use codex_utils_plugins::mention_syntax::PLUGIN_TEXT_MENTION_SIGIL;
use codex_utils_plugins::mention_syntax::TOOL_MENTION_SIGIL;

use crate::bottom_pane::MentionBinding;

/// Rewrites bound composer elements in order and rebases the spans of all elements.
pub(crate) fn rewrite_mention_elements(
    original: &str,
    text_elements: &mut [AppServerTextElement],
    bindings: &[MentionBinding],
    mut render: impl FnMut(&MentionBinding, usize) -> Option<String>,
) -> String {
    let mut encoded = String::with_capacity(original.len());
    let mut ordered_bindings = bindings.iter().peekable();
    let mut offset = 0;
    for element in text_elements.iter_mut() {
        let range = element.byte_range.clone();
        let Some(prefix) = original.get(offset..range.start) else {
            continue;
        };
        let Some(value) = original.get(range.start..range.end) else {
            continue;
        };
        encoded.push_str(prefix);
        let start = encoded.len();
        if let Some(replacement) = ordered_bindings
            .next_if(|binding| {
                element
                    .placeholder()
                    .unwrap_or(value)
                    .strip_prefix(binding.sigil)
                    == Some(&binding.mention)
            })
            .and_then(|binding| render(binding, range.start))
        {
            encoded.push_str(&replacement);
        } else {
            encoded.push_str(value);
        }
        element.byte_range = ByteRange {
            start,
            end: encoded.len(),
        };
        offset = range.end;
    }
    encoded.push_str(&original[offset..]);
    encoded
}

pub(crate) fn cloud_skill_mention_name(name: &str) -> String {
    if name.bytes().all(is_mention_name_char) {
        return name.to_string();
    }
    let alias = name.replace(|ch| !is_mention_name_char_char(ch), "-");
    match alias.trim_matches('-') {
        "" => "skill".to_string(),
        alias if is_common_env_var(alias) => format!("skill-{alias}"),
        alias => alias.to_string(),
    }
}

pub(crate) fn format_cloud_skill_link(binding: &MentionBinding) -> Option<String> {
    if binding.sigil != TOOL_MENTION_SIGIL || !is_cloud_skill_uri(&binding.path) {
        return None;
    }
    let name = &binding.mention;
    let path = &binding.path;
    // The Cloud runtime skips common environment-variable names even inside links.
    let label = if is_common_env_var(name) {
        Cow::Owned(format!("skill-{name}"))
    } else {
        Cow::Borrowed(name.as_str())
    };
    Some(format!("[${label}]({path})"))
}

pub(crate) fn format_cloud_mention_link(binding: &MentionBinding) -> Option<String> {
    if binding.sigil == TOOL_MENTION_SIGIL && is_connector_path(&binding.path) {
        return Some(format!("[${}]({})", binding.mention, binding.path));
    }
    if is_cloud_skill_uri(&binding.path) {
        return format_cloud_skill_link(binding);
    }
    plugin_mention_target(&binding.path)?;
    let name = plugin_link_name(&binding.mention);
    Some(format_at_mention_link(&name, &binding.path))
}

fn plugin_link_name(name: &str) -> Cow<'_, str> {
    // The hosted text parser ignores common environment-variable names even inside links.
    if is_common_env_var(name) {
        Cow::Owned(format!("plugin-{name}"))
    } else {
        Cow::Borrowed(name)
    }
}

fn plugin_mention_target(path: &str) -> Option<&str> {
    path.strip_prefix("plugin://")
        .and_then(|target| target.split('?').next())
        .filter(|id| !id.is_empty())
}

pub(crate) fn is_cloud_plugin_mention_path(path: &str) -> bool {
    plugin_mention_target(path)
        .is_some_and(|id| is_valid_remote_plugin_id(id) || PluginId::parse(id).is_ok())
}

fn is_connector_path(path: &str) -> bool {
    path.strip_prefix("app://")
        .is_some_and(|id| !id.is_empty() && id.bytes().all(is_mention_name_char))
}

pub(crate) fn is_cloud_mention_path(path: &str) -> bool {
    is_connector_path(path) || is_cloud_plugin_mention_path(path) || is_cloud_skill_uri(path)
}

pub(crate) fn parse_at_mention_link(text: &str, start: usize) -> Option<(String, &str, usize)> {
    parse_sigil_mention_link(text, start, '@')
}

fn parse_sigil_mention_link(
    text: &str,
    start: usize,
    sigil: char,
) -> Option<(String, &str, usize)> {
    let remaining = text.get(start..)?.strip_prefix('[')?.strip_prefix(sigil)?;
    let mut title = String::new();
    let mut depth = 0;
    let mut chars = remaining.char_indices();
    for _ in 0..=crate::task_mentions::MAX_TASK_TITLE_CHARS {
        let (index, ch) = chars.next()?;
        match ch {
            '\\' => title.push(chars.next()?.1),
            '[' if sigil == TOOL_MENTION_SIGIL => {
                depth += 1;
                title.push(ch);
            }
            ']' if depth > 0 => {
                depth -= 1;
                title.push(ch);
            }
            ']' if !title.is_empty() => {
                let suffix = remaining.get(index + 1..)?.strip_prefix('(')?;
                let (path, _) = suffix.split_once(')')?;
                return Some((title, path, start + index + path.len() + 5));
            }
            ']' => return None,
            _ => title.push(ch),
        }
    }
    None
}

pub(crate) fn format_at_mention_link(title: &str, path: &str) -> String {
    format!(
        "[@{}]({path})",
        title
            .replace('\\', "\\\\")
            .replace('[', "\\[")
            .replace("](", "]\\(")
            .replace(']', "\\]")
    )
}

fn parse_cloud_skill_link(text: &str, start: usize) -> Option<(String, &str, usize)> {
    parse_linked_tool_mention(text, start, TOOL_MENTION_SIGIL)
        .map(|(name, path, end)| (name.to_string(), path, end))
        .or_else(|| {
            parse_sigil_mention_link(text, start, TOOL_MENTION_SIGIL).filter(|(_, path, _)| {
                is_cloud_skill_uri(path)
                    && !path.starts_with("skill://user/")
                    && !path.starts_with("skill://system/")
            })
        })
}

/// History and Cloud replay visit links in byte order. A link from the
/// question must never acquire a binding when a reply is recalled.
fn mention_position(text: &str) -> impl FnMut(usize) -> bool + '_ {
    let mut sections = codex_skills::mention_sections(text).peekable();
    move |at| {
        while sections.next_if(|section| section.end <= at).is_some() {}
        sections.peek().is_some_and(|section| section.contains(&at))
    }
}

/// Desktop sends Cloud mentions as Markdown without TUI text-element spans.
pub(crate) fn inline_cloud_mentions(
    text: &str,
    plugins_enabled: bool,
) -> impl Iterator<Item = (Range<usize>, String)> + '_ {
    let mut may_bind = mention_position(text);
    Parser::new(text)
        .into_offset_iter()
        .filter_map(move |(event, range)| {
            let Event::Start(Tag::Link {
                link_type: LinkType::Inline,
                dest_url,
                ..
            }) = event
            else {
                return None;
            };
            if !may_bind(range.start) {
                return None;
            }
            let (label, path, end) = if is_cloud_skill_uri(&dest_url) {
                let (name, path, end) = parse_cloud_skill_link(text, range.start)?;
                let display_name = name
                    .strip_prefix("skill-")
                    .filter(|original| {
                        is_common_env_var(original) && path.rsplit('/').next() == Some(*original)
                    })
                    .unwrap_or(&name);
                (
                    format!("${}", cloud_skill_mention_name(display_name)),
                    path,
                    end,
                )
            } else if is_connector_path(&dest_url) {
                let (name, path, end) = parse_linked_tool_mention(text, range.start, '$')?;
                (format!("${name}"), path, end)
            } else if plugins_enabled && is_cloud_plugin_mention_path(&dest_url) {
                let (name, path, end) = parse_at_mention_link(text, range.start)?;
                (format!("@{name}"), path, end)
            } else {
                return None;
            };
            (end == range.end && path == dest_url.as_ref()).then_some((range, label))
        })
}

/// Decodes mention links that were written into a composer element.
pub(crate) fn linked_mention_element(
    text: &str,
    range: Range<usize>,
    placeholder: &str,
) -> Option<MentionBinding> {
    let value = text.get(range)?;
    let sigil = placeholder.chars().next()?;
    let mention = placeholder.strip_prefix(sigil)?;
    if sigil == TOOL_MENTION_SIGIL
        && value.starts_with('[')
        && let Some((name, path, end)) = parse_cloud_skill_link(value, /*start*/ 0)
        && end == value.len()
        && is_cloud_skill_uri(path)
        && (cloud_skill_mention_name(&name) == mention
            || is_common_env_var(mention) && name.strip_prefix("skill-") == Some(mention))
    {
        return Some(MentionBinding {
            sigil,
            mention: mention.to_string(),
            path: path.to_string(),
        });
    }
    let (path, end) =
        if let Some((name, path, end)) = parse_at_mention_link(value, /*start*/ 0) {
            let matches = match sigil {
                '@' if crate::task_mentions::valid_thread_path(path).is_some() => name == mention,
                '@' | '$' => {
                    is_cloud_plugin_mention_path(path)
                        && (name == mention || name == plugin_link_name(mention))
                }
                _ => false,
            };
            matches.then_some((path, end))?
        } else {
            let (name, path, end) = parse_linked_tool_mention(value, /*start*/ 0, '$')?;
            (sigil == TOOL_MENTION_SIGIL && name == mention && is_connector_path(path))
                .then_some((path, end))?
        };
    (end == value.len()).then(|| MentionBinding {
        sigil,
        mention: mention.to_string(),
        path: path.to_string(),
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LinkedMention {
    pub(crate) sigil: char,
    pub(crate) mention: String,
    pub(crate) path: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DecodedHistoryText {
    pub(crate) text: String,
    pub(crate) mentions: Vec<LinkedMention>,
    pub(crate) linked_mention_ranges: Vec<std::ops::Range<usize>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum HistoryMentionMode {
    Standard,
    Cloud,
}

#[allow(dead_code)]
pub(crate) fn encode_history_mentions(text: &str, mentions: &[LinkedMention]) -> String {
    encode_history_mentions_at_elements(text, mentions, &[], HistoryMentionMode::Standard)
}

// Same-label tools must also keep their spans so recall binds them in selection order.
fn plugin_tokens(mentions: &[LinkedMention]) -> HashSet<(char, &str)> {
    mentions
        .iter()
        .filter(|mention| is_cloud_plugin_mention_path(&mention.path))
        .map(|mention| (mention.sigil, mention.mention.as_str()))
        .collect()
}

pub(crate) fn encode_history_mentions_at_elements(
    text: &str,
    mentions: &[LinkedMention],
    elements: &[codex_protocol::user_input::TextElement],
    mode: HistoryMentionMode,
) -> String {
    if mentions.is_empty() || text.is_empty() {
        return text.to_string();
    }
    let uses_span = |path| match mode {
        HistoryMentionMode::Standard => {
            is_cloud_skill_uri(path) || is_cloud_plugin_mention_path(path)
        }
        HistoryMentionMode::Cloud => is_cloud_mention_path(path),
    };
    let mut may_bind = mention_position(text);
    let plugin_tokens = plugin_tokens(mentions);
    let mut mentions_by_token: HashMap<(char, &str), VecDeque<&str>> = HashMap::new();
    for mention in mentions {
        if !matches!(
            mention.sigil,
            TOOL_MENTION_SIGIL | PLUGIN_TEXT_MENTION_SIGIL
        ) {
            continue;
        }
        mentions_by_token
            .entry((mention.sigil, mention.mention.as_str()))
            .or_default()
            .push_back(mention.path.as_str());
    }

    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut index = 0usize;

    while index < bytes.len() {
        if matches!(
            bytes[index],
            byte if byte == TOOL_MENTION_SIGIL as u8 || byte == PLUGIN_TEXT_MENTION_SIGIL as u8
        ) && may_bind(index)
        {
            let sigil = bytes[index] as char;
            if let Some(element) = elements
                .iter()
                .find(|element| element.byte_range.start == index)
                && let Some(name) = text.get(index + 1..element.byte_range.end)
                && mentions_by_token
                    .get(&(sigil, name))
                    .and_then(VecDeque::front)
                    .is_some_and(|path| {
                        uses_span(path)
                            || plugin_tokens.contains(&(sigil, name))
                            || (sigil == PLUGIN_TEXT_MENTION_SIGIL
                                && crate::task_mentions::valid_thread_path(path).is_some())
                    })
                && let Some(path) = mentions_by_token
                    .get_mut(&(sigil, name))
                    .and_then(VecDeque::pop_front)
            {
                if path.starts_with(crate::task_mentions::CLOUD_THREAD_PREFIX) {
                    // Text history cannot authenticate a selection. Keep the label inert on recall.
                    out.push(sigil);
                    out.push_str(&crate::task_mentions::inert_title(name));
                } else if sigil == TOOL_MENTION_SIGIL {
                    out.push_str(&format!("[{sigil}{name}]({path})"));
                } else {
                    out.push_str(&format_at_mention_link(name, path));
                }
                index += 1 + name.len();
                continue;
            }
            if sigil == TOOL_MENTION_SIGIL || starts_plaintext_mention(text, index) {
                let name_start = index + 1;
                if let Some(first) = bytes.get(name_start)
                    && is_mention_name_char(*first)
                {
                    let mut name_end = name_start + 1;
                    while let Some(next) = bytes.get(name_end)
                        && is_mention_name_char(*next)
                    {
                        name_end += 1;
                    }

                    let name = &text[name_start..name_end];
                    if (sigil == TOOL_MENTION_SIGIL || ends_plaintext_mention(bytes, name_end))
                        && mentions_by_token
                            .get(&(sigil, name))
                            .and_then(VecDeque::front)
                            .is_some_and(|path| {
                                crate::task_mentions::valid_thread_path(path).is_none()
                                    && ((!uses_span(path)
                                        && !plugin_tokens.contains(&(sigil, name)))
                                        || elements.is_empty() && !is_cloud_skill_uri(path))
                            })
                        && let Some(path) = mentions_by_token
                            .get_mut(&(sigil, name))
                            .and_then(VecDeque::pop_front)
                    {
                        out.push('[');
                        out.push(sigil);
                        out.push_str(name);
                        out.push_str("](");
                        out.push_str(path);
                        out.push(')');
                        index = name_end;
                        continue;
                    }
                }
            }
        }

        let Some(ch) = text[index..].chars().next() else {
            break;
        };
        out.push(ch);
        index += ch.len_utf8();
    }

    out
}

pub(crate) fn decode_history_mentions_with_at_mentions(
    text: &str,
    at_mentions_enabled: bool,
) -> DecodedHistoryText {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut mentions = Vec::new();
    let mut linked_mention_ranges = Vec::new();
    let hosted_links: HashMap<_, _> = if text.contains("skill://") {
        inline_cloud_mentions(text, /*plugins_enabled*/ false)
            .filter_map(|(range, label)| {
                let binding = linked_mention_element(text, range.clone(), &label)?;
                Some((range.start, (range.end, binding)))
            })
            .collect()
    } else {
        HashMap::new()
    };
    let mut index = 0usize;

    // Saved history has no selection metadata to distinguish account mentions from code examples.
    let mut may_bind = mention_position(text);
    let mut code_ranges = None;
    let mut in_code = |at: usize| {
        let ranges = code_ranges.get_or_insert_with(|| {
            Parser::new(text)
                .into_offset_iter()
                .filter_map(|(event, range)| {
                    matches!(event, Event::Code(_) | Event::Start(Tag::CodeBlock(_)))
                        .then_some(range)
                })
                .peekable()
        });
        while ranges.next_if(|range| range.end <= at).is_some() {}
        ranges.peek().is_some_and(|range| range.contains(&at))
    };

    while index < bytes.len() {
        if bytes[index] == b'[' && !may_bind(index) {
            out.push('[');
            index += 1;
            continue;
        }
        if at_mentions_enabled
            && let Some((name, path, end_index)) = parse_at_mention_link(text, index)
            // Text-only history cannot distinguish a pasted link from a selection.
            // Only the TUI picker can authorize a cross-backend read.
            && !path.starts_with(crate::task_mentions::CLOUD_THREAD_PREFIX)
            && (crate::task_mentions::valid_thread_path(path).is_some()
                || (is_cloud_plugin_mention_path(path) && !in_code(index)))
        {
            let start = out.len();
            out.push('@');
            out.push_str(&name);
            linked_mention_ranges.push(start..out.len());
            mentions.push(LinkedMention {
                sigil: '@',
                mention: name,
                path: path.to_string(),
            });
            index = end_index;
            continue;
        }
        if bytes[index] == b'['
            && let Some((sigil, name, path, end_index)) =
                parse_history_linked_mention(text, index, at_mentions_enabled)
            && (!(path.starts_with("plugin://") || is_connector_path(path)) || !in_code(index))
            && (!is_cloud_skill_uri(path) || hosted_links.contains_key(&index))
        {
            let start = out.len();
            out.push(sigil);
            out.push_str(name);
            linked_mention_ranges.push(start..out.len());
            mentions.push(LinkedMention {
                sigil,
                mention: name.to_string(),
                path: path.to_string(),
            });
            index = end_index;
            continue;
        }

        if let Some((end, binding)) = hosted_links.get(&index) {
            let start = out.len();
            out.push(binding.sigil);
            out.push_str(&binding.mention);
            linked_mention_ranges.push(start..out.len());
            mentions.push(LinkedMention {
                sigil: binding.sigil,
                mention: binding.mention.clone(),
                path: binding.path.clone(),
            });
            index = *end;
            continue;
        }

        let Some(ch) = text[index..].chars().next() else {
            break;
        };
        out.push(ch);
        index += ch.len_utf8();
    }

    let plugin_tokens = plugin_tokens(&mentions);
    let linked_mention_ranges = linked_mention_ranges
        .into_iter()
        .zip(&mentions)
        .filter_map(|(range, mention)| {
            (is_cloud_mention_path(&mention.path)
                || crate::task_mentions::valid_thread_path(&mention.path).is_some()
                || plugin_tokens.contains(&(mention.sigil, mention.mention.as_str())))
            .then_some(range)
        })
        .collect();
    DecodedHistoryText {
        text: out,
        mentions,
        linked_mention_ranges,
    }
}

fn parse_history_linked_mention(
    text: &str,
    start: usize,
    at_mentions_enabled: bool,
) -> Option<(char, &str, &str, usize)> {
    // TUI historically wrote `$name`, but selected unified `@` mentions should preserve `@` on
    // history round-trip for any canonical tool path.
    if let Some((name, path, end_index)) =
        parse_linked_tool_mention(text, start, TOOL_MENTION_SIGIL)
        && (!is_common_env_var(name) || is_cloud_mention_path(path))
        && is_tool_path(path)
    {
        return Some((TOOL_MENTION_SIGIL, name, path, end_index));
    }

    if at_mentions_enabled {
        if let Some((name, path, end_index)) =
            parse_linked_tool_mention(text, start, PLUGIN_TEXT_MENTION_SIGIL)
            && (!is_common_env_var(name) || is_cloud_mention_path(path))
            && is_tool_path(path)
        {
            return Some((PLUGIN_TEXT_MENTION_SIGIL, name, path, end_index));
        }
    } else if let Some((name, path, end_index)) =
        parse_linked_tool_mention(text, start, PLUGIN_TEXT_MENTION_SIGIL)
        && (!is_common_env_var(name) || is_cloud_mention_path(path))
        && path.starts_with("plugin://")
    {
        return Some((TOOL_MENTION_SIGIL, name, path, end_index));
    }

    None
}

/// Parse a linked mention at an opening `[` byte, returning its name, path, and end offset.
pub(crate) fn parse_linked_tool_mention(
    text: &str,
    start: usize,
    sigil: char,
) -> Option<(&str, &str, usize)> {
    let text_bytes = text.as_bytes();
    let sigil_index = start + 1;
    if text_bytes.get(sigil_index) != Some(&(sigil as u8)) {
        return None;
    }

    let name_start = sigil_index + 1;
    let first_name_byte = text_bytes.get(name_start)?;
    if !is_mention_name_char(*first_name_byte) {
        return None;
    }

    let mut name_end = name_start + 1;
    while let Some(next_byte) = text_bytes.get(name_end)
        && is_mention_name_char(*next_byte)
    {
        name_end += 1;
    }

    if text_bytes.get(name_end) != Some(&b']') {
        return None;
    }

    let mut path_start = name_end + 1;
    while let Some(next_byte) = text_bytes.get(path_start)
        && next_byte.is_ascii_whitespace()
    {
        path_start += 1;
    }
    if text_bytes.get(path_start) != Some(&b'(') {
        return None;
    }

    let mut path_end = path_start + 1;
    while let Some(next_byte) = text_bytes.get(path_end)
        && *next_byte != b')'
    {
        path_end += 1;
    }
    if text_bytes.get(path_end) != Some(&b')') {
        return None;
    }

    let path = text[path_start + 1..path_end].trim();
    if path.is_empty() {
        return None;
    }

    let name = &text[name_start..name_end];
    Some((name, path, path_end + 1))
}

pub(crate) fn is_mention_name_char(byte: u8) -> bool {
    matches!(byte, b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'-')
}

pub(crate) fn starts_plaintext_mention(text: &str, index: usize) -> bool {
    if index == 0 {
        return true;
    }

    text.get(..index)
        .and_then(|prefix| prefix.chars().next_back())
        .is_some_and(|ch| ch.is_whitespace() || !is_mention_name_char_char(ch))
}

pub(crate) fn ends_plaintext_mention(text_bytes: &[u8], index: usize) -> bool {
    text_bytes.get(index).is_none_or(|byte| {
        byte.is_ascii_whitespace()
            || *byte == b'.'
                && text_bytes.get(index + 1).is_none_or(|next| {
                    next.is_ascii_whitespace()
                        || !next.is_ascii_alphanumeric() && *next != b'_' && *next != b'-'
                })
            || !matches!(*byte, b'.' | b'/' | b'\\')
                && !byte.is_ascii_alphanumeric()
                && *byte != b'_'
                && *byte != b'-'
    })
}

fn is_mention_name_char_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-')
}

pub(crate) fn is_common_env_var(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "PATH"
            | "HOME"
            | "USER"
            | "SHELL"
            | "PWD"
            | "TMPDIR"
            | "TEMP"
            | "TMP"
            | "LANG"
            | "TERM"
            | "XDG_CONFIG_HOME"
    )
}

fn is_tool_path(path: &str) -> bool {
    path.starts_with("app://")
        || path.starts_with("mcp://")
        || path.starts_with("plugin://")
        || path.starts_with("skill://")
        || path
            .rsplit(['/', '\\'])
            .next()
            .is_some_and(|name| name.eq_ignore_ascii_case("SKILL.md"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn parse_linked_mentions_preserves_byte_offsets_and_trims_paths() {
        let prefix = "before 🦀 ";
        for sigil in [TOOL_MENTION_SIGIL, PLUGIN_TEXT_MENTION_SIGIL] {
            let text =
                format!("{prefix}[{sigil}tool_1-name] \n\t( skill://路径/SKILL.md ) trailing");
            assert_eq!(
                parse_linked_tool_mention(&text, prefix.len(), sigil),
                Some((
                    "tool_1-name",
                    "skill://路径/SKILL.md",
                    text.len() - " trailing".len()
                ))
            );
        }
    }

    #[test]
    fn parse_linked_mentions_rejects_malformed_links() {
        for text in [
            "[",
            "[$",
            "[$](app://tool)",
            "[$tool.name](app://tool)",
            "[$tool(app://tool)",
            "[$tool]app://tool)",
            "[$tool](app://tool",
            "[$tool]()",
            "[$tool]( \t )",
            "[@tool](app://tool)",
        ] {
            assert_eq!(
                parse_linked_tool_mention(text, /*start*/ 0, TOOL_MENTION_SIGIL),
                None,
                "{text}"
            );
        }
    }

    #[test]
    fn decode_history_mentions_restores_visible_tokens() {
        let decoded = decode_history_mentions_with_at_mentions(
            "Use [$figma](app://figma-1), [$sample](plugin://sample@test), and [$figma](/tmp/figma/SKILL.md).",
            /*at_mentions_enabled*/ true,
        );
        assert_eq!(decoded.text, "Use $figma, $sample, and $figma.");
        assert_eq!(
            decoded.mentions,
            vec![
                LinkedMention {
                    sigil: '$',
                    mention: "figma".to_string(),
                    path: "app://figma-1".to_string(),
                },
                LinkedMention {
                    sigil: '$',
                    mention: "sample".to_string(),
                    path: "plugin://sample@test".to_string(),
                },
                LinkedMention {
                    sigil: '$',
                    mention: "figma".to_string(),
                    path: "/tmp/figma/SKILL.md".to_string(),
                },
            ]
        );
    }

    #[test]
    fn decode_history_mentions_restores_plugin_links_with_at_sigil() {
        let decoded = decode_history_mentions_with_at_mentions(
            "Use [@sample](plugin://sample@test) and [$figma](app://figma-1).",
            /*at_mentions_enabled*/ true,
        );
        assert_eq!(decoded.text, "Use @sample and $figma.");
        assert_eq!(
            decoded.mentions,
            vec![
                LinkedMention {
                    sigil: '@',
                    mention: "sample".to_string(),
                    path: "plugin://sample@test".to_string(),
                },
                LinkedMention {
                    sigil: '$',
                    mention: "figma".to_string(),
                    path: "app://figma-1".to_string(),
                },
            ]
        );
    }

    #[test]
    fn decode_history_mentions_without_at_mentions_uses_legacy_plugin_fallback() {
        let decoded = decode_history_mentions_with_at_mentions(
            "Use [@sample](plugin://sample@test) and [$figma](app://figma-1).",
            /*at_mentions_enabled*/ false,
        );
        assert_eq!(decoded.text, "Use $sample and $figma.");
        assert_eq!(
            decoded.mentions,
            vec![
                LinkedMention {
                    sigil: '$',
                    mention: "sample".to_string(),
                    path: "plugin://sample@test".to_string(),
                },
                LinkedMention {
                    sigil: '$',
                    mention: "figma".to_string(),
                    path: "app://figma-1".to_string(),
                },
            ]
        );
    }

    #[test]
    fn cloud_history_keeps_selected_range_next_to_text() {
        let mention = LinkedMention {
            sigil: '@',
            mention: "Team Site".into(),
            path: "plugin://sites@custom".into(),
        };
        let text = "@Team Site x@Team Site2";
        let range = 12..22;
        let element = codex_protocol::user_input::TextElement::new(
            range.clone().into(),
            /*placeholder*/ None,
        );
        let saved = encode_history_mentions_at_elements(
            text,
            std::slice::from_ref(&mention),
            &[element],
            HistoryMentionMode::Cloud,
        );
        assert_eq!(saved, "@Team Site x[@Team Site](plugin://sites@custom)2");
        assert_eq!(
            decode_history_mentions_with_at_mentions(&saved, /*at_mentions_enabled*/ true),
            DecodedHistoryText {
                text: text.into(),
                mentions: vec![mention],
                linked_mention_ranges: vec![range],
            }
        );
    }

    #[test]
    fn recalled_question_links_stay_literal_and_do_not_take_the_answers_binding() {
        let quote = "> Re: Try [@Site](plugin://sites@custom) or $route?\n\n";
        let text = format!("{quote}$route");
        let mention = LinkedMention {
            sigil: '$',
            mention: "route".into(),
            path: "/tmp/route/SKILL.md".into(),
        };
        let saved = encode_history_mentions(&text, std::slice::from_ref(&mention));
        assert_eq!(saved, format!("{quote}[$route](/tmp/route/SKILL.md)"));
        let decoded =
            decode_history_mentions_with_at_mentions(&saved, /*at_mentions_enabled*/ true);
        assert_eq!(decoded.text, text);
        assert_eq!(decoded.mentions, [mention]);
        assert_eq!(
            inline_cloud_mentions(quote, /*plugins_enabled*/ true).count(),
            0
        );
    }

    #[test]
    fn saved_account_links_in_code_remain_literal() {
        let examples = concat!(
            "`[@Team Site](plugin://sites@custom)` `[$HOME](app://connector_sites)`\n",
            "```\n[@Sites](plugin://sites@custom)\n[$sites](app://connector_sites)\n```\n",
        );
        let saved = format!("{examples}[@Team Site](plugin://sites@custom)");
        let text = format!("{examples}@Team Site");
        assert_eq!(
            decode_history_mentions_with_at_mentions(&saved, /*at_mentions_enabled*/ true),
            DecodedHistoryText {
                linked_mention_ranges: std::iter::once(examples.len()..text.len()).collect(),
                text,
                mentions: vec![LinkedMention {
                    sigil: '@',
                    mention: "Team Site".into(),
                    path: "plugin://sites@custom".into(),
                }],
            }
        );
    }

    #[test]
    fn plugin_labels_matching_environment_variables_survive_saved_history() {
        for (sigil, at_mentions_enabled, path) in [
            ('@', true, "plugin://plugins~Plugin_path"),
            ('$', false, "plugin://plugins~Plugin_path"),
            ('@', true, "plugin://path@openai-curated-remote"),
            ('@', true, "plugin://path@local"),
        ] {
            let mention = LinkedMention {
                sigil,
                mention: "Path".into(),
                path: path.into(),
            };
            let text = format!("{sigil}Path");
            let saved = encode_history_mentions(&text, std::slice::from_ref(&mention));
            assert_eq!(
                decode_history_mentions_with_at_mentions(&saved, at_mentions_enabled),
                DecodedHistoryText {
                    linked_mention_ranges: std::iter::once(0..text.len()).collect(),
                    text,
                    mentions: vec![mention],
                }
            );
        }
    }

    #[test]
    fn decode_history_mentions_without_at_mentions_ignores_at_non_plugin_paths() {
        let decoded = decode_history_mentions_with_at_mentions(
            "Use [@figma](app://figma-1).",
            /*at_mentions_enabled*/ false,
        );

        assert_eq!(decoded.text, "Use [@figma](app://figma-1).");
        assert_eq!(decoded.mentions, Vec::<LinkedMention>::new());
    }

    #[test]
    fn decode_history_mentions_restores_at_sigil_for_tool_paths() {
        let decoded = decode_history_mentions_with_at_mentions(
            "Use [@figma](app://figma-1).",
            /*at_mentions_enabled*/ true,
        );

        assert_eq!(decoded.text, "Use @figma.");
        assert_eq!(
            decoded.mentions,
            vec![LinkedMention {
                sigil: '@',
                mention: "figma".to_string(),
                path: "app://figma-1".to_string(),
            }]
        );
    }

    #[test]
    fn encode_history_mentions_links_bound_mentions_in_order() {
        let text = "$figma then $sample then $figma then $other";
        let encoded = encode_history_mentions(
            text,
            &[
                LinkedMention {
                    sigil: '$',
                    mention: "figma".to_string(),
                    path: "app://figma-app".to_string(),
                },
                LinkedMention {
                    sigil: '$',
                    mention: "sample".to_string(),
                    path: "plugin://sample@test".to_string(),
                },
                LinkedMention {
                    sigil: '$',
                    mention: "figma".to_string(),
                    path: "/tmp/figma/SKILL.md".to_string(),
                },
            ],
        );
        assert_eq!(
            encoded,
            "[$figma](app://figma-app) then [$sample](plugin://sample@test) then [$figma](/tmp/figma/SKILL.md) then $other"
        );
    }

    #[test]
    fn encode_history_mentions_links_dollar_mentions_after_punctuation() {
        let encoded = encode_history_mentions(
            "($figma)",
            &[LinkedMention {
                sigil: '$',
                mention: "figma".to_string(),
                path: "app://figma".to_string(),
            }],
        );
        assert_eq!(encoded, "([$figma](app://figma))");
    }

    #[test]
    fn encode_history_mentions_links_dollar_mentions_with_path_like_suffixes() {
        let mention = LinkedMention {
            sigil: '$',
            mention: "figma".to_string(),
            path: "app://figma".to_string(),
        };

        assert_eq!(
            encode_history_mentions("$figma/docs", std::slice::from_ref(&mention)),
            "[$figma](app://figma)/docs"
        );
        assert_eq!(
            encode_history_mentions("$figma.suffix", std::slice::from_ref(&mention)),
            "[$figma](app://figma).suffix"
        );
        assert_eq!(
            encode_history_mentions("$figma\\docs", &[mention]),
            "[$figma](app://figma)\\docs"
        );
    }

    #[test]
    fn encode_history_mentions_preserves_at_sigils() {
        let text = "@figma then @sample then $other";
        let encoded = encode_history_mentions(
            text,
            &[
                LinkedMention {
                    sigil: '@',
                    mention: "figma".to_string(),
                    path: "/tmp/figma/SKILL.md".to_string(),
                },
                LinkedMention {
                    sigil: '@',
                    mention: "sample".to_string(),
                    path: "plugin://sample@test".to_string(),
                },
            ],
        );
        assert_eq!(
            encoded,
            "[@figma](/tmp/figma/SKILL.md) then [@sample](plugin://sample@test) then $other"
        );
    }

    #[test]
    fn encode_history_mentions_links_both_sigils_for_same_name() {
        let text = "@figma then $figma";
        let encoded = encode_history_mentions(
            text,
            &[
                LinkedMention {
                    sigil: '@',
                    mention: "figma".to_string(),
                    path: "plugin://figma@test".to_string(),
                },
                LinkedMention {
                    sigil: '$',
                    mention: "figma".to_string(),
                    path: "app://figma".to_string(),
                },
            ],
        );
        assert_eq!(
            encoded,
            "[@figma](plugin://figma@test) then [$figma](app://figma)"
        );
    }

    #[test]
    fn encode_history_mentions_does_not_let_at_token_steal_later_tool_binding() {
        let text = "@figma then $figma";
        let encoded = encode_history_mentions(
            text,
            &[LinkedMention {
                sigil: '$',
                mention: "figma".to_string(),
                path: "app://figma-app".to_string(),
            }],
        );
        assert_eq!(encoded, "@figma then [$figma](app://figma-app)");
    }

    #[test]
    fn encode_history_mentions_links_at_mentions_after_unicode_whitespace() {
        // Fix coverage: full-width space should remain a valid plaintext boundary for `@` links.
        let text = "foo　@sample";
        let encoded = encode_history_mentions(
            text,
            &[LinkedMention {
                sigil: '@',
                mention: "sample".to_string(),
                path: "plugin://sample@test".to_string(),
            }],
        );
        assert_eq!(encoded, "foo　[@sample](plugin://sample@test)");
    }

    #[test]
    fn encode_history_mentions_links_sentence_ending_at_mentions() {
        let text = "Please ask @figma.";
        let encoded = encode_history_mentions(
            text,
            &[LinkedMention {
                sigil: '@',
                mention: "figma".to_string(),
                path: "/tmp/figma/SKILL.md".to_string(),
            }],
        );
        assert_eq!(encoded, "Please ask [@figma](/tmp/figma/SKILL.md).");
    }

    #[test]
    fn encode_history_mentions_links_parenthesized_at_mentions() {
        let text = "Please ask (@figma)";
        let encoded = encode_history_mentions(
            text,
            &[LinkedMention {
                sigil: '@',
                mention: "figma".to_string(),
                path: "plugin://figma@test".to_string(),
            }],
        );
        assert_eq!(encoded, "Please ask ([@figma](plugin://figma@test))");
    }

    #[test]
    fn encode_history_mentions_skips_embedded_at_substrings() {
        let text = "foo@sample.com npx @sample/pkg then @sample";
        let encoded = encode_history_mentions(
            text,
            &[LinkedMention {
                sigil: '@',
                mention: "sample".to_string(),
                path: "plugin://sample@test".to_string(),
            }],
        );
        assert_eq!(
            encoded,
            "foo@sample.com npx @sample/pkg then [@sample](plugin://sample@test)"
        );
    }
}
