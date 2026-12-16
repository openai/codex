use std::path::Path;
use std::process::Command;
use std::process::Output;

use anyhow::Context;
use anyhow::Result;
use app_test_support::ChatGptAuthFixture;
use app_test_support::write_chatgpt_auth;
use codex_config::ConfigLoadOptions;
use codex_config::types::AuthCredentialsStoreMode;
use codex_core::config::load_config_toml_with_layer_stack;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_cargo_bin::cargo_bin;
use pretty_assertions::assert_eq;
#[cfg(target_os = "linux")]
use pretty_assertions::assert_ne;
use serde_json::Value;
use serde_json::json;
use tempfile::TempDir;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::header;
use wiremock::matchers::method;
use wiremock::matchers::path;

const CLOUD_MANAGED_PERMISSION_PROFILE_REQUIREMENTS: &str = r#"
default_permissions = "managed-cloud"

[allowed_permission_profiles]
managed-cloud = true

[permissions.managed-cloud]
extends = ":workspace"

[permissions.managed-cloud.network]
enabled = true
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sandbox_fetches_and_enforces_cloud_managed_permission_profile() -> Result<()> {
    let requirements = json!({"enterprise_managed": [{
        "id": "req-managed-cloud", "name": "Managed permissions",
        "contents": CLOUD_MANAGED_PERMISSION_PROFILE_REQUIREMENTS,
    }]});
    let Some(codex_home) = run_cloud_sandbox(
        &["-P", "managed-cloud", "--include-managed-config"],
        json!({"requirements_toml": requirements}),
    )
    .await?
    else {
        return Ok(());
    };
    let cache: Value = serde_json::from_slice(&std::fs::read(
        codex_home.path().join("cloud-config-bundle-cache.json"),
    )?)?;
    let payload = &cache["signed_payload"];
    assert_eq!(payload["chatgpt_user_id"], "user-123");
    assert_eq!(payload["account_id"], "workspace-123");
    assert_eq!(payload["bundle"]["requirements_toml"], requirements);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sandbox_loads_cloud_provider_for_cua_style_invocation() -> Result<()> {
    run_cloud_sandbox(
        &[
            "-c",
            "model_provider='cloud-provider'",
            "-c",
            "default_permissions='cua'",
            "-c",
            "permissions.cua={extends=':workspace',network={enabled=true}}",
            "-c",
            "approval_policy='never'",
        ],
        json!({"config_toml": {"enterprise_managed": [{
            "id": "cloud-provider", "name": "Cloud provider",
            "contents": "[model_providers.cloud-provider]\nname = 'Cloud provider'\nwire_api = 'responses'",
        }]}}),
    )
    .await?;
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn credential_masking_keeps_files_unchanged_without_file_opt_in() -> Result<()> {
    let dir = TempDir::new()?;
    let file = dir.path().join("token");
    let token = concat!("ghp_", "abcdefghijklmnopqrstuvwxyz0123456789");
    std::fs::write(&file, token)?;

    let policy = format!(
        r#"{CLOUD_MANAGED_PERMISSION_PROFILE_REQUIREMENTS}
[features]
network_proxy = true
credential_masking = true
"#
    );
    let bundle = json!({"requirements_toml": {"enterprise_managed": [{
        "id": "file-policy", "name": "File policy", "contents": policy,
    }]}});
    let read = r#"printf '%s\n' "$GH_TOKEN"; cat "$1""#;
    let Some((_, output)) = run_cloud_sandbox_command(
        &cargo_bin("codex")?,
        &["-P", "managed-cloud", "--include-managed-config"],
        bundle,
        |cmd| {
            cmd.env("GH_TOKEN", token)
                .env_remove("GH_HOST")
                .args(["/bin/sh", "-c", read, "sh"])
                .arg(&file);
        },
    )
    .await?
    else {
        return Ok(());
    };
    if !output.status.success() {
        eprintln!("skipping credential file assertions: nested bubblewrap is unavailable");
        return Ok(());
    }
    let stdout = String::from_utf8(output.stdout)?;
    let (env_token, file_token) = stdout.split_once('\n').context("missing child output")?;
    assert!(env_token.starts_with("ghp_"));
    assert_ne!(env_token, token);
    assert_eq!(file_token, token);
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sandbox_masks_a_credential_file_read_by_path_and_redirected_stdin() -> Result<()> {
    // Projection enumerates siblings along this path. Shared /tmp can exceed its limit.
    let dir = match std::env::var_os("CODEX_TEST_REQUIRED_CREDENTIAL_PROJECTION_PARENT") {
        Some(parent) => TempDir::new_in(parent)?,
        None => TempDir::new_in("/var/tmp").or_else(|_| TempDir::new())?,
    };
    let file = dir.path().canonicalize()?.join("token");
    let token = b"synthetic-credential-for-redirects\n";
    std::fs::write(&file, token)?;
    let stdin = std::fs::File::open(&file)?;
    let log = dir.path().join("output.log");
    let stdout = std::fs::File::create(&log)?;
    let policy = format!(
        r#"
[features]
credential_masking = true
network_proxy = true

[permissions.base]
extends = ":read-only"

[permissions.base.network]
enabled = true

[permissions.base.credentials]
mask_files = true
files = [{{ path = {file:?}, url_prefixes = ["https://api.example/"] }}]
"#
    );
    let bundle = json!({
        "config_toml": {"enterprise_managed": [{
            "id": "build", "name": "Build profile",
            "contents": "[permissions.build]\nextends = 'base'",
        }]},
        "requirements_toml": {"enterprise_managed": [{
            "id": "file-policy", "name": "File policy", "contents": policy,
        }]},
    });
    // The helper starts without Bazel's runfiles environment. Give it the
    // same adjacent bwrap executable it can discover in a local build.
    let codex = if std::env::var_os("CARGO_BIN_EXE_bwrap").is_some() {
        for name in ["codex", "bwrap"] {
            codex_utils_cargo_bin::copy_executable(&cargo_bin(name)?, &dir.path().join(name))?;
        }
        dir.path().join("codex")
    } else {
        cargo_bin("codex")?
    };
    let Some((_, output)) = run_cloud_sandbox_command(
        &codex,
        &["-P", "build", "--include-managed-config"],
        bundle,
        |cmd| {
            let script =
                r#"test -p /proc/self/fd/0 && test -p /proc/self/fd/1 && cmp - "$1" && cat "$1""#;
            cmd.stdin(stdin)
                .stdout(stdout)
                .args(["/bin/sh", "-c", script, "sh"])
                .arg(&file);
        },
    )
    .await?
    else {
        return Ok(());
    };
    if !output.status.success() {
        eprintln!("skipping credential file assertions: nested bubblewrap is unavailable");
        return Ok(());
    }
    let masked = std::fs::read(log)?;
    assert_eq!(masked.len(), token.len());
    assert_eq!(masked.last(), Some(&b'\n'));
    assert!(
        masked[..masked.len() - 1]
            .iter()
            .all(u8::is_ascii_alphanumeric)
    );
    assert_eq!(std::fs::read(file)?.as_slice(), token);
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn conflicting_file_rules_do_not_append_a_diagnostic_to_the_credential() -> Result<()> {
    let home = TempDir::new()?;
    let file = home.path().join("token");
    let token = b"synthetic-credential\n";
    std::fs::write(&file, token)?;
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            r#"
[features]
credential_masking = true
[permissions.build]
extends = ":read-only"
[permissions.build.credentials]
mask_files = true
files = [
    {{ path = {file:?}, url_prefixes = ["https://one.example/"] }},
    {{ path = {file:?}, url_prefixes = ["https://two.example/"] }},
]
"#
        ),
    )?;
    let mut cli = Command::new(cargo_bin("codex")?);
    cli.current_dir(home.path())
        .env("CODEX_HOME", home.path())
        .args(["sandbox", "-P", "build", "--", "true"]);
    let output = cli.output()?;
    assert!(!output.status.success());
    assert!(String::from_utf8(output.stderr)?.contains("conflicting credential rules"));

    let stderr = std::fs::OpenOptions::new().append(true).open(&file)?;
    assert!(!cli.stderr(stderr).output()?.status.success());
    assert_eq!(std::fs::read(file)?.as_slice(), token);
    Ok(())
}

async fn run_cloud_sandbox(args: &[&str], bundle: Value) -> Result<Option<TempDir>> {
    let codex = cargo_bin("codex")?;
    let Some((home, output)) = run_cloud_sandbox_command(&codex, args, bundle, |cmd| {
        cmd.arg(&codex).arg("--version");
    })
    .await?
    else {
        return Ok(None);
    };
    if output.status.success() {
        assert!(
            String::from_utf8(output.stdout)?.starts_with("codex"),
            "expected the sandboxed Codex version command to run",
        );
    }
    Ok(Some(home))
}

async fn run_cloud_sandbox_command(
    codex: &Path,
    args: &[&str],
    bundle: Value,
    child: impl FnOnce(&mut Command),
) -> Result<Option<(TempDir, Output)>> {
    let server = MockServer::start().await;
    let chatgpt_base_url = format!("{}/backend-api", server.uri());
    let codex_home = TempDir::new()?;
    std::fs::write(
        codex_home.path().join("config.toml"),
        format!(
            "cli_auth_credentials_store = \"file\"\nchatgpt_base_url = \"{chatgpt_base_url}\"\n",
        ),
    )?;
    let bootstrap_config = load_config_toml_with_layer_stack(
        codex_home.path(),
        Some(&AbsolutePathBuf::from_absolute_path(codex_home.path())?),
        vec![
            (
                "cli_auth_credentials_store".to_string(),
                toml::Value::String("file".to_string()),
            ),
            (
                "chatgpt_base_url".to_string(),
                toml::Value::String(chatgpt_base_url.clone()),
            ),
        ],
        ConfigLoadOptions::default(),
    )
    .await?;
    if bootstrap_config.config_toml.cli_auth_credentials_store
        != Some(AuthCredentialsStoreMode::File)
        || bootstrap_config.config_toml.chatgpt_base_url.as_deref()
            != Some(chatgpt_base_url.as_str())
    {
        eprintln!(
            "skipping cloud-managed sandbox subprocess: host-managed authentication or backend routing prevents isolated mock credentials"
        );
        return Ok(None);
    }

    write_chatgpt_auth(
        codex_home.path(),
        ChatGptAuthFixture::new("chatgpt-token")
            .account_id("workspace-123")
            .chatgpt_account_id("workspace-123")
            .chatgpt_user_id("user-123")
            .plan_type("enterprise"),
        AuthCredentialsStoreMode::File,
    )?;
    Mock::given(method("GET"))
        .and(path("/backend-api/wham/config/bundle"))
        .and(header("authorization", "Bearer chatgpt-token"))
        .and(header("chatgpt-account-id", "workspace-123"))
        .respond_with(ResponseTemplate::new(200).set_body_json(bundle))
        .expect(1)
        .mount(&server)
        .await;

    let chatgpt_base_url_override = format!("chatgpt_base_url=\"{chatgpt_base_url}\"");
    let mut cli = Command::new(codex);
    cli.current_dir(codex_home.path())
        .env("CODEX_HOME", codex_home.path())
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("no_proxy", "127.0.0.1,localhost")
        .env_remove("CODEX_ACCESS_TOKEN")
        .env_remove("OPENAI_API_KEY")
        .env_remove("OPENAI_FEDERATION_RULE_ID")
        .env_remove("OPENAI_IDENTITY_TOKEN_FILE")
        .env_remove("OPENAI_WORKLOAD_IDENTITY_CONTEXT")
        .args(["-c", "cli_auth_credentials_store=\"file\""])
        .args(["-c", chatgpt_base_url_override.as_str()])
        .arg("sandbox")
        .args(args)
        .arg("--");
    child(&mut cli);
    let output = cli.output()?;
    let cloud_bundle_request_paths: Vec<_> = server
        .received_requests()
        .await
        .context("failed to read mock cloud configuration requests")?
        .into_iter()
        .map(|request| request.url.path().to_string())
        .collect();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let nested_sandbox_unavailable = (cfg!(target_os = "macos")
        && output.status.code() == Some(71)
        && stderr.contains("sandbox-exec: sandbox_apply: Operation not permitted"))
        || (cfg!(target_os = "linux")
            && stderr.contains("bwrap: Failed to make / slave: Permission denied"));

    assert!(
        output.status.success() || nested_sandbox_unavailable,
        "cloud-managed sandbox profile was not enforced: status={:?}; stdout={}; stderr={}; cloud bundle requests={cloud_bundle_request_paths:?}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        stderr,
    );
    server.verify().await;
    Ok(Some((codex_home, output)))
}
