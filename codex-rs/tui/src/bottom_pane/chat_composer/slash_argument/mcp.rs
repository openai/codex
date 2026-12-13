//! Locate the editable server name without consulting the inventory. Login accepts
//! a literal name, or shell-quoted arguments when an environment is specified.

use super::ChatComposer;
use super::Source;
use super::Target;

const COLLAPSED: Source = Source::Blocked("Cannot complete collapsed text");

fn environment(option: &str) -> Option<String> {
    match shlex::split(option)?.as_slice() {
        [flag, value] if flag == "--environment" || flag == "--environment=" => Some(value.clone()),
        [flag] => flag
            .strip_prefix("--environment=")
            .filter(|v| !v.is_empty())
            .map(str::to_owned),
        _ => None,
    }
}

impl ChatComposer {
    pub(super) fn mcp_server_target(&self, start: usize, cursor: usize) -> Option<Target> {
        let text = self.draft.textarea.text();
        let args = &text[start..];
        let (subcommand, name) = args.split_once(' ')?;
        if !subcommand.eq_ignore_ascii_case("login") {
            // A paste can hide all or part of "login ". Inspect only that prefix.
            let hidden = self.draft.pending_pastes.iter().any(|(label, paste)| {
                let Some((head, _)) = args.split_once(label) else {
                    return false;
                };
                head.chars()
                    .chain(paste.chars())
                    .skip_while(|c| c.is_whitespace())
                    .take(6)
                    .collect::<String>()
                    .eq_ignore_ascii_case("login ")
            });
            return hidden.then(|| Target {
                range: start..text.len(),
                prefix: String::new(),
                identity: format!("{start}:{text}"),
                source: COLLAPSED,
            });
        }
        // Keep an empty name editable before a trailing option.
        let before = text.get(text.len() - name.len()..cursor)?;
        let mut left = cursor - before.trim_start().len();
        let name = &text[left..];
        let mut right = text.len();
        let mut source = Source::McpServers(None);
        let option = name.rmatch_indices('-').find_map(|(i, _)| {
            if i > 0 && !name[..i].ends_with(char::is_whitespace) {
                return None;
            }
            let at = left + i;
            let end = if cursor > at { cursor } else { right };
            let flag = text[at..end].split([' ', '\t', '\n', '=']).next()?;
            let bare_dash = matches!(flag, "-" | "--") && at + flag.len() < end;
            (!bare_dash && "--environment".starts_with(flag)).then_some(i)
        });
        let invalid = Source::Blocked("Check --environment");
        let scoped = |id| Source::McpServers(Some(id));
        if option == Some(0) || name.split([' ', '\t', '\n', '=']).next()? == "--environment" {
            // Settings can also precede the positional argument.
            let (offset, id) = name
                .match_indices(char::is_whitespace)
                .find_map(|(i, _)| environment(&name[..i]).map(|id| (i, id)))?;
            let rest = name[offset..].trim_start();
            let (name, valid) = match rest.split_once(char::is_whitespace) {
                Some(("--", name)) => (name.trim_start(), true),
                _ => (rest, option == Some(0)),
            };
            left = text.len() - name.len();
            source = if valid { scoped(id) } else { invalid };
        } else if let Some(i) = option {
            right = left + name[..i].trim_end().len();
            source = environment(&name[i..]).map_or(invalid, scoped);
        }
        // Read settings across lines, but only replace the name on its own line.
        let (prefix, suffix) = text[left..right].split_at_checked(cursor.checked_sub(left)?)?;
        right = cursor + suffix.split(['\r', '\n']).next()?.len();
        // Joining shell words across lines would make unrelated text match a server name.
        let shell_quoted = matches!(source, Source::McpServers(Some(_)));
        let prefix = if shell_quoted && !prefix.contains(['\r', '\n']) {
            shlex::split(prefix).map_or_else(
                || prefix.trim_start_matches(['\'', '"']).to_owned(),
                |words| words.join(" "),
            )
        } else {
            prefix.to_owned()
        };
        let atomic = self
            .draft
            .textarea
            .text_element_ranges()
            .any(|r| r.start < right && r.end > left);
        Some(Target {
            range: left..right,
            prefix,
            identity: format!("{left}:{text}"),
            source: if atomic { COLLAPSED } else { source },
        })
    }
}
