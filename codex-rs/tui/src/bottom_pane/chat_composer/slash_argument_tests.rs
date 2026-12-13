#![cfg(test)]

use super::*;
use crate::app_event::AppEvent;
use crate::bottom_pane::CommandPrefixHandling;
use crate::render::renderable::Renderable;
use pretty_assertions::assert_eq;
use ratatui::Terminal;
use ratatui::backend::TestBackend;

#[test]
fn slash_argument_completion_and_dismissal() {
    let (mut composer, _rx) = super::super::tests::new_test_composer();
    composer.set_disable_paste_burst(/*disabled*/ true);
    composer.draft.textarea.set_text_clearing_elements("/raw");
    composer.draft.textarea.set_cursor(/*pos*/ 4);
    composer.sync_popups();
    composer.handle_key_event(KeyCode::Tab.into());
    assert_eq!(composer.draft.textarea.text(), "/raw ");
    assert!(matches!(composer.popups.active, ActivePopup::Argument(_)));

    let mut terminal = Terminal::new(TestBackend::new(/*width*/ 8, /*height*/ 2)).unwrap();
    terminal
        .draw(|frame| {
            let ActivePopup::Argument(popup) = &composer.popups.active else {
                unreachable!()
            };
            popup.render_ref(frame.area(), frame.buffer_mut());
        })
        .unwrap();
    insta::assert_snapshot!("slash_argument_popup", terminal.backend());

    composer.handle_key_event(KeyCode::Down.into());
    composer.handle_key_event(KeyCode::Tab.into());
    assert_eq!(composer.draft.textarea.text(), "/raw off");
    assert!(!composer.popup_active());

    composer.draft.textarea.set_text_clearing_elements("/raw o");
    composer.draft.textarea.set_cursor(/*pos*/ 6);
    composer.sync_popups();
    composer.handle_key_event(KeyCode::Esc.into());
    composer.sync_popups();
    assert!(!composer.popup_active());
    composer.handle_key_event(KeyCode::Char('n').into());
    assert!(matches!(composer.popups.active, ActivePopup::Argument(_)));
}

#[test]
fn removing_the_recalled_slash_enables_the_exposed_command() {
    let (mut composer, _rx) = super::super::tests::new_test_composer();
    let text = "//raw off";
    composer.set_text_content_with_command_prefix(
        text.into(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        CommandPrefixHandling::for_recall(text, /*literal*/ true),
    );
    composer.handle_key_event(KeyCode::Delete.into());
    composer.handle_key_event(KeyCode::End.into());
    assert_eq!(
        composer.handle_key_event(KeyCode::Enter.into()).0,
        InputResult::CommandWithArgs(SlashCommand::Raw, "off".to_owned(), Vec::new())
    );
}

#[test]
fn slash_argument_completion_preserves_tail_and_enter_submits_literal() {
    let (mut composer, _rx) = super::super::tests::new_test_composer();
    composer
        .draft
        .textarea
        .set_text_clearing_elements("/mcp loX server\nmore");
    composer.draft.textarea.set_cursor(/*pos*/ 7);
    composer.sync_popups();
    composer.handle_key_event(KeyCode::Tab.into());
    assert_eq!(composer.draft.textarea.text(), "/mcp login server\nmore");

    composer.draft.textarea.set_text_clearing_elements("/raw o");
    composer.draft.textarea.set_cursor(/*pos*/ 6);
    composer.sync_popups();
    assert_eq!(
        composer.handle_key_event(KeyCode::Enter.into()).0,
        InputResult::CommandWithArgs(SlashCommand::Raw, "o".to_owned(), Vec::new())
    );
}

#[test]
fn slash_mcp_login_opens_before_names_arrive() {
    let (mut composer, mut rx) = super::super::tests::new_test_composer();
    composer.set_disable_paste_burst(/*disabled*/ true);
    for draft in ["/mc", "/mcp", "/mcp ", "/mcp l", "/mcp login"] {
        set_named_draft(&mut composer, draft, draft.len());
        assert!(composer.popup_active(), "{draft}");
    }
    assert!(rx.try_recv().is_err());
    composer.set_task_running(/*running*/ true);
    let tab = KeyCode::Tab.into();
    let render = |composer: &ChatComposer| {
        let width = 40;
        let mut terminal =
            Terminal::new(TestBackend::new(width, composer.desired_height(width))).unwrap();
        terminal
            .draw(|f| composer.render(f.area(), f.buffer_mut()))
            .unwrap();
        terminal.backend().to_string()
    };
    composer.handle_key_event(KeyCode::Char(' ').into());
    let AppEvent::FetchMcpServerNames { request_id, .. } = rx.try_recv().unwrap() else {
        panic!("expected server lookup");
    };
    assert_eq!(composer.handle_key_event(tab).0, InputResult::None);
    let loading = render(&composer);
    for ch in "sam".chars() {
        composer.handle_key_event(KeyCode::Char(ch).into());
    }
    assert!(rx.try_recv().is_err());
    let names = ["other", "sample-db", "sample-files"].map(String::from);
    composer.on_mcp_server_names(request_id, Some(names.into()));
    composer.handle_key_event(KeyCode::Down.into());
    let selected = render(&composer);
    assert_eq!(composer.handle_key_event(tab).0, InputResult::None);
    assert_eq!(composer.current_text(), "/mcp login sample-files");
    assert!(!composer.popup_active());

    let draft = "/mcp login samX\nimportant";
    set_named_draft(&mut composer, draft, "/mcp login samX\n".len());
    let AppEvent::FetchMcpServerNames { request_id, .. } = rx.try_recv().unwrap() else {
        panic!("expected server lookup");
    };
    composer.on_mcp_server_names(request_id, Some(vec!["sample-files".into()]));
    assert_eq!(composer.handle_key_event(tab).0, InputResult::None);
    assert_eq!(composer.current_text(), draft);
    set_named_draft(&mut composer, draft, "/mcp login sam".len());
    assert_eq!(composer.handle_key_event(tab).0, InputResult::None);
    assert_eq!(
        composer.current_text(),
        "/mcp login sample-files\nimportant"
    );
    let completed = render(&composer);
    insta::assert_snapshot!(
        "mcp_server_picker",
        format!("{loading}\n{selected}\n{completed}")
    );
}

#[test]
fn slash_mcp_login_empty_and_stale_results_do_not_dismiss_or_reopen_picker() {
    let tab = KeyCode::Tab.into();
    for names in [None, Some(vec![]), Some(vec!["other".into()])] {
        let (mut composer, mut rx) = super::super::tests::new_test_composer();
        composer.set_task_running(/*running*/ true);
        let draft = "\n/mcp login sam";
        set_named_draft(&mut composer, draft, draft.len());
        let AppEvent::FetchMcpServerNames { request_id, .. } = rx.try_recv().unwrap() else {
            panic!()
        };
        composer.on_mcp_server_names(request_id, names);
        assert_eq!(composer.handle_key_event(tab).0, InputResult::None);
        assert!(composer.popup_active());
        assert_eq!(composer.current_text(), draft);
        composer.handle_key_event(KeyCode::Esc.into());
        composer.on_mcp_server_names(request_id, Some(vec!["sample-files".into()]));
        assert!(!composer.popup_active());
        let (result, _) = composer.handle_key_event(tab);
        assert!(matches!(result, InputResult::Queued { .. }));
    }
    let (mut composer, _rx) = super::super::tests::new_test_composer();
    let draft = "/mcp verbose ";
    set_named_draft(&mut composer, draft, draft.len());
    assert_eq!(
        composer.handle_key_event(tab).0,
        InputResult::CommandWithArgs(SlashCommand::Mcp, "verbose".into(), Vec::new())
    );
}

#[test]
fn slash_mcp_login_scope_change_rejects_old_names_and_preserves_settings() {
    let (mut composer, mut rx) = super::super::tests::new_test_composer();
    let empty = "/mcp LOGIN  --environment=env-b";
    set_named_draft(&mut composer, empty, "/mcp LOGIN ".len());
    let mut request = || match rx.try_recv().unwrap() {
        AppEvent::FetchMcpServerNames {
            request_id,
            environment_id,
        } if environment_id.as_deref() == Some("env-b") => request_id,
        _ => panic!("expected scoped server lookup"),
    };
    let old = request();
    composer.invalidate_mcp_server_names();
    let draft = "/mcp LOGIN 'Team --ops' --environment=env-b";
    set_named_draft(&mut composer, draft, "/mcp LOGIN 'Team".len());
    composer.on_mcp_server_names(old, Some(vec!["Team stale".into()]));
    composer.handle_key_event(KeyCode::Tab.into());
    assert_eq!(composer.current_text(), draft);
    composer.on_mcp_server_names(request(), Some(vec!["Team notes".into()]));
    composer.handle_key_event(KeyCode::Tab.into());
    assert_eq!(composer.current_text(), draft.replace("--ops", "notes"));
    let draft = "/mcp login --environment env-b -- -";
    set_named_draft(&mut composer, draft, draft.len());
    composer.on_mcp_server_names(request(), Some(vec!["-sample".into()]));
    composer.handle_key_event(KeyCode::Tab.into());
    assert_eq!(composer.current_text(), format!("{draft}sample"));
    let draft = "/mcp login Team\nnotes --environment=env-b";
    set_named_draft(&mut composer, draft, "/mcp login Team\nn".len());
    composer.on_mcp_server_names(request(), Some(vec!["Team notes".into()]));
    assert_eq!(
        composer.handle_key_event(KeyCode::Tab.into()).0,
        InputResult::None
    );
    assert_eq!(composer.current_text(), draft);
    let draft = "/mcp login srv --enX=dev";
    set_named_draft(&mut composer, draft, draft.find('X').unwrap());
    composer.handle_key_event(KeyCode::Tab.into());
    assert_eq!(composer.current_text(), "/mcp login srv --environment=dev");
}

#[test]
fn slash_argument_popup_gives_modified_down_to_submit_binding() {
    let (mut composer, _rx) = super::super::tests::new_test_composer();
    let submit = KeyEvent::new(KeyCode::Down, KeyModifiers::CONTROL | KeyModifiers::ALT);
    composer.keymap.composer.submit = vec![crate::key_hint::KeyBinding::from_event(submit)];
    composer
        .draft
        .textarea
        .set_text_clearing_elements("/raw off");
    composer.draft.textarea.set_cursor(/*pos*/ 8);
    composer.sync_popups();

    assert!(matches!(composer.popups.active, ActivePopup::Argument(_)));
    assert_eq!(
        composer.handle_key_event(submit).0,
        InputResult::CommandWithArgs(SlashCommand::Raw, "off".to_owned(), Vec::new())
    );
}

#[test]
fn slash_argument_respects_catalog_and_unavailable_thread() {
    let (mut composer, _rx) = super::super::tests::new_test_composer();
    composer
        .draft
        .textarea
        .set_text_clearing_elements("/usage ");
    composer.draft.textarea.set_cursor(/*pos*/ 7);
    composer.sync_popups();
    assert!(!composer.popup_active());

    composer.set_side_conversation_active(/*active*/ true);
    composer.draft.textarea.set_text_clearing_elements("/mcp ");
    composer.draft.textarea.set_cursor(/*pos*/ 5);
    composer.sync_popups();
    assert!(!composer.popup_active());

    composer.set_side_conversation_active(/*active*/ false);
    composer.draft.textarea.set_text_clearing_elements("/raw");
    composer.draft.textarea.set_cursor(/*pos*/ 4);
    composer.sync_popups();
    let mode = super::super::reconnect::RestrictedInputMode::UnavailableThread;
    composer.handle_restricted_key(KeyCode::Tab.into(), mode);
    assert!(matches!(composer.popups.active, ActivePopup::Argument(_)));
    composer.sync_popups();
    composer.handle_restricted_key(KeyCode::Tab.into(), mode);
    assert_eq!(composer.draft.textarea.text(), "/raw on");
}

fn set_named_draft(composer: &mut ChatComposer, text: &str, cursor: usize) {
    composer.draft.textarea.set_text_clearing_elements(text);
    composer.draft.textarea.set_cursor(/*pos*/ cursor);
    composer.sync_popups();
}

#[test]
fn named_settings_complete_names_and_both_value_forms() {
    let (mut composer, _rx) = super::super::tests::new_test_composer();
    for (draft, expected) in [
        (
            "/permissions p --reviewer=a",
            "/permissions p --reviewer=auto_review",
        ),
        (
            "/permissions p --reviewer a",
            "/permissions p --reviewer auto_review",
        ),
        ("/statusline model --no-c", "/statusline model --no-colors"),
        ("/model\u{a0}--sp", "/model\u{a0}--speed"),
        ("/model\n--speed=s", "/model\n--speed=standard"),
        ("/model --speed\n  s", "/model --speed\n  standard"),
        ("/model\n\u{a0}--sp", "/model\n\u{a0}--speed"),
        ("/mcp login 'a b' --e", "/mcp login 'a b' --environment"),
    ] {
        set_named_draft(&mut composer, draft, /*cursor*/ draft.len());
        composer.handle_key_event(KeyCode::Tab.into());
        assert_eq!(composer.draft.textarea.text(), expected);
    }
}

#[test]
fn named_setting_completion_preserves_tail_and_respects_shell_context() {
    let (mut composer, _rx) = super::super::tests::new_test_composer();
    let draft = "/mcp login --enX=\"foo bar\" srv";
    set_named_draft(&mut composer, draft, "/mcp login --en".len());
    composer.handle_key_event(KeyCode::Tab.into());
    assert_eq!(
        composer.draft.textarea.text(),
        "/mcp login --environment=\"foo bar\" srv"
    );
    composer
        .model_speeds
        .insert(Some("other".into()), vec!["Fast lane".into()]);
    set_named_draft(
        &mut composer,
        "/model --speed=f\u{a0}x --reasoning high other",
        "/model --speed=f".len(),
    );
    composer.handle_key_event(KeyCode::Tab.into());
    assert_eq!(
        shlex::split(composer.draft.textarea.text()).unwrap(),
        [
            "/model",
            "--speed=Fast lane",
            "--reasoning",
            "high",
            "other"
        ]
    );
    let cursor = "/model --spe".len();
    set_named_draft(&mut composer, "/model --spe --reasoning=high", cursor);
    for (draft, cursor) in [
        ("/model --spe --speed=flex", cursor),
        ("/model --speed  flex", "/model --speed ".len()),
        ("/model --speed= flex", "/model --speed=".len()),
        ("/model --speed # comment\nflex", "/model --speed ".len()),
        ("/title --cl -- model", "/title --cl".len()),
        ("/model --spe\n--speed=flex", cursor),
        ("/statusline --no-c=true", "/statusline --no-c".len()),
    ] {
        set_named_draft(&mut composer, draft, cursor);
        assert!(!composer.popup_active(), "{draft}");
    }
    let draft = "/model --spe --rea";
    set_named_draft(&mut composer, draft, cursor);
    composer.handle_key_event(KeyCode::Esc.into());
    set_named_draft(&mut composer, draft, /*cursor*/ draft.len());
    assert!(matches!(composer.popups.active, ActivePopup::Argument(_)));

    for draft in [
        "/raw\no",
        "/model --speed=flex\n--spe",
        "/model -- --spe",
        "/model 'quoted --spe",
        "/model escaped\\ --spe",
        "/model --speed=flex --speed=s",
        "/model --speed=flex --speed s",
        "/statusline --colors --no-c",
        "/mcp verbose --env",
        "/mcp login sample-files --environment env-b",
        "/mcp 'login' server --env",
        "/model __codex_completion_probe__ # --spe",
    ] {
        set_named_draft(&mut composer, draft, /*cursor*/ draft.len());
        assert!(!composer.popup_active(), "{draft}");
    }

    set_named_draft(
        &mut composer,
        "/statusline -- model",
        "/statusline --".len(),
    );
    assert_eq!(
        composer.handle_key_event(KeyCode::Tab.into()).0,
        InputResult::CommandWithArgs(SlashCommand::Statusline, "-- model".to_owned(), Vec::new())
    );
}

#[test]
fn named_setting_popup_snapshot() {
    let (mut composer, _rx) = super::super::tests::new_test_composer();
    let draft = "/model --";
    set_named_draft(&mut composer, draft, /*cursor*/ draft.len());
    let mut terminal = Terminal::new(TestBackend::new(/*width*/ 16, /*height*/ 2)).unwrap();
    terminal
        .draw(|frame| {
            let ActivePopup::Argument(popup) = &composer.popups.active else {
                unreachable!()
            };
            popup.render_ref(frame.area(), frame.buffer_mut());
        })
        .unwrap();
    insta::assert_snapshot!("named_setting_popup", terminal.backend());
}

#[test]
fn slash_argument_acceptance_revalidates_the_draft() {
    let (mut composer, _rx) = super::super::tests::new_test_composer();
    composer.set_disable_paste_burst(/*disabled*/ true);
    composer.draft.textarea.set_text_clearing_elements("/raw ");
    composer.draft.textarea.set_cursor(/*pos*/ 5);
    composer.sync_popups();

    // A different command can have the same still-valid replacement range.
    composer.draft.textarea.set_text_clearing_elements("/ide ");
    composer.draft.textarea.set_cursor(/*pos*/ 5);
    composer.handle_slash_argument_key(KeyCode::Tab.into());
    assert_eq!(composer.draft.textarea.text(), "/ide ");

    composer.draft.textarea.set_text_clearing_elements("/raw ");
    composer.draft.textarea.set_cursor(/*pos*/ 5);
    composer.sync_popups();
    let mode = super::super::reconnect::RestrictedInputMode::UnavailableThread;
    assert_eq!(
        composer.handle_restricted_key(KeyCode::Enter.into(), mode),
        InputResult::Command(SlashCommand::Raw)
    );
    composer.handle_restricted_key(KeyCode::Tab.into(), mode);
    assert_eq!(composer.draft.textarea.text(), "");
    assert!(!composer.popup_active());
}

#[test]
fn slash_argument_revalidates_restricted_mode_before_acceptance_and_redraw() {
    let (mut composer, _rx) = super::super::tests::new_test_composer();
    composer.draft.textarea.set_text_clearing_elements("/mcp ");
    composer.draft.textarea.set_cursor(/*pos*/ 5);
    composer.sync_popups();
    assert!(matches!(composer.popups.active, ActivePopup::Argument(_)));

    let mode = RestrictedInputMode::UnavailableThread;
    composer.handle_restricted_key(KeyCode::Tab.into(), mode);
    assert_eq!(composer.draft.textarea.text(), "/mcp ");
    composer.sync_popups();
    assert!(!composer.popup_active());
    composer.handle_restricted_key(KeyCode::Tab.into(), mode);
    assert_eq!(composer.draft.textarea.text(), "/mcp ");
}

#[test]
fn slash_argument_respects_parent_owned_policy_before_acceptance() {
    let (mut composer, _rx) = super::super::tests::new_test_composer();
    composer.draft.textarea.set_text_clearing_elements("/raw ");
    composer.draft.textarea.set_cursor(/*pos*/ 5);
    composer.sync_popups();
    assert!(matches!(composer.popups.active, ActivePopup::Argument(_)));

    composer.set_parent_owned_thread();
    composer.sync_popups();
    assert!(!composer.popup_active());
    // With no suggestion to accept, Tab retains ordinary bare-command submission.
    assert_eq!(
        composer.handle_key_event(KeyCode::Tab.into()).0,
        InputResult::Command(SlashCommand::Raw)
    );
    assert_eq!(composer.draft.textarea.text(), "");
}

#[test]
fn slash_argument_restricted_completion_retains_single_line_recovery_semantics() {
    let (mut composer, _rx) = super::super::tests::new_test_composer();
    composer
        .draft
        .textarea
        .set_text_clearing_elements("/raw o\nmore");
    composer.draft.textarea.set_cursor(/*pos*/ 6);
    composer.sync_popups();
    composer.handle_restricted_key(KeyCode::Tab.into(), RestrictedInputMode::UnavailableThread);
    composer.sync_popups();
    assert!(!composer.popup_active());
    assert_eq!(composer.draft.textarea.text(), "/raw o\nmore");
}

#[test]
fn parent_owned_unavailable_thread_retains_argument_recovery() {
    let (mut composer, _rx) = super::super::tests::new_test_composer();
    composer.set_parent_owned_thread();
    composer.draft.textarea.set_text_clearing_elements("/raw ");
    composer.draft.textarea.set_cursor(/*pos*/ 5);
    composer.sync_popups();
    assert!(!composer.popup_active());

    let mode = RestrictedInputMode::UnavailableThread;
    composer.handle_restricted_key(KeyCode::Null.into(), mode);
    composer.sync_popups();
    assert!(matches!(composer.popups.active, ActivePopup::Argument(_)));
    composer.handle_restricted_key(KeyCode::Tab.into(), mode);
    assert_eq!(composer.draft.textarea.text(), "/raw on");
    assert_eq!(
        composer.handle_restricted_key(KeyCode::Enter.into(), mode),
        InputResult::CommandWithArgs(SlashCommand::Raw, "on".to_owned(), Vec::new())
    );
}

#[test]
fn slash_tab_completion_moves_cursor_to_end() {
    let (mut composer, _rx) = super::super::tests::new_test_composer();
    super::super::tests::type_chars_humanlike(&mut composer, &['/', 'c']);

    composer.handle_key_event(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    assert_eq!(composer.draft.textarea.text(), "/compact ");
    assert_eq!(
        composer.draft.textarea.cursor(),
        composer.draft.textarea.text().len()
    );
}
