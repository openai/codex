#![cfg(test)]
use super::*;
use crate::history_cell::HistoryCell;
use app_test_support::ChatGptAuthFixture;
use app_test_support::write_chatgpt_auth;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use pretty_assertions::assert_eq;
use serde_json::json;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::body_json;
use wiremock::matchers::method;
use wiremock::matchers::path;
use wiremock::matchers::query_param;
use wiremock::matchers::query_param_is_missing;

#[tokio::test]
async fn primary_room_checks_membership_and_confirms_delivery() -> Result<()> {
    let home = tempfile::tempdir()?;
    let mut config = core_test_support::load_default_config_for_test(&home).await;
    let http = MockServer::start().await;
    config.chatgpt_base_url = http.uri();
    let claims = json!({"https://api.openai.com/auth": {
        "chatgpt_account_id": "account", "chatgpt_account_user_id": "viewer"
    }});
    let token = URL_SAFE_NO_PAD.encode(claims.to_string());
    write_chatgpt_auth(
        config.codex_home.as_path(),
        ChatGptAuthFixture::new(format!("e30.{token}.signature"))
            .account_id("account")
            .chatgpt_account_id("account")
            .chatgpt_user_id("user"),
        config.cli_auth_credentials_store_mode,
    )?;
    let server = crate::start_embedded_app_server_for_picker(&config)
        .await
        .expect("start embedded app-server");
    let client = Client::connect(&config, &server.request_handle()).await?;
    let room = Uuid::new_v4().simple().to_string();
    let primary = json!({"profile": {
        "id": "dot", "display_name": "My Dot", "messaging_room_id": room
    }});
    let message = json!({
        "id": "message-0", "created_at": "2026-01-01T00:00:00Z", "role": "user",
        "account_user_id": "dot-member", "content": {"text": "Hello"},
        "reply_to": {"message_id": "assistant-parent", "message": {"role": "assistant", "raw_messages": []}}
    });
    let request = Uuid::new_v4();
    let sent = json!({
        "id": "sent", "created_at": "2026-01-01T00:00:02Z", "role": "user",
        "account_user_id": "viewer", "request_id": request, "content": {"text": "Hi"}
    });
    let mut items = vec![message.clone()];
    items.extend((1..MESSAGE_PAGE_SIZE - 1).map(|index| {
        json!({
            "id": format!("message-{index}"), "created_at": "2026-01-01T00:00:01Z",
            "role": "assistant", "raw_messages": []
        })
    }));
    items.push(sent.clone());
    let mut older_message = message;
    older_message["id"] = json!("older");
    older_message["created_at"] = json!("2025-12-31T23:59:59Z");
    let messages_path = format!("/messaging/rooms/{room}/messages");
    Mock::given(method("GET"))
        .and(path("/tbo/primary"))
        .respond_with(ResponseTemplate::new(200).set_body_json(primary))
        .mount(&http)
        .await;
    Mock::given(method("GET"))
        .and(path(&messages_path))
        .and(query_param("limit", MESSAGE_PAGE_SIZE.to_string()))
        .and(query_param_is_missing("before"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"items": items, "prev_cursor": null})),
        )
        .expect(4)
        .mount(&http)
        .await;
    Mock::given(method("GET"))
        .and(path(&messages_path))
        .and(query_param("before", "message-0"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"items": [older_message], "prev_cursor": null})),
        )
        .mount(&http)
        .await;
    let profile = client.primary().await?.expect("primary Dot");
    assert_eq!(profile.display_name, "My Dot");
    let mut receipt_frames = Vec::new();
    for (participant, last_read_at) in [
        ("viewer", None),
        ("viewer", Some("2026-01-01T00:00:02Z")),
        ("another-viewer", None),
    ] {
        let membership = json!({
            "id": room, "aeon_id": "dot", "read_receipts": [
                {"account_user_id": participant, "last_read_at": null},
                {"account_user_id": "dot-member", "last_read_at": last_read_at}
            ], "members": [
                {"account_user_id": participant}, {"aeon_id": "dot", "account_user_id": "dot-member"}
            ]
        });
        let _room = Mock::given(method("GET"))
            .and(path(format!("/messaging/rooms/{room}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(membership))
            .mount_as_scoped(&http)
            .await;
        let snapshot = client.snapshot(&profile, /*since*/ None).await;
        if participant != "viewer" {
            assert_eq!(
                snapshot.err().unwrap().to_string(),
                "The room belongs to another viewer"
            );
            continue;
        }
        let room_snapshot = snapshot.expect("open a room with unread receipt rows");
        let member = room_snapshot.dot_member;
        let page = room_snapshot.page;
        assert_eq!(
            (room_snapshot.viewer.as_str(), member.as_str()),
            ("viewer", "dot-member")
        );
        assert_eq!(page.items.len(), MESSAGE_PAGE_SIZE);
        assert_eq!(page.items[1].role, "assistant");
        assert_eq!(page.items[1].content.text, None);
        let message = &page.items[0];
        assert_eq!(message.account_user_id.as_deref(), Some(member.as_str()));
        assert_eq!(message.content.text.as_deref(), Some("Hello"));
        assert_eq!(
            message.reply_to.as_ref().unwrap().preview_text(),
            "Original message unavailable"
        );
        assert_eq!(message.role, "user");
        assert_eq!(message.created_at.to_rfc3339(), "2026-01-01T00:00:00+00:00");
        assert!(message.deleted_at.is_none());
        let before = page.older().context("expected an older history cursor")?;
        let older = client.page(&room, Some(&before)).await?;
        assert!(matches!(older.items.as_slice(), [message] if message.id == "older"));
        assert_eq!(older.older(), None);
        let outgoing = page.items.into_iter().last().unwrap();
        let marker = crate::dot::irc::receipt(&outgoing, room_snapshot.receipt.as_ref());
        let cell = crate::dot::irc::DotMessageCell {
            reaction_status: None,
            message: std::sync::Arc::new(outgoing),
            quote: Some(crate::dot::irc::QuoteStyle::Link),
            reply_label: None,
            viewer: room_snapshot.viewer,
            show_time: false,
            receipt: Some(marker),
            links: Vec::new(),
        };
        receipt_frames
            .push(ratatui::text::Text::from(cell.display_lines(/*width*/ 31)).to_string());
    }
    insta::assert_snapshot!(receipt_frames.join("\n---\n"), @"
    you │ Hi
        │ Delivered
    ---
    you │ Hi
        │ Read
    ");
    for (reply_to, reply) in [
        (None, ResponseTemplate::new(200).set_body_json(&sent)),
        (
            Some("parent"),
            ResponseTemplate::new(200).set_body_json(&sent),
        ),
        (Some("parent"), ResponseTemplate::new(503)),
    ] {
        let mut body = json!({
            "content": {"text": "Hi", "attachments": []},
            "request_id": request, "idempotency_token": request
        });
        if let Some(id) = reply_to {
            body["reply_to"] = json!({"message_id": id});
        }
        let _post = Mock::given(method("POST"))
            .and(path(&messages_path))
            .and(body_json(body))
            .respond_with(reply)
            .expect(1)
            .mount_as_scoped(&http)
            .await;
        assert_eq!(
            client.send(&room, request, "Hi", &[], reply_to).await?.id,
            "sent"
        );
    }
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn a_different_login_without_user_claims_cannot_reuse_a_room() -> Result<()> {
    let home = tempfile::tempdir()?;
    let config = core_test_support::load_default_config_for_test(&home).await;
    let login = |fixture: ChatGptAuthFixture| {
        write_chatgpt_auth(
            config.codex_home.as_path(),
            fixture.account_id("team"),
            config.cli_auth_credentials_store_mode,
        )
    };
    login(ChatGptAuthFixture::new("first"))?;
    let server = crate::start_embedded_app_server_for_picker(&config)
        .await
        .unwrap();
    let client = Client::connect(&config, &server.request_handle()).await?;
    client.auth_headers().await?;
    login(ChatGptAuthFixture::new("rotated"))?;
    client.check_login().await?;
    login(ChatGptAuthFixture::new("second").refresh_token("second-login"))?;
    assert!(matches!(client.auth_headers().await, Err(e) if e.is::<LoginChanged>()));
    server.shutdown().await?;
    for account in [Some("team"), None] {
        let save = |token: &str, owner: &str| {
            let mut auth = ChatGptAuthFixture::new(token).login_owner_id(owner);
            if let Some(id) = account {
                auth = auth.account_id(id);
            }
            write_chatgpt_auth(
                config.codex_home.as_path(),
                auth,
                config.cli_auth_credentials_store_mode,
            )
        };
        save("first", "alice")?;
        let server = crate::start_embedded_app_server_for_picker(&config)
            .await
            .unwrap();
        let client = Client::connect(&config, &server.request_handle()).await?;
        save("refreshed", "alice")?;
        client.check_login().await?;
        save("different", "bob")?;
        assert!(matches!(client.check_login().await, Err(e) if e.is::<LoginChanged>()));
        server.shutdown().await?;
    }
    Ok(())
}

#[test]
fn rotated_daemon_token_must_identify_the_same_dot_user_and_workspace() {
    use codex_login::token_data::IdTokenInfo;

    let local = TokenData {
        access_token: "local-access-token".into(),
        account_id: Some("team".into()),
        id_token: IdTokenInfo {
            chatgpt_user_id: Some("alice".into()),
            ..Default::default()
        },
        ..Default::default()
    };
    for (account, user, expected) in [
        (Some("team"), Some("alice"), true),
        (Some("team"), Some("bob"), false),
        (Some("other-team"), Some("alice"), false),
        (None, Some("alice"), false),
        (Some("team"), None, false),
    ] {
        let payload = URL_SAFE_NO_PAD.encode(json!({
            "https://api.openai.com/auth": {"chatgpt_account_id": account, "chatgpt_user_id": user}
        }).to_string());
        let status = GetAuthStatusResponse {
            auth_method: Some(AuthMode::Chatgpt),
            auth_token: Some(format!("e30.{payload}.test")),
            requires_openai_auth: Some(true),
        };
        assert_eq!(matches_local_login(&local, &status), expected);
    }
}
#[test]
fn room_history_keeps_messages_with_malformed_task_attachments() -> Result<()> {
    let thread_id = codex_protocol::ThreadId::new();
    let page: Page = serde_json::from_value(json!({
        "items": [
            {
                "id": "first", "role": "user", "created_at": "2026-01-02T00:00:00Z",
                "content": { "text": "First message", "attachments": null }
            },
            {
                "id": "second", "role": "user", "created_at": "2026-01-02T00:00:01Z",
                "content": {
                    "text": "Second message",
                    "attachments": [
                        { "type": "thread" },
                        { "type": "thread", "thread_id": 7 },
                        { "type": "thread", "thread_id": thread_id.to_string() }
                    ]
                }
            }
        ]
    }))?;
    let contents = page
        .items
        .iter()
        .map(|message| {
            (
                message.content.text.as_deref(),
                message.content.thread_ids().collect::<Vec<_>>(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        contents,
        [
            (Some("First message"), vec![]),
            (Some("Second message"), vec![thread_id]),
        ]
    );
    Ok(())
}
