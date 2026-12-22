#![cfg(test)]

//! Covers rollout image round trips, damaged references, and replay fallback.

use std::io;

use codex_history::GuardianHistoryCheckpoint;
use codex_history::ImageReplaySource;
use codex_history::ResponseItemEnvelope;
use codex_protocol::SessionId;
use codex_protocol::ThreadId;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ImageReference;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ItemStartedEvent;
use codex_protocol::protocol::UserMessageEvent;
use pretty_assertions::assert_eq;
use tempfile::TempDir;

use super::*;
use crate::image_db_path;

async fn hydrate_rollout_images(
    home: &Path,
    owner: RolloutImageOwner,
    items: &mut [RolloutItem],
) -> io::Result<()> {
    let unavailable =
        hydrate_rollout_image_fields(home, owner, rollout_image_references(items)).await?;
    unavailable.replace_in_rollout(items);
    Ok(())
}

#[tokio::test]
async fn identical_user_and_generated_images_share_one_owner_entry() -> anyhow::Result<()> {
    let home = TempDir::new()?;
    let owner = RolloutImageOwner::new(SessionId::new(), ThreadId::new());
    let encoded = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";
    let png = format!("data:image/png;base64,{encoded}");
    let mut items = vec![
        RolloutItem::ResponseItem(image_response("user", &png)),
        RolloutItem::ResponseItem(
            serde_json::from_value::<ResponseItem>(serde_json::json!({
                "type": "image_generation_call", "status": "completed", "result": encoded
            }))?
            .into(),
        ),
        RolloutItem::EventMsg(EventMsg::UserMessage(UserMessageEvent {
            images: Some(vec![Arc::from(png.as_str())]),
            ..Default::default()
        })),
    ];
    for item in [
        serde_json::json!({
            "type": "FunctionCallOutput", "id": "output", "name": "screenshot",
            "output": [{"type": "input_image", "image_url": png}],
        }),
        serde_json::json!({
            "type": "DynamicToolCall", "id": "dynamic", "tool": "image",
            "arguments": null, "status": "completed",
            "content_items": [{"type": "inputImage", "imageUrl": format!("data:image/webp;base64,{encoded}")}],
        }),
    ] {
        items.push(RolloutItem::EventMsg(EventMsg::ItemStarted(
            ItemStartedEvent {
                thread_id: owner.thread_id,
                turn_id: "turn".to_string(),
                item: serde_json::from_value(item)?,
                started_at_ms: 0,
            },
        )));
    }
    let expected = serde_json::to_value(&items)?;

    externalize_rollout_images(home.path(), owner, &mut items).await?;
    // With no other connections, the standalone writer must finish SQLite cleanup
    // before a caller independently reopens the database (notably on Windows).
    let db_path = image_db_path(home.path());
    let files = std::fs::read_dir(db_path.parent().expect("image DB directory"))?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<io::Result<Vec<_>>>()?;
    assert_eq!(files, [db_path]);

    for item in &mut items {
        let line = crate::RolloutLine {
            timestamp: "2026-07-09T00:00:00Z".to_owned(),
            ordinal: Some(1),
            item: item.clone(),
        };
        let encoded_line = crate::encode_rollout_line(&line)?;
        assert!(!encoded_line.contains(IMAGE_REFERENCE_PREFIX));
        assert!(!encoded_line.contains(encoded));
        let mut legacy_item = crate::parse_rollout_item(&encoded_line)?;
        let legacy_fields = rollout_images([&mut legacy_item]);
        assert_eq!(legacy_fields.len(), 1);
        assert!(
            STANDARD
                .decode(legacy_fields[0].value.rsplit(',').next().unwrap())?
                .starts_with(b"\x89PNG")
        );
        *item = crate::parse_rollout_line(&encoded_line)?.item;
    }

    let digest = blake3::hash(&STANDARD.decode(encoded)?)
        .to_hex()
        .to_string();
    let fields = rollout_image_references(&mut items);
    assert_eq!(fields.len(), 5);
    for field in fields {
        assert_eq!(field.digest()?, Some(digest.as_str()));
        assert_eq!(rollout_image_dimensions(field.value), Some([1, 1]));
    }
    // Broken display hints do not prevent an owner-checked read.
    let first = rollout_image_references(&mut items).remove(0);
    *first.value = first.value.replace("[1,1]", "[0,1]").into();
    assert_eq!(rollout_image_dimensions(first.value), None);
    hydrate_rollout_images(home.path(), owner, &mut items).await?;
    let restored = rollout_images(&mut items);
    assert!(Arc::ptr_eq(restored[0].value, restored[2].value));
    assert_eq!(serde_json::to_value(items)?, expected);
    Ok(())
}

#[tokio::test]
async fn replay_originals_round_trip_in_regular_and_compacted_history() -> anyhow::Result<()> {
    let home = TempDir::new()?;
    let owner = RolloutImageOwner::new(SessionId::new(), ThreadId::new());
    let mut prepared = image_response("user", "data:image/jpeg;base64,YQ==");
    prepared.metadata.get_or_insert_default().history_sequence = Some(7);
    let mut entry = prepared.clone();
    let original = "data:application/octet-stream;base64,Yg==";
    entry
        .metadata
        .get_or_insert_default()
        .image_replay_sources
        .push(ImageReplaySource {
            prepared_url_digest: vec![1; 20],
            detail: None,
            original_data_url: Arc::from(original),
        });
    let history = |entry: ResponseItemEnvelope| -> anyhow::Result<_> {
        let mut compacted: Box<crate::CompactedItem> =
            serde_json::from_value(serde_json::json!({"message": "summary"}))?;
        compacted.replacement_history = Some(vec![entry.clone()]);
        compacted.guardian_history = Some(GuardianHistoryCheckpoint(vec![entry.clone()]));
        Ok([
            RolloutItem::ResponseItem(entry),
            RolloutItem::Compacted(compacted),
        ])
    };
    let mut items = history(entry)?;
    let expected = serde_json::to_value(&items)?;
    externalize_rollout_images(home.path(), owner, &mut items).await?;
    let persisted = serde_json::to_string(&items)?;
    assert!(!persisted.contains(original));
    assert_eq!(
        persisted
            .matches("data:application/octet-stream;base64,")
            .count(),
        3
    );
    let mut restored: Vec<RolloutItem> = serde_json::from_str(&persisted)?;
    hydrate_rollout_images(home.path(), owner, &mut restored).await?;
    assert_eq!(serde_json::to_value(restored)?, expected);

    let fallback = serde_json::to_value(history(prepared)?)?;
    let digest = blake3::hash(b"b").to_hex().to_string();
    for damaged in [
        persisted.replace(
            "data:application/octet-stream;base64,",
            "data:image/jpeg;base64,",
        ),
        persisted.replace(&digest, &"0".repeat(64)),
    ] {
        let mut damaged: Vec<RolloutItem> = serde_json::from_str(&damaged)?;
        hydrate_rollout_images(home.path(), owner, &mut damaged).await?;
        assert_eq!(serde_json::to_value(damaged)?, fallback);
    }

    let sqlite = codex_state::rollout_images::standalone_config(home.path())?;
    let db = RolloutImageDb::create(home.path(), &sqlite).await?;
    let mut write = db.start_write(owner).await?;
    write.store(&digest, b"corrupt".to_vec()).await?;
    write.commit().await?;
    hydrate_rollout_images(home.path(), owner, &mut items).await?;
    assert_eq!(serde_json::to_value(items)?, fallback);

    // Skipping the corrupt original must not hide corruption in a required part.
    let mut required: Vec<RolloutItem> = serde_json::from_str(&persisted)?;
    required.push(RolloutItem::ResponseItem(image_response(
        "user",
        &Image {
            pointer: "",
            digest: digest.as_str(),
            prefix: "data:image/jpeg;base64,",
            dimensions: None,
        }
        .token()?,
    )));
    let error = hydrate_rollout_images(home.path(), owner, &mut required)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    Ok(())
}

#[tokio::test]
async fn unsupported_images_and_non_user_messages_remain_unchanged() -> anyhow::Result<()> {
    let home = TempDir::new()?;
    let owner = RolloutImageOwner::new(SessionId::new(), ThreadId::new());
    let mut items = vec![
        RolloutItem::ResponseItem(image_response(
            "assistant",
            "data:image/png;base64,aGVsbG8=",
        )),
        RolloutItem::ResponseItem(image_response("user", "DATA:image/png;BASE64,aGVsbG8=")),
        RolloutItem::ResponseItem(image_response("user", "https://example.com/image.png")),
        RolloutItem::ResponseItem(image_response("user", "data:image/png;base64,not-base64")),
        RolloutItem::ResponseItem(image_response(
            "user",
            "data:application/octet-stream;base64,Yg==",
        )),
    ];
    let expected = serde_json::to_value(&items)?;

    externalize_rollout_images(home.path(), owner, &mut items).await?;

    assert_eq!(serde_json::to_value(items)?, expected);
    assert!(!image_db_path(home.path()).exists());
    Ok(())
}

#[tokio::test]
async fn missing_images_become_text_and_malformed_references_still_fail() -> anyhow::Result<()> {
    let home = TempDir::new()?;
    let owner = RolloutImageOwner::new(SessionId::new(), ThreadId::new());
    let digest = blake3::hash(b"missing").to_hex();
    let mut items = [RolloutItem::ResponseItem(image_response(
        "user",
        &Image {
            pointer: "",
            digest: digest.as_str(),
            prefix: "data:image/png;base64,",
            dimensions: None,
        }
        .token()?,
    ))];
    hydrate_rollout_images(home.path(), owner, &mut items).await?;
    let restored = serde_json::to_value(&items[0])?;
    assert_eq!(
        restored["payload"]["content"],
        serde_json::json!([{"type":"input_text","text":"[image unavailable]"}])
    );
    assert_eq!(
        restored["payload"]["internal_chat_message_metadata_passthrough"]["content_item_kinds"],
        serde_json::json!(["images.unavailable"])
    );

    let mut malformed = [RolloutItem::ResponseItem(image_response(
        "user",
        "@codex-rollout-image:invalid",
    ))];
    let error = hydrate_rollout_images(home.path(), owner, &mut malformed)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    Ok(())
}

fn image_response(role: &str, image_url: &str) -> ResponseItemEnvelope {
    ResponseItemEnvelope::new(ResponseItem::Message {
        status: None,
        encrypted_content: None,
        id: None,
        role: role.to_string(),
        content: vec![ContentItem::InputImage {
            image: ImageReference::Inline {
                image_url: Arc::from(image_url),
            },
            detail: None,
        }],
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    })
}

#[tokio::test]
async fn envelope_only_authorizes_typed_image_slots() -> anyhow::Result<()> {
    let home = TempDir::new()?;
    let owner = RolloutImageOwner::new(SessionId::new(), ThreadId::new());
    let mut line = crate::RolloutLine {
        timestamp: "2026-07-09T00:00:00Z".into(),
        ordinal: Some(1),
        item: RolloutItem::EventMsg(EventMsg::UserMessage(UserMessageEvent {
            images: Some(vec![Arc::from("data:image/png;base64,YQ==")]),
            ..Default::default()
        })),
    };
    externalize_rollout_images(home.path(), owner, std::slice::from_mut(&mut line.item)).await?;
    let mut value: serde_json::Value = serde_json::from_str(&crate::encode_rollout_line(&line)?)?;
    value["payload"]["message"] = value["payload"]["images"][0].clone();
    let expected = crate::parse_rollout_item(&value.to_string())?;
    value["images"][0]["pointer"] = "/payload/message".into();
    let actual = crate::decode_rollout_line(value.clone())?;
    assert_eq!(
        serde_json::to_value(actual.item)?,
        serde_json::to_value(&expected)?
    );
    value["images"][0]["pointer"] = "/payload/images/0".into();
    value["images"][0]["prefix"] = "data:text/plain;base64,".into();
    assert_eq!(
        serde_json::to_value(crate::decode_rollout_line(value)?.item)?,
        serde_json::to_value(expected)?
    );
    let untrusted = crate::parse_rollout_line(&serde_json::to_string(&line)?)?;
    assert!(!serde_json::to_string(&untrusted)?.contains(IMAGE_REFERENCE_PREFIX));
    Ok(())
}
