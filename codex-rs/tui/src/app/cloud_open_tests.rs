#![cfg(test)]

use super::*;
use crate::app::owned_transcript::tests::buffer_text;
use crate::app::tests::make_test_app_with_channels;
use crate::backend_id::BackendId;
use codex_app_server_protocol::ThreadItemPayload;
use codex_protocol::ThreadId;
use pretty_assertions::assert_eq;

fn target() -> SessionTarget {
    SessionTarget {
        backend_id: BackendId::new(),
        thread_id: ThreadId::new(),
        path: None,
        cwd: None,
        history_mode: None,
    }
}

#[tokio::test]
async fn cached_history_is_scrollable_and_back_discards_preparation() -> Result<()> {
    let (mut app, _events, mut operations) = make_test_app_with_channels().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let target = target();
    app.begin_cloud_open(&mut tui, target.clone(), "Release notes".into())?;
    let opening = app.agents_overview.cloud_open.as_mut().unwrap();
    let items: Vec<_> = (1..=80)
        .map(|i| {
            ThreadItem::untimed(ThreadItemPayload::AgentMessage {
                file_environment: None,
                id: i.to_string(),
                text: format!("Saved reply {i}\n\n::codex-inline-vis{{}}"),
                phase: None,
                delivery: None,
                moderation: None,
                memory_citation: None,
                questions: None,
                intelligent_ui: None,
            })
        })
        .collect();
    let cached = Some(Arc::new(items.clone()));
    opening.update_history(cached, &app.config, &app.keymap.pager);
    opening.reader.draw(&mut tui)?;
    let frame = buffer_text(tui.terminal.previous_buffer());
    assert!(frame.contains("Saved reply 80"));
    assert!(!frame.contains("Saved reply 1\n"));
    insta::assert_snapshot!(frame.lines().last().unwrap().trim(), @"Esc back · Opening Release notes…");
    assert!(opening.reader.navigate_pager(KeyCode::Home.into()));
    opening.update_history(Some(Arc::new(items)), &app.config, &app.keymap.pager);
    opening.reader.draw(&mut tui)?;
    assert!(buffer_text(tui.terminal.previous_buffer()).contains("Saved reply 1"));
    assert!(!buffer_text(tui.terminal.previous_buffer()).contains("Saved reply 80"));

    assert!(opening.reader.navigate_pager(KeyCode::End.into()));
    opening.reader.draw(&mut tui)?;
    assert!(opening.reader.navigate_pager(KeyCode::Up.into()));
    opening.reader.draw(&mut tui)?;
    opening.update_history(/*snapshot*/ None, &app.config, &app.keymap.pager);
    opening.reader.draw(&mut tui)?;
    let frame = buffer_text(tui.terminal.previous_buffer());
    assert!(!frame.contains("Saved reply"), "{frame}");
    insta::assert_snapshot!(frame.lines().last().unwrap().trim(), @"Esc back · Opening Cloud thread…");

    let (input, receiver) = tokio::sync::mpsc::unbounded_channel();
    let rpc = async {
        input.send(TuiEvent::Paste("not a command".into())).unwrap();
        input.send(TuiEvent::Key(KeyCode::Enter.into())).unwrap();
        input.send(TuiEvent::Key(KeyCode::Esc.into())).unwrap();
        std::future::pending::<Result<()>>().await
    };
    let events = tokio_stream::wrappers::UnboundedReceiverStream::new(receiver);
    let result = app.wait_for_cloud_open(&mut tui, rpc, events).await;
    assert!(result.unwrap_err().is::<Canceled>());
    app.finish_cloud_open(&mut tui);
    let config = serde_json::from_value(serde_json::json!({"global":{"open_agents":"ctrl-x a"}}))?;
    app.keymap = crate::keymap::RuntimeKeymap::from_config(&config).unwrap();
    app.begin_cloud_open(&mut tui, target, "Release notes".into())?;
    let prefix = crossterm::event::KeyEvent::new(
        KeyCode::Char('x'),
        crossterm::event::KeyModifiers::CONTROL,
    );
    app.handle_cloud_open_event(&mut tui, TuiEvent::Key(prefix))?;
    assert!(
        app.handle_cloud_open_event(&mut tui, TuiEvent::Key(KeyCode::Char('a').into()))
            .unwrap_err()
            .is::<Canceled>()
    );
    assert!(operations.try_recv().is_err());
    Ok(())
}

#[tokio::test]
async fn committing_finishes_adoption_even_when_back_arrives() -> Result<()> {
    let (mut app, _events, mut operations) = make_test_app_with_channels().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.begin_cloud_open(&mut tui, target(), "Release notes".into())?;
    let opening = app.agents_overview.cloud_open.as_mut().unwrap();
    opening.set_phase(Phase::Committing);
    let events = tokio_stream::iter([
        TuiEvent::Draw,
        TuiEvent::Key(KeyCode::Esc.into()),
        TuiEvent::Key(KeyCode::Enter.into()),
    ]);
    assert_eq!(
        app.wait_for_cloud_open(&mut tui, std::future::ready(Ok(42)), events)
            .await?,
        42
    );
    let frame = buffer_text(tui.terminal.previous_buffer());
    insta::assert_snapshot!(frame.lines().last().unwrap().trim(), @"Connecting to Cloud thread…");
    let opening = app.agents_overview.cloud_open.as_mut().unwrap();
    opening.set_phase(Phase::Preparing);
    app.handle_cloud_open_event(&mut tui, TuiEvent::Draw)?;
    let frame = buffer_text(tui.terminal.previous_buffer());
    insta::assert_snapshot!(frame.lines().last().unwrap().trim(), @"Esc back · Opening Cloud thread…");
    assert!(operations.try_recv().is_err());
    Ok(())
}
