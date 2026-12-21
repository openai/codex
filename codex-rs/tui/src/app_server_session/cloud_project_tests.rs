#![cfg(test)]

use pretty_assertions::assert_eq;

#[tokio::test]
async fn cloud_starts_use_each_requests_host_project_without_caching() {
    use super::AppServerSession;
    use super::ThreadParamsMode;
    use crate::legacy_core::config::ConfigBuilder;
    use codex_app_server_client::AppServerClient;
    use codex_app_server_client::CloudClient;
    use codex_app_server_client::CloudOperation;
    use codex_app_server_client::EnvironmentSelection;
    use codex_app_server_protocol::ClientRequest;
    use codex_app_server_protocol::JSONRPCErrorError;

    let home = tempfile::tempdir().unwrap();
    let config = ConfigBuilder::default()
        .codex_home(home.path().to_path_buf())
        .build()
        .await
        .unwrap();
    let local_settings = crate::test_support::client_settings(&config);
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let misleading = tempfile::tempdir().unwrap();
    for (directory, origin) in [
        (first.path(), "git@github.com:org/first.git"),
        (second.path(), "ssh://git@ssh.github.com:443/Org/Second.git"),
        (
            misleading.path(),
            "https://example.com?target=@github.com/org/wrong",
        ),
    ] {
        for args in [
            vec!["init", "--quiet"],
            vec!["remote", "add", "origin", origin],
        ] {
            assert!(
                tokio::process::Command::new("git")
                    .args(args)
                    .current_dir(directory)
                    .status()
                    .await
                    .unwrap()
                    .success()
            );
        }
    }
    let nested = first.path().join("src");
    std::fs::create_dir(&nested).unwrap();
    let projectless = tempfile::tempdir().unwrap();
    let (client, mut commands, _events) = CloudClient::channel(/*capacity*/ 1);
    let mut session = AppServerSession::new(
        crate::backend_id::BackendId::new(),
        AppServerClient::Cloud(client),
        ThreadParamsMode::Cloud,
    );
    let worker = tokio::spawn(async move {
        for expected in [
            Some("first"),
            Some("second"),
            Some("saved"),
            None,
            None,
            None,
            None,
        ] {
            let command = commands.recv().await.unwrap();
            match (expected, command.operation) {
                (
                    Some(expected),
                    CloudOperation::StartThreadWithEnvironment {
                        params,
                        environment: EnvironmentSelection::Project(project),
                        ..
                    },
                ) => {
                    assert_eq!(project.name, expected);
                    assert_eq!(project.cwd, Some(format!("/workspace/org/{expected}")));
                    assert_eq!(params.cwd, None);
                    assert_eq!(params.runtime_workspace_roots, None);
                    assert_eq!(
                        project.origin_urls,
                        vec![format!("https://github.com/org/{expected}")]
                    );
                }
                (
                    Some("saved"),
                    CloudOperation::StartThreadWithEnvironment {
                        params,
                        environment: EnvironmentSelection::Saved(id),
                        ..
                    },
                ) => {
                    assert_eq!(id, "ws~asenvcfg_saved");
                    assert_eq!(params.cwd, None);
                    assert_eq!(params.runtime_workspace_roots, None);
                }
                (None, CloudOperation::Request(request)) => {
                    assert!(matches!(*request, ClientRequest::ThreadStart { .. }))
                }
                _ => panic!("incorrect project routing"),
            }
            command
                .response
                .send(Ok(Err(JSONRPCErrorError {
                    code: -32000,
                    message: "checkout failed".into(),
                    data: None,
                })))
                .unwrap();
        }
    });
    use super::CloudThreadStart::Project;
    use super::CloudThreadStart::Saved;
    for (mode, environment) in [
        (ThreadParamsMode::Cloud, Project(Some(nested.as_path()))),
        (ThreadParamsMode::Cloud, Project(Some(second.path()))),
        (ThreadParamsMode::Cloud, Saved("ws~asenvcfg_saved".into())),
        (ThreadParamsMode::Cloud, Project(Some(misleading.path()))),
        (ThreadParamsMode::Cloud, Project(Some(projectless.path()))),
        (ThreadParamsMode::Cloud, Project(None)),
        (ThreadParamsMode::Remote, Project(Some(first.path()))),
    ] {
        session.thread_params_mode = mode;
        let result = session
            .start_thread_with_environment(
                crate::session_start::SessionStartConfig {
                    local_settings: &local_settings,
                    config: &config,
                },
                crate::app_server_session::ThreadStartChoices::Session {
                    additional_dirs: &[],
                    execution: &Default::default(),
                },
                /*session_start_source*/ None,
                /*remote_cwd_override*/ None,
                /*selected_profile*/ None,
                environment,
            )
            .await;
        assert!(result.unwrap_err().to_string().contains("checkout failed"));
    }
    worker.await.unwrap();
}
