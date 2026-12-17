//! Exercise year boundaries, local history filtering, and the resulting film.
#![cfg(test)]

use super::film::Card;
use super::film::Film;
use super::history::Stats;
use super::*;
use crate::chatwidget::tests::helpers::normalize_snapshot_paths;
use crate::chatwidget::tests::make_chatwidget_manual_with_sender;
use crate::chatwidget::tests::render_bottom_popup;
use codex_protocol::ThreadId;
use codex_thread_store::LocalHistoryAccount;
use codex_utils_absolute_path::AbsolutePathBuf;
use crossterm::event::KeyCode;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::fmt::Write;
use std::fs;

fn account() -> LocalHistoryAccount {
    LocalHistoryAccount {
        user_id: Some("user".into()),
        account_id: Some("workspace".into()),
    }
}

#[tokio::test]
async fn invitation_navigates_with_arrows_and_accepts_with_enter() {
    let (mut chat, _tx, mut rx, _ops) = make_chatwidget_manual_with_sender().await;
    chat.offer_year_recap();
    let _ = render_bottom_popup(&chat, /*width*/ 80);
    chat.handle_key_event(KeyCode::Down.into());
    insta::assert_snapshot!(
        "year_recap_invitation",
        normalize_snapshot_paths(render_bottom_popup(&chat, /*width*/ 80))
    );
    chat.handle_key_event(KeyCode::Enter.into());
    assert!(matches!(
        rx.try_recv(),
        Ok(AppEvent::YearRecap(Action::Dismiss))
    ));

    chat.handle_key_event(KeyCode::Up.into());
    chat.handle_key_event(KeyCode::Enter.into());
    assert!(matches!(
        rx.try_recv(),
        Ok(AppEvent::YearRecap(Action::Watch))
    ));
    chat.bottom_pane.set_disable_paste_burst(/*disabled*/ true);
    chat.handle_key_event(KeyCode::Char('2').into());
    assert_eq!(chat.bottom_pane.composer_text(), "2");
}

#[tokio::test]
async fn usage_menu_keeps_the_recap_available_after_watching() -> anyhow::Result<()> {
    use crate::status::remote_connection::RemoteConnectionStatus;

    let (mut chat, _tx, mut rx, _ops) = make_chatwidget_manual_with_sender().await;
    crate::chatwidget::tests::helpers::set_chatgpt_auth(&mut chat);
    chat.thread_id = Some(ThreadId::new());
    let today = "2026-12-12".parse()?;
    chat.remote_connection = Some(RemoteConnectionStatus {
        address: "local".into(),
        version: None,
        is_local_daemon: true,
        is_managed_daemon: false,
    });
    let home = tempfile::tempdir()?;
    let path = home.path().join("config.toml");
    chat.local_settings.codex_home = AbsolutePathBuf::from_absolute_path(home.path())?;
    chat.local_settings.user_config_path = chat.local_settings.codex_home.join("work.config.toml");
    assert!(chat.year_recap_idle());
    chat.record_year_recap_seen().await;
    let saved: toml::Value = toml::from_str(&fs::read_to_string(path)?)?;
    assert_eq!(saved["tui"]["recap_2026_seen"].as_bool(), Some(true));
    assert!(!chat.year_recap_idle());

    chat.show_selection_view(chat.usage_menu_params(today));
    insta::assert_snapshot!("usage_year_recap", render_bottom_popup(&chat, /*width*/ 80));
    chat.handle_key_event(KeyCode::Char('3').into());
    assert!(matches!(
        rx.try_recv(),
        Ok(AppEvent::YearRecap(Action::Replay))
    ));
    assert!(chat.year_recap_usage_item("2027-01-31".parse()?).is_some());
    assert!(chat.year_recap_usage_item("2027-02-01".parse()?).is_none());
    chat.set_local_worktree_operations(/*enabled*/ false);
    assert!(chat.year_recap_usage_item("2027-01-31".parse()?).is_none());
    chat.set_local_worktree_operations(/*enabled*/ true);
    chat.remote_connection.as_mut().unwrap().is_local_daemon = false;
    assert!(chat.year_recap_usage_item(today).is_none());
    Ok(())
}

#[tokio::test]
async fn counts_local_prompts_but_skips_side_chats_and_other_accounts() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let sessions = home.path().join("sessions");
    let archive = home.path().join("archived_sessions");
    fs::create_dir(&sessions)?;
    fs::create_dir(&archive)?;
    let first = ThreadId::new();
    for (directory, id, extra) in [
        (&sessions, first, json!({})),
        (&archive, ThreadId::new(), json!({})),
        (
            &sessions,
            ThreadId::new(),
            json!({"forked_from_id": first, "forked_from_ordinal_exclusive": 3}),
        ),
        (
            &sessions,
            ThreadId::new(),
            json!({"thread_source": "tui_side_chat"}),
        ),
        (
            &sessions,
            ThreadId::new(),
            json!({"account_scoped": true, "creator_account_id": "other"}),
        ),
    ] {
        let timestamp = "2026-03-03T13:00:00Z";
        let mut payload = json!({
            "id": id, "timestamp": timestamp, "source": "cli",
            "cwd": ".", "originator": "codex-tui", "cli_version": "0.0.0"
        });
        for (key, value) in extra.as_object().unwrap() {
            payload[key] = value.clone();
        }
        let header = json!({"timestamp": timestamp, "type": "session_meta", "payload": payload});
        let before = json!({
            "timestamp": timestamp, "type": "event_msg",
            "payload": {"type": "user_message", "message": "ignored before metadata"}
        });
        let mut data = format!("{before}\n{header}\n");
        for (time, client) in [
            (timestamp, None),
            (timestamp, None),
            ("2026-03-04T13:00:00Z", Some("follow-up")),
        ] {
            let event = json!({
                "timestamp": time, "type": "event_msg",
                "payload": {"type": "user_message", "message": "hello", "client_id": client}
            });
            writeln!(data, "{event}")?;
        }
        for item_id in ["one", "two", "two"] {
            let event = json!({
                "timestamp": timestamp, "type": "event_msg",
                "payload": {"type": "item_completed", "thread_id": id, "turn_id": item_id,
                    "item": {"type": "UserMessage", "id": item_id, "client_id": "reused",
                             "content": [{"type": "text", "text": "hello"}]}}
            });
            writeln!(data, "{event}")?;
        }
        let usage = codex_protocol::protocol::TokenUsage {
            total_tokens: 100,
            ..Default::default()
        };
        let count = json!({
            "timestamp": timestamp, "type": "event_msg",
            "payload": {"type": "token_count", "info": {"total_token_usage": usage, "last_token_usage": usage}}
        });
        writeln!(data, "{count}")?;
        let migrated = json!({
            "timestamp": timestamp, "type": "event_msg",
            "payload": {"type": "item_completed", "thread_id": id, "turn_id": "two",
                "item": {"type": "Extension", "kind": "image_gen.generation", "id": "saved",
                         "status": "generating", "result": "image", "savedPath": home.path().join("saved.png")}}
        });
        writeln!(data, "{migrated}")?;
        data.push_str(concat!(
            r#"{"timestamp":"2026-03-03T13:00:00Z","type":"response_item","payload":{"type":"image_generation_call","id":"failed","status":"failed","result":""}}"#, "\n",
            r#"{"timestamp":"2026-03-03T13:00:00Z","type":"event_msg","payload":{"type":"mcp_tool_call_end","call_id":"nested","invocation":{"server":"s","tool":"t"},"duration":{"secs":0,"nanos":0},"result":{"Err":"failed"}}}"#, "\n",
            r#"{"timestamp":"2026-03-03T13:00:00Z","type":"event_msg","payload":{"type":"patch_apply_end","call_id":"patch","stdout":"","stderr":"","success":true,"status":"completed"}}"#, "\n",
            r#"{"timestamp":"2026-03-03T13:00:00Z","type":"response_item","payload":{"type":"custom_tool_call","name":"apply_patch","call_id":"patch","input":"..."}}"#, "\n",
            r#"{"timestamp":"2026-03-03T13:00:00Z","type":"response_item","payload":{"type":"tool_search_call","execution":"server","call_id":null,"arguments":{}}}"#, "\n",
            r#"{"timestamp":"2026-03-03T13:00:00Z","type":"response_item","payload":{"type":"image_generation_call","id":"img","status":"completed","result":"image"}}"#, "\n",
            r#"{"timestamp":"2026-03-03T13:00:00Z","type":"response_item","payload":{"type":"local_shell_call","call_id":"sh","status":"completed","action":{"type":"exec","command":["pwd"]}}}"#, "\n",
        ));
        fs::write(
            directory.join(format!("rollout-2026-03-03T13-00-00-{id}.jsonl")),
            data,
        )?;
    }
    let account = account();
    let stats = history::collect(home.path(), &account, |_, _| {}).await?;
    assert_eq!(
        (stats.conversations, stats.prompts, stats.streak()),
        (3, 15, 2)
    );
    assert_eq!((stats.tokens, stats.images, stats.tools), (300, 6, 21));
    assert!(stats.eligible());
    let cancel = CancellationToken::new();
    assert!(!history::should_invite(home.path(), &cancel));
    // The invitation only needs filenames, including those of archived, compressed sessions.
    for day in [4, 4, 5, 6, 6] {
        let id = ThreadId::new();
        fs::write(
            archive.join(format!("rollout-2026-03-0{day}T13-00-00-{id}.jsonl.zst")),
            [],
        )?;
    }
    assert!(!history::should_invite(home.path(), &cancel));
    fs::write(
        sessions.join(format!(
            "rollout-2026-03-07T13-00-00-{}.jsonl",
            ThreadId::new()
        )),
        [],
    )?;
    assert!(history::should_invite(home.path(), &cancel));
    cancel.cancel();
    assert!(!history::should_invite(home.path(), &cancel));

    // A file in place of a directory forces read_dir to fail even when running as root.
    fs::rename(&archive, home.path().join("saved_archive"))?;
    fs::write(&archive, [])?;
    let active = history::collect(home.path(), &account, |_, _| {}).await?;
    assert_eq!((active.conversations, active.prompts), (2, 10));
    Ok(())
}

#[test]
fn player_prompts() -> std::io::Result<()> {
    let film = Film::new(Stats::default());
    let mut screen = vt100::Parser::new(
        /*rows*/ 12, /*cols*/ 72, /*scrollback_len*/ 0,
    );
    let mut screens = Vec::new();
    for (cols, rows, completed, time, hint) in [
        (72, 12, 10_666, 3.9, player::Hint::Mute),
        (28, 10, 10_666, 3.9, player::Hint::Cancel),
        (72, 12, 10_666, 4., player::Hint::Mute),
        (72, 12, 15_000, 12., player::Hint::Unmute),
        (28, 4, 22_674, 18., player::Hint::Cancel),
    ] {
        let mut loading = vt100::Parser::new(rows, cols, /*scrollback_len*/ 0);
        let view = display::Viewport {
            left: 0,
            top: 0,
            width: cols.into(),
            height: usize::from(rows - 1),
        };
        let mut overlay = display::Overlay::default();
        player::Loading::Reading {
            completed,
            total: 22_675,
        }
        .draw(&mut overlay, view, time)?;
        let mut frame = overlay.bytes;
        hint.draw(&mut frame, cols, rows)?;
        loading.process(&frame);
        screens.push(loading.screen().contents());
    }
    let mut overlay = display::Overlay::default();
    player::caption(
        &mut overlay,
        film.cards.last().unwrap(),
        display::viewport(
            /*columns*/ 72, /*rows*/ 11, /*cell_ratio*/ 0.5,
        ),
    )?;
    let mut frame = overlay.bytes;
    player::Hint::Mute.draw(&mut frame, /*cols*/ 72, /*rows*/ 12)?;
    screen.process(&frame);
    let playback = screen.screen().contents();
    screens.push(playback.clone());
    frame.clear();
    player::Hint::Replay.draw(&mut frame, /*cols*/ 72, /*rows*/ 12)?;
    screen.process(&frame);
    screens.push(screen.screen().contents());
    // Sample the lead-in, both ends of /usage, and the replay shortcut.
    let colors =
        [1, 19, 24, 42].map(|col| screen.screen().cell(/*row*/ 11, col).unwrap().fgcolor());
    let blue = vt100::Color::Rgb(155, 187, 187);
    let white = vt100::Color::Rgb(255, 255, 255);
    assert_eq!(colors, [blue, white, white, blue]);
    // Replaying and toggling sound in place must replace the whole footer.
    for hint in [player::Hint::Unmute, player::Hint::Mute] {
        frame.clear();
        hint.draw(&mut frame, /*cols*/ 72, /*rows*/ 12)?;
        screen.process(&frame);
    }
    assert_eq!(screen.screen().contents(), playback);
    let mut narrow =
        vt100::Parser::new(/*rows*/ 1, /*cols*/ 28, /*scrollback_len*/ 0);
    frame.clear();
    player::Hint::Replay.draw(&mut frame, /*cols*/ 28, /*rows*/ 1)?;
    narrow.process(&frame);
    screens.push(narrow.screen().contents());
    insta::assert_snapshot!("recap_player_prompts", screens.join("\n---\n"));
    Ok(())
}

#[test]
fn marine_details() {
    // Sample the open water, manta, solo bell and both siphonophores.
    let mut detail = String::new();
    for (scene, time, left, top, threshold) in [
        (film::Scene::Opening, 5., 202, 16, 36),
        (film::Scene::Rays, 0., 232, 40, 44),
        (film::Scene::Model, 3., 207, 29, 100),
        (film::Scene::Colony, 4., 196, 40, 44),
        (film::Scene::Curl, 4., 180, 38, 80),
    ] {
        let frame = ocean::render(scene, time, /*progress*/ 0.5);
        writeln!(detail, "{scene:?}").unwrap();
        for y in (top..top + 48).step_by(4) {
            for x in (left..left + 60).step_by(2) {
                let red = frame[(y * ocean::WIDTH + x) * 3];
                detail.push(if red >= threshold { '█' } else { '·' });
            }
            detail.push('\n');
        }
    }
    insta::assert_snapshot!("recap_marine_details", detail);
}

#[test]
fn farewell_blossom() {
    // Sample the 240-pixel mark at a 1:2 character aspect ratio.
    let mask = crate::empty_state_animation::blossom_coverage(0.0..240.0, 0.0..240.0);
    let mut silhouette = String::new();
    for row in mask.as_chunks::<240>().0.iter().skip(6).step_by(12) {
        for &coverage in row.iter().skip(3).step_by(6) {
            silhouette.push(if coverage >= 0.5 { '█' } else { '·' });
        }
        silhouette.push('\n');
    }
    insta::assert_snapshot!("recap_blossom", silhouette);
}

fn caption_screen(card: &Card, columns: u16) -> vt100::Parser {
    let mut overlay = display::Overlay::default();
    let view = display::viewport(columns.into(), /*rows*/ 12, /*cell_ratio*/ 0.5);
    assert!(player::caption(&mut overlay, card, view).unwrap());
    let mut screen = vt100::Parser::new(/*rows*/ 12, columns, /*scrollback_len*/ 0);
    screen.process(&overlay.bytes);
    screen
}

#[test]
fn optional_scenes_and_cues_follow_activity() {
    let short = Film::new(Stats::default());
    assert!(short.cues.windows(2).all(|w| w[0] < w[1]));
    let mut stats = Stats {
        tokens: 259_000_000_000,
        agents: 2,
        goals: 100,
        longest_thread: (40, 1234),
        longest_goal: 2 * 86400 + 5 * 3600,
        tools: 2,
        ..Stats::default()
    };
    for (name, date, count) in [
        ("first", "2026-03-01", 2),
        ("my-custom-model-with-a-long-name", "2026-04-01", 9),
        ("later", "2026-05-01", 9),
    ] {
        stats.models.insert(
            name.to_owned(),
            (format!("{date}T12:00:00Z").parse().unwrap(), count),
        );
    }
    let without_work = Film::new(Stats {
        models: stats.models.clone(),
        images: 1,
        ..Stats::default()
    });
    let film = Film::new(stats);
    let scenes = |film: &Film| film.cards.iter().map(|card| card.scene).collect::<Vec<_>>();
    let sparse = Film::new(Stats {
        weekdays: [1, 0, 0, 0, 0, 0, 0],
        goals: 1,
        ..Stats::default()
    });
    let order = format!(
        "Minimal: {:?}\nRhythm and goals: {:?}\nModels and images: {:?}\nModels, work and goals: {:?}",
        scenes(&short),
        scenes(&sparse),
        scenes(&without_work),
        scenes(&film)
    );
    insta::assert_snapshot!("recap_scene_order", order);
    let card = |title: &str| film.cards.iter().find(|c| c.title == title).unwrap();
    let screen = caption_screen(card("Your favorite model"), /*columns*/ 48);
    insta::assert_snapshot!("recap_favorite_model", screen.screen().contents());
    let screen = caption_screen(card("Your persistence"), /*columns*/ 30);
    insta::assert_snapshot!("recap_narrow_persistence", screen.screen().contents());
    let screen = caption_screen(card("Your work"), /*columns*/ 72);
    insta::assert_snapshot!("recap_work", screen.screen().contents());
    assert!(film.seconds > short.seconds);
    assert!(film.cues.windows(2).all(|w| w[0] < w[1]));
}

#[test]
fn work_captions_agree_with_their_counts() {
    for (tokens, expected) in [
        (1, "1 token"),
        (1_250_000, "1.25 million tokens"),
        (999_500_000_000, "1 trillion tokens"),
    ] {
        let film = Film::new(Stats {
            tokens,
            tools: 1,
            agents: 1,
            ..Stats::default()
        });
        let work = film.cards.iter().find(|c| c.title == "Your work").unwrap();
        assert_eq!(work.lines, [expected, "1 tool call", "1 subagent"]);
    }
}
