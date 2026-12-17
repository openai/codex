//! Exercises lazy feedback attachment reads across rollout representations.

use crate::*;
use pretty_assertions::assert_eq;

const JSONL: &[u8] = b"{\"message\":\"old diagnostic\"}\n{\"message\":\"more details\"}\n";
// A fixed zstd frame for JSONL; the attachment reader does not need an encoder dependency.
const COMPRESSED: &[u8] = &[
    40, 181, 47, 253, 0, 88, 165, 1, 0, 196, 2, 123, 34, 109, 101, 115, 115, 97, 103, 101, 34, 58,
    34, 111, 108, 100, 32, 100, 105, 97, 103, 110, 111, 115, 116, 105, 99, 34, 125, 10, 109, 111,
    114, 101, 32, 100, 101, 116, 97, 105, 108, 115, 34, 125, 10, 1, 0, 1, 78, 57, 1,
];

struct Fixture {
    directory: tempfile::TempDir,
    plain: PathBuf,
    compressed: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let thread_id = ThreadId::new();
        let directory = tempfile::tempdir().expect("create fixture directory");
        let plain = directory
            .path()
            .join(format!("rollout-2026-09-09T12-00-00-{thread_id}.jsonl"));
        let compressed = plain.with_extension("jsonl.zst");
        fs::write(&compressed, COMPRESSED).expect("write compressed rollout");
        Self {
            directory,
            plain,
            compressed,
        }
    }

    fn attachment(&self) -> FeedbackAttachmentPath {
        FeedbackAttachmentPath {
            path: self.plain.clone(),
            attachment_filename_override: None,
        }
    }
}

#[tokio::test]
async fn feedback_upload_archives_readable_rollouts_and_undecodable_sources() -> Result<()> {
    use codex_http_client::OutboundProxyPolicy;
    use flate2::read::GzDecoder;
    use sentry::protocol::Envelope;
    use sentry::protocol::EnvelopeItem;
    use wiremock::Mock;
    use wiremock::MockServer;
    use wiremock::ResponseTemplate;
    use wiremock::matchers::method;
    use wiremock::matchers::path;

    let fixture = Fixture::new();
    let damaged = Fixture::new();
    let damaged_bytes = &COMPRESSED[..10];
    fs::write(&damaged.compressed, damaged_bytes)?;
    let second_filename = format!("rollout-2026-09-09T12-00-00-{}.jsonl", ThreadId::new());
    let second_bytes = b"{\"message\":\"second rollout\"}\n";
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/42/envelope/"))
        .respond_with(ResponseTemplate::new(200))
        .expect(/*r*/ 2)
        .mount(&server)
        .await;
    let dsn = format!("http://public@{}/42", server.address());
    CodexFeedback::new()
        .snapshot(/*session_id*/ None)
        .with_feedback_diagnostics(FeedbackDiagnostics::default())
        .upload_feedback_with_dsn(
            FeedbackUploadOptions {
                classification: "bug",
                reason: None,
                tags: None,
                include_logs: false,
                extra_attachments: vec![],
                rollouts: FeedbackRollouts {
                    selected: vec![
                        FeedbackAttachment {
                            filename: second_filename.clone(),
                            content_type: Some("text/plain".to_string()),
                            buffer: second_bytes.to_vec(),
                        },
                        FeedbackAttachment {
                            filename: "run:notes.jsonl".to_string(),
                            content_type: Some(ROLLOUT_CONTENT_TYPE.to_string()),
                            buffer: JSONL.to_vec(),
                        },
                    ],
                    images: Some(FeedbackAttachment {
                        filename: ROLLOUT_IMAGES_FILENAME.to_string(),
                        content_type: Some("application/vnd.sqlite3".to_string()),
                        buffer: b"image database".to_vec(),
                    }),
                    omissions: None,
                },
                extra_attachment_paths: &[fixture.attachment(), damaged.attachment()],
                session_source: None,
                logs_override: None,
            },
            &HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
            &dsn,
            Instant::now() + UPLOAD_TIMEOUT,
            |_| {},
        )
        .await?;

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    let mut body = requests[1].body.clone();
    if body.starts_with(&[0x1f, 0x8b]) {
        let mut decoded = Vec::new();
        GzDecoder::new(body.as_slice()).read_to_end(&mut decoded)?;
        body = decoded;
    }
    let envelope = Envelope::from_slice(&body)?;
    let mut items = envelope.items();
    let Some(EnvelopeItem::Attachment(attachment)) = items.next() else {
        anyhow::bail!("expected a rollout archive attachment");
    };
    assert_eq!(attachment.filename, "rollouts.tar.gz");
    assert!(items.next().is_none());

    let extracted = tempfile::tempdir()?;
    tar::Archive::new(GzDecoder::new(attachment.buffer.as_slice())).unpack(extracted.path())?;
    let files = fs::read_dir(extracted.path())?
        .map(|entry| {
            let entry = entry?;
            Ok((entry.file_name(), fs::read(entry.path())?))
        })
        .collect::<io::Result<BTreeMap<_, _>>>()?;
    assert_eq!(
        files,
        BTreeMap::from([
            (
                fixture.plain.file_name().unwrap().to_owned(),
                JSONL.to_vec()
            ),
            (second_filename.into(), second_bytes.to_vec()),
            ("custom-rollout-3.jsonl".into(), JSONL.to_vec()),
            (ROLLOUT_IMAGES_FILENAME.into(), b"image database".to_vec()),
            (
                damaged.compressed.file_name().unwrap().to_owned(),
                damaged_bytes.to_vec(),
            ),
        ])
    );
    Ok(())
}

#[test]
fn upload_retries_without_images_when_archive_or_envelope_exceeds_limit() -> Result<()> {
    let headers = sentry::protocol::EnvelopeHeaders::default();
    let selected = JSONL.repeat(32);
    let upload = |max_bytes| -> Result<FeedbackAttachment> {
        let files = FeedbackRollouts {
            selected: vec![FeedbackAttachment {
                filename: "selected.jsonl".into(),
                content_type: Some(ROLLOUT_CONTENT_TYPE.into()),
                buffer: selected.clone(),
            }],
            images: Some(FeedbackAttachment {
                filename: ROLLOUT_IMAGES_FILENAME.into(),
                content_type: Some("application/vnd.sqlite3".into()),
                // Use poorly compressible bytes to make the image database dominate the tar.
                buffer: (0..512_u32)
                    .flat_map(|i| i.wrapping_mul(2_654_435_769).to_le_bytes())
                    .collect(),
            }),
            omissions: None,
        };
        let mut attachments = rollout_archive::upload_rollouts(&headers, vec![], files, max_bytes);
        let archive = attachments.next().context("missing archive")??;
        assert_eq!(archive.filename, "rollouts.tar.gz");
        assert!(attachments.next().is_none());
        Ok(archive)
    };
    let full_size = upload(/*max_bytes*/ 8192)?.buffer.len();
    assert!(full_size > 2048);
    // First the tar itself is too large, then only the Sentry framing takes it over.
    for limit in [full_size - 1, full_size] {
        let archive = upload(limit)?;
        let extracted = tempfile::tempdir()?;
        tar::Archive::new(flate2::read::GzDecoder::new(archive.buffer.as_slice()))
            .unpack(extracted.path())?;
        assert_eq!(fs::read(extracted.path().join("selected.jsonl"))?, selected);
        assert!(!extracted.path().join(ROLLOUT_IMAGES_FILENAME).exists());
    }
    Ok(())
}

#[test]
fn compressed_paths_keep_canonical_names_and_filename_overrides() {
    let mut fixture = Fixture::new();
    // Reverted rollouts carry a stable thread ID and a separate immutable rollout ID.
    let plain = fixture.directory.path().join(format!(
        "rollout-2026-09-09T12-00-00-{}_{}.jsonl",
        ThreadId::new(),
        ThreadId::new()
    ));
    let compressed = plain.with_extension("jsonl.zst");
    fs::rename(&fixture.compressed, &compressed).unwrap();
    fixture.plain = plain;
    fixture.compressed = compressed;

    for filename_override in [None, Some("reviewer-rollout.jsonl".to_string())] {
        let path = FeedbackAttachmentPath {
            path: fixture.compressed.clone(),
            attachment_filename_override: filename_override.clone(),
        };
        let attachment = path.read_attachment(JSONL.len()).unwrap().unwrap();
        let expected_filename = filename_override.unwrap_or_else(|| {
            fixture
                .plain
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .to_string()
        });
        assert_eq!(
            (
                attachment.filename,
                attachment.content_type,
                attachment.buffer
            ),
            (
                expected_filename,
                Some("text/plain".to_string()),
                JSONL.to_vec()
            )
        );
    }
}

#[test]
fn custom_rollout_snapshots_never_substitute_a_sibling() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let plain = directory.path().join("export.jsonl");
    let compressed = plain.with_extension("jsonl.zst");
    let sibling = b"unrelated plain file";
    fs::write(&plain, sibling)?;
    fs::write(&compressed, COMPRESSED)?;
    let snapshot = |path: &Path| {
        FeedbackAttachmentPath {
            path: path.to_path_buf(),
            attachment_filename_override: None,
        }
        .read_rollout_attachment(/*max_bytes*/ 1024)
    };
    assert_eq!(snapshot(&compressed)?.unwrap().buffer, JSONL);
    assert_eq!(snapshot(&plain)?.unwrap().buffer, sibling);

    // A zstd frame encoding 1 KiB of 'a' in one repeated-byte block.
    let repeated = [0x28, 0xb5, 0x2f, 0xfd, 0x60, 0, 3, 3, 0x20, 0, b'a'];
    fs::write(&compressed, repeated)?;
    let selected = FeedbackAttachmentPath {
        path: compressed.clone(),
        attachment_filename_override: None,
    };
    assert_eq!(
        selected
            .read_rollout_attachment(/*max_bytes*/ 1024)?
            .unwrap()
            .buffer,
        vec![b'a'; 1024]
    );
    let raw = selected.read_rollout_attachment(/*max_bytes*/ 64)?.unwrap();
    assert_eq!(raw.filename, "export.jsonl.zst");
    assert_eq!(raw.buffer, repeated);
    assert!(
        selected
            .read_rollout_attachment(/*max_bytes*/ 10)?
            .is_none()
    );

    for (path, bytes) in [(&plain, sibling.as_slice()), (&compressed, COMPRESSED)] {
        fs::remove_file(path)?;
        assert_eq!(
            snapshot(path).err().unwrap().kind(),
            io::ErrorKind::NotFound
        );
        fs::write(path, bytes)?;
    }
    Ok(())
}

#[test]
fn compressed_attachment_prefers_newer_plain_sibling() {
    let fixture = Fixture::new();
    let current = b"{\"message\":\"new diagnostic\"}\n";
    fs::write(&fixture.plain, current).unwrap();
    let attachment = FeedbackAttachmentPath {
        path: fixture.compressed.clone(),
        attachment_filename_override: None,
    }
    .read_attachment(/*max_bytes*/ 1024)
    .unwrap()
    .unwrap();
    assert_eq!(attachment.buffer, current);
    assert_eq!(fs::read(&fixture.compressed).unwrap(), COMPRESSED);
}

#[test]
fn queued_attachments_follow_both_representation_transitions() {
    let fixture = Fixture::new();
    let compressed_path = FeedbackAttachmentPath {
        path: fixture.compressed.clone(),
        attachment_filename_override: None,
    };
    // The compressed file is materialized after the attachment path was queued.
    fs::write(&fixture.plain, JSONL).unwrap();
    fs::remove_file(&fixture.compressed).unwrap();
    assert_eq!(
        compressed_path
            .read_attachment(/*max_bytes*/ 1024)
            .unwrap()
            .unwrap()
            .buffer,
        JSONL
    );
    let plain_path = fixture.attachment();
    // The plain file is compressed after the attachment path was queued.
    fs::write(&fixture.compressed, COMPRESSED).unwrap();
    fs::remove_file(&fixture.plain).unwrap();
    assert_eq!(
        plain_path
            .read_attachment(/*max_bytes*/ 1024)
            .unwrap()
            .unwrap()
            .buffer,
        JSONL
    );
}

#[test]
fn compressed_attachment_bounds_decoded_bytes() {
    let fixture = Fixture::new();
    let path = fixture.attachment();
    assert!(path.read_attachment(/*max_bytes*/ 35).unwrap().is_none());
    assert_eq!(
        path.read_attachment(JSONL.len()).unwrap().unwrap().buffer,
        JSONL
    );
    assert!(!fixture.plain.exists());
}

#[test]
fn undecodable_attachment_preserves_raw_bytes_with_bounds_and_filename_override() {
    let fixture = Fixture::new();
    let damaged_bytes = &COMPRESSED[..10];
    fs::write(&fixture.compressed, damaged_bytes).unwrap();
    for path in [&fixture.plain, &fixture.compressed] {
        let attachment = FeedbackAttachmentPath {
            path: path.clone(),
            attachment_filename_override: Some("diagnostic.jsonl".to_string()),
        };
        assert!(
            attachment
                .read_attachment(damaged_bytes.len() - 1)
                .unwrap()
                .is_none()
        );
        let uploaded = attachment
            .read_attachment(damaged_bytes.len())
            .unwrap()
            .unwrap();
        assert_eq!(
            (uploaded.filename, uploaded.buffer),
            ("diagnostic.jsonl.zst".to_string(), damaged_bytes.to_vec())
        );
    }
    assert_eq!(fs::read(&fixture.compressed).unwrap(), damaged_bytes);
}

#[test]
fn nonregular_rollout_is_omitted_and_unrelated_zstd_attachment_stays_opaque() {
    let fixture = Fixture::new();
    fs::create_dir(&fixture.plain).unwrap();
    assert!(
        fixture
            .attachment()
            .read_attachment(/*max_bytes*/ 1024)
            .unwrap()
            .is_none()
    );
    let opaque_path = fixture.directory.path().join("diagnostics.jsonl.zst");
    fs::rename(&fixture.compressed, &opaque_path).unwrap();
    let path = FeedbackAttachmentPath {
        path: opaque_path,
        attachment_filename_override: None,
    };
    let attachment = path.read_attachment(/*max_bytes*/ 1024).unwrap().unwrap();
    assert_eq!(
        (attachment.filename.as_str(), attachment.buffer.as_slice()),
        ("diagnostics.jsonl.zst", COMPRESSED)
    );
    let rollout = path.read_rollout_attachment(JSONL.len()).unwrap().unwrap();
    assert_eq!(
        (
            rollout.filename.as_str(),
            rollout.content_type.as_deref(),
            rollout.buffer.as_slice()
        ),
        ("diagnostics.jsonl", Some(ROLLOUT_CONTENT_TYPE), JSONL)
    );
}
