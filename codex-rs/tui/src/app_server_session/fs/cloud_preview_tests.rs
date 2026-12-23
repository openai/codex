#![cfg(test)]
//! Check path resolution against the workspace roots saved with the message.

use super::*;
use pretty_assertions::assert_eq;

#[test]
fn links_use_the_original_computer_and_most_specific_workspace() -> Result<()> {
    let mut environment = MessageFileEnvironment {
        environment_id: "vm_A".into(),
        cwd: Some(LegacyAppPathString::from_string("/workspace/project")),
        workspace_roots: ["/workspace", "/workspace/docs", "/other"]
            .map(LegacyAppPathString::from_string)
            .into(),
    };
    let relative = AppServerPath::from_app_server("../docs/review guide.md");
    let expected = ResolvedDocument {
        path: PathUri::parse("file:///workspace/docs/review%20guide.md")?,
        cloud_root: Some(RegisteredPath::new(
            "vm_A".into(),
            PathUri::parse("file:///workspace/docs")?,
        )),
    };
    assert_eq!(resolve_cloud_path(&relative, &environment)?, expected);
    for target in [
        "../../private",
        "/workspace-other/file",
        "/workspace",
        "//host/share",
    ] {
        assert!(
            resolve_cloud_path(&AppServerPath::from_app_server(target), &environment).is_err(),
            "{target}"
        );
    }

    // Older messages sometimes only have roots. There is no implicit choice of cwd.
    environment.cwd = None;
    assert!(resolve_cloud_path(&relative, &environment).is_err());
    let absolute = AppServerPath::from_app_server("/workspace/docs/review guide.md");
    assert_eq!(resolve_cloud_path(&absolute, &environment)?, expected);
    environment.workspace_roots = vec![LegacyAppPathString::from_string("/")];
    assert!(resolve_cloud_path(&absolute, &environment).is_err());
    Ok(())
}
