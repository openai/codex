use super::super::RequirementsLayerEntry;
use super::super::hooks::HookDirectoryField;
use super::RequirementsCompositionError;
use super::compose_requirements_for_hostname;
use super::compose_requirements_for_hostname_and_hook_directory;
use super::compose_requirements_with_hostname_resolver;
use crate::ConfigRequirements;
use crate::ConfigRequirementsToml;
use crate::ConfigRequirementsWithSources;
use crate::OtelHeadersHelperTargets;
use crate::RequirementSource;
use crate::Sourced;
use codex_protocol::protocol::AskForApproval;
use codex_utils_absolute_path::AbsolutePathBuf;
use pretty_assertions::assert_eq;
use std::cell::Cell;
use std::collections::BTreeMap;
use tempfile::TempDir;
use tempfile::tempdir;

fn layer(id: &str, name: &str, contents: &str) -> RequirementsLayerEntry {
    RequirementsLayerEntry::from_toml(
        RequirementSource::EnterpriseManaged {
            id: id.to_string(),
            name: name.to_string(),
        },
        contents,
    )
}

fn compose(
    layers: Vec<RequirementsLayerEntry>,
) -> Result<Option<ConfigRequirementsToml>, RequirementsCompositionError> {
    Ok(
        compose_requirements_for_hostname(layers, /*hostname*/ None)?
            .map(ConfigRequirementsWithSources::into_toml),
    )
}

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

fn expected_requirements(contents: impl AsRef<str>) -> ConfigRequirementsToml {
    let mut expected: ConfigRequirementsToml =
        toml::from_str(contents.as_ref()).expect("parse expected requirements TOML");
    if let Some(shared) = expected
        .permissions
        .as_ref()
        .and_then(|p| p.network.as_deref())
    {
        expected.network = Some(shared.clone());
    }
    expected
}

#[test]
fn empty_layers_compose_to_none() {
    let composed = compose(Vec::new()).expect("compose empty layers");
    assert_eq!(composed, None);
}

#[test]
fn allow_local_defaults_to_true_after_composition() {
    for (contents, configured, allowed) in [
        ("", None, true),
        ("allow_local = true", Some(true), true),
        ("allow_local = false", Some(false), false),
    ] {
        let raw: ConfigRequirementsToml = toml::from_str(contents).expect("valid requirements");
        assert_eq!(raw.is_empty(), configured.is_none());

        let composed = compose_requirements_for_hostname(
            vec![
                layer("baseline", "Baseline", contents),
                layer("other", "Other settings", "allow_remote_control = false"),
            ],
            /*hostname*/ None,
        )
        .expect("compose requirements")
        .expect("other settings present");
        let toml = composed.clone().into_toml();
        assert_eq!(toml.allow_local, configured);
        assert_eq!(toml.local_allowed(), allowed);

        let normalized = ConfigRequirements::try_from(composed).expect("normalize requirements");
        assert_eq!(normalized.local_allowed(), allowed);
        assert_eq!(
            normalized.allow_local,
            configured.map(|value| Sourced::new(
                value,
                RequirementSource::EnterpriseManaged {
                    id: "baseline".to_string(),
                    name: "Baseline".to_string(),
                }
            ))
        );
    }
}

#[test]
fn allow_local_rejects_non_boolean_requirements() {
    let err = compose(vec![layer(
        "invalid",
        "Invalid",
        r#"allow_local = "false""#,
    )])
    .expect_err("a string cannot configure a boolean requirement");
    assert!(err.to_string().contains("allow_local"), "{err}");
}

#[test]
fn cloud_auth_requirements_do_not_override_local_or_discard_other_policy() {
    let local = RequirementsLayerEntry::from_toml(
        RequirementSource::Unknown,
        r#"allowed_login_methods = ["api"]
cli_auth_credentials_store = "keyring"
chatgpt_base_url = "https://managed.example/backend-api/""#,
    );
    for cloud_auth in [
        r#"allowed_login_methods = ["api", "chatgpt"]
allowed_chatgpt_workspaces = ["other"]"#,
        r#"allowed_login_methods = ["saml"]
allowed_chatgpt_workspaces = "invalid"
cli_auth_credentials_store = "invalid"
chatgpt_base_url = false"#,
    ] {
        let cloud = layer(
            "req_cloud",
            "Cloud policy",
            &format!("{cloud_auth}\nallow_login_shell = false"),
        );
        assert_eq!(
            compose(vec![local.clone(), cloud])
                .expect("cloud auth cannot invalidate enterprise policy"),
            Some(expected_requirements(
                r#"allowed_login_methods = ["api"]
cli_auth_credentials_store = "keyring"
chatgpt_base_url = "https://managed.example/backend-api/"
allow_login_shell = false"#
            ))
        );
    }
}

#[test]
fn top_level_values_use_toml_priority() {
    let composed = compose(vec![
        layer(
            "req_low",
            "Low",
            r#"
allowed_approval_policies = ["on-request"]
allowed_sandbox_modes = ["workspace-write"]
default_permissions = ":workspace"
allow_local = true
allow_remote_control = true
unsafe_enforce_sqlite_journal_mode = false
additional_developer_instructions = "Lower-priority instructions."

[allowed_permission_profiles]
":read-only" = true
":workspace" = true
"#,
        ),
        layer(
            "req_high",
            "High",
            r#"
allowed_approval_policies = ["never"]
allowed_sandbox_modes = ["read-only"]
default_permissions = ":read-only"
allow_local = false
allow_remote_control = false
unsafe_enforce_sqlite_journal_mode = true
additional_developer_instructions = ""

[allowed_permission_profiles]
":danger-full-access" = false
":workspace" = false
"#,
        ),
    ])
    .expect("compose requirements")
    .expect("requirements present");

    assert_eq!(
        composed,
        expected_requirements(
            r#"
allowed_approval_policies = ["never"]
allowed_sandbox_modes = ["read-only"]
default_permissions = ":read-only"
allow_local = false
allow_remote_control = false
unsafe_enforce_sqlite_journal_mode = true
additional_developer_instructions = ""

[allowed_permission_profiles]
":danger-full-access" = false
":read-only" = true
":workspace" = false
"#
        )
    );
}

#[test]
fn new_thread_model_defaults_use_toml_priority() {
    let composed = compose(vec![
        layer(
            "req_low",
            "Low",
            r#"
[models.new_thread]
model = "low-priority-model"
model_reasoning_effort = "low"
service_tier = "flex"
"#,
        ),
        layer(
            "req_high",
            "High",
            r#"
[models.new_thread]
model = "high-priority-model"
model_reasoning_effort = "high"
service_tier = "fast"
"#,
        ),
    ])
    .expect("compose requirements")
    .expect("requirements present");

    assert_eq!(
        composed,
        expected_requirements(
            r#"
[models.new_thread]
model = "high-priority-model"
model_reasoning_effort = "high"
service_tier = "fast"
"#
        )
    );
}

#[test]
fn auto_review_required_models_are_unioned_without_overwriting_new_thread_defaults() {
    let low = layer(
        "req_low",
        "Low",
        r#"[auto_review]
required_on_models = ["low-model", "shared-model"]
[models.new_thread]
model = "low-priority-model"
model_reasoning_effort = "low""#,
    );
    let high = layer(
        "req_high",
        "High",
        r#"[auto_review]
required_on_models = ["high-model", "shared-model"]
[models.new_thread]
model = "high-priority-model""#,
    );
    let expected_source = RequirementSource::composite([high.source.clone(), low.source.clone()]);
    let composed = compose_requirements_for_hostname(
        vec![
            low,
            high,
            layer(
                "req_empty",
                "Empty",
                "[auto_review]\nrequired_on_models = []",
            ),
        ],
        /*hostname*/ None,
    )
    .expect("compose requirements")
    .expect("requirements present");

    assert_eq!(
        composed.clone().into_toml(),
        expected_requirements(
            r#"[auto_review]
required_on_models = ["high-model", "shared-model", "low-model"]
[models.new_thread]
model = "high-priority-model"
model_reasoning_effort = "low""#
        )
    );
    assert_eq!(
        composed.auto_review.map(|auto_review| auto_review.source),
        Some(expected_source)
    );
}

#[test]
fn relative_paths_resolve_against_their_own_layer_base() {
    let low_dir = tempdir().expect("low-priority requirements directory");
    let high_dir = tempdir().expect("high-priority requirements directory");
    let low_base = AbsolutePathBuf::from_absolute_path(low_dir.path()).expect("absolute low base");
    let high_base =
        AbsolutePathBuf::from_absolute_path(high_dir.path()).expect("absolute high base");

    let composed = compose(vec![
        layer(
            "req_low",
            "Low",
            "sqlite_home = \"state\"\nlog_dir = \"low-logs\"",
        )
        .with_base_dir(low_base),
        layer(
            "req_high",
            "High",
            "log_dir = \"high-logs\"\nmodel_catalog_json = \"models.json\"",
        )
        .with_base_dir(high_base),
    ])
    .expect("compose requirements")
    .expect("requirements present");

    assert_eq!(
        composed.sqlite_home.as_deref(),
        Some(low_dir.path().join("state").as_path())
    );
    assert_eq!(
        composed.log_dir.as_deref(),
        Some(high_dir.path().join("high-logs").as_path())
    );
    assert_eq!(
        composed.model_catalog_json.as_deref(),
        Some(high_dir.path().join("models.json").as_path())
    );
}

#[test]
fn provider_auth_fragments_merge_without_losing_source_paths_or_explicit_values() {
    let low_dir = tempdir().expect("low-priority requirements directory");
    let high_dir = tempdir().expect("high-priority requirements directory");
    let absolute_cwd = toml::Value::String(low_dir.path().display().to_string()).to_string();
    for (cwd_override, expected_cwd) in [
        (String::new(), low_dir.path().join("auth")),
        (
            "cwd = 'other-auth'".to_string(),
            high_dir.path().join("other-auth"),
        ),
        (
            format!("cwd = {absolute_cwd}"),
            low_dir.path().to_path_buf(),
        ),
    ] {
        let composed = compose(vec![
            layer(
                "low",
                "Command",
                r#"
[model_providers.gateway]
name = "Gateway"
[model_providers.gateway.auth]
command = "get-token"
args = ["--token"]
cwd = "auth"
timeout_ms = 7000
refresh_interval_ms = 12345
"#,
            )
            .with_base_dir(AbsolutePathBuf::from_absolute_path(low_dir.path()).unwrap()),
            layer(
                "high",
                "Timeout",
                &format!("[model_providers.gateway.auth]\ntimeout_ms = 10000\n{cwd_override}"),
            )
            .with_base_dir(AbsolutePathBuf::from_absolute_path(high_dir.path()).unwrap()),
        ])
        .expect("merge partial auth before parsing")
        .expect("requirements present");
        let expected_cwd = toml::Value::String(expected_cwd.display().to_string());
        assert_eq!(
            composed,
            expected_requirements(format!(
                r#"
[model_providers.gateway]
name = "Gateway"
[model_providers.gateway.auth]
command = "get-token"
args = ["--token"]
cwd = {expected_cwd}
timeout_ms = 10000
refresh_interval_ms = 12345
"#,
            ))
        );
    }
}

#[test]
fn otel_requirements_compose_exact_values_atomic_exporters_and_metadata() {
    let low_dir = tempdir().expect("low-priority requirements directory");
    let high_dir = tempdir().expect("high-priority requirements directory");
    let low_base = AbsolutePathBuf::from_absolute_path(low_dir.path()).expect("absolute low base");
    let high_base =
        AbsolutePathBuf::from_absolute_path(high_dir.path()).expect("absolute high base");

    let low = layer(
        "req_low",
        "Low",
        r#"
[otel]
tool_result = { max_bytes = 1024 }
log_user_prompt = true
environment = "low"
exporter = { otlp-http = { endpoint = "https://low.example", protocol = "json", headers = { stale = "low" }, tls = { ca-certificate = "low-ca.pem" } } }
trace_exporter = { otlp-grpc = { endpoint = "https://low.example", tls = { client-certificate = "low-client.pem" } } }
metrics_exporter = "statsig"
span_attributes = { shared = "low", lower = "preserved" }
tracestate = { shared = { tenant = "low", region = "us" }, lower = { tenant = "preserved" }, empty = {} }
"#,
    )
    .with_base_dir(low_base);
    let high = layer(
        "req_high",
        "High",
        r#"
[otel]
tool_result = { max_bytes = 4096 }
log_user_prompt = false
environment = "high"
exporter = { otlp-http = { endpoint = "https://high.example", protocol = "binary", tls = { ca-certificate = "high-ca.pem" } } }
metrics_exporter = "none"
span_attributes = { shared = "high", higher = "added" }
tracestate = { shared = { tenant = "replacement" }, lower = {}, higher = { tenant = "added" } }
"#,
    )
    .with_base_dir(high_base);
    let expected_source = RequirementSource::composite([high.source.clone(), low.source.clone()]);
    let composed = compose_requirements_for_hostname(
        vec![
            low,
            high,
            layer(
                "empty",
                "Empty",
                "[otel]\nspan_attributes = {}\ntracestate = { lower = {} }",
            ),
        ],
        /*hostname*/ None,
    )
    .expect("compose OTEL requirements")
    .expect("requirements present")
    .otel
    .expect("OTEL requirements present");
    assert_eq!(composed.source, expected_source);

    let expected = r#"
[otel]
tool_result = { max_bytes = 4096 }
log_user_prompt = false
environment = "high"
exporter = { otlp-http = { endpoint = "https://high.example", protocol = "binary", tls = { ca-certificate = '$HIGH_CA' } } }
trace_exporter = { otlp-grpc = { endpoint = "https://low.example", tls = { client-certificate = '$LOW_CLIENT' } } }
metrics_exporter = "none"
span_attributes = { shared = "high", lower = "preserved", higher = "added" }
tracestate = { shared = { tenant = "replacement", region = "us" }, lower = { tenant = "preserved" }, higher = { tenant = "added" } }
"#
    .replace(
        "$HIGH_CA",
        &high_dir.path().join("high-ca.pem").display().to_string(),
    )
    .replace(
        "$LOW_CLIENT",
        &low_dir.path().join("low-client.pem").display().to_string(),
    );
    assert_eq!(
        composed.value,
        *expected_requirements(expected).otel.unwrap()
    );
    assert_eq!(
        compose(vec![layer(
            "mixed",
            "Mixed",
            "[otel]\nexporter = 'none'\nspan_attributes = {}\ntracestate = { empty = {} }",
        )]),
        Ok(Some(expected_requirements("[otel]\nexporter = 'none'"))),
    );

    for empty in [
        "[otel]",
        "[otel.span_attributes]",
        "[otel.tracestate.empty]",
    ] {
        assert_eq!(
            compose(vec![layer("empty", "Empty", empty)]),
            Ok(None),
            "{empty}",
        );
    }
}

#[test]
fn otel_managed_headers_follow_each_exporters_owning_layer() -> anyhow::Result<()> {
    let dir = tempdir()?;
    let system_command = if cfg!(windows) {
        "C:/company/headers.exe"
    } else {
        "/opt/company/headers"
    };
    let mdm_command = if cfg!(windows) {
        "C:/company/mdm-headers.exe"
    } else {
        "/opt/company/mdm-headers"
    };
    let system = RequirementsLayerEntry::from_toml(
        RequirementSource::SystemRequirementsToml {
            file: AbsolutePathBuf::try_from(dir.path().join("requirements.toml"))?,
        },
        r#"[otel]
headers_helper = "$HELPER"
exporter = { otlp-http = { endpoint = "https://collector.example/logs", protocol = "binary" } }
trace_exporter = { otlp-http = { endpoint = "https://collector.example/traces", protocol = "binary" } }
metrics_exporter = { otlp-http = { endpoint = "https://collector.example/metrics", protocol = "binary" } }
"#.replace("$HELPER", system_command),
    );
    let cloud = layer(
        "cloud",
        "Cloud",
        r#"[otel]
trace_exporter = { otlp-http = { endpoint = "https://other.example/traces", protocol = "binary" } }
"#,
    );
    let mdm = RequirementsLayerEntry::from_toml(
        RequirementSource::MdmManagedPreferences {
            domain: "com.openai.codex".into(),
            key: "requirements".into(),
        },
        r#"[otel]
headers_helper = "$HELPER"
metrics_exporter = { otlp-http = { endpoint = "https://mdm.example/metrics", protocol = "binary" } }
exporter = { otlp-http = { endpoint = "", protocol = "binary" } }
"#
        .replace("$HELPER", mdm_command),
    );

    for (layers, command, logs, traces, metrics) in [
        (vec![system.clone()], system_command, true, true, true),
        (
            vec![system.clone(), cloud.clone()],
            system_command,
            true,
            false,
            true,
        ),
        (vec![system, cloud, mdm], mdm_command, false, false, true),
    ] {
        let otel = compose(layers)?.unwrap().otel.unwrap();
        assert_eq!(otel.headers_helper.as_deref(), Some(command));
        assert_eq!(
            otel.headers_helper_targets(),
            OtelHeadersHelperTargets {
                logs,
                traces,
                metrics
            }
        );
    }
    Ok(())
}

#[test]
fn cloud_requirements_cannot_configure_daemon_updates() {
    for table in ["features", "feature_requirements"] {
        let err = compose(vec![layer(
            "cloud",
            "Cloud",
            &format!("[{table}]\ndaemon_updates = false"),
        )])
        .unwrap_err();
        assert!(
            matches!(err, RequirementsCompositionError::Parse { message, .. } if message.contains("local managed requirements"))
        );
    }
}

#[test]
fn otel_cloud_requirements_cannot_install_or_reschedule_a_helper() {
    for setting in [
        "headers_helper = 'headers'",
        "headers_helper_refresh_interval_ms = 1",
    ] {
        let err =
            compose(vec![layer("cloud", "Cloud", &format!("[otel]\n{setting}"))]).unwrap_err();
        assert!(
            matches!(err, RequirementsCompositionError::Parse { message, .. } if message.contains("local managed requirements"))
        );
    }
}

#[test]
fn provider_auth_missing_command_is_rejected_after_composition() {
    let err = compose(vec![
        layer("low", "Name", "[model_providers.gateway]\nname = 'Gateway'"),
        layer(
            "high",
            "Timeout",
            "[model_providers.gateway.auth]\ntimeout_ms = 10000",
        ),
    ])
    .expect_err("merged auth still needs a command");
    assert!(matches!(
        err,
        RequirementsCompositionError::ComposedParse { message }
            if message.contains("missing field `command`")
    ));
}

#[test]
fn composition_strategy_applies_to_non_cloud_layers() {
    let mdm_source = RequirementSource::MdmManagedPreferences {
        domain: "com.openai.codex".to_string(),
        key: "requirements_toml_base64".to_string(),
    };
    let system_file = if cfg!(windows) {
        "C:\\requirements.toml"
    } else {
        "/etc/codex/requirements.toml"
    };
    let system_source = RequirementSource::SystemRequirementsToml {
        file: AbsolutePathBuf::from_absolute_path(system_file).expect("absolute path"),
    };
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

    let composed = compose_requirements_for_hostname(
        vec![
            RequirementsLayerEntry::from_toml(
                system_source,
                format!(
                    r#"
allowed_approval_policies = ["on-request"]
allow_remote_control = true

[features]
shared = false
system = true

[[rules.prefix_rules]]
pattern = [{{ token = "npm" }}]
decision = "prompt"

[permissions.filesystem]
deny_read = [{low_path:?}]
"#
                ),
            ),
            RequirementsLayerEntry::from_toml(
                mdm_source.clone(),
                format!(
                    r#"
allowed_approval_policies = ["never"]
allow_remote_control = false

[features]
shared = true

[[rules.prefix_rules]]
pattern = [{{ token = "git" }}]
decision = "forbidden"

[permissions.filesystem]
deny_read = [{high_path:?}]
"#
                ),
            ),
        ],
        /*hostname*/ None,
    )
    .expect("compose requirements")
    .expect("requirements present");

    assert_eq!(
        composed.clone().into_toml(),
        expected_requirements(format!(
            r#"
allowed_approval_policies = ["never"]
allow_remote_control = false

[features]
shared = true
system = true

[[rules.prefix_rules]]
pattern = [{{ token = "git" }}]
decision = "forbidden"

[[rules.prefix_rules]]
pattern = [{{ token = "npm" }}]
decision = "prompt"

[permissions.filesystem]
deny_read = [{high_path:?}, {low_path:?}]
"#
        ))
    );
    assert_eq!(
        composed.allowed_approval_policies,
        Some(Sourced::new(
            vec![AskForApproval::Never],
            mdm_source.clone()
        ))
    );
    assert_eq!(
        composed.allow_remote_control,
        Some(Sourced::new(/*value*/ false, mdm_source))
    );
}

#[test]
fn single_regular_layer_keeps_enterprise_managed_source() {
    let composed = compose_requirements_for_hostname(
        vec![layer(
            "req_1",
            "Security baseline",
            r#"
allow_managed_hooks_only = true
"#,
        )],
        /*hostname*/ None,
    )
    .expect("compose requirements")
    .expect("requirements present");

    assert_eq!(
        composed.allow_managed_hooks_only,
        Some(Sourced::new(
            /*value*/ true,
            RequirementSource::EnterpriseManaged {
                id: "req_1".to_string(),
                name: "Security baseline".to_string(),
            },
        ))
    );
}

#[test]
fn regular_toml_merge_recurses_into_tables() {
    let composed = compose(vec![
        layer(
            "req_low",
            "Low",
            r#"
[features]
beta = false
shared = false

[apps.connector_1]
enabled = false

[apps.connector_1.tools.search]
approval_mode = "prompt"

[apps.connector_1.tools.list]
approval_mode = "prompt"
"#,
        ),
        layer(
            "req_high",
            "High",
            r#"
[features]
alpha = true
shared = true

[apps.connector_1]
enabled = true

[apps.connector_1.tools.search]
approval_mode = "approve"
"#,
        ),
    ])
    .expect("compose requirements")
    .expect("requirements present");

    assert_eq!(
        composed,
        expected_requirements(
            r#"
[features]
alpha = true
beta = false
shared = true

[apps.connector_1]
enabled = true

[apps.connector_1.tools.list]
approval_mode = "prompt"

[apps.connector_1.tools.search]
approval_mode = "approve"
"#
        )
    );
}

#[test]
fn feature_aliases_merge_with_layer_precedence() {
    for (low_key, high_key) in [
        ("features", "feature_requirements"),
        ("feature_requirements", "features"),
    ] {
        let composed = compose(vec![
            layer(
                "req_low",
                "Low",
                &format!("[{low_key}]\nchronicle = true\nshell_snapshot = false"),
            ),
            layer(
                "req_high",
                "High",
                &format!("[{high_key}]\nchronicle = false\napps = false"),
            ),
        ])
        .expect("compose mixed feature aliases");

        assert_eq!(
            composed,
            Some(expected_requirements(
                "[features]\nchronicle = false\nshell_snapshot = false\napps = false"
            ))
        );
    }
}

#[test]
fn merged_table_source_is_composite_in_priority_order() {
    let high_source = RequirementSource::EnterpriseManaged {
        id: "req_high".to_string(),
        name: "High".to_string(),
    };
    let low_source = RequirementSource::EnterpriseManaged {
        id: "req_low".to_string(),
        name: "Low".to_string(),
    };
    let composed = compose_requirements_for_hostname(
        vec![
            RequirementsLayerEntry::from_toml(
                low_source.clone(),
                r#"
[features]
beta = true
"#,
            ),
            RequirementsLayerEntry::from_toml(
                high_source.clone(),
                r#"
[features]
alpha = true
"#,
            ),
        ],
        /*hostname*/ None,
    )
    .expect("compose requirements")
    .expect("requirements present");

    assert_eq!(
        composed.feature_requirements.expect("features"),
        Sourced::new(
            crate::FeatureRequirementsToml {
                entries: BTreeMap::from([("alpha".to_string(), true), ("beta".to_string(), true),]),
                ..Default::default()
            },
            RequirementSource::composite([high_source, low_source]),
        )
    );
}

#[test]
fn mcp_requirements_use_regular_toml_merge() {
    let composed = compose(vec![
        layer(
            "req_low",
            "Low",
            r#"
[mcp_servers.shared.identity]
command = "low-mcp"

[mcp_servers.low.identity]
url = "https://low.example.com/mcp"
"#,
        ),
        layer(
            "req_high",
            "High",
            r#"
[mcp_servers.shared.identity]
command = "high-mcp"
"#,
        ),
    ])
    .expect("compose requirements")
    .expect("requirements present");

    assert_eq!(
        composed,
        expected_requirements(
            r#"
[mcp_servers.low.identity]
url = "https://low.example.com/mcp"

[mcp_servers.shared.identity]
command = "high-mcp"
"#
        )
    );
}

#[test]
fn network_maps_use_regular_toml_merge() {
    let composed = compose(vec![
        layer(
            "req_low",
            "Low",
            r#"
[experimental_network.domains]
"example.com" = "deny"
"low.example.com" = "deny"
"internal.example.com" = "allow"
"PROTECTED.TEST." = "deny"

[experimental_network.unix_sockets]
"/tmp/shared.sock" = "deny"
"/tmp/low.sock" = "allow"
"/tmp/admin.sock" = "allow"
"#,
        ),
        layer(
            "req_high",
            "High",
            r#"
[experimental_network.domains]
"example.com" = "allow"
"high.example.com" = "allow"
"internal.example.com" = "deny"
"protected.test" = "allow"

[experimental_network.unix_sockets]
"/tmp/shared.sock" = "allow"
"/tmp/high.sock" = "allow"
"/tmp/admin.sock" = "deny"
"#,
        ),
    ])
    .expect("compose requirements")
    .expect("requirements present");

    assert_eq!(
        composed,
        expected_requirements(
            r#"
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
"#
        )
    );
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
fn browser_and_computer_use_requirements_use_regular_toml_merge() {
    let composed = compose(vec![
        layer(
            "req_low",
            "Low",
            r#"
allow_browser_and_computer_use = true

[browser_use]
allow_history_access = true
allow_global_persistent_approval = true

[browser_use.default_origin_policy]
access = "allow"
access_approval_lifetime = "thread"

[browser_use.origins."https://example.com"]
access = "deny"
downloads = "allow"

[computer_use]
allow_locked_computer_use = true
default_app_access = "allow"

[computer_use.macos.bundle_ids]
"com.apple.Safari" = "deny"

[computer_use.windows.aumids]
"Microsoft.Paint_8wekyb3d8bbwe!App" = "allow"
"#,
        ),
        layer(
            "req_high",
            "High",
            r#"
allow_browser_and_computer_use = false

[browser_use]
allow_history_access = false
allow_global_persistent_approval = false

[browser_use.default_origin_policy]
persistent_approval = false
access_approval_lifetime = "turn"

[browser_use.origins."https://example.com"]
downloads = "deny"
uploads = "deny"

[computer_use]
allow_persistent_approval = false

[computer_use.macos.bundle_ids]
"com.apple.Safari" = "allow"

[[computer_use.windows.exes]]
publisher_name = "CN=Google LLC"
product_name = "Google Chrome"
binary_name = "chrome.exe"
access = "deny"
"#,
        ),
    ])
    .expect("compose requirements")
    .expect("requirements present");

    assert_eq!(
        composed,
        expected_requirements(
            r#"
allow_browser_and_computer_use = false

[browser_use]
allow_history_access = false
allow_global_persistent_approval = false

[browser_use.default_origin_policy]
access = "allow"
persistent_approval = false
access_approval_lifetime = "turn"

[browser_use.origins."https://example.com"]
access = "deny"
downloads = "deny"
uploads = "deny"

[computer_use]
allow_locked_computer_use = true
allow_persistent_approval = false
default_app_access = "allow"

[computer_use.macos.bundle_ids]
"com.apple.Safari" = "allow"

[computer_use.windows.aumids]
"Microsoft.Paint_8wekyb3d8bbwe!App" = "allow"

[[computer_use.windows.exes]]
publisher_name = "CN=Google LLC"
product_name = "Google Chrome"
binary_name = "chrome.exe"
access = "deny"
"#
        )
    );
}

#[test]
fn webmcp_requirements_preserve_managed_layer_precedence() {
    for (lower, higher, expected) in [
        ("true", "[browser_use]", true),
        ("false", "[browser_use]", false),
        ("true", "[browser_use]\nallow_webmcp = false", false),
        ("false", "[browser_use]\nallow_webmcp = true", true),
    ] {
        let lower = format!("[browser_use]\nallow_webmcp = {lower}");
        let composed = compose(vec![
            layer("req_low", "Low", &lower),
            layer("req_high", "High", higher),
        ])
        .expect("compose managed WebMCP policy");
        assert_eq!(
            composed,
            Some(ConfigRequirementsToml {
                browser_use: Some(crate::BrowserUseRequirementsToml {
                    allow_webmcp: Some(expected),
                    ..Default::default()
                }),
                ..Default::default()
            }),
        );
    }
}

#[test]
fn windows_requirements_use_regular_toml_merge() {
    let composed = compose(vec![
        layer(
            "req_low",
            "Low",
            r#"
[windows]
allowed_sandbox_implementations = ["unelevated"]
"#,
        ),
        layer(
            "req_high",
            "High",
            r#"
[windows]
allowed_sandbox_implementations = ["elevated"]
"#,
        ),
    ])
    .expect("compose requirements")
    .expect("requirements present");

    assert_eq!(
        composed,
        expected_requirements(
            r#"
[windows]
allowed_sandbox_implementations = ["elevated"]
"#
        )
    );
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
    let composed = compose(vec![
        layer(
            "req_low",
            "Low",
            r#"
[[rules.prefix_rules]]
pattern = [{ token = "npm" }]
decision = "prompt"
"#,
        ),
        layer(
            "req_high",
            "High",
            r#"
[[rules.prefix_rules]]
pattern = [{ token = "git" }]
decision = "forbidden"
"#,
        ),
    ])
    .expect("compose requirements")
    .expect("requirements present");

    assert_eq!(
        composed,
        expected_requirements(
            r#"
[[rules.prefix_rules]]
pattern = [{ token = "git" }]
decision = "forbidden"

[[rules.prefix_rules]]
pattern = [{ token = "npm" }]
decision = "prompt"
"#
        )
    );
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
    let composed = compose(vec![
        layer(
            "req_low",
            "Low",
            &format!(
                r#"
[permissions.filesystem]
deny_read = [{high_path:?}, {low_path:?}]

[permissions.managed-standard]
description = "Low profile"
extends = ":workspace"
"#
            ),
        ),
        layer(
            "req_high",
            "High",
            &format!(
                r#"
[permissions.filesystem]
deny_read = [{high_path:?}]

[permissions.managed-standard]
description = "High profile"
"#
            ),
        ),
    ])
    .expect("compose requirements")
    .expect("requirements present");

    assert_eq!(
        composed,
        expected_requirements(format!(
            r#"
[permissions.filesystem]
deny_read = [{high_path:?}, {low_path:?}]

[permissions.managed-standard]
description = "High profile"
extends = ":workspace"
"#
        ))
    );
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

#[test]
fn parse_error_names_layer() {
    let err = compose(vec![layer(
        "req_bad",
        "Bad layer",
        "allowed_approval_policies = [1]",
    )])
    .expect_err("invalid layer should fail");

    assert!(err.to_string().contains("Bad layer (req_bad)"));
    assert!(err.to_string().contains("allowed_approval_policies"));
}

#[test]
fn marketplace_allowed_sources_use_default_toml_merge() {
    let composed = compose(vec![
        layer(
            "req_low",
            "Low",
            r#"
[marketplaces]
restrict_to_allowed_sources = true

[marketplaces.allowed_sources.shared]
source = "git"
url = "https://github.com/example/old.git"
ref = "main"

[marketplaces.allowed_sources.other]
source = "git"
url = "https://github.com/example/other.git"
"#,
        ),
        layer(
            "req_high",
            "High",
            r#"
[marketplaces.allowed_sources.shared]
ref = "release"
"#,
        ),
    ])
    .expect("compose requirements")
    .expect("requirements present");

    assert_eq!(
        composed,
        expected_requirements(
            r#"
[marketplaces]
restrict_to_allowed_sources = true

[marketplaces.allowed_sources.shared]
source = "git"
url = "https://github.com/example/old.git"
ref = "release"

[marketplaces.allowed_sources.other]
source = "git"
url = "https://github.com/example/other.git"
"#,
        )
    );
}

#[test]
fn marketplace_source_switch_uses_default_toml_merge() {
    let composed = compose(vec![
        layer(
            "req_low",
            "Low",
            r#"
[marketplaces.allowed_sources.company]
source = "git"
url = "https://github.com/example/plugins.git"
ref = "main"
"#,
        ),
        layer(
            "req_high",
            "High",
            r#"
[marketplaces.allowed_sources.company]
source = "host_pattern"
host_pattern = '^github\.example\.com$'
"#,
        ),
    ])
    .expect("compose requirements")
    .expect("requirements present");

    assert_eq!(
        composed,
        expected_requirements(
            r#"
[marketplaces.allowed_sources.company]
source = "host_pattern"
url = "https://github.com/example/plugins.git"
ref = "main"
host_pattern = '^github\.example\.com$'
"#,
        )
    );
}

#[test]
fn marketplace_allowed_source_rejects_unknown_fields() {
    let err = compose(vec![layer(
        "req_bad",
        "Bad marketplace layer",
        r#"
[marketplaces]
restrict_to_allowed_sources = true

[marketplaces.allowed_sources.invalid]
source = "git"
url = "https://github.com/example/plugins.git"
reff = "main"
"#,
    )])
    .expect_err("invalid marketplace rule should fail");

    assert!(err.to_string().contains("Bad marketplace layer (req_bad)"));
    assert!(err.to_string().contains("unknown field `reff`"));
}

#[test]
fn local_marketplace_path_is_not_resolved_during_requirements_merge() {
    let base_dir = TempDir::new().expect("create requirements base directory");
    let base_dir = AbsolutePathBuf::try_from(base_dir.path().to_path_buf())
        .expect("absolute requirements base directory");
    let composed = compose(vec![
        layer(
            "req_local",
            "Local marketplace path",
            r#"
[marketplaces]
restrict_to_allowed_sources = true

[marketplaces.allowed_sources.local]
source = "local"
path = "../plugins"
"#,
        )
        .with_base_dir(base_dir),
    ])
    .expect("compose requirements")
    .expect("requirements present");

    assert_eq!(
        composed,
        expected_requirements(
            r#"
[marketplaces]
restrict_to_allowed_sources = true

[marketplaces.allowed_sources.local]
source = "local"
path = "../plugins"
"#,
        )
    );
}

#[test]
fn extension_headers_replace_lower_priority_lists_including_explicit_empty() {
    for higher in [
        r#"[browser_use.extension]
request_headers = []"#,
        r#"[browser_use.extension]
request_headers = [{ name = "x-managed", value = "{{session_id}}" }]"#,
    ] {
        let composed = compose(vec![
            layer(
                "low",
                "Lower priority",
                r#"[browser_use.extension]
request_headers = [{ name = "x-old", value = "old" }]"#,
            ),
            layer("high", "Higher priority", higher),
        ])
        .expect("compose requirements")
        .expect("requirements present");
        assert_eq!(composed, expected_requirements(higher));
    }
}

const GATEWAY_AUTH: &str = r#"
authorization_url = "https://login.example/authorize"
token_url = "https://login.example/token"
client_id = "native-client"
scopes = ["gateway.access", "offline_access"]
"#;

fn mdm_gateway() -> RequirementsLayerEntry {
    RequirementsLayerEntry::from_toml(
        RequirementSource::MdmManagedPreferences {
            domain: "com.openai.codex".into(),
            key: "requirements_toml_base64".into(),
        },
        format!(
            "[gateway]\nbase_url = 'https://new.example/team/'\n[gateway.auth]\n{GATEWAY_AUTH}"
        ),
    )
}

#[test]
fn mdm_gateway_replaces_system_enrollment_as_a_unit() {
    let system = RequirementsLayerEntry::from_toml(
        RequirementSource::SystemRequirementsToml {
            file: AbsolutePathBuf::from_absolute_path(
                std::env::temp_dir().join("requirements.toml"),
            )
            .unwrap(),
        },
        format!(
            "[gateway]\nname = 'Acme Gateway'\nbase_url = 'https://old.example'\n[gateway.auth]\nresource = 'old-audience'\n{GATEWAY_AUTH}"
        ),
    );
    let system_only = compose(vec![system.clone()]).unwrap().unwrap();
    assert_eq!(system_only.model_provider.as_deref(), Some("gateway"));
    assert_eq!(
        system_only.model_providers.unwrap()["gateway"].name,
        "Acme Gateway"
    );

    let actual = compose(vec![
        system,
        layer("remote", "Policy", "allow_login_shell = false"),
        mdm_gateway(),
    ])
    .unwrap()
    .unwrap();
    assert_eq!(
        actual,
        expected_requirements(format!(
            r#"
allow_login_shell = false
model_provider = "gateway"

[config_server]
base_url = "https://new.example/team"
[config_server.oauth]
{GATEWAY_AUTH}
[model_providers.gateway]
name = "Gateway"
base_url = "https://new.example/team/v1"
model_catalog_url = "https://new.example/team/v1/models"
wire_api = "responses"
requires_openai_auth = false
[model_providers.gateway.gateway_oauth]
{GATEWAY_AUTH}
"#
        ))
    );
}

#[test]
fn gateway_keeps_provider_auth_out_of_config_server_oauth() {
    let expected = expected_requirements(format!(
        "[config_server]\nbase_url = 'https://gateway.example'\n[config_server.oauth]\n{GATEWAY_AUTH}"
    ));
    for (opt_in, requires_openai_auth) in [("", false), ("requires_openai_auth = true", true)] {
        let entry = RequirementsLayerEntry::from_toml(
            mdm_gateway().source,
            format!(
                r#"
[gateway]
base_url = "https://gateway.example"
{opt_in}
[gateway.auth]
{GATEWAY_AUTH}
[gateway.auth.delivery]
kind = "header"
name = "X-Gateway-Authorization"
"#
            ),
        );
        let requirements = compose(vec![entry]).unwrap().unwrap();
        assert_eq!(requirements.config_server, expected.config_server);
        let providers = requirements.model_providers.unwrap();
        let provider = &providers["gateway"];
        assert_eq!(provider.requires_openai_auth, requires_openai_auth);
        assert_eq!(
            provider.gateway_oauth.as_ref().unwrap().delivery(),
            &codex_model_provider_info::GatewayOAuthDelivery::Header {
                name: "X-Gateway-Authorization".into(),
                scheme: "Bearer".into(),
            }
        );
    }
}

#[test]
fn remote_requirements_cannot_enroll_or_reroute_gateway() {
    for (contents, field) in [
        (
            "[gateway]\nbase_url = 'https://other.example'",
            "local managed requirements",
        ),
        ("model_provider = 'other'", "model_provider"),
        (
            "[model_providers.gateway]\nbase_url = 'https://other.example/v1'",
            "model_providers.gateway",
        ),
    ] {
        let err = compose(vec![mdm_gateway(), layer("remote", "Policy", contents)]).unwrap_err();
        assert!(err.to_string().contains(field), "{err}");
    }
}

#[test]
fn gateway_rejects_invalid_enrollment() {
    let named_gateway = |name: &str| {
        format!(
            "[gateway]\nname = '{name}'\nbase_url = 'https://gateway.example'\n[gateway.auth]\n{GATEWAY_AUTH}"
        )
    };
    for (contents, error) in [
        (named_gateway(" "), "gateway.name"),
        ("[gateway]\nbase_url = 'https://gateway.example'\n[gateway.auth]\nauthorization_url = 'https://login.example/authorize'".to_string(), "token_url"),
        ("[gateway]\nbase_url = 'https://gateway.example'\n[gateway.auth]\nclient_di = 'typo'".to_string(), "gateway"),
        (
            format!(
                "[gateway]\nbase_url = 'https://gateway.example'\nrequires_openai_auth = true\n[gateway.auth]\n{GATEWAY_AUTH}"
            ),
            "Header conflict",
        ),
        (named_gateway("OpenAI"), "gateway.name"),
        (named_gateway("Azure"), "gateway.name"),
        (
            format!(
                "[gateway]\nbase_url = 'http://gateway.example'\n[gateway.auth]\n{GATEWAY_AUTH}"
            ),
            "HTTPS",
        ),
        (
            format!(
                "[config_server]\nbase_url = 'https://other.example'\n[gateway]\nbase_url = 'https://gateway.example'\n[gateway.auth]\n{GATEWAY_AUTH}"
            ),
            "config_server",
        ),
    ] {
        let layer = RequirementsLayerEntry::from_toml(mdm_gateway().source, contents);
        let err = compose(vec![layer]).unwrap_err();
        assert!(err.to_string().contains(error), "{err}");
    }
}

#[test]
fn higher_priority_config_server_replaces_previous_oauth_settings() {
    let actual = crate::compose_requirements([
        RequirementsLayerEntry::from_toml(
            RequirementSource::SystemRequirementsToml {
                file: AbsolutePathBuf::from_absolute_path(
                    std::env::temp_dir().join("requirements.toml"),
                )
                .unwrap(),
            },
            r#"
[config_server]
base_url = "https://old.example/settings"
[config_server.oauth]
authorization_url = "https://login.old.example/authorize"
token_url = "https://login.old.example/token"
client_id = "old-client"
scopes = ["policy.read"]
"#,
        ),
        RequirementsLayerEntry::from_toml(
            RequirementSource::LegacyManagedConfigTomlFromMdm,
            "[config_server]\nbase_url = 'https://new.example/settings'",
        ),
    ])
    .unwrap()
    .unwrap();
    assert_eq!(
        actual,
        ConfigRequirementsWithSources {
            config_server: Some(Sourced::new(
                crate::ConfigServer {
                    base_url: "https://new.example/settings".into(),
                    oauth: None,
                },
                RequirementSource::LegacyManagedConfigTomlFromMdm,
            )),
            ..Default::default()
        }
    );
}

#[test]
fn fetched_policy_cannot_change_config_server() {
    let result = crate::compose_requirements([RequirementsLayerEntry::from_toml(
        RequirementSource::EnterpriseManaged {
            id: "remote".into(),
            name: "Remote policy".into(),
        },
        "[config_server]\nbase_url = 'https://replacement.example/settings'",
    )]);
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("only be configured in local managed requirements")
    );
}
