#![cfg(test)]
use super::super::tests::connect_fixture_dot;
use super::super::tests::install_fixture_dot;
use super::*;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn a_late_download_failure_cannot_erase_a_recovered_upload() -> Result<()> {
    let mut app = crate::app::test_support::make_test_app().await;
    let (server, client) = connect_fixture_dot(&mut app).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    install_fixture_dot(&mut app, &mut tui, client);
    let room = app.threads.dots.room.as_mut().unwrap();
    // Cached failures keep their small labels in view. The next file must still load.
    let mut attachments = Vec::new();
    for i in 0..65 {
        let id = format!("missing-{i}");
        room.previews.insert(id.clone(), /*preview*/ None);
        attachments.push(serde_json::json!({"type":"file","file_id":id}));
    }
    attachments.push(serde_json::json!({"type":"file","file_id":"id"}));
    let message = serde_json::from_value(serde_json::json!({
        "id":"files","created_at":chrono::Utc::now(),"role":"user","account_user_id":"viewer",
        "content":{"attachments":attachments}
    }))?;
    let generation = room.generation;
    app.merge_dot_messages(&mut tui, generation, vec![message]);
    app.transcript_view.image_protocol = Some(crate::pets::ImageProtocol::Kitty);
    let area = ratatui::layout::Rect::new(0, 0, 80, 80);
    let thread = app.thread_views.current_mut();
    thread.transcript_view.render(
        area,
        &mut ratatui::buffer::Buffer::empty(area),
        &thread.transcript_cells,
    );
    app.request_dot_previews(&tui);
    // The server's deadline belongs to the file, even if the view cancels its download.
    let retry = codex_http_client::RetryAfter::from_header("20").unwrap();
    let cache = &mut app.threads.dots.room.as_mut().unwrap().previews;
    cache.deadlines["id"].send_replace(Some(retry));
    cache.jobs.remove("id");
    app.request_dot_previews(&tui);
    let cache = &mut app.threads.dots.room.as_mut().unwrap().previews;
    assert_eq!(*cache.deadlines["id"].borrow(), Some(retry));
    let job = cache.jobs["id"].0;
    let image = Preview::new(
        image::DynamicImage::new_rgb8(8, 8),
        Some("chart.png".into()),
    );
    cache.insert("id".into(), Some(image.clone()));
    app.finish_dot_preview(&mut tui, job, "id".into(), /*preview*/ None);
    let cached = &app.threads.dots.room.as_ref().unwrap().previews.files["id"];
    assert_eq!(cached.name.as_deref(), Some("chart.png"));
    let room = app.threads.dots.room.as_mut().unwrap();
    for i in 0..=MAX_PREVIEWS {
        room.previews
            .insert(format!("other-{i}"), Some(image.clone()));
    }
    room.prune_preview_names();
    assert_eq!(
        room.previews.names,
        HashMap::from([("id".into(), Arc::from("chart.png"))])
    );
    server.shutdown().await?;
    Ok(())
}
