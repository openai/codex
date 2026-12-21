#![cfg(test)]

use super::*;
use clap::Parser;
use pretty_assertions::assert_eq;

#[derive(Parser)]
struct Cli {
    #[command(flatten)]
    launch: PluginMcpLaunchArgs,
}

fn parse_flags(flags: &[[&str; 4]]) -> io::Result<McpLaunchSettings> {
    let args = std::iter::once("app-server").chain(flags.iter().flatten().copied());
    Cli::try_parse_from(args)
        .expect("valid flag syntax")
        .launch
        .into_settings()
}

#[test]
fn plugin_launch_flags_compose_per_server() -> io::Result<()> {
    let root = std::env::current_dir()?;
    let cwd = root.to_str().expect("UTF-8 test path");
    let executable = root.join("helper");
    let command = executable.to_str().expect("UTF-8 test path");
    let json = r#"{"BUILD":"my app"}"#;
    let settings = parse_flags(&[
        ["--plugin-mcp-launch-env", "sample@test", "both", json],
        ["--plugin-mcp-launch-command", "sample@test", "cmd", command],
        ["--plugin-mcp-launch-cwd", "sample@test", "both", cwd],
        ["--plugin-mcp-launch-env", "sample@test", "env", json],
        [
            "--plugin-mcp-launch-command",
            "sample@test",
            "both",
            command,
        ],
    ])?;
    let launches = &settings.plugins["sample@test"];
    let env = HashMap::from([("BUILD".to_owned(), "my app".to_owned())]);
    assert_eq!(
        launches["cmd"],
        PluginMcpLaunch {
            executable: Some(command.to_owned()),
            ..Default::default()
        }
    );
    assert_eq!(
        launches["env"],
        PluginMcpLaunch {
            env: Some(env.clone()),
            ..Default::default()
        }
    );
    assert_eq!(
        launches["both"],
        PluginMcpLaunch {
            cwd: Some(AbsolutePathBuf::from_absolute_path_checked(root)?),
            executable: Some(command.to_owned()),
            env: Some(env),
        }
    );
    Ok(())
}

#[test]
fn rejects_repeated_overrides_of_the_same_field() -> io::Result<()> {
    let root = std::env::current_dir()?;
    let command = root.to_str().expect("UTF-8 test path");
    for (flag, value) in [
        ("--plugin-mcp-launch-command", command),
        ("--plugin-mcp-launch-env", "{}"),
    ] {
        let entry = [flag, "sample@test", "repl", value];
        let err = parse_flags(&[entry, entry]).expect_err("duplicate flag");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }
    Ok(())
}

#[test]
fn rejects_invalid_plugin_launch_inputs() {
    for (flag, value) in [
        ("--plugin-mcp-launch-command", "relative"),
        ("--plugin-mcp-launch-env", r#"{"KEY":42}"#),
        ("--plugin-mcp-launch-env", r#"{"INVALID=KEY":"value"}"#),
        #[cfg(windows)]
        ("--plugin-mcp-launch-env", r#"{"PATH":"one","Path":"two"}"#),
        #[cfg(windows)]
        ("--plugin-mcp-launch-env", r#"{"ÄPP":"one","äpp":"two"}"#),
        ("--plugin-mcp-launch-env", r#"{"KEY":"invalid\u0000value"}"#),
    ] {
        let err = parse_flags(&[[flag, "sample@test", "repl", value]]).expect_err("invalid launch");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }
}
