#![cfg(test)]

use super::directory_tests::next_directory_event;
use super::tests::install_fixture_dot;
use super::tests::seed_dot_login;
use super::*;
use crate::app::owned_transcript::tests::buffer_text;
use crate::app::test_support::make_test_app;
use crate::dot::MessageAction;
use crate::dot::transport::automation::Label;
use chrono::TimeZone;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::body_partial_json;
use wiremock::matchers::method;
use wiremock::matchers::path;
use wiremock::matchers::query_param;
use wiremock::matchers::query_param_is_missing;

fn review(id: &str) -> Value {
    let sdk = json!({
        "resource_name":"user_message.request_setup",
        "attribution_id":"connector_openai_orbit_user_channel",
        "resolved_pineapple_uri":"connectors://connector_openai_orbit_user_channel",
        "distribution_channel":"openai",
        "html_asset_pointer":"internal://plugin-management-suggestions"
    });
    let mut result = sdk.clone();
    result["tool_response_metadata"] = json!({"call_tool_result":{"structuredContent":{
        "kind":"setup_suggestion", "version":1, "status":"suggested",
        "action":"review_automation", "automation_id":id
    }}});
    json!({"type":"widget", "product_sku":"aeon", "original_message_id":"call", "messages":[
        {"id":"call","author":{"role":"assistant"},"metadata":{"chatgpt_sdk":sdk}},
        {"id":"result","author":{"role":"tool"},"metadata":{"chatgpt_sdk":result}}
    ]})
}

#[test]
fn untrusted_widget_does_not_discard_sibling_attachments() {
    let mut forged = review("forged");
    forged["messages"][0]["metadata"]["chatgpt_sdk"]["attribution_id"] = json!("other");
    let mut failed = review("failed");
    failed["messages"][1]["metadata"]["is_error"] = json!(true);
    let content: crate::dot::transport::Content = serde_json::from_value(json!({
        "attachments":[forged, failed, review("monitor"), {"type":"file","file_id":"123"}]
    }))
    .unwrap();
    assert_eq!(content.automation_ids().count(), 1);
    assert!(content.has_files());
}

async fn fixture(
    http: &MockServer,
) -> Result<(
    Box<App>,
    AppServerSession,
    tui::Tui,
    tokio::sync::mpsc::UnboundedReceiver<AppEvent>,
)> {
    let mut app = make_test_app().await;
    app.config.chatgpt_base_url = http.uri();
    seed_dot_login(&app);
    let server = crate::start_embedded_app_server_for_picker(&app.config).await?;
    let client = Client::connect(&app.config, &server.request_handle())
        .await
        .expect("connect with fixture login");
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    let (tx, events) = tokio::sync::mpsc::unbounded_channel();
    app.app_event_tx = AppEventSender::new(tx);
    install_fixture_dot(&mut app, &mut tui, client);
    Ok((app, server, tui, events))
}

fn card() -> Message {
    serde_json::from_value(json!({
        "id":"task", "role":"user", "account_user_id":"dot-member",
        "created_at":"2026-12-01T12:00:00Z","content":{"attachments":[review("monitor")]}
    }))
    .unwrap()
}

fn show_card(room: &mut Room) {
    let id = card().content.automation_ids().next().unwrap().clone();
    room.links.automations.labels.insert(
        id,
        Some(Label {
            title: "Verify the build".into(),
            status: "Monitoring".into(),
        }),
    );
}

#[tokio::test]
async fn automation_labels_follow_the_room_and_refresh_both_views() -> Result<()> {
    let http = MockServer::start().await;
    let (mut app, mut server, mut tui, mut events) = fixture(&http).await?;
    let room = app.threads.dots.room.as_mut().unwrap();
    let generation = room.generation;
    let message = |id: u8, text: &str, attachments: Value| -> Message {
        serde_json::from_value(json!({
            "id":id.to_string(), "role":"user", "account_user_id":"dot-member",
            "created_at":chrono::Local.with_ymd_and_hms(2026, 12, 1, 12, 0, u32::from(id)).unwrap(),
            "reply_root_message_id":(id>0).then_some("0"),
            "content":{"text":text,"attachments":attachments}
        }))
        .unwrap()
    };
    let mut outgoing = message(4, "", json!([review("private")]));
    outgoing.account_user_id = Some("viewer".into());
    room.append_new_messages([
        message(0, "Keep me posted.", json!([])),
        message(1, "Two tasks", json!([review("monitor"), review("paused")])),
        message(2, "", json!([review("monitor")])),
        message(3, "", json!([review("completed"), review("missing")])),
        outgoing,
    ]);
    app.paint_dot_messages(&mut tui, /*history_page*/ false);
    // The same cached room gains management permission between the two reads.
    for (permissions, requests) in [(json!([]), 1), (json!(["chatgpt.orbit.manage"]), 3)] {
        let profile =
            json!({"id":"dot","display_name":"Juniper","scope":"shared","permissions":permissions});
        Mock::given(method("GET"))
            .and(path("/tbo/dot"))
            .respond_with(ResponseTemplate::new(200).set_body_json(profile))
            .up_to_n_times(requests)
            .expect(requests)
            .mount(&http)
            .await;
    }
    let automation = |e: &Event| matches!(e, Event::Automations(..));
    app.resolve_dot_links(&server);
    let event = next_directory_event(&mut events, automation).await;
    Box::pin(app.handle_dot(&mut tui, &mut server, event)).await?;
    assert_eq!(app.transcript_cells.len(), 2);
    let list = || Mock::given(method("GET")).and(path("/tbo/dot/automations"));
    list().and(query_param_is_missing("cursor")).respond_with(ResponseTemplate::new(200).set_body_json(json!({
        "items":[
            {"id":"paused","title":"Do not use","display_title":"Morning\nbrief","timing_mode":"condition_watch","is_enabled":false,"next_run_times":[]},
            {"id":"completed","title":"Old task","is_enabled":false,"next_run_times":[]},
            {"id":"private","title":"Outgoing widget","is_enabled":true,"next_run_times":["soon"]}
        ], "cursor":"next"
    }))).up_to_n_times(1).expect(1).mount(&http).await;
    list()
        .and(query_param("cursor", "next"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "items":[{"id":"monitor","title":"Verify the build","is_enabled":true,
                "timing_mode":"condition_watch","next_run_times":[]}]
        })))
        .expect(1)
        .mount(&http)
        .await;
    let room = app.threads.dots.room.as_mut().unwrap();
    room.links.cancel_refresh();
    room.observe_tail();
    app.resolve_dot_links(&server);
    app.resolve_dot_links(&server);
    let event = next_directory_event(&mut events, automation).await;
    let Event::Automations(_, job, ref labels) = event else {
        unreachable!()
    };
    for stale in [
        Event::Automations(Uuid::new_v4(), job, labels.clone()),
        Event::Automations(generation, Uuid::new_v4(), labels.clone()),
    ] {
        Box::pin(app.handle_dot(&mut tui, &mut server, stale)).await?;
        assert_eq!(app.transcript_cells.len(), 2);
    }
    Box::pin(app.handle_dot(&mut tui, &mut server, event)).await?;
    let area = ratatui::layout::Rect::new(0, 0, 80, 20);
    app.render_transcript(area, &mut ratatui::buffer::Buffer::empty(area));
    app.acknowledge_visible_dot(&tui);
    let room = app.threads.dots.room.as_ref().unwrap();
    assert!(room.sync.read_task.is_some());
    assert_eq!(room.last_visible_message().unwrap().id, "2");
    // Pin the rendered transcript before the automation list denies access.
    let view = app.thread_views.current_mut();
    let cells = &view.transcript_cells;
    view.transcript_view.focus_dot_entry(cells, /*index*/ 1);
    view.transcript_view
        .handle_select_mode_key(KeyCode::Char('s').into(), cells);
    app.dot_message_action(&mut tui, MessageAction::Exchange("2".into()));
    let Some(Overlay::Transcript(reader)) = &app.overlay else {
        panic!("expected Replies")
    };
    assert_eq!(app.transcript_cells.len(), 3);
    let render = |width| {
        reader
            .dot_cells()
            .iter()
            .flat_map(|cell| cell.display_lines(width))
            .map(|line| line.to_string().trim().to_owned())
            .collect::<Vec<_>>()
            .join("\n")
    };
    insta::assert_snapshot!(format!("{}\n---\n{}", render(70), render(26)));
    // A new review causes a refresh. Losing access hides old labels but preserves captions.
    list()
        .respond_with(ResponseTemplate::new(403))
        .expect(2)
        .mount(&http)
        .await;
    let new = message(5, "", json!([review("new")]));
    app.merge_dot_messages(&mut tui, generation, vec![new]);
    app.resolve_dot_links(&server);
    let event = next_directory_event(&mut events, automation).await;
    Box::pin(app.handle_dot(&mut tui, &mut server, event)).await?;
    let mut screen = ratatui::buffer::Buffer::empty(area);
    app.render_transcript(area, &mut screen);
    let text = buffer_text(&screen);
    assert!(
        text.contains("Two tasks") && !text.contains("Verify the build"),
        "{text}"
    );
    assert_eq!(app.transcript_cells.len(), 2);
    let room = app.threads.dots.room.as_ref().unwrap();
    assert!(room.links.automations.job.is_none());

    // The queued result belongs to this job, but the login can change before dispatch.
    let last = message(6, "", json!([review("last")]));
    app.merge_dot_messages(&mut tui, generation, vec![last]);
    app.resolve_dot_links(&server);
    let event = next_directory_event(&mut events, automation).await;
    super::tests::seed_dot_login_with_account(&app, "different-account");
    Box::pin(app.handle_dot(&mut tui, &mut server, event)).await?;
    assert!(app.threads.dots.room.is_none());
    server.shutdown().await?;
    Ok(())
}

async fn mock_lookup(http: &MockServer, status: u16) {
    Mock::given(method("GET")).and(path("/tbo/dot"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id":"dot","display_name":"Juniper","scope":"shared","permissions":["chatgpt.orbit.manage"]
        }))).mount(http).await;
    Mock::given(method("GET"))
        .and(path("/tbo/dot/automations"))
        .respond_with(ResponseTemplate::new(status).set_body_json(json!({
            "items":[{"id":"monitor","title":"Verify the build","is_enabled":true,
               "timing_mode":"condition_watch","next_run_times":[]}]
        })))
        .expect(1)
        .mount(http)
        .await;
}

#[tokio::test]
async fn an_embedded_task_can_supply_a_quote_without_fetching_the_parent() -> Result<()> {
    let http = MockServer::start().await;
    let (mut app, mut server, mut tui, mut events) = fixture(&http).await?;
    let room = app.threads.dots.room.as_mut().unwrap();
    let child = |id: &str, author: &str| -> Message {
        serde_json::from_value(json!({
            "id":id, "role":"user", "account_user_id":"viewer",
            "created_at":"2026-12-01T12:00:00Z","content":{"text":"What changed?"},
            "reply_to":{"message_id":format!("parent-{id}"),"message":{
                "account_user_id":author,"content":{"attachments":[review("monitor")]}
            }}
        }))
        .unwrap()
    };
    room.append_new_messages([child("a", "dot-member"), child("b", "viewer")]);
    app.paint_dot_messages(&mut tui, /*history_page*/ false);
    mock_lookup(&http, /*status*/ 200).await;
    Mock::given(path("/messaging/rooms/room/messages"))
        .respond_with(ResponseTemplate::new(404))
        .expect(0)
        .mount(&http)
        .await;
    app.resolve_dot_links(&server);
    let event = next_directory_event(&mut events, |e| matches!(e, Event::Automations(..))).await;
    Box::pin(app.handle_dot(&mut tui, &mut server, event)).await?;
    let quotes = app
        .transcript_cells
        .iter()
        .flat_map(|c| c.display_lines(/*width*/ 90))
        .map(|l| l.to_string())
        .filter_map(|l| l.split_once('↪').map(|(_, text)| text.trim().to_owned()))
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!(quotes, @r"
    In reply to dot · Verify the build
    In reply to you · Original message unavailable
    ");
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn a_late_card_keeps_room_order_and_the_visible_read_target() -> Result<()> {
    for card_first in [true, false] {
        let http = MockServer::start().await;
        let (mut app, server, mut tui, mut events) = fixture(&http).await?;
        Mock::given(method("POST"))
            .and(path("/messaging/rooms/room/read"))
            .and(body_partial_json(json!({"last_read_at":card().created_at})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&http)
            .await;
        let mut text = card();
        text.id = "answer".into();
        text.content = serde_json::from_value(json!({"text":"I will check."}))?;
        let mut ordered = [card(), text];
        if !card_first {
            ordered.reverse();
        }
        let expected = ordered.each_ref().map(|m| m.id.clone());
        let room = app.threads.dots.room.as_mut().unwrap();
        room.append_new_messages(ordered);
        room.observe_tail();
        app.paint_dot_messages(&mut tui, /*history_page*/ false);
        assert_eq!(app.transcript_cells.len(), 1);
        show_card(app.threads.dots.room.as_mut().unwrap());
        app.paint_dot_messages(&mut tui, /*history_page*/ false);
        let ids = app
            .transcript_cells
            .iter()
            .filter_map(|c| DotMessageCell::from_cell(c.as_ref()))
            .map(|c| c.message.id.clone())
            .collect::<Vec<_>>();
        assert_eq!(ids, expected);
        let area = ratatui::layout::Rect::new(0, 0, 80, 20);
        app.render_transcript(area, &mut ratatui::buffer::Buffer::empty(area));
        app.acknowledge_visible_dot(&tui);
        let room = app.threads.dots.room.as_ref().unwrap();
        assert_eq!(room.last_visible_message().unwrap().id, expected[1]);
        let event =
            next_directory_event(&mut events, |e| matches!(e, Event::ReadFinished(..))).await;
        assert!(matches!(event, Event::ReadFinished(_, _, true)));
        server.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn saved_task_replies_survive_reopening_without_replaying_a_send() -> Result<()> {
    for on_page in [true, false] {
        for status in [200, 503, 403] {
            let http = MockServer::start().await;
            let (mut app, mut server, mut tui, mut events) = fixture(&http).await?;
            let room = app.threads.dots.room.as_mut().unwrap();
            let generation = room.generation;
            room.append_new_messages([card()]);
            show_card(room);
            app.paint_dot_messages(&mut tui, /*history_page*/ false);
            app.dot_message_action(&mut tui, MessageAction::Reply("task".into()));
            app.chat_widget.apply_external_edit("Please check".into());
            app.park_dot();

            mock_lookup(&http, status).await;
            Mock::given(method("POST")).and(path("/messaging/rooms/room/messages"))
                .and(body_partial_json(json!({"reply_to":{"message_id":"task"},"content":{"text":"Please check"}})))
                .respond_with(|req: &wiremock::Request| {
                    let body: Value = req.body_json().unwrap();
                    ResponseTemplate::new(200).set_body_json(json!({
                        "id":"sent","role":"user","account_user_id":"viewer","created_at":"2026-12-01T12:01:00Z",
                        "request_id":body["request_id"],"content":body["content"],"reply_to":body["reply_to"]
                    }))
                }).expect(u64::from(status != 403)).mount(&http).await;
            let snapshot = Snapshot {
                viewer: "viewer".into(),
                dot_member: "dot-member".into(),
                receipt: None,
                viewer_read: None,
                page: crate::dot::transport::Page {
                    items: on_page.then(card).into_iter().collect(),
                    prev_cursor: Some("older".into()),
                    next_cursor: None,
                },
            };
            app.pending_thread_switch_resets += 1;
            Box::pin(app.handle_dot(
                &mut tui,
                &mut server,
                Event::PresentHistory(generation, Some(snapshot)),
            ))
            .await?;
            assert_eq!(app.chat_widget.composer_text_with_pending(), "Please check");
            // Hold a successful result in the queue until after Enter. Exercise errors first.
            let mut lookup = Some(
                next_directory_event(&mut events, |e| matches!(e, Event::Automations(..))).await,
            );
            if status != 200 {
                Box::pin(app.handle_dot(&mut tui, &mut server, lookup.take().unwrap())).await?;
            }
            let reply = app.chat_widget.dot_reply.take().unwrap();
            app.chat_widget.apply_external_edit(String::new());
            app.send_dot_message(
                &mut tui,
                &server,
                "room".into(),
                "Please check".to_string().into(),
                Some(reply),
                /*retry*/ None,
            );
            let room = app.threads.dots.room.as_ref().unwrap();
            if status == 403 {
                assert!(room.pending_sends.is_empty());
                assert_eq!(app.chat_widget.composer_text_with_pending(), "Please check");
            } else {
                assert_eq!(
                    room.pending_sends.len(),
                    1,
                    "on page {on_page}, status {status}"
                );
                if let Some(event) = lookup {
                    Box::pin(app.handle_dot(&mut tui, &mut server, event)).await?;
                }
                let sent =
                    next_directory_event(&mut events, |e| matches!(e, Event::Sent { .. })).await;
                assert!(matches!(sent, Event::Sent { result: Ok(_), .. }));
            }
            server.shutdown().await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn an_embedded_deletion_revokes_an_off_page_task_reply() -> Result<()> {
    let http = MockServer::start().await;
    let (mut app, server, mut tui, _) = fixture(&http).await?;
    let room = app.threads.dots.room.as_mut().unwrap();
    room.append_new_messages([card()]);
    show_card(room);
    app.paint_dot_messages(&mut tui, /*history_page*/ false);
    app.dot_message_action(&mut tui, MessageAction::Reply("task".into()));
    let reply = app.chat_widget.dot_reply.take().unwrap();
    let room = app.threads.dots.room.as_mut().unwrap();
    room.links.cancel_refresh();
    room.messages.clear();
    room.append_new_messages([serde_json::from_value(json!({
        "id":"child","role":"user","account_user_id":"viewer","created_at":"2026-12-01T12:02:00Z",
        "content":{"text":"Earlier reply"},
        "reply_to":{"message_id":"task","message":{"deleted_at":"2026-12-01T12:01:00Z"}}
    }))?]);
    app.send_dot_message(
        &mut tui,
        &server,
        "room".into(),
        "Draft".to_string().into(),
        Some(reply),
        /*retry*/ None,
    );
    assert_eq!(app.chat_widget.composer_text_with_pending(), "Draft");
    assert_eq!(
        app.chat_widget.dot_reply.as_ref().unwrap().preview_text(),
        "Original message deleted"
    );
    server.shutdown().await?;
    Ok(())
}
