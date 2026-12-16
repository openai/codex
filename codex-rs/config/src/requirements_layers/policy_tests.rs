#![cfg(test)]

//! How network, sandbox, rule, hook and filesystem policies compose across layers.

use super::super::compose_requirements_for_hostname_and_hook_directory;
use super::super::compose_requirements_with_hostname_resolver;
use super::*;
use crate::requirements_layers::hooks::HookDirectoryField;
use pretty_assertions::assert_eq;
use std::cell::Cell;

fn compose_with_hook_directory_field(
    layers: Vec<RequirementsLayerEntry>,
    hook_directory_field: HookDirectoryField,
) -> Result<Option<ConfigRequirementsToml>, RequirementsCompositionError> {
    Ok(compose_requirements_for_hostname_and_hook_directory(
        layers,
        /*hostname*/ None,
        hook_directory_field,
    )?
    .map(ConfigRequirementsWithSources::into_toml))
}

#[test]
fn network_maps_use_regular_toml_merge() {
    let low = r#"
[experimental_network.domains]
"example.com" = "deny"
"low.example.com" = "deny"
"internal.example.com" = "allow"
"PROTECTED.TEST." = "deny"

[experimental_network.unix_sockets]
"/tmp/shared.sock" = "deny"
"/tmp/low.sock" = "allow"
"/tmp/admin.sock" = "allow"
"#;
    let high = r#"
[experimental_network.domains]
"example.com" = "allow"
"high.example.com" = "allow"
"internal.example.com" = "deny"
"protected.test" = "allow"

[experimental_network.unix_sockets]
"/tmp/shared.sock" = "allow"
"/tmp/high.sock" = "allow"
"/tmp/admin.sock" = "deny"
"#;
    let expected = r#"
[permissions.network.domains]
"example.com" = "allow"
"high.example.com" = "allow"
"internal.example.com" = "deny"
"low.example.com" = "deny"
"PROTECTED.TEST." = "deny"
"protected.test" = "allow"

[permissions.network.unix_sockets]
"/tmp/admin.sock" = "deny"
"/tmp/high.sock" = "allow"
"/tmp/low.sock" = "allow"
"/tmp/shared.sock" = "allow"
"#;

    assert_composed(low, high, expected);
}

#[test]
fn network_aliases_merge_with_layer_precedence_and_sources() {
    for (low_key, high_key) in [
        ("network_proxy", "experimental_network"),
        ("experimental_network", "network_proxy"),
    ] {
        let low = layer(
            "req_low",
            "Low",
            &format!(
                "[{low_key}]\nenabled = true\nallow_local_binding = false\n\
                 [{low_key}.domains]\n'low.example.com' = 'allow'\n'shared.example.com' = 'allow'"
            ),
        );
        let high = layer(
            "req_high",
            "High",
            &format!(
                "[{high_key}]\nenabled = false\nallow_upstream_proxy = true\n\
                 [{high_key}.domains]\n'high.example.com' = 'allow'\n'shared.example.com' = 'deny'"
            ),
        );
        let expected_source =
            RequirementSource::composite([high.source.clone(), low.source.clone()]);
        let composed = compose_requirements_for_hostname(vec![low, high], /*hostname*/ None)
            .expect("compose network aliases")
            .expect("requirements present");
        let expected: crate::NetworkRequirementsToml = toml::from_str(
            "enabled = false\nallow_local_binding = false\nallow_upstream_proxy = true\n[domains]\n'low.example.com' = 'allow'\n'high.example.com' = 'allow'\n'shared.example.com' = 'deny'",
        ).expect("expected network");
        assert_eq!(
            composed,
            ConfigRequirementsWithSources {
                permissions_network: Some(Box::new(Sourced::new(
                    expected.clone(),
                    expected_source
                ))),
                ..Default::default()
            }
        );
        let public_view = composed.into_toml();
        assert_eq!(public_view.network.as_ref(), Some(&expected));
        assert_eq!(
            public_view
                .permissions
                .and_then(|permissions| permissions.network),
            Some(Box::new(expected))
        );
    }
}

#[test]
fn list_replacements_preserve_unrelated_keyed_hosts() {
    let old = "allowed_domains = ['old.test']\ndenied_domains = ['retired.test']";
    let mirror = format!("[network_proxy]\n{old}\n[permissions.network]\n{old}");
    let cloud = "[permissions.network]\ndangerously_allow_all_unix_sockets = true";
    let device =
        "[experimental_network]\nallowed_domains = ['new.test']\ndenied_domains = ['shared.test']";
    for (domains, allowed) in [
        ("{}", "['new.test']"),
        (
            "{ 'cloud.test' = 'allow', 'shared.test' = 'allow', 'NEW.TEST.' = 'deny' }",
            "['cloud.test', 'new.test']",
        ),
    ] {
        let update = format!("{cloud}\ndomains = {domains}");
        let merged = compose(vec![
            layer("old", "Old", &mirror),
            layer("cloud", "Cloud", &update),
            layer("device", "Device", device),
        ]);
        let expected = expected_requirements(format!(
            "{cloud}\nallowed_domains = {allowed}\ndenied_domains = ['shared.test']"
        ));
        assert_eq!(merged.unwrap(), Some(expected), "{domains}");
    }
}

#[test]
fn only_a_surviving_empty_allowlist_clears_keyed_grants() {
    let deny = "[network_proxy.domains]\n'a.test' = 'deny'";
    let grant =
        "[permissions.network.domains]\n'a.test' = 'allow'\n'B.TEST.' = 'allow'\n'b.test' = 'deny'";
    let clear =
        "[network_proxy]\nallowed_domains = []\n[permissions.network]\nallowed_domains = []";
    let mut layers = vec![
        layer("deny", "Deny", deny),
        layer("grant", "Grant", grant),
        layer("clear", "Clear", clear),
    ];
    let cleared =
        expected_requirements("[permissions.network]\ndenied_domains = ['a.test', 'b.test']");
    assert_eq!(compose(layers.clone()).unwrap(), Some(cleared));

    let replacement = "[network_proxy]\nallowed_domains = ['new.test']\ndenied_domains = []";
    layers.push(layer("replacement", "Replacement", replacement));
    let replaced = expected_requirements(
        "[permissions.network]\nallowed_domains = ['a.test', 'B.TEST.', 'new.test']\ndenied_domains = ['b.test']",
    );
    assert_eq!(compose(layers).unwrap(), Some(replaced));
}

#[test]
fn wildcard_ports_revoke_local_exceptions_and_respect_the_surviving_deny_list() {
    let deny = "[network_proxy]\ndenied_domains = ['127.0.0.1']";
    let grants = "[permissions.network.domains]\n'127.0.0.1' = 'allow'\n'localhost' = 'allow'\n'::1' = 'allow'";
    let wildcards = "[network_proxy]\nallowed_domains = ['127.0.0.1:*', 'localhost:*', '[::01]:*']";
    let merged = compose(vec![
        layer("deny", "Deny", deny),
        layer("grants", "Grants", grants),
        layer("wildcards", "Wildcards", wildcards),
    ]);
    let expected = expected_requirements(
        "[permissions.network]\nallowed_domains = ['127.0.0.1:*', 'localhost:*', '[::1]:*', '[::01]:*']\ndenied_domains = ['127.0.0.1']",
    );
    assert_eq!(merged.unwrap(), Some(expected));
}

#[test]
fn ipv6_grants_and_denials_preserve_published_spellings() {
    let low = "[network_proxy.domains]\n'2001:db8::1' = 'allow'\n'2001:db8::2' = 'deny'";
    let grant = "[network_proxy.domains]\n'[2001:db8::2]' = 'allow'";
    let high = "[permissions.network.domains]\n'2001:0db8::1' = 'allow'\n'2001:0db8::2' = 'deny'";
    let merged = compose(vec![
        layer("low", "Low", low),
        layer("grant", "Grant", grant),
        layer("high", "High", high),
    ]);
    let expected = expected_requirements(
        "[permissions.network]\nallowed_domains = ['2001:db8::1', '2001:0db8::1', '[2001:db8::2]']\ndenied_domains = ['2001:db8::2', '2001:0db8::2']",
    );
    assert_eq!(merged.unwrap(), Some(expected));
}

#[test]
fn layered_mirrors_must_agree_on_replacements_and_the_effective_allowlist() {
    let policy = "[permissions.network]\nallowed_domains = ['a.test']\ndenied_domains = ['b.test']";
    let cloud = layer("cloud", "Cloud", policy);
    for (legacy, nested) in [
        ("", "allowed_domains = []"),
        ("", "denied_domains = []"),
        ("allowed_domains = ['c.test']", "domains.'c.test' = 'allow'"),
        (
            "denied_domains = ['a.test']",
            "denied_domains = ['A.TEST.']",
        ),
    ] {
        let device = format!("[network_proxy]\n{legacy}\n[permissions.network]\n{nested}");
        let error =
            compose(vec![cloud.clone(), layer("device", "Device", &device)]).expect_err(&device);
        assert!(error.to_string().contains("Device"), "{error}");
    }
}

#[test]
fn mixed_network_tables_reject_socket_path_rules() {
    let cloud = layer("cloud", "Cloud", "[network_proxy]");
    for device in [
        "[permissions.network.unix_sockets]\n'/tmp/managed.sock' = 'deny'",
        "[experimental_network]\n[permissions.network]\nallow_unix_sockets = []",
    ] {
        let error =
            compose(vec![cloud.clone(), layer("device", "Device", device)]).expect_err(device);
        let message = error.to_string();
        assert!(
            message.contains("Unix socket path rules")
                && message.contains("Device")
                && message.contains("Cloud"),
            "{error}"
        );
    }
}

#[test]
fn shadowed_allows_agree_across_network_spellings() {
    let legacy = "[experimental_network]\nallowed_domains = ['a.test', 'b.test']\ndenied_domains = ['a.test', 'b.test']";
    let expected = expected_requirements(
        "[permissions.network.domains]\n'a.test' = 'deny'\n'b.test' = 'deny'",
    );
    for nested in [
        "[permissions.network]\nallowed_domains = ['a.test']\ndenied_domains = ['a.test', 'b.test']",
        "[permissions.network.domains]\n'a.test' = 'deny'\n'b.test' = 'deny'",
    ] {
        let dual = format!("{legacy}\n{nested}");
        assert_eq!(
            compose(vec![layer("same", "Same", &dual)]).expect("both hosts remain denied"),
            Some(expected.clone()),
        );
    }
}

#[test]
fn empty_network_allowlist_clears_inherited_allows() {
    for table in ["experimental_network", "permissions.network"] {
        let low = format!(
            "[{table}]\nallowed_domains = ['inherited.test']\ndenied_domains = ['blocked.test']"
        );
        let clear = format!("[{table}]\nallowed_domains = []");
        assert_eq!(
            compose(vec![
                layer("low", "Low", &low),
                layer("high", "High", &clear)
            ])
            .expect("clear inherited allowlist"),
            Some(expected_requirements(
                "[permissions.network.domains]\n'blocked.test' = 'deny'"
            ))
        );
    }
}

#[test]
fn network_surfaces_in_one_layer_must_agree() {
    for table in ["network_proxy", "experimental_network"] {
        for fields in ["", "allowed_domains = []", "description = 'device policy'"] {
            let entry = layer("device", "Device", &format!("[{table}]\n{fields}"));
            let expected = Sourced::new(
                crate::NetworkRequirementsToml {
                    domains: (fields == "allowed_domains = []")
                        .then(crate::NetworkDomainPermissionsToml::default),
                    ..Default::default()
                },
                entry.source.clone(),
            );
            assert_eq!(
                compose_requirements_for_hostname([entry], /*hostname*/ None)
                    .expect("valid legacy input"),
                Some(ConfigRequirementsWithSources {
                    permissions_network: Some(Box::new(expected)),
                    ..Default::default()
                }),
            );
        }
        let legacy_lists = "allowed_domains = ['MANAGED.TEST.']\ndenied_domains = ['2001:db8::1']";
        let legacy_map = "domains = { 'MANAGED.TEST.' = 'allow', '2001:db8::1' = 'deny' }";
        let nested_lists =
            "allowed_domains = ['managed.test']\ndenied_domains = ['2001:0db8:0:0:0:0:0:1']";
        let nested_map = "domains = { 'managed.test' = 'allow', '2001:0db8:0:0:0:0:0:1' = 'deny' }";
        let expected = expected_requirements(format!(
            "[permissions.network]\n{legacy_lists}\nreview_domains = ['*.First.Test.', 'second.test', '2001:db8::2']"
        ));
        for legacy in [legacy_lists, legacy_map] {
            for nested in [nested_lists, nested_map] {
                let dual = format!(
                    "[{table}]\n{legacy}\nreview_domains = ['*.First.Test.', 'second.test', '2001:db8::2']\n\
                     [permissions.network]\n{nested}\nreview_domains = ['SECOND.TEST.', '?*.first.test', '*.first.test', '2001:0db8:0:0:0:0:0:2']"
                );
                assert_eq!(
                    compose(vec![layer("same", "Same", &dual)]).expect("equivalent copies"),
                    Some(expected.clone())
                );
            }
        }
        // An exact allow/deny pair stays a single denial even when only the nested
        // copy supplies the shadowed allow. The published denial keeps the legacy text.
        for (left, right, published) in [
            (
                "allowed_domains = ['ONE.TEST.']\ndenied_domains = ['ONE.TEST.']",
                "denied_domains = ['one.test']",
                "ONE.TEST.",
            ),
            (
                "denied_domains = ['one.test']",
                "allowed_domains = ['ONE.TEST.']\ndenied_domains = ['ONE.TEST.']",
                "one.test",
            ),
        ] {
            let dual = format!("[{table}]\n{left}\n[permissions.network]\n{right}");
            assert_eq!(
                compose(vec![layer("same", "Same", &dual)]).expect("equivalent list operations"),
                Some(expected_requirements(format!(
                    "[permissions.network]\ndenied_domains = ['{published}']"
                ))),
            );
        }
        for (legacy, nested) in [
            (
                "allowed_domains = ['127.0.0.1:*']",
                "allowed_domains = ['127.0.0.1']",
            ),
            (
                "allowed_domains = ['one.test']",
                "allowed_domains = ['one.test:443/path']",
            ),
            (
                "review_domains = ['*.one.test']",
                "review_domains = ['**.ONE.TEST.']",
            ),
            (
                "allowed_domains = ['ONE.TEST.']\ndenied_domains = ['one.test']",
                "denied_domains = ['one.test']",
            ),
        ] {
            let conflicting = format!("[{table}]\n{legacy}\n[permissions.network]\n{nested}");
            assert!(matches!(
                compose(vec![layer("conflict", "Conflict", &conflicting)]),
                Err(RequirementsCompositionError::Parse { .. })
            ));
        }
        let shadowed = format!(
            "[{table}]\nallowed_domains = ['host.test']\ndenied_domains = ['host.test']\n[permissions.network]\nallowed_domains = []\ndenied_domains = ['host.test']"
        );
        assert!(matches!(
            compose(vec![layer("dual", "Dual", &shadowed)]),
            Err(RequirementsCompositionError::Parse { message, .. }) if message.contains("different allowed_domains replacements")
        ));
        let entry = layer(
            "invalid",
            "Invalid",
            &format!("[{table}]\n[permissions.network]\nenabled = false"),
        );
        let source = entry.source.clone();
        let err = compose_requirements_for_hostname(vec![entry], /*hostname*/ None)
            .expect_err("conflicting network requirement surfaces must fail within one layer");
        assert!(
            matches!(&err, RequirementsCompositionError::Parse { layer_source, .. } if *layer_source == source),
            "{err}"
        );
        assert!(err.to_string().contains("same network policy"), "{err}");
    }
}

#[test]
fn remote_sandbox_config_is_applied_per_layer() {
    let composed = compose_requirements_for_hostname(
        vec![
            layer(
                "req_low",
                "Low",
                r#"
allowed_sandbox_modes = ["read-only"]
"#,
            ),
            layer(
                "req_high",
                "High",
                r#"
[[remote_sandbox_config]]
hostname_patterns = ["build-*.example.com"]
allowed_sandbox_modes = ["workspace-write"]
"#,
            ),
        ],
        Some("BUILD-01.EXAMPLE.COM."),
    )
    .expect("compose requirements")
    .expect("requirements present")
    .into_toml();

    assert_eq!(
        composed,
        expected_requirements(
            r#"
allowed_sandbox_modes = ["workspace-write"]
"#
        )
    );
}

#[test]
fn unmatched_remote_sandbox_config_does_not_shadow_lower_layers() {
    let composed = compose_requirements_for_hostname(
        vec![
            layer(
                "req_low",
                "Low",
                r#"
allowed_sandbox_modes = ["read-only"]
"#,
            ),
            layer(
                "req_high",
                "High",
                r#"
[[remote_sandbox_config]]
hostname_patterns = ["mac-*.example.com"]
allowed_sandbox_modes = ["workspace-write"]
"#,
            ),
        ],
        Some("linux-01.example.com"),
    )
    .expect("compose requirements")
    .expect("requirements present")
    .into_toml();

    assert_eq!(
        composed,
        expected_requirements(
            r#"
allowed_sandbox_modes = ["read-only"]
"#
        )
    );
}

#[test]
fn hostname_resolver_is_not_called_without_remote_sandbox_config() {
    let calls = Cell::<usize>::default();
    let composed = compose_requirements_with_hostname_resolver(
        vec![layer(
            "req",
            "No remote selector",
            r#"
allowed_sandbox_modes = ["read-only"]
"#,
        )],
        /*resolution*/ None,
        /*bootstrap*/ false,
        || {
            calls.set(calls.get() + 1);
            Some("build-01.example.com".to_string())
        },
        HookDirectoryField::current_platform(),
    )
    .expect("compose requirements")
    .expect("requirements present")
    .into_toml();

    assert_eq!(calls.get(), 0);
    assert_eq!(
        composed,
        expected_requirements(
            r#"
allowed_sandbox_modes = ["read-only"]
"#
        )
    );
}

#[test]
fn hostname_resolver_is_called_once_for_multiple_remote_sandbox_layers() {
    let calls = Cell::<usize>::default();
    let composed = compose_requirements_with_hostname_resolver(
        vec![
            layer(
                "req_low",
                "Low",
                r#"
[[remote_sandbox_config]]
hostname_patterns = ["build-*.example.com"]
allowed_sandbox_modes = ["read-only"]
"#,
            ),
            layer(
                "req_high",
                "High",
                r#"
[[remote_sandbox_config]]
hostname_patterns = ["build-*.example.com"]
allowed_sandbox_modes = ["workspace-write"]
"#,
            ),
        ],
        /*resolution*/ None,
        /*bootstrap*/ false,
        || {
            calls.set(calls.get() + 1);
            Some("build-01.example.com".to_string())
        },
        HookDirectoryField::current_platform(),
    )
    .expect("compose requirements")
    .expect("requirements present")
    .into_toml();

    assert_eq!(calls.get(), 1);
    assert_eq!(
        composed,
        expected_requirements(
            r#"
allowed_sandbox_modes = ["workspace-write"]
"#
        )
    );
}

#[test]
fn rules_are_appended_in_priority_order() {
    let low = r#"
[[rules.prefix_rules]]
pattern = [{ token = "npm" }]
decision = "prompt"
"#;
    let high = r#"
[[rules.prefix_rules]]
pattern = [{ token = "git" }]
decision = "forbidden"
"#;
    let expected = r#"
[[rules.prefix_rules]]
pattern = [{ token = "git" }]
decision = "forbidden"

[[rules.prefix_rules]]
pattern = [{ token = "npm" }]
decision = "prompt"
"#;

    assert_composed(low, high, expected);
}

#[test]
fn hooks_append_groups_and_reject_conflicting_managed_dirs() {
    let composed = compose_with_hook_directory_field(
        vec![
            layer(
                "req_low",
                "Low",
                r#"
[hooks]
managed_dir = "/managed/hooks"

[[hooks.PreToolUse]]
matcher = "Bash"

[[hooks.PreToolUse.hooks]]
type = "command"
command = "low"
"#,
            ),
            layer(
                "req_high",
                "High",
                r#"
[hooks]
managed_dir = "/managed/hooks"

[[hooks.PreToolUse]]
matcher = "Edit"

[[hooks.PreToolUse.hooks]]
type = "command"
command = "high"
"#,
            ),
        ],
        HookDirectoryField::ManagedDir,
    )
    .expect("compose requirements")
    .expect("requirements present");

    assert_eq!(
        composed,
        expected_requirements(
            r#"
[hooks]
managed_dir = "/managed/hooks"

[[hooks.PreToolUse]]
matcher = "Edit"

[[hooks.PreToolUse.hooks]]
type = "command"
command = "high"

[[hooks.PreToolUse]]
matcher = "Bash"

[[hooks.PreToolUse.hooks]]
type = "command"
command = "low"
"#
        )
    );

    let err = compose_with_hook_directory_field(
        vec![
            layer(
                "req_low",
                "Low",
                r#"
[hooks]
managed_dir = "/managed/low"
"#,
            ),
            layer(
                "req_high",
                "High",
                r#"
[hooks]
managed_dir = "/managed/high"
"#,
            ),
        ],
        HookDirectoryField::ManagedDir,
    )
    .expect_err("conflicting managed dirs should fail closed");
    assert!(err.to_string().contains("hooks.managed_dir"));
    assert!(err.to_string().contains("High (req_high)"));
    assert!(err.to_string().contains("Low (req_low)"));
}

#[test]
fn active_windows_managed_dir_conflicts_fail_closed() {
    let err = compose_with_hook_directory_field(
        vec![
            layer(
                "req_low",
                "Low",
                r#"
[hooks]
windows_managed_dir = 'C:\managed\low'
"#,
            ),
            layer(
                "req_high",
                "High",
                r#"
[hooks]
windows_managed_dir = 'C:\managed\high'
"#,
            ),
        ],
        HookDirectoryField::WindowsManagedDir,
    )
    .expect_err("conflicting windows managed dirs should fail closed");

    assert!(err.to_string().contains("hooks.windows_managed_dir"));
    assert!(err.to_string().contains("High (req_high)"));
    assert!(err.to_string().contains("Low (req_low)"));
}

#[test]
fn inactive_hook_dir_conflicts_do_not_fail_composition() {
    let composed = compose_with_hook_directory_field(
        vec![
            layer(
                "req_low",
                "Low",
                r#"
[hooks]
managed_dir = "/managed/hooks"
windows_managed_dir = 'C:\managed\low'

[[hooks.PreToolUse]]
matcher = "Bash"

[[hooks.PreToolUse.hooks]]
type = "command"
command = "low"
"#,
            ),
            layer(
                "req_high",
                "High",
                r#"
[hooks]
managed_dir = "/managed/hooks"
windows_managed_dir = 'C:\managed\high'

[[hooks.PreToolUse]]
matcher = "Edit"

[[hooks.PreToolUse.hooks]]
type = "command"
command = "high"
"#,
            ),
        ],
        HookDirectoryField::ManagedDir,
    )
    .expect("inactive windows managed dir conflict should not fail")
    .expect("requirements present");

    assert_eq!(
        composed,
        expected_requirements(
            r#"
[hooks]
managed_dir = "/managed/hooks"
windows_managed_dir = 'C:\managed\high'

[[hooks.PreToolUse]]
matcher = "Edit"

[[hooks.PreToolUse.hooks]]
type = "command"
command = "high"

[[hooks.PreToolUse]]
matcher = "Bash"

[[hooks.PreToolUse.hooks]]
type = "command"
command = "low"
"#
        )
    );

    let composed = compose_with_hook_directory_field(
        vec![
            layer(
                "req_low",
                "Low",
                r#"
[hooks]
managed_dir = "/managed/low"
windows_managed_dir = 'C:\managed\hooks'

[[hooks.PreToolUse]]
matcher = "Bash"

[[hooks.PreToolUse.hooks]]
type = "command"
command = "low"
"#,
            ),
            layer(
                "req_high",
                "High",
                r#"
[hooks]
managed_dir = "/managed/high"
windows_managed_dir = 'C:\managed\hooks'

[[hooks.PreToolUse]]
matcher = "Edit"

[[hooks.PreToolUse.hooks]]
type = "command"
command = "high"
"#,
            ),
        ],
        HookDirectoryField::WindowsManagedDir,
    )
    .expect("inactive managed dir conflict should not fail")
    .expect("requirements present");

    assert_eq!(
        composed,
        expected_requirements(
            r#"
[hooks]
managed_dir = "/managed/high"
windows_managed_dir = 'C:\managed\hooks'

[[hooks.PreToolUse]]
matcher = "Edit"

[[hooks.PreToolUse.hooks]]
type = "command"
command = "high"

[[hooks.PreToolUse]]
matcher = "Bash"

[[hooks.PreToolUse.hooks]]
type = "command"
command = "low"
"#
        )
    );
}

#[test]
fn permissions_deny_read_unions_while_profiles_use_regular_toml_merge() {
    let high_path = if cfg!(windows) {
        "C:\\secret"
    } else {
        "/secret"
    };
    let low_path = if cfg!(windows) {
        "C:\\other-secret"
    } else {
        "/other-secret"
    };
    let low = format!(
        r#"
[permissions.filesystem]
deny_read = [{high_path:?}, {low_path:?}]

[permissions.managed-standard]
description = "Low profile"
extends = ":workspace"
"#
    );
    let high = format!(
        r#"
[permissions.filesystem]
deny_read = [{high_path:?}]

[permissions.managed-standard]
description = "High profile"
"#
    );
    let expected = format!(
        r#"
[permissions.filesystem]
deny_read = [{high_path:?}, {low_path:?}]

[permissions.managed-standard]
description = "High profile"
extends = ":workspace"
"#
    );

    assert_composed(&low, &high, &expected);
}

#[test]
fn managed_file_rules_preserve_denials_and_normalize_destinations() -> anyhow::Result<()> {
    let low = r#"
[permissions.credentials]
future_setting = true
files = [{ path = "/token", url_prefixes = ["https://a.example/", "https://b.example/"] }]
[permissions.build]
extends = ":read-only"
credentials.mask_files = true
credentials.future_setting = true
[permissions.team]
extends = ":read-only"
credentials.mask_files = false
[permissions.conflict.credentials]
mask_files = true
files = [{ path = "/token", url_prefixes = ["https://a.example/private"] }]
"#;
    let high = r#"
[permissions.credentials]
files = [{ path = "/token", url_prefixes = ["https://b.example/", "https://a.example/", "https://a.example/"] }]
[permissions.team.credentials]
mask_files = true
[permissions.conflict.credentials]
files = [{ path = "/token", url_prefixes = ["https://a.example/", "https://b.example/"] }]
"#;
    let user: toml::Value = toml::from_str(
        r#"
[build.credentials]
mask_files = false
files = [{ path = "/other", url_prefixes = ["https://other.example/"] }]
[child]
extends = "team"
credentials.mask_files = true
"#,
    )?;
    let policy = compose(vec![layer("low", "Low", low), layer("high", "High", high)])?
        .unwrap()
        .permissions
        .unwrap();
    let profiles = user.clone().try_into()?;
    let rules_for =
        |profile_id| policy.credential_files_for_profile(profile_id, &profiles, user.as_table());

    assert!(rules_for(/*profile_id*/ None)?.is_empty());
    assert!(rules_for(Some("child"))?.is_empty());
    // Distinct routes for the same path must reach the CLI's conflict check.
    assert_eq!(rules_for(Some("conflict"))?.len(), 2);
    assert_eq!(
        rules_for(Some("build"))?,
        vec![crate::permissions_toml::CredentialFileRule {
            path: "/token".to_string(),
            extract: None,
            url_prefixes: vec![
                "https://a.example/".to_string(),
                "https://b.example/".to_string()
            ],
        }]
    );
    Ok(())
}

#[test]
fn permissions_network_merges_with_higher_precedence_filesystem_requirements() {
    let denied_path = if cfg!(windows) {
        "C:\\secret"
    } else {
        "/secret"
    };
    let low = layer(
        "req_low",
        "Low",
        "[permissions.network]\nenabled = true\n[permissions.managed]\nextends = ':workspace'",
    );
    let high = layer(
        "req_high",
        "High",
        &format!(
            r#"
[permissions.filesystem]
deny_read = [{denied_path:?}]

[permissions.network.domains]
'example.com' = 'allow'
"#
        ),
    );
    let network_source = RequirementSource::composite([high.source.clone(), low.source.clone()]);
    let filesystem_source = high.source.clone();
    let composed = compose_requirements_for_hostname(
        [
            low,
            high,
            layer(
                "profile",
                "Profile",
                "[permissions.other]\nextends = ':workspace'\n[permissions.other.network]\nenabled = false",
            ),
        ],
        /*hostname*/ None,
    )
    .expect("compose requirements")
    .expect("requirements present");
    let effective = crate::ConfigRequirements::try_from(composed.clone()).expect("requirements");
    assert_eq!(effective.network.expect("network").source, network_source);
    assert_eq!(
        effective.filesystem.expect("filesystem").source,
        filesystem_source
    );
    assert_eq!(
        composed.into_toml(),
        expected_requirements(format!(
            r#"
[permissions.filesystem]
deny_read = [{denied_path:?}]

[permissions.network]
enabled = true
[permissions.network.domains]
'example.com' = 'allow'

[permissions.other]
extends = ":workspace"
[permissions.other.network]
enabled = false

[permissions.managed]
extends = ":workspace"
"#
        ))
    );
}

#[test]
fn deny_read_only_layers_do_not_leave_empty_permissions_tables() {
    let path = if cfg!(windows) {
        "C:\\secret"
    } else {
        "/secret"
    };
    let composed = compose(vec![layer(
        "req_high",
        "High",
        &format!(
            r#"
[permissions.filesystem]
deny_read = [{path:?}]
"#
        ),
    )])
    .expect("compose requirements")
    .expect("requirements present");

    assert_eq!(
        composed,
        expected_requirements(format!(
            r#"
[permissions.filesystem]
deny_read = [{path:?}]
"#
        ))
    );
}
