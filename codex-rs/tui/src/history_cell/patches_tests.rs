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
fn viewed_image_retains_original_path_in_details() {
    for path in [
        "/workspace/assets/example.png",
        r"C:\workspace\assets\example.png",
    ] {
        let cell =
            new_view_image_tool_call("view".to_string(), LegacyAppPathString::from_string(path));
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
    let mut cell = new_view_image_tool_call("view".into(), LegacyAppPathString::from_path(&path));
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
