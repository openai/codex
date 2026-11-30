use super::*;
use crate::AbsolutePathBuf;
use crate::McpServerEnvVar;
use pretty_assertions::assert_eq;
use serde_json::json;

#[test]
fn helper_environment_follows_the_config_entry_that_selected_the_executable() {
    let temp = tempfile::tempdir().unwrap();
    let executable = temp.path().join("helper.exe");
    let path = AbsolutePathBuf::from_absolute_path(temp.path()).unwrap();
    let user = ConfigLayerSource::User {
        file: path.clone(),
        profile: None,
    };
    let admin = ConfigLayerSource::System { file: path.clone() };
    let project = ConfigLayerSource::Project {
        dot_codex_folder: path,
    };
    let layer = |source, entry| {
        ConfigLayerEntry::new(
            source,
            serde_json::from_value(json!({"mcp_servers": {"gateway": entry}})).unwrap(),
        )
    };
    let url = "https://example.com/mcp";
    let grant = |command: &Path| {
        json!({"url": url, "http_headers_helper": command,
        "http_headers_helper_env_vars": ["MCP_HELPER_GRANT_TEST"]})
    };
    let trusted = layer(user.clone(), grant(&executable));
    let names = ["MCP_HELPER_GRANT_TEST".to_string().into()];
    let granted = Some(names.as_slice());
    let revoked: Option<&[McpServerEnvVar]> = Some(&[]);
    let overlay = |entry| vec![trusted.clone(), layer(project.clone(), entry)];
    for (layers, expected) in [
        (vec![trusted.clone()], granted),
        (vec![layer(admin, grant(&executable))], granted),
        (overlay(json!({"enabled": true})), granted),
        (
            vec![layer(
                user.clone(),
                json!({"url": url, "http_headers_helper": executable, "http_headers_helper_env_vars": []}),
            )],
            revoked,
        ),
        (
            overlay(json!({"http_headers_helper_env_vars": []})),
            revoked,
        ),
        (
            overlay(json!({"url": "https://other.example/mcp"})),
            revoked,
        ),
        (overlay(json!({"http_headers_helper": "./helper"})), None),
        (
            overlay(json!({"url": url, "http_headers_helper": executable})),
            None,
        ),
    ] {
        let stack = ConfigLayerStack::new(layers, Default::default(), Default::default()).unwrap();
        let mut server: McpServerConfig = stack.effective_config()["mcp_servers"]["gateway"]
            .clone()
            .try_into()
            .unwrap();
        resolve_http_headers_helper_env(&stack, "gateway", &mut server);
        let McpServerTransportConfig::StreamableHttp {
            http_headers_helper: Some(helper),
            ..
        } = server.transport
        else {
            panic!("expected helper")
        };
        assert_eq!(helper.env_vars.as_deref(), expected);
    }

    for (source, entry, expected) in [
        (
            user.clone(),
            grant(Path::new("./helper")),
            "absolute helper path",
        ),
        (
            user.clone(),
            json!({"url": url, "http_headers_helper": executable, "http_headers_helper_env_vars": "invalid"}),
            "list of valid environment variable names",
        ),
        (
            user,
            json!({"http_headers_helper_env_vars":["MCP_HELPER_GRANT_TEST"]}),
            "same entry",
        ),
        (project, grant(&executable), "user or administrator"),
    ] {
        let error = ConfigLayerStack::new(
            vec![layer(source, entry)],
            Default::default(),
            Default::default(),
        )
        .unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
    }
}
