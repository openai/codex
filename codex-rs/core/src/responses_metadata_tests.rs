#![cfg(test)]

use super::*;
use pretty_assertions::assert_eq;
use serde_json::json;

fn metadata_with_remote(url: &str) -> CodexResponsesMetadata {
    let mut metadata = CodexResponsesMetadata::new(
        "install".into(),
        "session".into(),
        "thread".into(),
        "window".into(),
    );
    metadata.request_kind = Some(CodexResponsesRequestKind::Turn);
    metadata.turn_id = Some("turn".into());
    metadata.workspaces.insert(
        "/workspace/東京".into(),
        TurnMetadataWorkspace {
            associated_remote_urls: Some(BTreeMap::from([(
                "origin".into(),
                SanitizedGitUrl::try_from(url).unwrap(),
            )])),
            latest_git_commit_hash: Some("abc123".into()),
            has_changes: Some(false),
        },
    );
    metadata
}

#[test]
fn memory_positive_status_requires_matching_head_and_unknown_full_status() {
    let root = std::path::Path::new("/workspace/東京");
    let mut metadata = metadata_with_remote("https://example.invalid/repo");
    metadata.request_kind = Some(CodexResponsesRequestKind::Memory);
    let observation = |head: &str| codex_git_utils::GitWorktreeStatus {
        head_commit_hash: Some(codex_git_utils::GitSha::new(head)),
        has_changes: true,
    };
    metadata.apply_memory_git_change_observation(root, observation("abc123"));
    assert_eq!(
        metadata.workspaces["/workspace/東京"].has_changes,
        Some(false)
    );
    metadata
        .workspaces
        .get_mut("/workspace/東京")
        .unwrap()
        .has_changes = None;
    metadata.apply_memory_git_change_observation(root, observation("other"));
    assert_eq!(metadata.workspaces["/workspace/東京"].has_changes, None);
    metadata.apply_memory_git_change_observation(root, observation("abc123"));
    assert_eq!(
        metadata.workspaces["/workspace/東京"].has_changes,
        Some(true)
    );
}

#[test]
fn turn_metadata_keeps_the_exact_boundary_and_omits_an_overlong_remote() {
    let prefix = "https://example.invalid/";
    let mut sample = metadata_with_remote(prefix);
    let original = sample.turn_metadata_json().unwrap();
    sample.sampling_request_id = Some(uuid::Uuid::new_v4());
    sample.predecessor_response_ids = Some(vec!["resp_11111111111111111111111111111111".into()]);
    assert_eq!(
        sample
            .provider_turn_metadata_json(/*include_internal*/ false)
            .unwrap(),
        original
    );
    assert_eq!(
        sample.compatibility_headers()[X_CODEX_TURN_METADATA_HEADER]
            .to_str()
            .unwrap(),
        original
    );

    let padding = "x".repeat(MAX_TURN_METADATA_BYTES - original.len());
    let boundary_url = format!("{prefix}{padding}");
    let mut boundary = metadata_with_remote(&boundary_url);
    let expected = to_ascii_json_string(&boundary.turn_metadata_payload()).unwrap();
    assert_eq!(expected.len(), MAX_TURN_METADATA_BYTES);
    assert_eq!(boundary.turn_metadata_json().unwrap(), expected);
    // Drop the whole list first, then the sampling ID if it still cannot fit.
    sample.predecessor_response_ids =
        Some(vec!["resp_11111111111111111111111111111111".into(); 220]);
    let reduced = sample
        .provider_turn_metadata_json(/*include_internal*/ true)
        .unwrap();
    let reduced: Value = serde_json::from_str(&reduced).unwrap();
    assert_eq!(
        reduced[SAMPLING_REQUEST_ID_KEY],
        json!(sample.sampling_request_id)
    );
    assert!(reduced.get(PREDECESSOR_RESPONSE_IDS_KEY).is_none());
    boundary.sampling_request_id = sample.sampling_request_id;
    boundary.predecessor_response_ids = sample.predecessor_response_ids;
    assert_eq!(
        boundary
            .provider_turn_metadata_json(/*include_internal*/ true)
            .unwrap(),
        expected
    );

    let over = metadata_with_remote(&format!("{boundary_url}x"));
    let body = over.client_metadata("test", /*include_internal*/ false);
    let canonical = &body[X_CODEX_TURN_METADATA_HEADER];
    assert_eq!(
        canonical,
        over.compatibility_headers()[X_CODEX_TURN_METADATA_HEADER]
            .to_str()
            .unwrap()
    );
    assert_eq!(
        serde_json::from_str::<Value>(canonical).unwrap()["workspaces"]["/workspace/東京"],
        json!({"latest_git_commit_hash":"abc123","has_changes":false})
    );
}

#[test]
fn websocket_refresh_preserves_remotes_that_fit_before_status_arrived() {
    let with_status = |padding: usize| {
        let mut metadata = metadata_with_remote("https://example.invalid/origin");
        let url = format!("https://example.invalid/{}", "x".repeat(padding));
        metadata
            .workspaces
            .get_mut("/workspace/東京")
            .unwrap()
            .associated_remote_urls
            .as_mut()
            .unwrap()
            .insert(
                "upstream".into(),
                SanitizedGitUrl::try_from(url.as_str()).unwrap(),
            );
        metadata
    };
    let frame = |metadata: &CodexResponsesMetadata| {
        metadata.client_metadata("test", /*include_internal*/ true)[X_CODEX_TURN_METADATA_HEADER]
            .clone()
    };
    let boundary = MAX_TURN_METADATA_BYTES - frame(&with_status(0)).len();
    assert_eq!(frame(&with_status(boundary)).len(), MAX_TURN_METADATA_BYTES);

    // Exactly fits, one byte over, and upstream was already too long to send.
    for (padding, keep_status) in [
        (boundary, true),
        (boundary + 1, false),
        (MAX_TURN_METADATA_BYTES, true),
    ] {
        let mut metadata = with_status(padding);
        let latest = metadata.workspaces.clone();
        metadata
            .workspaces
            .get_mut("/workspace/東京")
            .unwrap()
            .has_changes = None;
        let mut expected: Value = serde_json::from_str(&frame(&metadata)).unwrap();
        if keep_status {
            expected["workspaces"]["/workspace/東京"]["has_changes"] = json!(false);
        }
        let (sender, receiver) = watch::channel(metadata.workspaces.clone());
        metadata.workspace_updates = Some(receiver);
        sender.send(latest).unwrap();
        metadata.refresh_websocket_workspaces();
        assert_eq!(
            serde_json::from_str::<Value>(&frame(&metadata)).unwrap(),
            expected
        );
    }
}

#[test]
fn oversized_remote_preserves_other_metadata_and_short_remote_urls() {
    let mut metadata =
        metadata_with_remote(&format!("https://example.invalid/{}é", "o".repeat(5000)));
    let workspace = metadata.workspaces.get_mut("/workspace/東京").unwrap();
    let remotes = workspace.associated_remote_urls.as_mut().unwrap();
    remotes.insert(
        "large".into(),
        SanitizedGitUrl::try_from(format!("https://example.invalid/{}", "x".repeat(5000)).as_str())
            .unwrap(),
    );
    remotes.insert(
        "upstream".into(),
        SanitizedGitUrl::try_from("git@example.invalid:upstream.git").unwrap(),
    );
    metadata.extra.insert("custom".into(), "retained".into());
    metadata.tool_namespaces_info = Some(BTreeMap::from([(
        "shell".into(),
        TurnToolNamespaceInfo {
            name: "shell".into(),
            functions: BTreeMap::new(),
        },
    )]));
    let body = metadata.client_metadata("test", /*include_internal*/ true);
    let canonical = &body[X_CODEX_TURN_METADATA_HEADER];
    assert!(canonical.len() <= MAX_TURN_METADATA_BYTES);
    assert!(canonical.is_ascii());
    let actual: Value = serde_json::from_str(canonical).unwrap();
    let mut expected = metadata.turn_metadata_value().unwrap();
    expected["workspaces"]["/workspace/東京"]["associated_remote_urls"]
        .as_object_mut()
        .unwrap()
        .remove("large");
    assert_eq!(actual, expected);
    let header = metadata.compatibility_headers();
    let header: Value =
        serde_json::from_str(header[X_CODEX_TURN_METADATA_HEADER].to_str().unwrap()).unwrap();
    assert_eq!(header["workspaces"], expected["workspaces"]);
    assert!(header.get("tool_namespaces_info").is_none());
}
