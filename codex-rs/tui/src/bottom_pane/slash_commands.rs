//! Shared helpers for filtering and matching built-in and model service-tier slash commands.
//!
//! The same sandbox- and feature-gating rules are used by both the composer
//! and the command popup. Centralizing them here keeps those call sites small
//! and ensures they stay in sync.
use std::str::FromStr;

use super::QueuedInputAction;
use super::prompt_args::parse_slash_name;
use crate::slash_command::SlashCommand;
use crate::slash_command::built_in_slash_commands;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ServiceTierCommand {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) description: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SlashCommandItem {
    Builtin(SlashCommand),
    ServiceTier(ServiceTierCommand),
}

pub(crate) const GOAL_CONTROLS: &[&str] = &["clear", "edit", "pause", "resume"];

impl SlashCommandItem {
    pub(crate) fn accepts_args(&self, args: &str, flags: BuiltinCommandFlags) -> bool {
        if matches!(self, Self::Builtin(SlashCommand::Goal))
            && flags.persistent_command_description.is_some()
        {
            return flags.goal_command_enabled
                && GOAL_CONTROLS
                    .iter()
                    .any(|control| args.trim().eq_ignore_ascii_case(control));
        }
        self.supports_inline_args()
    }

    pub(crate) fn command(&self) -> &str {
        match self {
            Self::Builtin(cmd) => cmd.command(),
            Self::ServiceTier(command) => &command.name,
        }
    }

    pub(crate) fn supports_inline_args(&self) -> bool {
        match self {
            Self::Builtin(cmd) => cmd.supports_inline_args(),
            Self::ServiceTier(_) => false,
        }
    }

    pub(crate) fn available_during_task(&self) -> bool {
        match self {
            Self::Builtin(cmd) => cmd.available_during_task(),
            Self::ServiceTier(_) => true,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct BuiltinCommandFlags {
    pub(crate) collaboration_modes_enabled: bool,
    pub(crate) connectors_enabled: bool,
    pub(crate) plugins_command_enabled: bool,
    pub(crate) token_activity_command_enabled: bool,
    pub(crate) service_tier_commands_enabled: bool,
    pub(crate) daybreak_command_description: Option<&'static str>,
    pub(crate) goal_command_enabled: bool,
    pub(crate) persistent_command_description: Option<&'static str>,
    pub(crate) pets_command_enabled: bool,
    pub(crate) dots_enabled: bool,
    pub(crate) voice_command_enabled: bool,
    pub(crate) worktrees_enabled: bool,
    pub(crate) allow_elevate_sandbox: bool,
    pub(crate) side_conversation_active: bool,
}

/// Return the built-ins that should be visible/usable for the current input.
pub(crate) fn builtins_for_input(flags: BuiltinCommandFlags) -> Vec<(&'static str, SlashCommand)> {
    built_in_slash_commands()
        .into_iter()
        .filter(|(_, cmd)| flags.allow_elevate_sandbox || *cmd != SlashCommand::ElevateSandbox)
        .filter(|(_, cmd)| flags.collaboration_modes_enabled || *cmd != SlashCommand::Plan)
        .filter(|(_, cmd)| flags.connectors_enabled || *cmd != SlashCommand::Apps)
        .filter(|(_, cmd)| flags.plugins_command_enabled || *cmd != SlashCommand::Plugins)
        .filter(|(_, cmd)| flags.token_activity_command_enabled || *cmd != SlashCommand::Usage)
        .filter(|(_, cmd)| {
            flags.goal_command_enabled
                || flags.persistent_command_description.is_some()
                || *cmd != SlashCommand::Goal
        })
        .filter(|(_, cmd)| {
            flags.persistent_command_description.is_some() || *cmd != SlashCommand::Persistent
        })
        .filter(|(_, cmd)| flags.pets_command_enabled || *cmd != SlashCommand::Pets)
        .filter(|(_, cmd)| flags.dots_enabled || *cmd != SlashCommand::Dot)
        .filter(|(_, cmd)| flags.worktrees_enabled || *cmd != SlashCommand::Worktree)
        .filter(|(_, cmd)| flags.voice_command_enabled || *cmd != SlashCommand::Voice)
        .filter(|(_, cmd)| {
            flags.daybreak_command_description.is_some() || *cmd != SlashCommand::Daybreak
        })
        .filter(|(_, cmd)| !flags.side_conversation_active || cmd.available_in_side_conversation())
        .collect()
}

pub(crate) fn commands_for_popup(
    flags: BuiltinCommandFlags,
    service_tier_commands: &[ServiceTierCommand],
) -> Vec<SlashCommandItem> {
    let mut commands = Vec::new();
    let tiers_enabled = flags.service_tier_commands_enabled;
    // Side conversations show unavailable commands without enabling dispatch.
    for (_, cmd) in builtins_for_input(BuiltinCommandFlags {
        side_conversation_active: false,
        ..flags
    }) {
        if cmd.command().starts_with("debug") || cmd == SlashCommand::Apps {
            continue;
        }
        commands.push(SlashCommandItem::Builtin(cmd));
        if cmd == SlashCommand::Model && tiers_enabled {
            commands.extend(
                service_tier_commands
                    .iter()
                    .cloned()
                    .map(SlashCommandItem::ServiceTier),
            );
        }
    }
    commands
}

/// Preserve the meaning of a command from the composer or a preset until delivery.
pub(crate) fn queued_slash_action(text: &str, flags: BuiltinCommandFlags) -> QueuedInputAction {
    if flags.persistent_command_description.is_some()
        && let Some((name, args, _)) = parse_slash_name(text)
        && let Some(cmd @ (SlashCommand::Goal | SlashCommand::Persistent)) =
            find_builtin_command(name, flags)
    {
        if args.is_empty() {
            return QueuedInputAction::PersistentCommand;
        }
        if !SlashCommandItem::Builtin(cmd).accepts_args(args, flags) {
            return QueuedInputAction::Literal;
        }
    }
    QueuedInputAction::ParseSlash
}

pub(crate) fn is_goal_prompt(text: &str) -> bool {
    matches!(
        parse_slash_name(text)
            .and_then(|(name, _, _)| builtin_command_name(&name.to_ascii_lowercase())),
        Some(SlashCommand::Goal | SlashCommand::Persistent)
    )
}

pub(crate) fn builtin_command_name(name: &str) -> Option<SlashCommand> {
    SlashCommand::from_str(name).ok().or_else(|| {
        let repeated_os = name.strip_prefix('g')?.strip_suffix("al")?;
        (!repeated_os.is_empty() && repeated_os.bytes().all(|byte| byte == b'o'))
            .then_some(SlashCommand::Goal)
    })
}

/// Find a single built-in command by a recognized name or alias, after applying feature gating.
///
/// Side-conversation and token-activity gating are intentionally enforced by dispatch rather than
/// command lookup so a typed command can produce a specific unavailable message while the popup
/// still hides it.
pub(crate) fn find_builtin_command(name: &str, flags: BuiltinCommandFlags) -> Option<SlashCommand> {
    let cmd = builtin_command_name(name)?;
    builtins_for_input(BuiltinCommandFlags {
        token_activity_command_enabled: true,
        daybreak_command_description: Some(""),
        side_conversation_active: false,
        ..flags
    })
    .into_iter()
    .any(|(_, visible_cmd)| visible_cmd == cmd)
    .then_some(cmd)
}

pub(crate) fn find_slash_command(
    name: &str,
    flags: BuiltinCommandFlags,
    service_tier_commands: &[ServiceTierCommand],
) -> Option<SlashCommandItem> {
    if let Some(cmd) = find_builtin_command(name, flags) {
        return Some(SlashCommandItem::Builtin(cmd));
    }

    let tiers_enabled = flags.service_tier_commands_enabled;
    tiers_enabled
        .then(|| {
            service_tier_commands
                .iter()
                .find(|command| command.name == name)
                .cloned()
                .map(SlashCommandItem::ServiceTier)
        })
        .flatten()
}

pub(crate) fn has_slash_command_prefix(
    name: &str,
    flags: BuiltinCommandFlags,
    service_tier_commands: &[ServiceTierCommand],
) -> bool {
    let filter = name.to_lowercase();
    commands_for_popup(flags, service_tier_commands)
        .iter()
        .any(|command| match_command_name(command.command(), &filter).is_some())
}

pub(super) enum CommandMatch {
    Exact,
    Prefix,
}

pub(super) fn match_command_name(command: &str, lowercase_filter: &str) -> Option<CommandMatch> {
    let name = command.to_lowercase();
    if name == lowercase_filter {
        Some(CommandMatch::Exact)
    } else if name.starts_with(lowercase_filter) {
        Some(CommandMatch::Prefix)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;
    use std::slice::from_ref;

    fn all_enabled_flags() -> BuiltinCommandFlags {
        BuiltinCommandFlags {
            collaboration_modes_enabled: true,
            connectors_enabled: true,
            plugins_command_enabled: true,
            token_activity_command_enabled: true,
            service_tier_commands_enabled: true,
            daybreak_command_description: Some(""),
            goal_command_enabled: true,
            persistent_command_description: Some("enable persistent mode"),
            pets_command_enabled: true,
            dots_enabled: true,
            voice_command_enabled: true,
            worktrees_enabled: true,
            allow_elevate_sandbox: true,
            side_conversation_active: false,
        }
    }

    #[test]
    fn worktree_command_lookup_requires_feature() {
        assert_eq!(
            find_builtin_command("worktree", BuiltinCommandFlags::default()),
            None
        );
        assert_eq!(
            find_builtin_command("worktree", all_enabled_flags()),
            Some(SlashCommand::Worktree)
        );
    }

    #[test]
    fn debug_command_still_resolves_for_dispatch() {
        let cmd = find_builtin_command("debug-config", all_enabled_flags());
        assert_eq!(cmd, Some(SlashCommand::DebugConfig));
    }

    #[test]
    fn clear_command_resolves_for_dispatch() {
        assert_eq!(
            find_builtin_command("clear", all_enabled_flags()),
            Some(SlashCommand::Clear)
        );
    }

    #[test]
    fn goal_command_allows_extra_os_for_dispatch() {
        assert_eq!(
            find_builtin_command("goooooooooooal", all_enabled_flags()),
            Some(SlashCommand::Goal)
        );
    }

    #[test]
    fn stop_command_resolves_for_dispatch() {
        assert_eq!(
            find_builtin_command("stop", all_enabled_flags()),
            Some(SlashCommand::Stop)
        );
    }

    #[test]
    fn clean_command_alias_resolves_for_dispatch() {
        assert_eq!(
            find_builtin_command("clean", all_enabled_flags()),
            Some(SlashCommand::Stop)
        );
    }

    #[test]
    fn service_tier_commands_are_hidden_when_disabled() {
        let mut flags = all_enabled_flags();
        flags.service_tier_commands_enabled = false;
        let commands = vec![ServiceTierCommand {
            id: "priority".to_string(),
            name: "fast".to_string(),
            description: "fastest inference".to_string(),
        }];

        assert_eq!(find_slash_command("fast", flags, &commands), None);
    }

    #[test]
    fn all_service_tiers_are_exposed_as_commands_after_model() {
        let commands = vec![
            ServiceTierCommand {
                id: "priority".to_string(),
                name: "fast".to_string(),
                description: "fastest inference".to_string(),
            },
            ServiceTierCommand {
                id: "batch".to_string(),
                name: "slow".to_string(),
                description: "slower inference with lower priority".to_string(),
            },
        ];

        let items = commands_for_popup(all_enabled_flags(), &commands);
        let model_idx = items
            .iter()
            .position(|item| matches!(item, SlashCommandItem::Builtin(SlashCommand::Model)))
            .expect("model command should be visible");
        let inserted = items
            .into_iter()
            .skip(model_idx + 1)
            .take(commands.len())
            .collect::<Vec<_>>();
        let expected = commands
            .into_iter()
            .map(SlashCommandItem::ServiceTier)
            .collect::<Vec<_>>();

        assert_eq!(inserted, expected);
    }

    #[test]
    fn goal_command_is_hidden_when_disabled() {
        let mut flags = all_enabled_flags();
        flags.goal_command_enabled = false;
        flags.persistent_command_description = None;
        assert_eq!(find_builtin_command("goal", flags), None);
    }

    #[test]
    fn dot_command_requires_opt_in() {
        let mut flags = BuiltinCommandFlags::default();
        assert_eq!(find_builtin_command("dot", flags), None);
        flags.dots_enabled = true;
        assert_eq!(find_builtin_command("dot", flags), Some(SlashCommand::Dot));
    }

    #[test]
    fn voice_command_is_hidden_when_disabled() {
        let mut flags = all_enabled_flags();
        flags.voice_command_enabled = false;
        assert_eq!(find_builtin_command("voice", flags), None);
    }

    #[test]
    fn usage_command_is_hidden_from_input_when_account_token_activity_is_disabled() {
        let mut flags = all_enabled_flags();
        flags.token_activity_command_enabled = false;
        assert_eq!(
            builtins_for_input(flags)
                .into_iter()
                .find(|(_, command)| *command == SlashCommand::Usage),
            None
        );
    }

    #[test]
    fn usage_command_exact_lookup_still_resolves_when_account_token_activity_is_disabled() {
        let mut flags = all_enabled_flags();
        flags.token_activity_command_enabled = false;
        assert_eq!(
            find_builtin_command("usage", flags),
            Some(SlashCommand::Usage)
        );
    }

    #[test]
    fn side_conversation_hides_commands_without_side_flag() {
        let commands = builtins_for_input(BuiltinCommandFlags {
            side_conversation_active: true,
            ..all_enabled_flags()
        })
        .into_iter()
        .map(|(_, command)| command)
        .collect::<Vec<_>>();

        assert_eq!(
            commands,
            vec![
                SlashCommand::Ide,
                SlashCommand::Rename,
                SlashCommand::Archive,
                SlashCommand::Agents,
                SlashCommand::Dot,
                SlashCommand::Copy,
                SlashCommand::Export,
                SlashCommand::Raw,
                SlashCommand::Diff,
                SlashCommand::Mention,
                SlashCommand::Status,
                SlashCommand::Daemon,
                SlashCommand::Rc,
                SlashCommand::Warnings,
                SlashCommand::Pwd,
                SlashCommand::Usage,
            ]
        );
    }

    #[test]
    fn side_conversation_exact_lookup_still_resolves_hidden_commands_for_dispatch_error() {
        assert_eq!(
            find_builtin_command(
                "review",
                BuiltinCommandFlags {
                    side_conversation_active: true,
                    ..all_enabled_flags()
                },
            ),
            Some(SlashCommand::Review)
        );
    }

    #[test]
    fn side_conversation_exact_lookup_still_resolves_service_tier_commands_for_dispatch_error() {
        let command = ServiceTierCommand {
            id: "priority".to_string(),
            name: "fast".to_string(),
            description: "fastest inference".to_string(),
        };
        let flags = BuiltinCommandFlags {
            side_conversation_active: true,
            ..all_enabled_flags()
        };

        assert_eq!(
            find_slash_command("fast", flags, from_ref(&command)),
            Some(SlashCommandItem::ServiceTier(command))
        );
    }
}
