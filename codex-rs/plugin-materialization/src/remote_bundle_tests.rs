#![cfg(test)]
//! Tests for remote bundle validation, extraction, and installation.

use super::*;
use codex_core_plugin_common::installed::MAX_REMOTE_PLUGIN_ID_BYTES;
use codex_core_plugin_common::installed::REMOTE_PLUGIN_INSTALL_METADATA_FILE;
use codex_utils_plugins::AGENT_PLUGIN_SCHEMA_URI;
use flate2::Compression;
use flate2::write::GzEncoder;
use pretty_assertions::assert_eq;
use serde_json::json;
use tempfile::tempdir;

const BUNDLE_URL: &str = "https://example.com/linear.tar.gz";
const REMOTE_PLUGIN_ID: &str = "plugins~Plugin_00000000000000000000000000000000";

#[test]
fn remote_version_normalization_preserves_portable_root_manifest() {
    let temp_dir = tempdir().expect("tempdir");
    let manifest_path = temp_dir.path().join("plugin.json");
    let original = r#"{"$schema":"https://agent-plugins.org/schemas/1.0.0/plugin.schema.json","name":"portable","version":"release-2026-07"}"#;
    fs::write(&manifest_path, original).expect("write portable manifest");

    overwrite_plugin_manifest_version(temp_dir.path(), "1.2.3")
        .expect("prepare portable remote plugin");

    assert_eq!(
        fs::read_to_string(manifest_path).expect("read portable manifest"),
        original
    );
}

#[test]
fn validate_remote_plugin_bundle_uses_detail_name_for_local_plugin_id() {
    let signed_url = "https://example.com/linear.tar.gz?sig=signed-token";
    let bundle = validate_linear_bundle(Some("1.2.3"), Some(signed_url)).unwrap();

    assert_eq!(bundle.plugin_id.plugin_name, "linear");
    assert_eq!(bundle.plugin_id.marketplace_name, "openai-curated-remote");
    assert_eq!(bundle.plugin_version, "1.2.3");
    assert_eq!(bundle.bundle_download_url, signed_url);
    assert!(!format!("{bundle:?}").contains("signed-token"));
}

#[test]
fn validate_remote_plugin_bundle_rejects_missing_release_version() {
    assert!(matches!(
        validate_linear_bundle(/*version*/ None, Some(BUNDLE_URL)),
        Err(RemotePluginBundleInstallError::MissingReleaseVersion { .. })
    ));
}

#[test]
fn validate_remote_plugin_bundle_rejects_invalid_release_version() {
    assert!(matches!(
        validate_linear_bundle(Some("../1.2.3"), Some(BUNDLE_URL)),
        Err(RemotePluginBundleInstallError::InvalidReleaseVersion { .. })
    ));
}

#[test]
fn validate_remote_plugin_bundle_rejects_missing_download_url() {
    assert!(matches!(
        validate_linear_bundle(Some("1.2.3"), /*url*/ None),
        Err(RemotePluginBundleInstallError::MissingBundleDownloadUrl { .. })
    ));
}

#[test]
fn validate_remote_plugin_bundle_rejects_unsupported_download_url_scheme() {
    assert!(matches!(
        validate_linear_bundle(Some("1.2.3"), Some("http://example.com/linear.tar.gz")),
        Err(RemotePluginBundleInstallError::UnsupportedBundleDownloadUrlScheme { .. })
    ));
}

#[test]
fn download_size_limit_rejects_oversized_bundle() {
    let err = enforce_download_size_limit("example.com", /*bytes*/ 5, /*max_bytes*/ 4)
        .expect_err("oversized bundle download should fail");

    assert!(matches!(
        err,
        RemotePluginBundleInstallError::DownloadTooLarge { .. }
    ));
}

#[test]
fn install_rejects_invalid_tar_gz_bundle() {
    let codex_home = tempdir().expect("tempdir");
    let bundle = valid_remote_plugin_bundle();

    let err = install_remote_plugin_bundle(
        &PluginStore::new(codex_home.path().to_owned()),
        bundle,
        b"not a tar.gz".to_vec(),
        &PluginStoreEntryState::Absent,
    )
    .expect_err("invalid tar.gz should be rejected");

    assert!(format!("{err}").contains("failed to read plugin bundle tar"));
}

#[test]
fn install_requires_a_manifest_at_the_bundle_root() {
    let home = tempdir().unwrap();
    for path in ["README.md", "nested/.codex-plugin/plugin.json"] {
        let bytes = tar_gz_bytes(&[(path, br#"{"name":"linear"}"#, /*mode*/ 0o644)]);
        let bundle = valid_remote_plugin_bundle();
        let result = install_remote_plugin_bundle(
            &PluginStore::new(home.path().to_owned()),
            bundle,
            bytes,
            &PluginStoreEntryState::Absent,
        );
        assert!(matches!(
            result,
            Err(RemotePluginBundleInstallError::InvalidBundle(_))
        ));
    }
}

#[cfg(unix)]
#[test]
fn symlinked_staging_only_blocks_installs_in_its_marketplace() {
    let home = tempdir().unwrap();
    let marketplace = home.path().join("plugins/cache/openai-curated-remote");
    fs::create_dir_all(&marketplace).unwrap();
    std::os::unix::fs::symlink(
        &marketplace,
        marketplace.join(".remote-plugin-install-staging"),
    )
    .unwrap();

    assert!(matches!(
        install_linear(home.path(), valid_remote_plugin_bundle()),
        Err(RemotePluginBundleInstallError::Store(
            PluginStoreError::Invalid(_)
        ))
    ));

    let mut workspace = valid_remote_plugin_bundle();
    workspace.scope = RemotePluginScope::Workspace;
    workspace.plugin_id.marketplace_name = REMOTE_WORKSPACE_MARKETPLACE_NAME.into();
    install_linear(home.path(), workspace).unwrap();
}

#[test]
fn staged_workspace_hooks_respect_manifest_format() {
    let home = tempdir().unwrap();
    let store = PluginStore::new(home.path().to_owned());
    let mut bundle = valid_remote_plugin_bundle();
    bundle.scope = RemotePluginScope::Workspace;
    bundle.plugin_id.marketplace_name = REMOTE_WORKSPACE_MARKETPLACE_NAME.into();
    let agent = json!({"$schema": AGENT_PLUGIN_SCHEMA_URI, "name": "linear"});
    let mut declared = agent.clone();
    declared["extensions"] = json!({"com.openai": {"hooks": "./hooks/hooks.json"}});

    for (path, manifest, expected) in [
        (".codex-plugin/plugin.json", json!({"name": "linear"}), true),
        ("plugin.json", declared, true),
        ("plugin.json", agent, false),
    ] {
        let bytes = tar_gz_bytes(&[
            (path, manifest.to_string().as_bytes(), /*mode*/ 0o644),
            ("hooks/hooks.json", br#"{"hooks":{}}"#, /*mode*/ 0o644),
        ]);
        let staged = stage_remote_plugin_bundle(&store, bundle.clone(), bytes).unwrap();
        assert_eq!(staged.hook_root.is_some(), expected, "{manifest}");
    }
}

#[test]
fn stages_the_bundle_and_receipt_before_upgrade_or_rollback() {
    let home = tempdir().unwrap();
    let store = PluginStore::new(home.path().to_owned());
    let id = valid_remote_plugin_bundle().plugin_id;
    let live = store.plugin_base_root(&id);
    let staging = home
        .path()
        .join("plugins/cache/openai-curated-remote/.remote-plugin-install-staging");
    let marker = live.join("previous-entry");
    for version in ["1", "2", "1"] {
        let mut bundle = valid_remote_plugin_bundle();
        bundle.plugin_version = version.into();
        let before = PluginStoreEntryState::read(live.as_path()).unwrap();
        let stage = stage_remote_plugin_bundle(&store, bundle, linear_bundle_bytes()).unwrap();
        assert_eq!(stage.directory.path().parent(), Some(staging.as_path()));
        let expected = PluginStoreEntryState::Remote {
            id: REMOTE_PLUGIN_ID.to_string(),
            version: Some(version.into()),
        };
        assert_eq!(
            PluginStoreEntryState::read(&stage.directory.path().join("entry")).unwrap(),
            expected
        );
        assert_eq!(PluginStoreEntryState::read(live.as_path()).unwrap(), before);
        assert!(matches!(
            replace_remote_plugin_root(live.as_path(), Some(&stage), &before),
            Ok(RemoteReplacement::Applied(_))
        ));
        assert!(!marker.as_path().exists());
        fs::write(marker.as_path(), "").unwrap();
        assert_eq!(
            PluginStoreEntryState::read(live.as_path()).unwrap(),
            expected
        );
    }
}

#[test]
fn concurrent_publication_recognizes_only_the_same_remote_release() {
    let home = tempdir().unwrap();
    let store = PluginStore::new(home.path().to_owned());
    let bundle = valid_remote_plugin_bundle();
    let live = store.plugin_base_root(&bundle.plugin_id);
    let before = PluginStoreEntryState::read(live.as_path()).unwrap();
    let install =
        |bundle| install_remote_plugin_bundle(&store, bundle, linear_bundle_bytes(), &before);
    let winner = install_linear(home.path(), bundle.clone()).unwrap();
    fs::write(live.join("winner").as_path(), "keep").unwrap();
    for different in [
        ValidatedRemotePluginBundle {
            plugin_version: "2.0.0".into(),
            ..bundle.clone()
        },
        ValidatedRemotePluginBundle {
            remote_plugin_id: "plugins~other".into(),
            ..bundle.clone()
        },
    ] {
        assert!(matches!(
            install(different),
            Err(RemotePluginBundleInstallError::Store(_))
        ));
    }
    assert_eq!(install(bundle.clone()).unwrap(), winner);
    assert_eq!(
        fs::read_to_string(live.join("winner").as_path()).unwrap(),
        "keep"
    );

    let manifest = live
        .join(&bundle.plugin_version)
        .join(".codex-plugin/plugin.json");
    let rejected = || {
        matches!(
            install(bundle.clone()),
            Err(RemotePluginBundleInstallError::Store(_))
        )
    };
    fs::remove_file(manifest.as_path()).unwrap();
    assert!(rejected());
    fs::write(manifest.as_path(), r#"{"name":"other"}"#).unwrap();
    assert!(rejected());
}

#[test]
fn backfill_checks_the_manifest_even_if_another_writer_created_the_receipt() {
    let home = tempdir().unwrap();
    let store = PluginStore::new(home.path().to_owned());
    let id = valid_remote_plugin_bundle().plugin_id;
    let root = store.plugin_root(&id, "1.0.0");
    let manifest = root.join(".codex-plugin/plugin.json");
    fs::create_dir_all(manifest.as_path().parent().unwrap()).unwrap();
    let backfill = || store.backfill_remote_plugin_id(&id, "1.0.0", REMOTE_PLUGIN_ID);
    assert!(backfill().is_err());
    fs::write(manifest.as_path(), r#"{"name":"other"}"#).unwrap();
    assert!(backfill().is_err());
    assert_eq!(store.remote_plugin_id(&id).unwrap(), None);
    store.write_remote_plugin_id(&id, REMOTE_PLUGIN_ID).unwrap();
    assert!(backfill().is_err());
    fs::write(manifest.as_path(), r#"{"name":"linear"}"#).unwrap();
    backfill().unwrap();
}

#[cfg(unix)]
#[test]
fn matching_version_backfills_through_a_link_and_upgrade_replaces_the_link() {
    let home = tempdir().unwrap();
    let store = PluginStore::new(home.path().to_owned());
    let bundle = valid_remote_plugin_bundle();
    let live = store.plugin_base_root(&bundle.plugin_id);
    let target = home.path().join("local");
    let manifest = target.join("1.0.0/.codex-plugin/plugin.json");
    fs::create_dir_all(manifest.parent().unwrap()).unwrap();
    fs::write(manifest, r#"{"name":"linear"}"#).unwrap();
    fs::create_dir_all(live.as_path().parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&target, live.as_path()).unwrap();

    assert!(
        store
            .backfill_remote_plugin_id(&bundle.plugin_id, &bundle.plugin_version, REMOTE_PLUGIN_ID)
            .is_err()
    );
    let receipt = target.join(REMOTE_PLUGIN_INSTALL_METADATA_FILE);
    assert!(!receipt.exists());
    store
        .backfill_remote_plugin_id(&bundle.plugin_id, "1.0.0", REMOTE_PLUGIN_ID)
        .unwrap();
    let backfilled = fs::read(&receipt).unwrap();
    let id = store.remote_plugin_id(&bundle.plugin_id).unwrap();
    assert_eq!(id.as_deref(), Some(REMOTE_PLUGIN_ID));
    assert_eq!(fs::read_link(live.as_path()).unwrap(), target);

    let installed = install_linear(home.path(), bundle).unwrap();
    assert!(!live.as_path().is_symlink());
    assert!(installed.installed_path.as_path().is_dir());
    assert!(target.join("1.0.0").is_dir());
    assert_eq!(fs::read(receipt).unwrap(), backfilled);
}

#[test]
fn reinstall_repairs_missing_or_corrupt_receipts() {
    for (version, receipt) in [
        ("", None),
        ("", Some(b"{")),
        ("1.0.0", None),
        ("1.2.3", None),
        ("1.2.3", Some(b"{")),
        ("1.2.3", Some(b"\xff")),
    ] {
        let home = tempdir().unwrap();
        let store = PluginStore::new(home.path().to_owned());
        let bundle = valid_remote_plugin_bundle();
        let live = store.plugin_base_root(&bundle.plugin_id);
        let root = live.as_path();
        fs::create_dir_all(root.join(version)).unwrap();
        if let Some(bytes) = receipt {
            fs::write(root.join(REMOTE_PLUGIN_INSTALL_METADATA_FILE), bytes).unwrap();
        }

        fs::write(root.join("leftover"), "old").unwrap();
        let installed = install_linear(home.path(), bundle).unwrap();
        assert!(!root.join("leftover").exists());
        let manifest = installed.installed_path.join(".codex-plugin/plugin.json");
        assert!(manifest.as_path().is_file());
        let id = store.remote_plugin_id(&installed.plugin_id).unwrap();
        assert_eq!(id.as_deref(), Some(REMOTE_PLUGIN_ID));
    }
}

#[cfg(unix)]
#[test]
fn reinstall_replaces_a_permission_denied_receipt() {
    use std::os::unix::fs::PermissionsExt;

    let home = tempdir().unwrap();
    let store = PluginStore::new(home.path().to_owned());
    let bundle = valid_remote_plugin_bundle();
    let live = store.plugin_base_root(&bundle.plugin_id);
    fs::create_dir_all(live.join("1.0.0").as_path()).unwrap();
    let receipt = live.join(REMOTE_PLUGIN_INSTALL_METADATA_FILE);
    fs::write(receipt.as_path(), "old").unwrap();
    fs::set_permissions(receipt.as_path(), fs::Permissions::from_mode(0o000)).unwrap();
    let installed = install_linear(home.path(), bundle).unwrap();
    let id = store.remote_plugin_id(&installed.plugin_id).unwrap();
    assert_eq!(id.as_deref(), Some(REMOTE_PLUGIN_ID));
}

#[test]
fn failed_receipt_write_does_not_activate_a_remote_bundle() {
    let home = tempdir().unwrap();
    let store = PluginStore::new(home.path().to_owned());
    let mut bundle = valid_remote_plugin_bundle();
    let live = store.plugin_base_root(&bundle.plugin_id);
    let mut conflict = bundle.clone();
    // Make the staged version directory collide with the receipt.
    conflict.plugin_version = REMOTE_PLUGIN_INSTALL_METADATA_FILE.into();
    assert!(matches!(
        install_linear(home.path(), conflict.clone()),
        Err(RemotePluginBundleInstallError::Store(
            PluginStoreError::Io { .. }
        ))
    ));
    assert!(!live.as_path().exists());

    bundle.remote_plugin_id = "x".repeat(MAX_REMOTE_PLUGIN_ID_BYTES);
    install_linear(home.path(), bundle.clone()).unwrap();
    let id = store.remote_plugin_id(&bundle.plugin_id).unwrap();
    assert_eq!(id.as_ref(), Some(&bundle.remote_plugin_id));
    let before = PluginStoreEntryState::read(live.as_path()).unwrap();
    bundle.plugin_version = "2.0.0".into();
    bundle.remote_plugin_id.push('x');
    for invalid in [conflict, bundle] {
        assert!(install_linear(home.path(), invalid).is_err());
        assert_eq!(PluginStoreEntryState::read(live.as_path()).unwrap(), before);
    }
}

#[test]
fn install_preserves_non_global_bundle_manifest_metadata() {
    let codex_home = tempdir().expect("tempdir");
    let bundle = validate_remote_plugin_bundle(
        REMOTE_PLUGIN_ID,
        "workspace-shared-with-me",
        RemotePluginScope::Workspace,
        "linear",
        Some("backend-version"),
        &RemotePluginArchiveDownload::new(Some(BUNDLE_URL.to_owned())),
        Some(serde_json::json!({"apps": {"remote": {"id": "remote-app"}}})),
    )
    .expect("valid install plan");

    let result = install_remote_plugin_bundle(
        &PluginStore::new(codex_home.path().to_owned()),
        bundle,
        tar_gz_bytes(&[
            (
                ".codex-plugin/plugin.json",
                br#"{"name":"linear","version":"bundle-version"}"#,
                /*mode*/ 0o644,
            ),
            (
                ".app.json",
                br#"{"apps":{"bundled":{"id":"bundled-app"}}}"#,
                /*mode*/ 0o644,
            ),
        ]),
        &PluginStoreEntryState::Absent,
    )
    .expect("install bundle");

    assert_eq!(result.plugin_version, "backend-version");
    let root = result.installed_path.as_path();
    assert_eq!(
        read_json(&root.join(".codex-plugin/plugin.json")),
        serde_json::json!({"name": "linear", "version": "bundle-version"})
    );
    assert_eq!(
        read_json(&root.join(".app.json")),
        serde_json::json!({"apps": {"bundled": {"id": "bundled-app"}}})
    );
}

#[test]
fn extraction_rejects_tar_path_traversal() {
    let destination = tempdir().expect("tempdir");
    let err = extract_plugin_bundle_tar_gz(
        &tar_gz_bytes_with_raw_path("../evil.txt", b"evil", /*mode*/ 0o644),
        destination.path(),
    )
    .expect_err("tar path traversal should be rejected");

    assert!(format!("{err}").contains("escapes extraction root"));
}

#[test]
fn extraction_rejects_total_size_over_limit() {
    let destination = tempdir().expect("tempdir");
    let err = extract_plugin_bundle_tar_gz_with_limits(
        &tar_gz_bytes(&[
            ("a.txt", b"1234", /*mode*/ 0o644),
            ("b.txt", b"5678", /*mode*/ 0o644),
        ]),
        destination.path(),
        /*max_total_bytes*/ 6,
    )
    .expect_err("oversized extracted bundle should be rejected");

    assert!(matches!(
        err,
        RemotePluginBundleInstallError::ExtractedBundleTooLarge { .. }
    ));
}

#[test]
fn extraction_supports_gnu_long_name_entries() {
    let destination = tempdir().expect("tempdir");
    let long_path = format!("{}/file.txt", ["segment"; 40].join("/"));

    extract_plugin_bundle_tar_gz(
        &tar_gz_bytes(&[(long_path.as_str(), b"long", /*mode*/ 0o644)]),
        destination.path(),
    )
    .expect("extract bundle with GNU long name entry");

    assert_eq!(
        std::fs::read(destination.path().join(long_path)).expect("read extracted file"),
        b"long"
    );
}

#[cfg(unix)]
#[test]
fn extraction_preserves_executable_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let destination = tempdir().expect("tempdir");
    extract_plugin_bundle_tar_gz(
        &tar_gz_bytes(&[
            (
                ".codex-plugin/plugin.json",
                b"{\"name\":\"linear\"}",
                /*mode*/ 0o644,
            ),
            ("bin/helper", b"#!/bin/sh\n", /*mode*/ 0o755),
        ]),
        destination.path(),
    )
    .expect("extract bundle");

    let mode = std::fs::metadata(destination.path().join("bin/helper"))
        .expect("helper metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o755);
}

fn read_json(path: &Path) -> JsonValue {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn validate_linear_bundle(
    version: Option<&str>,
    url: Option<&str>,
) -> Result<ValidatedRemotePluginBundle, RemotePluginBundleInstallError> {
    validate_remote_plugin_bundle(
        REMOTE_PLUGIN_ID,
        "openai-curated-remote",
        RemotePluginScope::Global,
        "linear",
        version,
        &RemotePluginArchiveDownload::new(url.map(str::to_owned)),
        /*app_manifest*/ None,
    )
}

fn valid_remote_plugin_bundle() -> ValidatedRemotePluginBundle {
    validate_linear_bundle(Some("1.2.3"), Some(BUNDLE_URL)).expect("valid install plan")
}

fn install_linear(
    home: &Path,
    bundle: ValidatedRemotePluginBundle,
) -> Result<PluginInstallResult, RemotePluginBundleInstallError> {
    let store = PluginStore::new(home.to_owned());
    let before = PluginStoreEntryState::read(store.plugin_base_root(&bundle.plugin_id).as_path())?;
    install_remote_plugin_bundle(&store, bundle, linear_bundle_bytes(), &before)
}

fn linear_bundle_bytes() -> Vec<u8> {
    tar_gz_bytes(&[(
        ".codex-plugin/plugin.json",
        br#"{"name":"linear","version":"1.2.3"}"#,
        /*mode*/ 0o644,
    )])
}

fn tar_gz_bytes(entries: &[(&str, &[u8], u32)]) -> Vec<u8> {
    let encoder = GzEncoder::new(Vec::new(), Compression::default());
    let mut tar = tar::Builder::new(encoder);
    for (path, contents, mode) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_size(contents.len() as u64);
        header.set_mode(*mode);
        tar.append_data(&mut header, path, *contents).unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap()
}

fn tar_gz_bytes_with_raw_path(path: &str, contents: &[u8], mode: u32) -> Vec<u8> {
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Regular);
    header.set_size(contents.len() as u64);
    header.set_mode(mode);
    // Bypass the builder's path validation to exercise the extractor with "../".
    header.as_mut_bytes()[..path.len()].copy_from_slice(path.as_bytes());
    header.set_cksum();

    let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
    tar.append(&header, contents).unwrap();
    tar.into_inner().unwrap().finish().unwrap()
}
