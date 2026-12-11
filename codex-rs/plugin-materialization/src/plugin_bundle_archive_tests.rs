#![cfg(test)]

use super::*;
use tempfile::tempdir;

#[cfg(windows)]
#[test]
fn rejects_nested_drive_prefixes() {
    for path in ["package/C:../file", r"package\d:\file"] {
        assert!(matches!(
            checked_tar_output_path(Path::new(r"C:\staging"), Path::new(path)),
            Err(PluginBundleUnpackError::InvalidBundle(_))
        ));
    }
}

#[test]
fn portable_root_manifest_can_be_packed_and_unpacked() {
    let source = tempdir().expect("source tempdir");
    fs::write(
        source.path().join("plugin.json"),
        r#"{"$schema":"https://agent-plugins.org/schemas/1.0.0/plugin.schema.json","name":"portable"}"#,
    )
    .expect("write portable manifest");
    let skills = Path::new("skills").join(["segment"; 40].join("/"));
    fs::create_dir_all(source.path().join(&skills)).expect("create skill directory");
    fs::write(source.path().join(&skills).join("SKILL.md"), "# Demo\n").expect("write skill");

    let archive =
        pack_plugin_bundle_tar_gz(source.path(), 1024 * 1024).expect("pack portable plugin");
    let destination = tempdir().expect("destination tempdir");
    unpack_plugin_bundle_tar_gz(&archive, destination.path(), 1024 * 1024)
        .expect("unpack portable plugin");

    assert!(destination.path().join("plugin.json").is_file());
    assert!(destination.path().join(&skills).join("SKILL.md").is_file());
}

#[test]
fn invalid_portable_manifest_is_rejected_before_packing() {
    let source = tempdir().expect("source tempdir");
    fs::write(
        source.path().join("plugin.json"),
        r#"{"$schema":"https://agent-plugins.org/schemas/1.0.0/plugin.schema.json","name":"UPPER"}"#,
    )
    .expect("write invalid portable manifest");

    let error = pack_plugin_bundle_tar_gz(source.path(), 1024 * 1024)
        .expect_err("invalid Agent Plugin manifest should fail");

    assert!(matches!(
        error,
        PluginBundlePackError::InvalidPluginPath { .. }
    ));
}

#[test]
fn npm_extraction_never_reuses_an_existing_directory() {
    let staging = tempdir().unwrap();
    let destination = staging.path().join("extracted");
    fs::create_dir(&destination).unwrap();
    let archive = npm_archive();
    assert!(unpack_npm_plugin_package(&archive, &staging).is_err());
    assert!(!destination.join("package").exists());
}

#[cfg(unix)]
#[test]
fn npm_extraction_never_follows_a_redirected_destination() {
    let staging = tempdir().unwrap();
    let elsewhere = tempdir().unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), staging.path().join("extracted")).unwrap();
    assert!(unpack_npm_plugin_package(&npm_archive(), &staging).is_err());
    assert!(!elsewhere.path().join("package").exists());
}

fn npm_archive() -> Vec<u8> {
    let encoder = GzEncoder::new(Vec::new(), Compression::default());
    let mut archive = tar::Builder::new(encoder);
    let mut header = tar::Header::new_gnu();
    header.set_mode(0o644);
    header.set_size(2);
    archive
        .append_data(&mut header, "package/package.json", &b"{}"[..])
        .unwrap();
    archive.into_inner().unwrap().finish().unwrap()
}
