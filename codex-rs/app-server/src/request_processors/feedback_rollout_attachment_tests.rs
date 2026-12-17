#![cfg(test)]
//! Tests which rollout bytes and images a feedback report includes.

use codex_feedback::FeedbackAttachmentPath;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::SessionMetaLine;
use codex_protocol::protocol::UserMessageEvent;
use codex_rollout::RolloutItem;
use codex_rollout::RolloutLine;
use pretty_assertions::assert_eq;
use std::sync::Arc;

use super::super::feedback_rollout_history::history_base_prefixes;
use super::prepare_feedback_rollout_attachments;

#[tokio::test]
async fn explicit_feedback_rollouts_exclude_binary_and_untrusted_paths() -> std::io::Result<()> {
    let home = tempfile::tempdir()?;
    let sessions = home.path().join("sessions/2026/07/24");
    std::fs::create_dir_all(&sessions)?;
    let canonical = format!(
        "rollout-2026-07-24T00-00-00-{}.jsonl",
        codex_protocol::ThreadId::new()
    );

    let canonical = sessions.join(canonical);
    std::fs::write(&canonical, [0xff])?;
    let custom = sessions.join("custom-rollout.jsonl");
    let header = RolloutLine {
        timestamp: "2026-07-24T00:00:00Z".to_string(),
        ordinal: None,
        item: RolloutItem::SessionMeta(Box::new(SessionMetaLine {
            meta: codex_protocol::protocol::SessionMeta::default(),
            git: None,
        })),
    };
    std::fs::write(&custom, format!("{}\n", serde_json::to_string(&header)?))?;
    let paired = custom.with_extension("jsonl.zst");
    std::fs::write(&paired, b"not a rollout")?;
    let outside = home.path().join("untrusted.jsonl");
    std::fs::copy(&custom, &outside)?;
    let mut explicit = [
        canonical.clone(),
        custom.clone(),
        paired.clone(),
        outside.clone(),
    ]
    .into_iter()
    .map(|path| FeedbackAttachmentPath {
        path,
        attachment_filename_override: None,
    })
    .collect();
    let mut selected = Vec::new();
    let bases = history_base_prefixes(
        home.path(),
        &mut selected,
        &mut explicit,
        /*include_ancestors*/ false,
    )
    .await;
    assert!(bases.prefixes.is_empty());
    let paths = |files: Vec<FeedbackAttachmentPath>| {
        files.into_iter().map(|file| file.path).collect::<Vec<_>>()
    };
    assert_eq!(paths(selected), [canonical, custom]);
    assert_eq!(paths(explicit), [paired, outside]);
    Ok(())
}

#[tokio::test]
async fn upload_defers_only_whole_selected_rollouts_over_the_snapshot_budget() -> anyhow::Result<()>
{
    let home = tempfile::tempdir()?;
    let selected: Vec<_> = (0..2)
        .map(|_| FeedbackAttachmentPath {
            path: home.path().join(format!(
                "rollout-2026-10-19T12-00-00-{}.jsonl",
                codex_protocol::ThreadId::new()
            )),
            attachment_filename_override: None,
        })
        .collect();
    let second_path = selected[1].path.clone();
    let first = vec![b'a'; 768];
    let second = vec![b'b'; 768];
    std::fs::write(&selected[0].path, &first)?;
    std::fs::write(&second_path, &second)?;
    let parent = home.path().join("parent.jsonl");
    std::fs::write(&parent, vec![b'c'; 768])?;
    let mut extra = codex_feedback::FeedbackRollouts::default();
    let mut upload_paths = Vec::new();
    prepare_feedback_rollout_attachments(
        home.path(),
        selected,
        super::FeedbackHistory {
            prefixes: vec![(parent, 512)],
            ..Default::default()
        },
        &mut extra,
        Some(&mut upload_paths),
        /*remaining_snapshot_bytes*/ 1024,
    )
    .await?;
    assert_eq!(extra.selected.len(), 1);
    assert_eq!(extra.selected[0].buffer, first);
    assert!(extra.omissions.is_some());
    let [deferred] = upload_paths.as_slice() else {
        anyhow::bail!("expected only the second selected rollout, never the entire parent");
    };
    assert_eq!(deferred.path, second_path);
    assert_eq!(
        deferred
            .read_attachment(/*max_bytes*/ 1024)?
            .unwrap()
            .buffer,
        second
    );
    Ok(())
}

#[tokio::test]
async fn feedback_keeps_readable_images_and_lists_the_missing_digest() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let directory = home.path().join("sessions/2026/07/24");
    std::fs::create_dir_all(&directory)?;
    let path = directory.join("feedback-rollout.jsonl");
    let meta = codex_protocol::protocol::SessionMeta::default();
    let owner = codex_rollout::RolloutImageOwner::new(meta.session_id, meta.id);
    let header = RolloutLine {
        timestamp: "2026-07-24T00:00:00Z".to_string(),
        ordinal: None,
        item: RolloutItem::SessionMeta(Box::new(SessionMetaLine { meta, git: None })),
    };
    let mut item = RolloutItem::EventMsg(EventMsg::UserMessage(UserMessageEvent {
        images: Some(vec![Arc::from("data:image/png;base64,aW1hZ2U=")]),
        ..Default::default()
    }));
    codex_rollout::externalize_rollout_images(home.path(), owner, std::slice::from_mut(&mut item))
        .await?;
    let missing = "0".repeat(64);
    let mut line: serde_json::Value =
        serde_json::from_str(&codex_rollout::encode_rollout_line(&RolloutLine {
            item,
            ..header.clone()
        })?)?;
    let fallback = line["payload"]["images"][0].clone();
    line["payload"]["images"]
        .as_array_mut()
        .unwrap()
        .push(fallback);
    let mut second = line["images"][0].clone();
    second["pointer"] = "/payload/images/1".into();
    second["digest"] = missing.clone().into();
    line["images"].as_array_mut().unwrap().push(second);
    let header = serde_json::to_string(&header)?;
    let original = format!(" \n{header}\n{line}\n").replace("pointer", r"\u0070ointer");
    std::fs::write(&path, &original)?;
    let mut extra = codex_feedback::FeedbackRollouts::default();
    let other_home = tempfile::tempdir()?;
    prepare_feedback_rollout_attachments(
        other_home.path(),
        vec![FeedbackAttachmentPath {
            path,
            attachment_filename_override: None,
        }],
        Default::default(),
        &mut extra,
        /*upload_paths*/ None,
        codex_feedback::MAX_DECODED_UPLOAD_BYTES,
    )
    .await?;
    assert_eq!(extra.selected[0].buffer, original.as_bytes());
    assert!(extra.images.is_some());
    assert!(std::str::from_utf8(&extra.omissions.unwrap().buffer)?.contains(&missing));
    Ok(())
}
