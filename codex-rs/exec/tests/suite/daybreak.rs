use anyhow::Context;
use core_test_support::responses;
use core_test_support::test_codex_exec::TestCodexExecBuilder;
use core_test_support::test_codex_exec::test_codex_exec;
use predicates::prelude::*;
use pretty_assertions::assert_eq;
use serde_json::json;

fn started_thread(output: std::process::Output) -> anyhow::Result<String> {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)?
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|event| event["type"] == "thread.started")
        .and_then(|event| event["thread_id"].as_str().map(str::to_owned))
        .context("exec should report its thread ID")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exec_resolves_daybreak_for_api_keys_and_allows_an_off_override() -> anyhow::Result<()> {
    let (test, server) = configured_daybreak_exec().await?;
    std::fs::remove_file(test.home_path().join("auth.json"))?;
    for (args, expected) in [
        (vec![], Some("daybreak_blue")),
        (vec!["-c", "daybreak=false"], Some("standard")),
        (vec!["-m", "unlisted-model"], None),
        (
            vec![
                "-c",
                "daybreak=false",
                "-c",
                "features.api_key_cyber_access_programs=false",
            ],
            None,
        ),
    ] {
        let response =
            responses::mount_sse_once(&server, responses::sse_completed("response")).await;
        test.cmd_with_server(&server)
            .env_remove("CODEX_ACCESS_TOKEN")
            .arg("--skip-git-repo-check")
            .args(args)
            .arg("hello")
            .assert()
            .success();
        assert_eq!(
            response.single_request().body_json().get("access_programs"),
            expected.map(|program| json!({"cyber": program})).as_ref()
        );
    }
    let response = responses::mount_sse_once(&server, responses::sse_completed("unexpected")).await;
    test.cmd_with_server(&server)
        .env_remove("CODEX_ACCESS_TOKEN")
        .args([
            "--skip-git-repo-check",
            "-c",
            "features.api_key_cyber_access_programs=false",
            "hello",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "Cyber access programs are disabled for this API-key session.",
        ));
    assert!(response.requests().is_empty());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exec_rejects_daybreak_for_non_openai_provider() -> anyhow::Result<()> {
    let test = test_codex_exec();
    let server = responses::start_mock_server().await;
    std::fs::write(
        test.home_path().join("config.toml"),
        "daybreak = true\nfeatures.cli_daybreak = true\n",
    )?;
    let response = responses::mount_sse_once(&server, responses::sse_completed("response")).await;

    test.cmd_with_server(&server)
        .env_remove("CODEX_ACCESS_TOKEN")
        .args([
            "--oss",
            "--local-provider",
            "ollama",
            "--skip-git-repo-check",
            "hello",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "Daybreak requires the OpenAI model provider",
        ));
    assert!(response.requests().is_empty());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exec_custom_provider_daybreak_uses_capability() -> anyhow::Result<()> {
    let (test, server) = configured_daybreak_exec().await?;
    std::fs::remove_file(test.home_path().join("auth.json"))?;
    let config_path = test.home_path().join("config.toml");
    let config = std::fs::read_to_string(&config_path)?;
    for capability in [None, Some(false), Some(true)] {
        let capability_config = capability
            .map(|value| format!("capabilities.cyber_access_programs = {value}\n"))
            .unwrap_or_default();
        std::fs::write(
            &config_path,
            format!(
                "{config}model_provider = 'proxy'\n[model_providers.proxy]\nname = 'Proxy'\nbase_url = '{}'\nwire_api = 'responses'\nrequires_openai_auth = true\n{capability_config}",
                server.uri()
            ),
        )?;
        for (enabled, expected) in [(true, "daybreak_blue"), (false, "standard")] {
            let rejected = enabled && capability != Some(true);
            let previous_requests = responses::received_responses_requests(&server).await.len();
            let response = if rejected {
                None
            } else {
                Some(responses::mount_sse_once(&server, responses::sse_completed("response")).await)
            };
            let assertion = test
                .cmd_with_server(&server)
                .env_remove("CODEX_ACCESS_TOKEN")
                .args([
                    "--skip-git-repo-check",
                    "-c",
                    &format!("daybreak={enabled}"),
                    "hello",
                ])
                .assert();
            if rejected {
                assertion.failure().stderr(predicate::str::contains(
                    "Daybreak requires a model provider with Cyber access program support",
                ));
                assert_eq!(
                    responses::received_responses_requests(&server).await.len(),
                    previous_requests
                );
            } else {
                assertion.success();
                assert_eq!(
                    response
                        .expect("successful turn response")
                        .single_request()
                        .body_json()
                        .get("access_programs"),
                    (capability == Some(true))
                        .then(|| json!({"cyber": expected}))
                        .as_ref()
                );
            }
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exec_command_auth_selects_daybreak_without_openai_sign_in() -> anyhow::Result<()> {
    let (test, server) = configured_daybreak_exec().await?;
    std::fs::remove_file(test.home_path().join("auth.json"))?;
    let config_path = test.home_path().join("config.toml");
    let config = std::fs::read_to_string(&config_path)?;
    let auth = if cfg!(windows) {
        "auth = { command = 'cmd.exe', args = ['/D', '/C', 'echo', 'proxy-token'] }"
    } else {
        "auth = { command = 'echo', args = ['proxy-token'] }"
    };
    std::fs::write(
        config_path,
        format!(
            "{config}model_provider = 'proxy'\n[model_providers.proxy]\nname = 'Proxy'\nbase_url = '{}'\nwire_api = 'responses'\ncapabilities.cyber_access_programs = true\n{auth}\n",
            server.uri()
        ),
    )?;

    std::fs::create_dir(test.cwd_path().join(".git"))?;
    std::fs::create_dir(test.cwd_path().join(".codex"))?;
    let command = || {
        let mut cmd = test.cmd_with_server(&server);
        cmd.env_remove("CODEX_API_KEY")
            .env_remove("OPENAI_API_KEY")
            .env_remove("CODEX_ACCESS_TOKEN")
            .args(["--skip-git-repo-check", "--json"]);
        cmd
    };
    for (enabled, expected) in [(true, "daybreak_blue"), (false, "standard")] {
        let response =
            responses::mount_sse_once(&server, responses::sse_completed("response")).await;
        let args = ["--trust", "-c", &format!("daybreak={enabled}"), "hello"];
        let thread_id = started_thread(command().args(args).output()?)?;
        let request = response.single_request();
        let auth = request.header("authorization");
        assert_eq!(auth.as_deref(), Some("Bearer proxy-token"));
        assert_eq!(
            request.body_json()["access_programs"],
            json!({"cyber": expected})
        );

        if !enabled {
            // The saved project opts out, while the directory invoking resume still forwards.
            std::fs::write(
                test.cwd_path().join(".codex/config.toml"),
                "features.api_key_cyber_access_programs = false\n",
            )?;
            let caller = tempfile::tempdir()?;
            let resumed =
                responses::mount_sse_once(&server, responses::sse_completed("resumed")).await;
            command()
                .current_dir(caller.path())
                .args(["resume", &thread_id, "continue"])
                .assert()
                .success();
            let body = resumed.single_request().body_json();
            assert_eq!(body.get("access_programs"), None);
        }
    }
    Ok(())
}

async fn configured_daybreak_exec() -> anyhow::Result<(TestCodexExecBuilder, wiremock::MockServer)>
{
    let test = test_codex_exec();
    let server = responses::start_mock_server().await;
    let token = concat!(
        "eyJhbGciOiJub25lIiwidHlwIjoiSldUIn0.",
        "eyJodHRwczovL2FwaS5vcGVuYWkuY29tL2F1dGgiOnsiY2hhdGdwdF9wbGFuX3R5cGUiOiJlbnRlcnByaXNlIiwiY2hhdGdwdF9hY2NvdW50X2lkIjoid29ya3NwYWNlIn19.",
        "c2lnbmF0dXJl",
    );
    std::fs::write(
        test.home_path().join("auth.json"),
        serde_json::to_vec(&json!({
            "auth_mode": "chatgpt",
            "tokens": {"id_token": token, "access_token": "test-token",
                       "refresh_token": "refresh-token", "account_id": "workspace"},
            "last_refresh": "2099-01-01T00:00:00Z"
        }))?,
    )?;
    let catalog = test.home_path().join("catalog.json");
    std::fs::write(
        &catalog,
        serde_json::to_vec(&json!({"models": [{
            "slug": "gpt-test", "display_name": "Test", "base_instructions": "Test instructions", "supported_reasoning_levels": [],
            "shell_type": "disabled", "visibility": "list", "supported_in_api": true,
            "priority": 0, "support_verbosity": false,
            "truncation_policy": {"mode": "tokens", "limit": 10000},
            "experimental_supported_tools": [],
            "available_access_programs": {"cyber": ["standard", "daybreak_red", "daybreak_blue"]}
        }]}))?,
    )?;
    std::fs::write(
        test.home_path().join("config.toml"),
        format!(
            "cli_auth_credentials_store = 'file'\nchatgpt_base_url = '{}/backend-api'\nmodel_catalog_json = '{}'\nmodel = 'gpt-test'\ndaybreak = true\nfeatures.cli_daybreak = true\n",
            server.uri(),
            catalog.display()
        ),
    )?;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/backend-api/wham/config/bundle"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
            "config_toml": {"enterprise_managed": []}
        })))
        .mount(&server)
        .await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/backend-api/wham/accounts/check"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
            "accounts": [{"id": "workspace", "workspace_backend_origin": "https://chatgpt.com",
                "account_routing_override": "NO_CONSTRAINT"}]
        })))
        .mount(&server)
        .await;
    Ok((test, server))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exec_resumes_and_forks_the_saved_daybreak_choice() -> anyhow::Result<()> {
    let (test, server) = configured_daybreak_exec().await?;
    let response = responses::mount_sse_once(&server, responses::sse_completed("started")).await;
    let output = test
        .cmd_with_server(&server)
        .env_remove("CODEX_ACCESS_TOKEN")
        .env_remove("CODEX_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .args(["--skip-git-repo-check", "--json", "hello"])
        .output()?;
    let thread_id = started_thread(output)?;
    assert_eq!(
        response.single_request().body_json()["access_programs"],
        json!({"cyber": "daybreak_blue"})
    );

    // The saved choice wins over a changed default; a CLI override affects only its invocation.
    std::fs::write(
        test.home_path().join("config.toml"),
        format!(
            "cli_auth_credentials_store = 'file'\nchatgpt_base_url = '{}/backend-api'\nmodel_catalog_json = '{}'\nmodel = 'gpt-test'\nfeatures.cli_daybreak = true\n",
            server.uri(),
            test.home_path().join("catalog.json").display()
        ),
    )?;
    for (args, expected) in [
        (
            vec![
                "-c",
                "daybreak=false",
                "resume",
                thread_id.as_str(),
                "continue",
            ],
            Some("standard"),
        ),
        (
            vec!["resume", thread_id.as_str(), "continue"],
            Some("daybreak_blue"),
        ),
        (
            vec!["fork", thread_id.as_str(), "continue"],
            Some("daybreak_blue"),
        ),
        (
            vec![
                "-c",
                "features.cli_daybreak=false",
                "--ephemeral",
                "fork",
                thread_id.as_str(),
                "continue",
            ],
            None,
        ),
        (
            vec![
                "--ephemeral",
                "-c",
                "daybreak=false",
                "fork",
                thread_id.as_str(),
                "continue",
            ],
            Some("standard"),
        ),
    ] {
        let response =
            responses::mount_sse_once(&server, responses::sse_completed("continued")).await;
        test.cmd_with_server(&server)
            .env_remove("CODEX_ACCESS_TOKEN")
            .env_remove("CODEX_API_KEY")
            .env_remove("OPENAI_API_KEY")
            .arg("--skip-git-repo-check")
            .args(args)
            .assert()
            .success();
        assert_eq!(
            response.single_request().body_json().get("access_programs"),
            expected.map(|program| json!({"cyber": program})).as_ref()
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exec_explicit_cyber_program_overrides_daybreak_for_one_turn() -> anyhow::Result<()> {
    let (test, server) = configured_daybreak_exec().await?;
    let response =
        responses::mount_sse_once(&server, responses::sse_completed("explicit-program")).await;
    let output = test
        .cmd_with_server(&server)
        .env_remove("CODEX_ACCESS_TOKEN")
        .env_remove("CODEX_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .args([
            "--skip-git-repo-check",
            "--json",
            "-c",
            "features.cli_daybreak=false",
            "--cyber-access-program",
            "daybreak_red",
            "hello",
        ])
        .output()?;
    let thread_id = started_thread(output)?;
    assert_eq!(
        response.single_request().body_json()["access_programs"],
        json!({"cyber": "daybreak_red"})
    );

    let response =
        responses::mount_sse_once(&server, responses::sse_completed("saved-daybreak")).await;
    test.cmd_with_server(&server)
        .env_remove("CODEX_ACCESS_TOKEN")
        .env_remove("CODEX_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .args(["--skip-git-repo-check", "resume", &thread_id, "continue"])
        .assert()
        .success();
    assert_eq!(
        response.single_request().body_json()["access_programs"],
        json!({"cyber": "daybreak_blue"})
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exec_resume_override_does_not_change_a_standard_thread() -> anyhow::Result<()> {
    let (test, server) = configured_daybreak_exec().await?;
    let response =
        responses::mount_sse_once(&server, responses::sse_completed("started-standard")).await;
    let output = test
        .cmd_with_server(&server)
        .env_remove("CODEX_ACCESS_TOKEN")
        .env_remove("CODEX_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .args([
            "--skip-git-repo-check",
            "--json",
            "-c",
            "features.cli_daybreak=false",
            "-c",
            "daybreak=false",
            "hello",
        ])
        .output()?;
    let thread_id = started_thread(output)?;
    assert_eq!(
        response.single_request().body_json().get("access_programs"),
        None
    );
    for (args, expected) in [
        (
            vec![
                "-c",
                "daybreak=true",
                "resume",
                thread_id.as_str(),
                "continue",
            ],
            "daybreak_blue",
        ),
        (vec!["resume", thread_id.as_str(), "continue"], "standard"),
    ] {
        let response =
            responses::mount_sse_once(&server, responses::sse_completed("continued-standard"))
                .await;
        test.cmd_with_server(&server)
            .env_remove("CODEX_ACCESS_TOKEN")
            .env_remove("CODEX_API_KEY")
            .env_remove("OPENAI_API_KEY")
            .arg("--skip-git-repo-check")
            .args(args)
            .assert()
            .success();
        assert_eq!(
            response.single_request().body_json()["access_programs"],
            json!({"cyber": expected})
        );
    }
    Ok(())
}
