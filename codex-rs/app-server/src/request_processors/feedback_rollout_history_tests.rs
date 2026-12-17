use super::*;
use codex_protocol::ThreadId;
use codex_protocol::protocol::HistoryPosition;
use pretty_assertions::assert_eq;
use serde_json::json;
use tempfile::TempDir;

#[tokio::test]
async fn includes_nested_history_bases() -> anyhow::Result<()> {
    let home = TempDir::new()?;
    let directory = home.path().join("sessions");
    std::fs::create_dir_all(&directory)?;
    let (grandparent, grandparent_end) = write_rollout(&directory, /*base*/ None)?;
    let (parent, parent_end) = write_rollout(&directory, Some(grandparent_end))?;
    let (rollout, _) = write_rollout(&directory, Some(parent_end))?;

    let history = history_base_prefixes(
        home.path(),
        &mut vec![FeedbackAttachmentPath {
            path: rollout,
            attachment_filename_override: None,
        }],
        &mut Vec::new(),
        /*include_ancestors*/ true,
    )
    .await;

    let attachments = read_history_base_attachments(history.prefixes, MAX_ATTACHMENTS_BYTES).await;

    let expected = [parent, grandparent]
        .into_iter()
        .map(|path| {
            Ok((
                path.file_name().unwrap().to_string_lossy().into_owned(),
                std::fs::read(path)?,
            ))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    assert_eq!(
        attachments
            .into_iter()
            .map(|(_, attachment)| (attachment.filename, attachment.buffer))
            .collect::<Vec<_>>(),
        expected
    );
    Ok(())
}

#[tokio::test]
async fn short_custom_copy_keeps_canonical_prefix_and_only_inherited_images() -> anyhow::Result<()>
{
    use std::io::Write as _;

    let home = TempDir::new()?;
    let directory = home.path().join("sessions");
    std::fs::create_dir_all(&directory)?;
    let (parent, mut cutoff) = write_rollout(&directory, /*base*/ None)?;
    let custom_parent = directory.join("explicit-parent.jsonl");
    std::fs::copy(&parent, &custom_parent)?;
    let owner = codex_rollout::rollout_image_owner(&parent).await?;
    let mut file = std::fs::OpenOptions::new().append(true).open(&parent)?;
    for (ordinal, image) in ["YQ==", "Yg=="].into_iter().enumerate() {
        let mut line = codex_rollout::decode_rollout_line(json!({
            "timestamp":"2026-09-22T12:00:00Z", "ordinal":ordinal + 1, "type":"compacted",
            "payload":{"message":"summary", "replacement_history":[{
                "type":"message", "role":"user", "content":[{
                    "type":"input_image","image_url":format!("data:image/png;base64,{image}")
                }]
            }]}
        }))?;
        codex_rollout::externalize_rollout_images(
            home.path(),
            owner,
            std::slice::from_mut(&mut line.item),
        )
        .await?;
        writeln!(file, "{}", codex_rollout::encode_rollout_line(&line)?)?;
        if ordinal == 0 {
            cutoff.end_byte_offset = file.metadata()?.len();
            cutoff.end_ordinal_exclusive += 1;
        }
    }
    let (canonical_child, _) = write_rollout(&directory, Some(cutoff))?;
    let child = directory.join("explicit-child.jsonl");
    std::fs::rename(canonical_child, &child)?;
    let mut explicit = [child, custom_parent.clone()]
        .into_iter()
        .map(|path| FeedbackAttachmentPath {
            path,
            attachment_filename_override: None,
        })
        .collect();
    let mut paths = Vec::new();
    let bases = history_base_prefixes(
        home.path(),
        &mut paths,
        &mut explicit,
        /*include_ancestors*/ true,
    )
    .await;
    let mut generated = codex_feedback::FeedbackRollouts::default();
    super::super::feedback_rollout_attachment::prepare_feedback_rollout_attachments(
        home.path(),
        paths,
        bases,
        &mut generated,
        /*upload_paths*/ None,
        codex_feedback::MAX_DECODED_UPLOAD_BYTES,
    )
    .await?;
    let [_, copy, prefix] = generated.selected.as_slice() else {
        anyhow::bail!("expected child, selected custom copy and canonical prefix");
    };
    assert_eq!(copy.buffer, std::fs::read(custom_parent)?);
    assert_eq!(
        prefix.filename,
        parent.file_name().unwrap().to_string_lossy()
    );
    assert_eq!(
        prefix.buffer,
        &std::fs::read(&parent)?[..cutoff.end_byte_offset as usize]
    );
    let export = tempfile::NamedTempFile::new()?;
    std::fs::write(export.path(), generated.images.unwrap().buffer)?;
    let db = codex_state::rollout_images::standalone_config(home.path())?
        .open_read_only_pool(export.path(), /*busy_timeout*/ None)
        .await?;
    let images = sqlx::query_scalar::<_, Vec<u8>>("SELECT bytes FROM images")
        .fetch_all(&db)
        .await?;
    db.close().await;
    assert_eq!(images, vec![b"a".to_vec()]);
    Ok(())
}

fn write_rollout(
    directory: &Path,
    base: Option<HistoryPosition>,
) -> anyhow::Result<(PathBuf, HistoryPosition)> {
    let id = ThreadId::new();
    let ordinal = base.map_or(0, |base| base.end_ordinal_exclusive);
    let path = directory.join(format!("rollout-2026-09-22T12-00-00-{id}.jsonl"));
    let meta = json!({
        "ordinal": ordinal,
        "timestamp": "2026-09-22T12:00:00Z", "type": "session_meta",
        "payload": {
            "id": id, "timestamp": "2026-09-22T12:00:00Z", "cwd": directory,
            "originator": "test", "cli_version": "test", "history_mode": "paginated", "history_base": base,
        },
    });
    let pre_header = json!({
        "timestamp": "2026-09-22T12:00:00Z", "type": "event_msg",
        "payload": {"type": "user_message", "message": "before metadata", "kind": "plain"},
    });
    let contents = format!(" \t\n{pre_header}\n{meta}\n");
    std::fs::write(&path, &contents)?;
    Ok((
        path,
        HistoryPosition {
            thread_id: id,
            end_ordinal_exclusive: ordinal + 1,
            end_byte_offset: contents.len() as u64,
        },
    ))
}
