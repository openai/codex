use super::*;
use codex_app_server_protocol::convert_patch_changes;
use codex_protocol::protocol::FileChange;
use codex_utils_path_uri::LegacyAppPathString;
use pretty_assertions::assert_eq;

#[test]
fn compact_patches_retain_full_changes_and_failure_details() {
    let patch = new_patch_event(
        convert_patch_changes(
            &HashMap::from([
                (
                    PathBuf::from("new.txt"),
                    FileChange::Add {
                        content: "one\ntwo\nthree\nfour\nfive\n".into(),
                    },
                ),
                (
                    PathBuf::from("existing.txt"),
                    FileChange::Update {
                        unified_diff: "@@ -1,3 +1,3 @@\n context\n-before\n+after\n tail\n".into(),
                        move_path: None,
                    },
                ),
            ]),
            /*environment_cwd*/ None,
        ),
        Path::new("."),
    );
    assert_eq!(patch.tool_call_labels(), ["Edited files"]);
    let failure = new_patch_apply_failure("first\nsecond\nthird\nfourth diagnostic".into());
    let missing = new_patch_apply_failure(String::new());
    let mut snapshots = Vec::new();
    for (label, cell) in [
        ("patch", &patch as &dyn HistoryCell),
        ("failure", &failure),
        ("missing diagnostics", &missing),
    ] {
        let compact = visible_lines(cell.compact_hyperlink_lines(/*width*/ 40));
        let full = visible_lines(cell.transcript_hyperlink_lines(/*width*/ 40));
        snapshots.push(format!(
            "{label}\nCompact\n{}\nFull\n{}",
            Text::from(compact),
            Text::from(full)
        ));
    }
    insta::assert_snapshot!(snapshots.join("\n\n"));
}

#[test]
fn generated_images_keep_the_label_without_linking_a_different_machine() {
    let saved = |wire: &str, server| {
        let item = serde_json::from_value(serde_json::json!({
            "id": "image", "status": "completed", "result": "",
            "savedPath": if cfg!(windows) { "D:/work/report.png" } else { "/work/report.png" },
            "savedPathUri": wire
        }))
        .unwrap();
        let cell = new_image_generation_call(item, Some(server));
        assert!(cell.raw_lines().last().unwrap().to_string().ends_with(wire));
        cell
    };
    let linked = |cell: &ImageGenerationHistoryCell| {
        cell.display_hyperlink_lines(/*width*/ 120)
            .iter()
            .any(|line| !line.hyperlinks.is_empty())
    };
    let unowned = serde_json::from_value(serde_json::json!({
        "id": "old", "status": "completed", "result": "",
        "savedPath": if cfg!(windows) { "D:/work/report.png" } else { "/work/report.png" }
    }))
    .unwrap();
    let unowned = new_image_generation_call(unowned, Some(PathConvention::native()));
    assert!(!linked(&unowned));
    assert_eq!(unowned.image_path(), None);

    let remote = saved("env://build/work/report.png", PathConvention::native());
    assert!(!linked(&remote));
    assert_eq!(remote.image_path(), None);

    let (wire, server) = if cfg!(windows) {
        ("env://local/work/report.png", PathConvention::Posix)
    } else {
        ("env://local/D:/work/report.png", PathConvention::Windows)
    };
    let foreign = saved(wire, server);
    assert!(linked(&foreign));
    assert_eq!(foreign.image_path(), None);
    assert!(!linked(&saved(wire, PathConvention::native())));

    let share = saved("env://local//server/share/a.png", PathConvention::Windows);
    assert!(!linked(&share));
    assert_eq!(share.image_path(), None);

    let raw = saved("env://local/work/%FF", PathConvention::Posix);
    assert!(!linked(&raw));
    #[cfg(unix)]
    assert_eq!(
        raw.image_path()
            .unwrap()
            .as_path()
            .as_os_str()
            .as_encoded_bytes(),
        b"/work/\xff"
    );
}

#[test]
fn a_display_name_is_not_a_local_image() {
    let path = LegacyAppPathString::from_string("/C:/a.md");
    let local = image_preview(Some(&path), /*owner*/ None).unwrap();
    assert_eq!(reader_path(&local).as_deref(), Some("/C:/a.md"));
    #[cfg(unix)]
    assert_eq!(
        local.to_abs_path().unwrap().as_path(),
        Path::new("/C:/a.md")
    );
    for wire in [
        "env://build/work/a.md",
        "env://local//server/share/a.md",
        "env://local/C:/NUL.txt",
    ] {
        let owner = EnvironmentPathUri::try_from(wire.to_owned()).unwrap();
        let cell = new_view_image_tool_call("view".into(), path.clone(), Some(&owner));
        assert_eq!(cell.image_path(), None);
        assert_eq!(cell.path_label, wire);
    }
}

#[test]
fn viewed_image_retains_original_path_in_details() {
    for path in [
        "/workspace/assets/example.png",
        "c:/workspace/assets/example.png",
        r"C:\workspace\assets\example.png",
    ] {
        let cell = new_view_image_tool_call(
            "view".to_string(),
            LegacyAppPathString::from_string(path),
            /*owner*/ None,
        );
        assert_eq!(cell.image_path(), None);
        assert_eq!(
            cell.display_lines(/*width*/ 80)
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            vec!["• Viewed image example.png"]
        );
        assert_eq!(
            cell.raw_lines(),
            vec![Line::from(format!("Viewed image {path}"))]
        );
        assert_eq!(
            cell.transcript_lines(/*width*/ 200)
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            vec![format!("• Viewed image {path}")]
        );
    }
}

#[test]
fn viewed_image_narrow_summary() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("very-long-screenshot #5.png");
    image::RgbaImage::new(1, 1).save(&path).unwrap();
    let url = Url::from_file_path(path.canonicalize().unwrap()).unwrap();
    let mut cell = new_view_image_tool_call(
        "view".into(),
        LegacyAppPathString::from_path(&path),
        Some(&crate::test_support::local_image_uri(&path)),
    );
    cell.link_local_image();
    let compact = cell.compact_hyperlink_lines(/*width*/ 32);
    let expanded = cell.expanded_hyperlink_lines(u16::MAX);
    for row in [&compact[0], &expanded[0]] {
        let [link] = row.hyperlinks.as_slice() else {
            panic!("expected one image link")
        };
        assert_eq!(
            (link.columns.clone(), link.terminal_destination()),
            (15..row.width(), Some(url.to_string()))
        );
    }
    insta::assert_snapshot!(compact[0].line.to_string());
}

#[test]
fn failed_patch_keeps_diagnostics_beyond_the_legacy_preview() {
    let diagnostics = (1..=12)
        .map(|line| format!("diagnostic line {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    let cell = new_patch_apply_failure(diagnostics.clone());
    assert_eq!(
        cell.raw_lines(),
        std::iter::once(Line::from("Failed to apply patch"))
            .chain(diagnostics.lines().map(|line| Line::from(line.to_owned())))
            .collect::<Vec<_>>()
    );
}
