use super::super::PreviousSectionState;
use super::super::WorldState;
use super::super::test_support::render_section_cases;
use super::*;
use crate::context::world_state::test_support::FragmentSectionTestExt as _;
use anyhow::Result;
use codex_environment_id::RegisteredEnvironmentId;
use codex_exec_server::LOCAL_ENVIRONMENT_ID;
use codex_protocol::models::PermissionProfile;
use codex_protocol::permissions::NetworkSandboxPolicy;
use codex_protocol_test_support::ContentItemTestExt;
use pretty_assertions::assert_eq;
use serde_json::json;

#[cfg(windows)]
#[tokio::test]
async fn reads_the_installed_powershell_version() {
    let shell = which::which("powershell.exe").expect("Windows PowerShell is unavailable");
    // The real query checks availability in one launch, outside the two-second probe deadline.
    let output = powershell_version_command(shell.as_path())
        .output()
        .await
        .expect("start Windows PowerShell");
    parse_powershell_version(output).expect("Windows PowerShell must report a parseable version");
}

#[test]
fn snapshots() -> Result<()> {
    use PreviousSectionState::Absent;
    use PreviousSectionState::Known;
    use PreviousSectionState::Unknown;

    let registered = RegisteredEnvironmentId::new;
    let full = EnvironmentsState {
        environments: [
            (registered("laptop"), legacy_owner("file:///repo", "zsh")?),
            (
                registered("devbox"),
                available("file:///workspace", "bash")?,
            ),
        ]
        .into_iter()
        .collect(),
        ..Default::default()
    };
    let before_environment_changes = EnvironmentsState {
        environments: [
            (registered("laptop"), legacy_owner("file:///repo", "bash")?),
            (registered("devbox"), starting("file:///workspace")?),
            (registered("old"), available("file:///old", "sh")?),
        ]
        .into_iter()
        .collect(),
        ..Default::default()
    };
    let after_environment_changes = EnvironmentsState {
        environments: [
            (registered("laptop"), legacy_owner("file:///repo", "zsh")?),
            (
                registered("devbox"),
                available("file:///workspace", "powershell")?,
            ),
            (registered("remote"), starting("file:///remote")?),
        ]
        .into_iter()
        .collect(),
        ..Default::default()
    };
    let environments = EnvironmentsState {
        environments: [(
            registered(LOCAL_ENVIRONMENT_ID),
            available("file:///repo", "zsh")?,
        )]
        .into_iter()
        .collect(),
        ..Default::default()
    };
    let before_turn_context_changes = EnvironmentsState {
        current_date: Some("2026-06-19".to_string()),
        timezone: Some("UTC".to_string()),
        network: Some(NetworkContext::new(
            vec!["old.example.com".to_string()],
            vec![],
        )),
        filesystem: Some(FileSystemContext::from_permission_profile(
            &PermissionProfile::Disabled,
            &[],
            FileSystemFormat::Full,
        )),
        ..environments.clone()
    };
    let after_turn_context_changes = EnvironmentsState {
        current_date: Some("2026-06-20".to_string()),
        timezone: Some("America/Los_Angeles".to_string()),
        network: Some(NetworkContext::new(
            vec!["new.example.com".to_string()],
            vec!["blocked.example.com".to_string()],
        )),
        filesystem: Some(FileSystemContext::from_permission_profile(
            &PermissionProfile::External {
                network: NetworkSandboxPolicy::Restricted,
            },
            &[],
            FileSystemFormat::Full,
        )),
        ..environments
    };
    let foreign_windows = EnvironmentsState {
        environments: [(
            registered("remote"),
            available("file:///C:/windows", "powershell")?,
        )]
        .into_iter()
        .collect(),
        filesystem: Some(FileSystemContext::from_permission_profile(
            &PermissionProfile::Disabled,
            &[],
            FileSystemFormat::Full,
        )),
        ..Default::default()
    };
    let unknown_shell = EnvironmentsState {
        environments: [(
            registered(LOCAL_ENVIRONMENT_ID),
            EnvironmentState {
                cwd: PathUri::parse("file:///repo")?,
                status: EnvironmentStatus::Available,
                error: None,
                shell: None,
                legacy_designation: false,
                filesystem: None,
                network_access: None,
            },
        )]
        .into_iter()
        .collect(),
        ..Default::default()
    };
    let known_shell = EnvironmentsState {
        environments: [(
            registered(LOCAL_ENVIRONMENT_ID),
            available("file:///repo", "zsh")?,
        )]
        .into_iter()
        .collect(),
        ..Default::default()
    };
    let legacy_environment = EnvironmentsState {
        environments: [(
            registered(LOCAL_ENVIRONMENT_ID),
            available("file:///repo", "bash")?,
        )]
        .into_iter()
        .collect(),
        ..Default::default()
    };
    let empty = EnvironmentsState::default();

    insta::assert_snapshot!(render_section_cases(&[
        (Absent, Absent),
        (Absent, Known(&full)),
        (Unknown, Known(&full)),
        (
            Known(&before_environment_changes),
            Known(&after_environment_changes),
        ),
        (
            Known(&before_turn_context_changes),
            Known(&after_turn_context_changes),
        ),
        (Absent, Known(&foreign_windows)),
        (Known(&unknown_shell), Known(&known_shell)),
        (Known(&legacy_environment), Known(&empty)),
    ]));
    Ok(())
}

#[test]
fn legacy_designation_is_replaced_once_on_resume() -> Result<()> {
    let registered = RegisteredEnvironmentId::new;
    let state = EnvironmentsState {
        environments: [
            (registered("local"), available("file:///local", "bash")?),
            (registered("remote"), available("file:///remote", "zsh")?),
        ]
        .into_iter()
        .collect(),
        per_environment: true,
        ..Default::default()
    };
    let (snapshot, full) = state.render_fragment_diff(PreviousSectionState::Absent);
    let current = serde_json::to_value(snapshot)?;
    let mut legacy = current.clone();
    legacy["environments"]["remote"]["is_primary"] = json!(true);
    let previous = serde_json::from_value(legacy)?;
    let (next, update) = state.render_fragment_diff(PreviousSectionState::Known(&previous));
    assert_eq!(update.unwrap().body(), full.unwrap().body());
    assert_eq!(serde_json::to_value(&next)?, current);
    let restored = serde_json::from_value(current)?;
    assert!(
        state
            .render_fragment_diff(PreviousSectionState::Known(&restored))
            .1
            .is_none()
    );
    Ok(())
}

#[test_case::test_case("local")]
#[test_case::test_case("env007"; "registered name resembles an alias")]
fn legacy_single_environment_snapshot_preserves_environment_and_refreshes_date(
    registered: &str,
) -> Result<()> {
    let environment = EnvironmentsState {
        environments: [(
            RegisteredEnvironmentId::new(registered),
            legacy_owner("file:///repo", "bash")?,
        )]
        .into_iter()
        .collect(),
        ..Default::default()
    };
    let mut legacy_value = json!({
        "environments": {
            (registered): {
                "cwd": PathUri::parse("file:///repo")?.inferred_native_path_string(),
                "status": "available",
                "shell": "bash",
            },
        },
    });
    let legacy_snapshot = serde_json::from_value::<EnvironmentsSnapshot>(legacy_value.clone())?;

    assert!(
        environment
            .render_fragment_diff(PreviousSectionState::Known(&legacy_snapshot))
            .1
            .is_none()
    );
    assert_eq!(
        serde_json::to_value(
            environment
                .render_fragment_diff(PreviousSectionState::Absent)
                .0
                .unwrap()
        )?["environments"],
        legacy_value["environments"]
    );

    let environment = EnvironmentsState {
        current_date: Some("2026-06-19".to_string()),
        ..environment
    };
    legacy_value["current_date"] = json!("2026-06-19");
    let legacy_snapshot = serde_json::from_value(legacy_value)?;
    assert!(
        environment
            .render_fragment_diff(PreviousSectionState::Known(&legacy_snapshot))
            .1
            .is_none()
    );
    let environment = EnvironmentsState {
        current_date_is_utc: true,
        ..environment
    };
    let (snapshot, update) =
        environment.render_fragment_diff(PreviousSectionState::Known(&legacy_snapshot));
    assert_eq!(
        update
            .expect("legacy date should be refreshed")
            .render()
            .expect_text(),
        "<environment_context>\n  <current_date_utc>2026-06-19</current_date_utc>\n</environment_context>"
    );
    let snapshot = serde_json::from_value(serde_json::to_value(snapshot.unwrap())?)?;
    assert!(
        environment
            .render_fragment_diff(PreviousSectionState::Known(&snapshot))
            .1
            .is_none()
    );

    Ok(())
}

#[tokio::test]
async fn assigned_environment_ids_survive_detach_and_full_render() -> Result<()> {
    use super::super::ModelIds;

    let (_, turn) = crate::session::tests::make_session_and_context().await;
    let mapping = SessionModelIdMapping::new(
        codex_protocol::SessionId::new(),
        Ok(Arc::new(codex_state::MemoryModelIdStore::default())),
    )
    .start_short_environment_ids()
    .await?;
    let selected = &turn.initial_environments;
    let pairs = selected.environment_ids(&mapping).await?;
    let first = WorldState {
        model_ids: Some(ModelIds::for_step(&pairs, /*baseline*/ None)?),
        ..WorldState::default()
    };
    let (baseline, _) = first.render_full();

    let compacted = WorldState {
        model_ids: Some(ModelIds::for_step(&[], Some(&baseline))?),
        ..WorldState::default()
    };
    let (snapshot, updates) = compacted.render_full();
    assert_eq!(snapshot, baseline);
    assert!(updates.is_empty());

    let empty = TurnEnvironmentSnapshot::default();
    let names = selected.environment_names(&mapping).await?;
    assert!(empty.environment_names(&mapping).await?.is_assigned());
    let alias = pairs[0].model().to_string();
    assert!(empty.get_by_name(&names, &alias).is_none());
    assert!(selected.get_by_name(&names, &alias).is_some());
    assert_eq!(selected.environment_ids(&mapping).await?, pairs);
    Ok(())
}

/// The two prompt modes project permissions with the configured grouping.
#[tokio::test]
async fn environment_info_preserves_the_configured_permission_layout() -> Result<()> {
    let (_session, mut turn) = crate::session::tests::make_session_and_context().await;
    for per_environment in [false, true] {
        Arc::make_mut(&mut turn.config)
            .features
            .set_enabled(Feature::PerEnvironmentContext, per_environment)
            .unwrap();
        for mode in [
            EnvironmentContextMode::Inline,
            EnvironmentContextMode::Roster,
        ] {
            let state = EnvironmentsState::from_turn_context_with_environments(
                &turn,
                &turn.initial_environments,
                /*current_date*/ None,
                /*mapping*/ None,
                mode,
            )
            .await?;
            let (_, _, environment) = state.environments.iter().next().unwrap();
            assert_eq!(state.filesystem.is_some(), !per_environment);
            assert_eq!(environment.filesystem.is_some(), per_environment);
            assert_eq!(environment.network_access.is_some(), per_environment);
        }
    }
    Ok(())
}

/// Roster updates depend on displayed IDs. Lookup details can change between turns
/// while the same roster stays in history, including after resume.
#[test]
fn environment_info_roster_after_resume() -> Result<()> {
    let state = EnvironmentsState {
        mode: EnvironmentContextMode::Roster,
        per_environment: true,
        environments: [(
            RegisteredEnvironmentId::new("devbox"),
            EnvironmentState {
                network_access: Some(NetworkAccess::Enabled),
                ..available("file:///repo", "bash")?
            },
        )]
        .into_iter()
        .collect(),
        ..Default::default()
    };
    let current = serde_json::from_value(json!({"environments": {}, "roster": ["devbox"]}))?;
    let (_, update) = state.render_fragment_diff(PreviousSectionState::Known(&current));
    assert!(update.is_none());

    // The same registered executor used to appear under its alias.
    let aliased = serde_json::from_value(json!({"environments": {}, "roster": ["env731"]}))?;
    let (_, update) = state.render_fragment_diff(PreviousSectionState::Known(&aliased));
    assert_eq!(
        update.unwrap().render().expect_text(),
        r#"<environment_context><environment id="devbox"/></environment_context>"#
    );

    let with_children = state
        .clone()
        .with_subagents(r#"<agent name="/root/worker" />"#.to_string());
    assert_eq!(
        with_children.render().expect_text(),
        r#"<environment_context><environment id="devbox"/>
  <subagents>
    <agent name="/root/worker" />
  </subagents>
</environment_context>"#
    );

    let fallback = EnvironmentsState {
        mode: EnvironmentContextMode::Inline,
        current_date: Some("2026-06-19".to_string()),
        current_date_is_utc: true,
        timezone: Some("UTC".to_string()),
        shell_version: Some("7.5".to_string()),
        ..state.clone()
    };
    let (inline_snapshot, inline) =
        fallback.render_fragment_diff(PreviousSectionState::Known(&current));
    assert_eq!(inline.unwrap().render(), fallback.render());

    let (_, restored) =
        state.render_fragment_diff(PreviousSectionState::Known(&inline_snapshot.unwrap()));
    assert_eq!(restored.unwrap().render(), state.render());

    let detached = EnvironmentsState {
        environments: Environments::default(),
        ..state
    };
    let (saved, empty) = detached.render_fragment_diff(PreviousSectionState::Known(&current));
    assert_eq!(empty.unwrap().render(), detached.render());
    assert_eq!(
        detached.render().expect_text(),
        "<environment_context></environment_context>"
    );
    assert!(
        detached
            .render_fragment_diff(PreviousSectionState::Known(&saved.unwrap()))
            .1
            .is_none()
    );
    Ok(())
}

/// A mid-window merge patch must remove the inline facts from disk so a downgraded
/// reader will send them again. The new reader can still recognize the retained roster.
#[test]
fn roster_checkpoint_restores_inline_facts_after_downgrade() -> Result<()> {
    let inline = EnvironmentsState {
        environments: [(
            RegisteredEnvironmentId::new("devbox"),
            available("file:///repo", "bash")?,
        )]
        .into_iter()
        .collect(),
        current_date: Some("2026-06-19".to_string()),
        timezone: Some("UTC".to_string()),
        ..Default::default()
    };
    let roster = EnvironmentsState {
        mode: EnvironmentContextMode::Roster,
        ..inline.clone()
    };
    let (mut persisted, _) = WorldState::render_section(inline.clone(), /*previous*/ None, []);
    let (checkpoint, _) = WorldState::render_section(roster.clone(), Some(&persisted), []);
    persisted.apply_merge_patch(&checkpoint.merge_patch_from(&persisted).unwrap());
    assert_eq!(
        serde_json::to_value(&persisted)?,
        json!({"environments": {"environments": {}, "roster": ["devbox"]}})
    );

    let mut changed = roster;
    changed.environments = [(
        RegisteredEnvironmentId::new("devbox"),
        starting("file:///another-repo")?,
    )]
    .into_iter()
    .collect();
    let (same_checkpoint, updates) = WorldState::render_section(changed, Some(&persisted), []);
    assert!(updates.is_empty());
    assert_eq!(same_checkpoint, persisted);

    // Older clients deserialize the known fields and ignore the new roster key.
    let mut section = persisted
        .into_object()
        .remove(EnvironmentsState::ID)
        .unwrap();
    section.as_object_mut().unwrap().remove("roster");
    let old_view = serde_json::from_value(section)?;
    let (restored, update) = inline.render_fragment_diff(PreviousSectionState::Known(&old_view));
    assert_eq!(update.unwrap().render(), inline.render());
    let (_, repeat) = inline.render_fragment_diff(PreviousSectionState::Known(&restored.unwrap()));
    assert!(repeat.is_none());
    Ok(())
}

/// Each ID stays in its own attribute even when a name contains whitespace, a quote,
/// or text that would otherwise close the environment context.
#[test]
fn environment_info_keeps_registered_ids_distinct() -> Result<()> {
    let state = EnvironmentsState {
        mode: EnvironmentContextMode::Roster,
        per_environment: true,
        environments: [
            (
                RegisteredEnvironmentId::new("local"),
                available("file:///repo", "bash")?,
            ),
            (
                RegisteredEnvironmentId::new("dev box"),
                starting("file:///remote")?,
            ),
            (
                RegisteredEnvironmentId::new(r#"x"</environment_context>"#),
                starting("file:///other")?,
            ),
        ]
        .into_iter()
        .collect(),
        ..Default::default()
    };
    assert_eq!(
        state.render().expect_text(),
        r#"<environment_context><environment id="dev box"/><environment id="local"/><environment id="x&quot;&lt;/environment_context&gt;"/></environment_context>"#
    );
    Ok(())
}

/// Removal after resume uses the recorded alias, and an empty window keeps its naming mode.
#[test]
fn assigned_snapshot_survives_resume_and_last_removal() -> Result<()> {
    let mut saved = json!({
        "uses_model_ids": true,
        "current_date": null,
        "timezone": null,
        "network": null,
        "filesystem": null,
        "subagents": null,
        "environments": {
            "ci": { "model_id": 731, "cwd": "/repo", "status": "available", "shell": "bash" }
        }
    });
    let previous: EnvironmentsSnapshot = serde_json::from_value(saved.clone())?;
    assert_eq!(serde_json::to_value(&previous)?, saved);

    let empty = EnvironmentsState {
        environments: Environments::Assigned(Vec::new()),
        ..Default::default()
    };
    let (snapshot, removal) = empty.render_fragment_diff(PreviousSectionState::Known(&previous));
    assert_eq!(
        removal.unwrap().render().expect_text(),
        "<environment_context>\n  <environments>\n    <environment id=\"env731\" status=\"unavailable\" />\n  </environments>\n</environment_context>"
    );
    let snapshot: EnvironmentsSnapshot =
        serde_json::from_value(serde_json::to_value(snapshot.unwrap())?)?;
    saved["environments"] = json!({});
    assert_eq!(serde_json::to_value(snapshot)?, saved);
    Ok(())
}

/// A mismatched naming mode gives us no reliable name for a detached executor.
#[test]
fn inconsistent_saved_names_refresh_context_without_guessing_removals() -> Result<()> {
    let current = EnvironmentsState {
        environments: [(
            RegisteredEnvironmentId::new("local"),
            legacy_owner("file:///repo", "bash")?,
        )]
        .into_iter()
        .collect(),
        ..Default::default()
    };
    for (uses_model_ids, model_id) in [(true, None), (false, Some(731))] {
        let previous = serde_json::from_value(json!({
            "uses_model_ids": uses_model_ids,
            "environments": {
                "ci": { "model_id": model_id, "cwd": "/repo", "status": "available", "shell": "bash" }
            }
        }))?;
        let (_, update) = current.render_fragment_diff(PreviousSectionState::Known(&previous));
        assert_eq!(
            update.unwrap().render().expect_text(),
            current.render().expect_text()
        );
    }
    Ok(())
}

#[test]
fn crossing_single_environment_boundary_restates_current_environments() -> Result<()> {
    let registered = RegisteredEnvironmentId::new;
    let single = EnvironmentsState {
        environments: [(registered("local"), legacy_owner("file:///local", "bash")?)]
            .into_iter()
            .collect(),
        ..Default::default()
    };
    let local_cwd = PathUri::parse("file:///local")?.inferred_native_path_string();
    let remote_cwd = PathUri::parse("file:///remote")?.inferred_native_path_string();

    for (local_legacy_designation, remote_legacy_designation) in [(true, false), (false, true)] {
        let multiple = EnvironmentsState {
            environments: [
                (
                    registered("local"),
                    EnvironmentState {
                        legacy_designation: local_legacy_designation,
                        ..available("file:///local", "bash")?
                    },
                ),
                (
                    registered("remote"),
                    EnvironmentState {
                        legacy_designation: remote_legacy_designation,
                        ..available("file:///remote", "zsh")?
                    },
                ),
            ]
            .into_iter()
            .collect(),
            ..Default::default()
        };

        let expanded = multiple
            .render_fragment_diff(PreviousSectionState::Known(
                &single
                    .render_fragment_diff(PreviousSectionState::Absent)
                    .0
                    .unwrap(),
            ))
            .1
            .expect("adding an environment should update the model")
            .render()
            .expect_text();
        assert_eq!(
            expanded,
            format!(
                "<environment_context>\n  <environments>\n    <environment id=\"local\" primary=\"{local_legacy_designation}\">\n      <cwd>{local_cwd}</cwd>\n      <shell>bash</shell>\n    </environment>\n    <environment id=\"remote\" primary=\"{remote_legacy_designation}\">\n      <cwd>{remote_cwd}</cwd>\n      <shell>zsh</shell>\n    </environment>\n  </environments>\n</environment_context>"
            )
        );

        let reduced = single
            .render_fragment_diff(PreviousSectionState::Known(
                &multiple
                    .render_fragment_diff(PreviousSectionState::Absent)
                    .0
                    .unwrap(),
            ))
            .1
            .expect("removing an environment should update the model")
            .render()
            .expect_text();
        assert_eq!(
            reduced,
            format!(
                "<environment_context>\n  <environments>\n    <environment id=\"local\" primary=\"true\">\n      <cwd>{local_cwd}</cwd>\n      <shell>bash</shell>\n    </environment>\n    <environment id=\"remote\" status=\"unavailable\" />\n  </environments>\n</environment_context>"
            )
        );
    }

    Ok(())
}

fn available(cwd: &str, shell: &str) -> Result<EnvironmentState> {
    Ok(EnvironmentState {
        cwd: PathUri::parse(cwd)?,
        status: EnvironmentStatus::Available,
        error: None,
        shell: Some(shell.to_string()),
        legacy_designation: false,
        filesystem: None,
        network_access: None,
    })
}

fn legacy_owner(cwd: &str, shell: &str) -> Result<EnvironmentState> {
    Ok(EnvironmentState {
        legacy_designation: true,
        ..available(cwd, shell)?
    })
}

fn starting(cwd: &str) -> Result<EnvironmentState> {
    Ok(EnvironmentState {
        cwd: PathUri::parse(cwd)?,
        status: EnvironmentStatus::Starting,
        error: None,
        shell: None,
        legacy_designation: false,
        filesystem: None,
        network_access: None,
    })
}

#[test]
fn failure_context_is_escaped_incremental_and_cleared_on_recovery() -> Result<()> {
    let failed = EnvironmentsState {
        environments: [(
            RegisteredEnvironmentId::new("remote"),
            EnvironmentState {
                cwd: PathUri::parse("file:///workspace")?,
                status: EnvironmentStatus::Failed,
                error: Some("Repository <empty> & unavailable".to_string()),
                shell: None,
                legacy_designation: false,
                filesystem: None,
                network_access: None,
            },
        )]
        .into_iter()
        .collect(),
        ..Default::default()
    };
    insta::assert_snapshot!(failed.body().expect_text(), @r#"

      <environments>
        <environment id="remote">
          <cwd>/workspace</cwd>
          <status>failed</status>
          <error>Repository &lt;empty&gt; &amp; unavailable</error>
        </environment>
      </environments>
    "#);
    assert!(
        failed
            .render_fragment_diff(PreviousSectionState::Known(
                &failed
                    .render_fragment_diff(PreviousSectionState::Absent)
                    .0
                    .unwrap()
            ))
            .1
            .is_none()
    );
    let recovered = EnvironmentsState {
        environments: [(
            RegisteredEnvironmentId::new("remote"),
            available("file:///workspace", "bash")?,
        )]
        .into_iter()
        .collect(),
        ..Default::default()
    };
    let update = recovered
        .render_fragment_diff(PreviousSectionState::Known(
            &failed
                .render_fragment_diff(PreviousSectionState::Absent)
                .0
                .unwrap(),
        ))
        .1
        .expect("recovery must be visible to the model");
    assert!(!update.body().expect_text().contains("<error>"));
    assert!(update.body().expect_text().contains("<shell>bash</shell>"));
    Ok(())
}

#[test]
fn failure_context_limits_total_detail_bytes_at_utf8_boundaries() {
    use codex_protocol::protocol::EnvironmentConfigState;
    use codex_protocol::protocol::TurnEnvironmentSelection;
    let long_error = "界".repeat(300);
    let mut snapshot = TurnEnvironmentSnapshot::default();
    for (index, error) in [long_error.as_str(), &long_error, &long_error, "abc", "d"]
        .into_iter()
        .enumerate()
    {
        snapshot.push_failed(
            TurnEnvironmentSelection {
                selected_capability_roots: Default::default(),
                environment_id: format!("remote-{index}"),
                cwd: PathUri::parse("file:///workspace").unwrap(),
                workspace_roots: Vec::new(),
                config: EnvironmentConfigState::FromThread,
            },
            error,
        );
    }
    let states: Vec<_> = environment_states(
        &snapshot,
        /*per_environment*/ false,
        /*legacy_environment*/ None,
        FileSystemFormat::Full,
    )
    .collect();
    let details: Vec<_> = states.iter().map(|state| state.error.as_deref()).collect();
    let truncated = "界".repeat(85);
    assert_eq!(
        details,
        vec![
            Some(truncated.as_str()),
            Some(truncated.as_str()),
            None,
            Some("ab"),
            None
        ]
    );

    // The same failure that didn't fit inline is still available on demand.
    let state = EnvironmentState::for_lookup(snapshot.get("remote-2").unwrap());
    let info = state.into_info("remote-2".to_string(), /*domains*/ None);
    assert_eq!(
        serde_json::to_value(info).unwrap(),
        json!({
            "id": "remote-2",
            "cwd": "/workspace",
            "status": "failed",
            "error": truncated,
        })
    );
}
