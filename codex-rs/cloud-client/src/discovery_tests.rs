#![cfg(test)]

use super::*;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn moves_and_lists_a_thread_in_native_section_order() {
    let thread = Bytes::from_static(
        b"\x22\x00\x28\x00\x32\x01/\x48\x00\x72\x01t\x82\x01\x00\xaa\x01\x00\
          \xca\x01\x18\x0a\x0b\x0a\x03red\x12\x04star\x12\x01s\x1a\x06Pinned\xd0\x01\x2a\
          \xda\x01\x00\xe2\x01\x02\x08\x01\xea\x01\x02\x12\x00\x80\x02\x00",
    );
    let mut rows = Vec::new();
    prost::encoding::bytes::encode(1, &thread, &mut rows);
    let mut page = Vec::new();
    prost::encoding::bytes::encode(1, &Bytes::from(rows), &mut page);
    let responses =
        [&[][..], &page, &[], &page].map(|data| response(vec![frame(data)], tonic::Status::ok("")));
    let mut fixture = fixture_responses(responses.into()).await;
    fixture
        .client
        .move_thread_to_section("t".into(), Some("s".into()), Some("u".into()))
        .await
        .unwrap();
    assert_request(
        &mut fixture,
        "MoveThreadToSection",
        b"\x0a\x01t\x12\x01s\x1a\x01u",
    )
    .await;
    let mut query = ThreadListQuery {
        sort_key: ThreadSortKey::SectionPosition("s".into()),
        sort_direction: ThreadSortDirection::Asc,
        ..Default::default()
    };
    let page = fixture.client.list_threads(&query).await.unwrap();
    assert_eq!(page.data, vec![ThreadSnapshot::decode(thread).unwrap()]);
    let row = &serde_json::to_value(page).unwrap()["data"][0];
    let appearance = serde_json::json!({"color": "red", "icon": "star"});
    let section = serde_json::json!({"id": "s", "name": "Pinned", "appearance": appearance});
    assert_eq!(row["section"], section);
    assert_eq!(row["sectionEnteredAt"], 42);
    assert_request(
        &mut fixture,
        "ListThreads",
        b"\x18\x04\x20\x01\x28\x00\x32\x00\x4a\x03\x0a\x01s",
    )
    .await;
    fixture
        .client
        .move_thread_to_section(
            "t".into(),
            /*section_id*/ None,
            /*before_thread_id*/ None,
        )
        .await
        .unwrap();
    assert_request(&mut fixture, "MoveThreadToSection", b"\x0a\x01t").await;
    query.sort_key = ThreadSortKey::SectionPosition("other".into());
    assert!(matches!(
        fixture.client.list_threads(&query).await,
        Err(Error::InvalidResponse)
    ));
}

#[tokio::test]
async fn discovery_preserves_pagination_and_order_on_each_request() {
    let payload = b"\x0a\x00\x12\x04next\x1a\x04back";
    let mut fixture = fixture_responses(vec![
        response(vec![frame(payload)], tonic::Status::ok("")),
        response(vec![frame(b"\x0a\x00")], tonic::Status::ok("")),
    ])
    .await;
    let mut query = ThreadListQuery {
        cursor: Some("cursor".into()),
        limit: Some(7),
        sort_key: ThreadSortKey::UpdatedAt,
        sort_direction: ThreadSortDirection::Asc,
        archived: false,
        originators: vec!["tui".into()],
    };
    let page = fixture.client.list_threads(&query).await.unwrap();
    assert_eq!(
        (
            page.data,
            page.next_cursor.clone(),
            page.backwards_cursor,
            page.read_states
        ),
        (Vec::new(), Some("next".into()), Some("back".into()), None)
    );
    assert_request(
        &mut fixture,
        "ListThreads",
        b"\x0a\x06cursor\x10\x07\x18\x02\x20\x01\x28\x00\x32\x05\x0a\x03tui",
    )
    .await;
    query.cursor = page.next_cursor;
    let last = fixture.client.list_threads(&query).await.unwrap();
    assert_eq!((last.data, last.next_cursor), (Vec::new(), None));
    assert_request(
        &mut fixture,
        "ListThreads",
        b"\x0a\x04next\x10\x07\x18\x02\x20\x01\x28\x00\x32\x05\x0a\x03tui",
    )
    .await;
    assert!(fixture.requests.try_recv().is_err());
}

#[tokio::test]
async fn discovery_lists_archived_threads_and_restores_the_selected_thread() {
    let thread = Bytes::from_static(
        b"\x22\x00\x28\x00\x32\x01/\x48\x00\x72\x06legacy\x82\x01\x00\xaa\x01\x00\xda\x01\x00\xe2\x01\x02\x08\x01\xea\x01\x02\x12\x00\xfa\x01\x00\x80\x02\x00",
    );
    let mut response_thread = Vec::new();
    prost::encoding::bytes::encode(1, &thread, &mut response_thread);
    let mut response_page = Vec::new();
    prost::encoding::bytes::encode(1, &Bytes::from(response_thread.clone()), &mut response_page);
    let mut active = response_thread.clone();
    active.extend_from_slice(b"\x18\x00\x20\x01");
    let mut archived = response_thread.clone();
    archived.extend_from_slice(b"\x18\x01\x20\x01");
    let mut fixture = fixture_responses(vec![
        response(vec![frame(&response_page)], tonic::Status::ok("")),
        response(vec![frame(&response_thread)], tonic::Status::ok("")),
        response(vec![frame(&response_thread)], tonic::Status::ok("")),
        response(vec![frame(&archived)], tonic::Status::ok("")),
        response(vec![frame(&active)], tonic::Status::ok("")),
        response(vec![frame(&response_thread)], tonic::Status::ok("")),
    ])
    .await;

    let page = fixture
        .client
        .list_threads(&ThreadListQuery {
            archived: true,
            ..Default::default()
        })
        .await
        .unwrap();
    let [row] = page.data.as_slice() else {
        panic!("expected one archived conversation");
    };
    assert_eq!(row.id, "legacy");
    assert_request(
        &mut fixture,
        "ListThreads",
        b"\x18\x01\x20\x02\x28\x01\x32\x00",
    )
    .await;

    let viewed = fixture.client.read_thread(&row.id).await.unwrap();
    assert_eq!(viewed, *row);
    assert_request(&mut fixture, "ReadThread", b"\x0a\x06legacy").await;

    let restored = fixture.client.unarchive_thread(&row.id).await.unwrap();
    assert_eq!(restored, *row);
    assert_request(&mut fixture, "UnarchiveThread", b"\x0a\x06legacy").await;
    assert_eq!(fixture.client.discover_thread(&row.id).await.unwrap(), None);
    assert_eq!(
        fixture.client.discover_thread(&row.id).await.unwrap(),
        Some((restored, false))
    );
    assert!(matches!(
        fixture.client.discover_thread(&row.id).await,
        Err(Error::InvalidResponse)
    ));
}

#[tokio::test]
async fn discovery_preserves_native_snapshots_and_read_state() {
    // Independent native Thread encodings: Git metadata and future field (99), and a legacy row.
    let thread = Bytes::from_static(
        b"\x22\x01v\x28\x01\x32\x01/\x48\x00\x62\x28\x0a\x04main\x12\x18https://example.com/repo\x1a\x06abc123\
          \x72\x01t\x82\x01\x01p\xaa\x01\x00\xda\x01\x01s\xe2\x01\x02\x08\x63\xea\x01\x02\x12\x00\xfa\x01\x00\x80\x02\x02\x98\x06\x01",
    );
    let legacy = Bytes::from_static(b"\x22\x00\x28\x00\x32\x01/\x48\x00\x72\x06legacy\x82\x01\x00\xaa\x01\x00\xda\x01\x00\xe2\x01\x02\x08\x01\xea\x01\x02\x12\x00\xfa\x01\x00\x80\x02\x00");
    let mut data = Vec::new();
    for row in [&thread, &legacy, &thread] {
        prost::encoding::bytes::encode(1, row, &mut data);
    }
    let mut payload = Vec::new();
    prost::encoding::bytes::encode(1, &Bytes::from(data), &mut payload);
    // Read state map: t -> {first_unread: thread_start, revision: r}.
    payload.extend_from_slice(b"\x22\x0e\x0a\x0c\x0a\x01t\x12\x07\x0a\x02\x0a\x00\x12\x01r");
    let mut fixture = fixture(response(vec![frame(&payload)], tonic::Status::ok(""))).await;
    let page = fixture
        .client
        .list_threads(&ThreadListQuery::default())
        .await
        .unwrap();
    assert_eq!(
        page.data
            .iter()
            .map(ThreadSnapshot::protobuf)
            .collect::<Vec<_>>(),
        vec![&thread, &legacy, &thread]
    );
    assert_eq!(
        (
            page.data[1].id.as_str(),
            page.data[1].session_id.as_str(),
            page.data[1].model_provider.as_str(),
            page.data[1].cli_version.as_str()
        ),
        ("legacy", "", "", "")
    );
    let page_json = serde_json::to_value(&page).unwrap();
    assert_eq!(
        page_json["data"][0]["gitInfo"],
        serde_json::json!({"branch": "main", "originUrl": "https://example.com/repo", "sha": "abc123"})
    );
    assert!(page.data[1].git_info.is_none());
    assert_eq!(page.data[0].status, ThreadStatus::Idle);
    assert_eq!(
        page.read_states,
        Some(std::collections::HashMap::from([(
            "t".into(),
            ThreadReadState {
                first_unread: Some(ThreadUnreadPosition::ThreadStart),
                revision: "r".into(),
            }
        )]))
    );
    assert_request(
        &mut fixture,
        "ListThreads",
        b"\x18\x01\x20\x02\x28\x00\x32\x00",
    )
    .await;
}

#[tokio::test]
async fn discovery_rejects_missing_data_invalid_snapshot_and_empty_revision() {
    for payload in [
        &b""[..],
        &b"\x0a\x02\x0a\x00"[..],
        &b"\x0a\x00\x22\x07\x0a\x05\x0a\x01t\x12\x00"[..],
    ] {
        let mut fixture = fixture(response(vec![frame(payload)], tonic::Status::ok(""))).await;
        assert!(matches!(
            fixture
                .client
                .list_threads(&ThreadListQuery::default())
                .await,
            Err(Error::InvalidResponse)
        ));
        assert_request(
            &mut fixture,
            "ListThreads",
            b"\x18\x01\x20\x02\x28\x00\x32\x00",
        )
        .await;
        assert!(fixture.requests.try_recv().is_err());
    }
}
