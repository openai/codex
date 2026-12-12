//! Check first-frame editor and screen settings using the real client configuration loader.

use super::*;
use clap::Parser;
use crossterm::event::KeyCode;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn selected_profile_controls_submit_before_the_first_frame() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    std::fs::write(
        home.path().join("config.toml"),
        "disable_paste_burst = false\n",
    )?;
    let selected = AbsolutePathBuf::from_absolute_path(home.path().join("work.config.toml"))?;
    let cli = Cli::try_parse_from(["codex"])?;
    for (submit, expected_bindings) in [
        ("[]", Vec::new()),
        ("\"f12\"", vec![crate::key_hint::plain(KeyCode::F(12))]),
    ] {
        std::fs::write(
            &selected,
            // Presentation must not compile the local execution profile.
            format!(
                "default_permissions = \"server-only\"\ndisable_paste_burst = true\n[permissions.server-only]\nextends = \"missing-local-parent\"\n[tui]\nmax_conversation_width = 80\n[tui.keymap.composer]\nsubmit = {submit}\n"
            ),
        )?;
        let presentation = load(
            &cli,
            home.path(),
            LoaderOverrides {
                user_config_path: Some(selected.clone()),
                user_config_profile: Some("work".parse()?),
                ignore_project_config: true,
                ..LoaderOverrides::without_managed_config_for_tests()
            },
            Vec::new(),
            /*config_cwd*/ None,
            std::future::ready(Ok(crate::motion::MotionMode::Animated)),
        )
        .await?;
        assert_eq!(
            (
                presentation.screen.keymap.composer.submit.clone(),
                presentation.screen.disable_paste_burst,
                presentation.screen.max_conversation_width,
            ),
            (expected_bindings, true, Some(80)),
        );
    }
    Ok(())
}

#[tokio::test]
async fn first_frame_respects_screen_and_status_line_overrides() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    for (config, args, expected) in [
        ("", vec!["codex"], (true, true, true)),
        ("[tui]\n", vec!["codex"], (true, true, true)),
        ("", vec!["codex", "--no-alt-screen"], (false, false, true)),
        (
            "[tui]\nfullscreen_transcript = true\n",
            vec!["codex"],
            (true, true, true),
        ),
        (
            "[tui]\nfullscreen_transcript = true\n",
            vec!["codex", "--no-alt-screen"],
            (false, false, true),
        ),
        (
            "[tui]\nfullscreen_transcript = false\n",
            vec!["codex"],
            (true, false, true),
        ),
        (
            "[tui]\nfullscreen_transcript = true\nalternate_screen = \"never\"\nstatus_line = []\n",
            vec!["codex"],
            (false, false, false),
        ),
    ] {
        std::fs::write(home.path().join("config.toml"), config)?;
        let cli = Cli::try_parse_from(args)?;
        let presentation = load(
            &cli,
            home.path(),
            LoaderOverrides {
                ignore_project_config: true,
                ..LoaderOverrides::without_managed_config_for_tests()
            },
            Vec::new(),
            /*config_cwd*/ None,
            std::future::ready(Ok(crate::motion::MotionMode::Animated)),
        )
        .await?;
        assert_eq!(
            (
                presentation.screen.use_alt_screen,
                presentation.screen.transcript_mode.is_owned(),
                presentation.screen.status_line_enabled
            ),
            expected,
        );
    }
    Ok(())
}

#[tokio::test]
async fn bootstrap_precedes_motion_but_first_frame_respects_it() -> anyhow::Result<()> {
    use crate::motion::MotionMode;

    let home = tempfile::tempdir()?;
    let cli = Cli::try_parse_from(["codex"])?;
    let config = home.path().join("config.toml");
    let overrides = LoaderOverrides {
        ignore_project_config: true,
        ..LoaderOverrides::without_managed_config_for_tests()
    };
    std::fs::write(&config, "[tui]\nanimations = true\n")?;
    let presentation = load(
        &cli,
        home.path(),
        overrides.clone(),
        Vec::new(),
        /*config_cwd*/ None,
        async {
            // The bootstrap snapshot must already have been read when we wait for motion.
            std::fs::write(&config, "[invalid")?;
            tokio::task::yield_now().await;
            Ok(MotionMode::Reduced)
        },
    )
    .await?;
    assert_eq!(
        (
            presentation.local_settings.tui.animations,
            presentation.screen.welcome_motion
        ),
        (false, MotionMode::Reduced)
    );
    let invalid = load(
        &cli,
        home.path(),
        overrides,
        Vec::new(),
        /*config_cwd*/ None,
        async { panic!("invalid config must not wait for motion") },
    )
    .await;
    assert!(invalid.is_err());
    Ok(())
}
