#![cfg(test)]
//! Exercises independent worker replies, stale pages, and action ownership.

use super::*;
use crate::resume_picker::tests::make_row;
use crate::resume_picker::tests::page;
use crate::resume_picker::tests::render_picker_list;
use pretty_assertions::assert_eq;
fn source() -> (
    Source,
    mpsc::UnboundedReceiver<PickerLoadRequest>,
    mpsc::UnboundedSender<BackgroundEvent>,
) {
    let (requests, receiver) = mpsc::unbounded_channel();
    let (events, responses) = mpsc::unbounded_channel();
    (
        Source {
            backend_id: BackendId::new(),
            initial_mode: PageLoadMode::StoreDefault,
            loader: Arc::new(move |request| {
                let _ = requests.send(request);
            }),
            events: responses,
            task: tokio::spawn(async {}),
        },
        receiver,
        events,
    )
}
fn request(token: usize, cursor: Option<PageCursor>) -> PickerLoadRequest {
    PickerLoadRequest::Page(PageLoadRequest {
        filter_owner: BackendId::new(),
        request_token: token,
        listing_token: token,
        cursor,
        search_token: None,
        mode: PageLoadMode::StoreDefault,
        cwd_filter: None,
        filter_mode: SessionFilterMode::All,
        status: SessionStatus::Active,
        provider_filter: ProviderFilter::Any,
        sort_key: ThreadSortKey::UpdatedAt,
    })
}
async fn next(receiver: &mut mpsc::UnboundedReceiver<BackgroundEvent>) -> BackgroundEvent {
    tokio::time::timeout(std::time::Duration::from_secs(2), receiver.recv())
        .await
        .unwrap()
        .unwrap()
}
async fn next_page_request(
    receiver: &mut mpsc::UnboundedReceiver<PickerLoadRequest>,
    expected: &str,
) -> PageLoadRequest {
    let request = tokio::time::timeout(std::time::Duration::from_secs(2), receiver.recv())
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {expected}"))
        .unwrap_or_else(|| panic!("worker closed before {expected}"));
    let PickerLoadRequest::Page(page) = request else {
        panic!("expected {expected} to be a page request");
    };
    page
}
fn reply(token: usize, thread: ThreadId, cursor: Option<&str>) -> BackgroundEvent {
    let mut row = make_row("/tmp/worker.jsonl", "2025-01-01T00:00:00Z", "conversation");
    row.thread_id = Some(thread);
    BackgroundEvent::Page {
        request_token: token,
        search_token: None,
        mode: PageLoadMode::StoreDefault,
        page: Ok(page(
            vec![row],
            cursor,
            /*num_scanned_files*/ 1,
            /*reached_scan_cap*/ false,
        )),
    }
}

#[tokio::test]
async fn directory_filters_only_query_the_backend_that_owns_the_directory() {
    let (local, mut local_requests, local_events) = source();
    let (cloud, mut cloud_requests, _cloud_events) = source();
    let local_id = local.backend_id;
    let cloud_id = cloud.backend_id;
    let (output, mut events) = mpsc::unbounded_channel();
    let PickerBackground { loader, task } = spawn(vec![cloud, local], output);
    let cwd = PathBuf::from("/tmp/project");
    let mut picker = PickerState::new(
        local_id,
        FrameRequester::test_dummy(),
        loader,
        ProviderFilter::All,
        /*show_all*/ false,
        Some(cwd.clone()),
        SessionPickerAction::Resume,
    );
    picker.cloud_backends.insert(cloud_id);
    picker.set_repo_filter_available(/*available*/ true);
    picker.start_initial_load();
    let toolbar = toolbar_for_width(&picker, /*width*/ 20).to_string();
    insta::assert_snapshot!(toolbar.trim_end(), @"Filter: Cwd");
    for mode in [SessionFilterMode::Cwd, SessionFilterMode::Repo] {
        let mut request = next_page_request(&mut local_requests, "local listing").await;
        assert_eq!(
            (request.filter_mode, request.cwd_filter.as_ref()),
            (mode, Some(&cwd))
        );
        // Fail Cwd immediately and Repo after a successful first page.
        if mode == SessionFilterMode::Repo {
            let mut row = make_row("/tmp/local.jsonl", "2025-01-01T00:00:00Z", "local session");
            row.cwd = Some(cwd.clone());
            row.thread_id = Some(ThreadId::new());
            local_events
                .send(BackgroundEvent::Page {
                    request_token: request.request_token,
                    search_token: None,
                    mode: request.mode,
                    page: Ok(page(
                        vec![row],
                        Some("next"),
                        /*num_scanned_files*/ 1,
                        /*reached_scan_cap*/ false,
                    )),
                })
                .unwrap();
            while picker.pagination.is_loading() {
                picker
                    .handle_background_event(next(&mut events).await)
                    .await
                    .unwrap();
            }
            picker.load_more_if_needed(LoadTrigger::Scroll);
            request = next_page_request(&mut local_requests, "older sessions").await;
        }
        local_events
            .send(BackgroundEvent::Page {
                request_token: request.request_token,
                search_token: None,
                mode: request.mode,
                page: Err(std::io::Error::other("local listing failed")),
            })
            .unwrap();
        while picker.pagination.is_loading() {
            picker
                .handle_background_event(next(&mut events).await)
                .await
                .unwrap();
        }
        picker.handle_key(KeyCode::Tab.into()).await.unwrap();
        if mode == SessionFilterMode::Cwd {
            let list = render_picker_list(&picker, /*width*/ 72, /*height*/ 1);
            insta::assert_snapshot!(list.trim_end(), @"Could not load sessions. Switch to All to see other backends.");
        } else {
            assert_eq!(picker.filtered_rows.len(), 1);
            let label =
                picker_footer_progress_label(&picker, /*list_height*/ 6, /*width*/ 72);
            insta::assert_snapshot!(label.trim(), @"Could not load older sessions. Try All.");
        }
        picker.change_filter_mode(ToolbarValueDirection::Next);
        assert_eq!(render_empty_state_line(&picker), loading_sessions_line());
    }
    // The first Cloud request must be the unfiltered listing.
    for requests in [&mut local_requests, &mut cloud_requests] {
        let page = next_page_request(requests, "all sessions").await;
        assert_eq!(
            (page.filter_mode, page.cwd_filter),
            (SessionFilterMode::All, None)
        );
    }
    drop(picker);
    task.await.unwrap();
}

#[tokio::test]
async fn mixed_sources_keep_indexed_and_recovery_modes_separate() {
    let (mut indexed, mut indexed_requests, indexed_events) = source();
    indexed.initial_mode = PageLoadMode::StateDbOnly;
    let (mut recovering, mut recovering_requests, recovering_events) = source();
    recovering.initial_mode = PageLoadMode::StateDbOnly;
    let (remote, mut remote_requests, remote_events) = source();
    let (output, mut events) = mpsc::unbounded_channel();
    let PickerBackground { loader, task } = spawn(vec![indexed, recovering, remote], output);

    loader(request(/*token*/ 1, /*cursor*/ None));
    for (requests, expected) in [
        (&mut indexed_requests, PageLoadMode::StateDbOnly),
        (&mut recovering_requests, PageLoadMode::StateDbOnly),
        (&mut remote_requests, PageLoadMode::StoreDefault),
    ] {
        let page = next_page_request(requests, "initial source listing").await;
        assert_eq!(page.mode, expected);
    }

    remote_events
        .send(reply(
            /*token*/ 1,
            ThreadId::new(),
            /*cursor*/ None,
        ))
        .unwrap();
    assert!(matches!(
        next(&mut events).await,
        BackgroundEvent::PartialPage { .. }
    ));
    assert!(matches!(
        next(&mut events).await,
        BackgroundEvent::Page { .. }
    ));
    indexed_events
        .send(reply(
            /*token*/ 1,
            ThreadId::new(),
            Some("indexed-next"),
        ))
        .unwrap();
    assert!(matches!(
        next(&mut events).await,
        BackgroundEvent::PartialPage { .. }
    ));
    recovering_events
        .send(BackgroundEvent::Page {
            request_token: 1,
            search_token: None,
            mode: PageLoadMode::StateDbOnly,
            page: Err(std::io::Error::other("indexed listing failed")),
        })
        .unwrap();
    let fallback = next_page_request(&mut recovering_requests, "source-specific repair").await;
    assert_eq!(fallback.mode, PageLoadMode::StoreDefault);
    recovering_events
        .send(reply(
            /*token*/ 1,
            ThreadId::new(),
            Some("recovery-next"),
        ))
        .unwrap();
    assert!(matches!(
        next(&mut events).await,
        BackgroundEvent::PartialPage { .. }
    ));

    loader(request(/*token*/ 2, Some(PageCursor::Catalog)));
    for (requests, expected_mode, expected_cursor) in [
        (
            &mut indexed_requests,
            PageLoadMode::StateDbOnly,
            "indexed-next",
        ),
        (
            &mut recovering_requests,
            PageLoadMode::StoreDefault,
            "recovery-next",
        ),
    ] {
        let page = next_page_request(requests, "continuation page").await;
        assert_eq!(page.mode, expected_mode);
        assert!(
            matches!(page.cursor, Some(PageCursor::AppServer(cursor)) if cursor == expected_cursor)
        );
    }
    assert!(remote_requests.try_recv().is_err());

    drop(loader);
    task.await.unwrap();
}

#[tokio::test]
async fn sources_stream_rows_and_route_actions_to_each_source() {
    let (first, mut first_requests, first_events) = source();
    let first_id = first.backend_id;
    let (second, mut second_requests, second_events) = source();
    let second_id = second.backend_id;
    let (third, mut third_requests, third_events) = source();
    let (output, mut events) = mpsc::unbounded_channel();
    let PickerBackground { loader, task } = spawn(vec![first, second, third], output);
    let PickerLoadRequest::Page(mut initial_request) =
        request(/*token*/ 1, /*cursor*/ None)
    else {
        unreachable!()
    };
    initial_request.mode = PageLoadMode::StateDbOnly;
    loader(PickerLoadRequest::Page(initial_request));
    for requests in [
        &mut first_requests,
        &mut second_requests,
        &mut third_requests,
    ] {
        assert!(matches!(
            requests.recv().await,
            Some(PickerLoadRequest::Page(_))
        ));
    }
    let thread = ThreadId::new();
    second_events
        .send(BackgroundEvent::Page {
            request_token: 1,
            search_token: None,
            mode: PageLoadMode::StateDbOnly,
            page: Err(std::io::Error::other("indexed listing failed")),
        })
        .unwrap();
    assert!(events.try_recv().is_err());
    let Some(PickerLoadRequest::Page(fallback_request)) = second_requests.recv().await else {
        panic!("expected source-specific fallback")
    };
    assert_eq!(fallback_request.mode, PageLoadMode::StoreDefault);
    second_events
        .send(reply(/*token*/ 1, thread, Some("second-next")))
        .unwrap();
    let BackgroundEvent::PartialPage { page, .. } = next(&mut events).await else {
        panic!("expected responsive source page")
    };
    assert_eq!(page.rows[0].backend_id, Some(second_id));
    assert!(matches!(
        next(&mut events).await,
        BackgroundEvent::Page {
            mode: PageLoadMode::StoreDefault,
            page: Ok(_),
            ..
        }
    ));
    loader(request(/*token*/ 2, Some(PageCursor::Catalog)));
    let Some(PickerLoadRequest::Page(second_page)) = second_requests.recv().await else {
        panic!("expected the responsive source to continue")
    };
    assert!(
        matches!(second_page.cursor, Some(PageCursor::AppServer(cursor)) if cursor == "second-next")
    );
    assert!(first_requests.try_recv().is_err());
    first_events
        .send(reply(/*token*/ 1, thread, Some("first-next")))
        .unwrap();
    let BackgroundEvent::PartialPage { page, .. } = next(&mut events).await else {
        panic!("expected other source page")
    };
    assert_eq!(page.rows[0].backend_id, Some(first_id));
    assert!(matches!(
        next(&mut events).await,
        BackgroundEvent::Page {
            request_token: 2,
            page: Ok(_),
            ..
        }
    ));
    loader(request(/*token*/ 3, Some(PageCursor::Catalog)));
    let Some(PickerLoadRequest::Page(next_page)) = first_requests.recv().await else {
        panic!("expected the newly ready source to continue")
    };
    assert_eq!(next_page.mode, PageLoadMode::StateDbOnly);
    assert!(
        matches!(next_page.cursor, Some(PageCursor::AppServer(cursor)) if cursor == "first-next")
    );
    assert!(second_requests.try_recv().is_err());
    loader(PickerLoadRequest::Archive {
        backend_id: first_id,
        thread_id: thread,
    });
    assert!(
        matches!(first_requests.recv().await, Some(PickerLoadRequest::Archive { backend_id, thread_id }) if (backend_id, thread_id) == (first_id, thread))
    );
    let (_cancel, cancellation) = oneshot::channel();
    loader(PickerLoadRequest::Transcript {
        backend_id: second_id,
        thread_id: thread,
        cancellation,
    });
    assert!(
        matches!(second_requests.recv().await, Some(PickerLoadRequest::Transcript { backend_id, thread_id, .. }) if (backend_id, thread_id) == (second_id, thread))
    );
    drop(third_events);
    assert!(matches!(
        next(&mut events).await,
        BackgroundEvent::SourceError { .. }
    ));
    second_events
        .send(reply(
            /*token*/ 2,
            ThreadId::new(),
            /*cursor*/ None,
        ))
        .unwrap();
    assert!(matches!(
        next(&mut events).await,
        BackgroundEvent::PartialPage { .. }
    ));
    first_events
        .send(reply(
            /*token*/ 3,
            ThreadId::new(),
            /*cursor*/ Some("last-page"),
        ))
        .unwrap();
    assert!(matches!(
        next(&mut events).await,
        BackgroundEvent::PartialPage { .. }
    ));
    assert!(matches!(
        next(&mut events).await,
        BackgroundEvent::Page { page: Ok(_), .. }
    ));
    loader(request(/*token*/ 4, Some(PageCursor::Catalog)));
    let Some(PickerLoadRequest::Page(last_page)) = first_requests.recv().await else {
        panic!("expected last page")
    };
    assert!(
        matches!(last_page.cursor, Some(PageCursor::AppServer(cursor)) if cursor == "last-page")
    );
    first_events
        .send(BackgroundEvent::Page {
            request_token: 4,
            search_token: None,
            mode: PageLoadMode::StateDbOnly,
            page: Err(std::io::Error::other("last page failed")),
        })
        .unwrap();
    assert!(matches!(
        next(&mut events).await,
        BackgroundEvent::SourceError { .. }
    ));
    assert!(matches!(
        next(&mut events).await,
        BackgroundEvent::Page {
            request_token: 4,
            page: Ok(_),
            ..
        }
    ));
    drop(loader);
    task.await.unwrap();
    assert!(first_requests.recv().await.is_none());
    assert!(second_requests.recv().await.is_none());
}
#[tokio::test]
async fn late_source_failure_clears_pending_cursor() {
    let (first, mut first_requests, first_events) = source();
    let (second, mut second_requests, second_events) = source();
    let (output, mut events) = mpsc::unbounded_channel();
    let PickerBackground { loader, task } = spawn(vec![first, second], output);
    loader(request(/*token*/ 1, /*cursor*/ None));
    first_requests.recv().await.unwrap();
    second_requests.recv().await.unwrap();

    first_events
        .send(reply(
            /*token*/ 1,
            ThreadId::new(),
            /*cursor*/ None,
        ))
        .unwrap();
    let BackgroundEvent::PartialPage { page, .. } = next(&mut events).await else {
        panic!("expected first source page")
    };
    assert!(matches!(page.next_cursor, Some(PageCursor::SourcesPending)));
    assert!(matches!(
        next(&mut events).await,
        BackgroundEvent::Page { .. }
    ));

    second_events
        .send(BackgroundEvent::Page {
            request_token: 1,
            search_token: None,
            mode: PageLoadMode::StoreDefault,
            page: Err(std::io::Error::other("source failed")),
        })
        .unwrap();
    assert!(matches!(
        next(&mut events).await,
        BackgroundEvent::SourceError {
            next_cursor: None,
            ..
        }
    ));

    drop(loader);
    task.await.unwrap();
}

#[tokio::test]
async fn late_source_failure_finishes_catalog_progress() {
    let (first, mut first_requests, first_events) = source();
    let (second, mut second_requests, second_events) = source();
    let (output, mut events) = mpsc::unbounded_channel();
    let PickerBackground { loader, task } = spawn(vec![first, second], output);
    loader(request(/*token*/ 1, /*cursor*/ None));
    first_requests.recv().await.unwrap();
    second_requests.recv().await.unwrap();
    first_events
        .send(BackgroundEvent::Page {
            request_token: 1,
            search_token: None,
            mode: PageLoadMode::StoreDefault,
            page: Ok(page(
                Vec::new(),
                /*next_cursor*/ None,
                /*num_scanned_files*/ 0,
                /*reached_scan_cap*/ false,
            )),
        })
        .unwrap();
    assert!(matches!(
        next(&mut events).await,
        BackgroundEvent::PartialPage { .. }
    ));
    assert!(matches!(
        next(&mut events).await,
        BackgroundEvent::Page {
            page: Ok(PickerPage {
                next_cursor: Some(PageCursor::SourcesPending),
                ..
            }),
            ..
        }
    ));
    second_events
        .send(BackgroundEvent::Page {
            request_token: 1,
            search_token: None,
            mode: PageLoadMode::StoreDefault,
            page: Err(std::io::Error::other("listing failed")),
        })
        .unwrap();
    assert!(matches!(
        next(&mut events).await,
        BackgroundEvent::SourceError {
            next_cursor: None,
            ..
        }
    ));
    drop(loader);
    task.await.unwrap();
}

#[tokio::test]
async fn single_source_initial_failure_preserves_fallback_error() {
    let (mut source, mut requests, replies) = source();
    source.initial_mode = PageLoadMode::StateDbOnly;
    let (output, mut events) = mpsc::unbounded_channel();
    let PickerBackground { loader, task } = spawn(vec![source], output);
    let PickerLoadRequest::Page(mut initial) = request(/*token*/ 1, /*cursor*/ None) else {
        unreachable!()
    };
    initial.mode = PageLoadMode::StateDbOnly;
    loader(PickerLoadRequest::Page(initial));
    let initial = next_page_request(&mut requests, "initial listing").await;
    assert_eq!(initial.mode, PageLoadMode::StateDbOnly);
    replies
        .send(BackgroundEvent::Page {
            request_token: 1,
            search_token: None,
            mode: PageLoadMode::StateDbOnly,
            page: Err(std::io::Error::other("indexed listing failed")),
        })
        .unwrap();
    let fallback = next_page_request(&mut requests, "store fallback").await;
    assert_eq!(fallback.mode, PageLoadMode::StoreDefault);
    replies
        .send(BackgroundEvent::Page {
            request_token: 1,
            search_token: None,
            mode: PageLoadMode::StoreDefault,
            page: Err(std::io::Error::other("store listing failed")),
        })
        .unwrap();
    assert!(matches!(
        next(&mut events).await,
        BackgroundEvent::SourceError { .. }
    ));
    let BackgroundEvent::Page {
        mode,
        page: Err(err),
        ..
    } = next(&mut events).await
    else {
        panic!("expected the fallback error")
    };
    assert_eq!(mode, PageLoadMode::StoreDefault);
    assert_eq!(err.to_string(), "store listing failed");

    let PickerLoadRequest::Page(mut recovery) = request(/*token*/ 2, /*cursor*/ None) else {
        unreachable!()
    };
    recovery.listing_token = 1;
    loader(PickerLoadRequest::Page(recovery));
    let recovery = next_page_request(&mut requests, "explicit recovery request").await;
    assert_eq!(recovery.mode, PageLoadMode::StoreDefault);
    drop(loader);
    task.await.unwrap();
}

#[tokio::test]
async fn reset_rejects_old_replies_and_missing_sources_never_fall_back() {
    let (source, mut requests, replies) = source();
    let owner = source.backend_id;
    let (output, mut events) = mpsc::unbounded_channel();
    let PickerBackground { loader, task } = spawn(vec![source], output);
    loader(request(/*token*/ 1, /*cursor*/ None));
    requests.recv().await.unwrap();
    loader(request(/*token*/ 2, /*cursor*/ None));
    let stale = ThreadId::new();
    let current = ThreadId::new();
    replies
        .send(reply(/*token*/ 1, stale, /*cursor*/ None))
        .unwrap();
    replies
        .send(reply(/*token*/ 2, current, /*cursor*/ None))
        .unwrap();
    let BackgroundEvent::PartialPage { page, .. } = next(&mut events).await else {
        panic!("expected current page")
    };
    assert_eq!(page.rows[0].backend_id, Some(owner));
    assert!(matches!(
        next(&mut events).await,
        BackgroundEvent::Page {
            request_token: 2,
            ..
        }
    ));
    loader(PickerLoadRequest::Archive {
        backend_id: BackendId::new(),
        thread_id: stale,
    });
    assert!(
        matches!(next(&mut events).await, BackgroundEvent::Archive { thread_id, result: Err(_), .. } if thread_id == stale)
    );
    requests.recv().await.unwrap();
    loader(PickerLoadRequest::Archive {
        backend_id: owner,
        thread_id: current,
    });
    drop(events);
    assert!(
        matches!(requests.recv().await, Some(PickerLoadRequest::Archive { thread_id, .. }) if thread_id == current)
    );
    task.await.unwrap();
    assert!(requests.recv().await.is_none());
}
#[tokio::test]
async fn reset_does_not_restore_a_disconnected_source() {
    let (preferred, mut preferred_requests, preferred_events) = source();
    let (fallback, mut fallback_requests, fallback_events) = source();
    let owner = fallback.backend_id;
    let (output, mut events) = mpsc::unbounded_channel();
    let PickerBackground { loader, task } = spawn(vec![preferred, fallback], output);
    let PickerLoadRequest::Page(mut initial) = request(/*token*/ 1, /*cursor*/ None) else {
        unreachable!()
    };
    initial.mode = PageLoadMode::StateDbOnly;
    loader(PickerLoadRequest::Page(initial));
    preferred_requests.recv().await.unwrap();
    fallback_requests.recv().await.unwrap();
    drop(preferred_events);
    assert!(matches!(
        next(&mut events).await,
        BackgroundEvent::SourceError { .. }
    ));
    fallback_events
        .send(reply(
            /*token*/ 1,
            ThreadId::new(),
            /*cursor*/ None,
        ))
        .unwrap();
    assert!(matches!(
        next(&mut events).await,
        BackgroundEvent::PartialPage { .. }
    ));
    assert!(matches!(
        next(&mut events).await,
        BackgroundEvent::Page {
            request_token: 1,
            mode: PageLoadMode::StoreDefault,
            page: Ok(_),
            ..
        }
    ));
    loader(request(/*token*/ 2, /*cursor*/ None));
    let thread = ThreadId::new();
    fallback_requests.recv().await.unwrap();
    fallback_events
        .send(reply(/*token*/ 2, thread, /*cursor*/ None))
        .unwrap();
    let BackgroundEvent::PartialPage { page, .. } = next(&mut events).await else {
        panic!("expected fallback page after reset")
    };
    assert_eq!(page.rows[0].backend_id, Some(owner));
    drop(loader);
    task.await.unwrap();
}
#[tokio::test]
async fn detached_picker_cleanup_drains_accepted_mutations() {
    let backend_id = BackendId::new();
    let thread_id = ThreadId::new();
    let (requests, mut request_rx) = mpsc::unbounded_channel();
    let (source_events, source_responses) = mpsc::unbounded_channel();
    let (mutation_finished, mutation_completion) = oneshot::channel();
    let source_task = tokio::spawn(async move {
        assert!(matches!(
            request_rx.recv().await,
            Some(PickerLoadRequest::Page(_))
        ));
        source_events.closed().await;
        assert!(
            matches!(request_rx.recv().await, Some(PickerLoadRequest::Archive { backend_id: source, thread_id: thread }) if (source, thread) == (backend_id, thread_id))
        );
        mutation_finished.send(()).unwrap();
        assert!(request_rx.recv().await.is_none());
    });
    let source = Source {
        backend_id,
        initial_mode: PageLoadMode::StoreDefault,
        loader: Arc::new(move |request| {
            let _ = requests.send(request);
        }),
        events: source_responses,
        task: source_task,
    };
    let (output, events) = mpsc::unbounded_channel();
    let PickerBackground { loader, task } = spawn(vec![source], output);
    loader(request(/*token*/ 1, /*cursor*/ None));
    loader(PickerLoadRequest::Archive {
        backend_id,
        thread_id,
    });
    drop(events);
    drop(task);
    mutation_completion.await.unwrap();
}
#[tokio::test]
async fn partial_failure_keeps_healthy_rows_visible() {
    let (mut picker, _) = crate::resume_picker::tests::local_db_first_state();
    picker.pagination.start_load(
        /*request_token*/ 42,
        /*search_token*/ None,
        PageLoadMode::StoreDefault,
    );
    picker
        .handle_background_event(BackgroundEvent::Page {
            request_token: 42,
            search_token: None,
            mode: PageLoadMode::StoreDefault,
            page: Ok(page(
                Vec::new(),
                /*next_cursor*/ None,
                /*num_scanned_files*/ 0,
                /*reached_scan_cap*/ false,
            )),
        })
        .await
        .unwrap();
    assert!(!picker.pagination.is_loading());
    let thread = ThreadId::new();
    let BackgroundEvent::Page { page: Ok(page), .. } =
        reply(/*token*/ 42, thread, /*cursor*/ None)
    else {
        unreachable!()
    };
    picker
        .handle_background_event(BackgroundEvent::PartialPage {
            listing_token: picker.listing_token,
            page,
        })
        .await
        .unwrap();
    picker.query = "missing".into();
    picker.apply_filter();
    picker.search_state = SearchState::Active { token: 1 };
    picker.pagination.next_cursor = Some(PageCursor::SourcesPending);
    picker
        .handle_background_event(BackgroundEvent::SourceError {
            listing_token: picker.listing_token,
            next_cursor: None,
        })
        .await
        .unwrap();
    assert_eq!(picker.all_rows.len(), 1);
    assert!(!picker.pagination.is_loading());
    assert!(matches!(picker.search_state, SearchState::Idle));
    let backend = crate::test_backend::VT100Backend::new(/*width*/ 80, /*height*/ 1);
    let mut terminal = crate::custom_terminal::Terminal::with_options(backend).unwrap();
    terminal.set_viewport_area(Rect::new(0, 0, 80, 1));
    {
        let mut frame = terminal.get_frame();
        let line = search_line(&picker, frame.area().width);
        frame.render_widget_ref(&line, frame.area());
    }
    terminal.flush().unwrap();
    insta::assert_snapshot!("partial_backend_failure", terminal.backend().to_string());
}

#[tokio::test]
async fn queued_partial_page_from_previous_listing_is_ignored() {
    let (mut picker, requests) = crate::resume_picker::tests::local_db_first_state();
    picker.start_initial_load();
    let stale_listing_token = requests.lock().unwrap()[0].listing_token;
    picker.start_initial_load();
    assert_ne!(stale_listing_token, picker.listing_token);
    picker
        .handle_background_event(BackgroundEvent::PartialPage {
            listing_token: stale_listing_token,
            page: page(
                vec![make_row("/repo/stale", "2025-01-01T00:00:00Z", "stale row")],
                /*next_cursor*/ None,
                /*num_scanned_files*/ 1,
                /*reached_scan_cap*/ false,
            ),
        })
        .await
        .unwrap();
    picker
        .handle_background_event(BackgroundEvent::SourceError {
            listing_token: stale_listing_token,
            next_cursor: None,
        })
        .await
        .unwrap();
    assert!(picker.all_rows.is_empty());
    assert!(picker.inline_error.is_none());
}
