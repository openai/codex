//! Keep image upload progress with the pending message until delivery is confirmed.
use super::*;
use crate::chatwidget::UserMessage;
use crate::dot::transport::Attachment;
use crate::dot::transport::FileInfo;
use crate::dot::transport::Preview;
use crate::dot::transport::ReceivedFile;
use crate::dot::transport::RetryDeadline;
use crate::dot::transport::UploadedImage;
use itertools::Itertools;

const MAX_PREVIEWS: usize = 64;

/// This cache belongs to a single room and login. Only display cells, never
/// persisted history, carry previews. 64 compact RGBA images use at most 9 MiB.
#[derive(Default)]
pub(super) struct Previews {
    files: HashMap<String, Preview>,
    // Evicted pixels can still supply a label when history has only a file ID.
    names: HashMap<String, Arc<str>>,
    names_changed: bool,
    failed: HashSet<String>,
    jobs: HashMap<String, (Uuid, AbortOnDropHandle<()>)>,
    deadlines: HashMap<String, RetryDeadline>,
    order: VecDeque<String>,
}

impl Previews {
    pub(super) fn pause(&mut self) {
        self.jobs.clear();
        self.failed.clear();
    }

    pub(super) fn insert(&mut self, id: String, preview: Option<Preview>) {
        // A recovered upload can supply pixels while a download of the same file is in flight.
        self.jobs.remove(&id);
        let Some(preview) = preview else {
            self.failed.insert(id);
            return;
        };
        self.failed.remove(&id);
        self.order.retain(|key| key != &id);
        self.order.push_back(id.clone());
        if preview.name.is_some() {
            self.names.remove(&id);
        }
        self.files.insert(id, preview);
        if self.order.len() > MAX_PREVIEWS
            && let Some(old) = self.order.pop_front()
            && let Some(name) = self.files.remove(&old).and_then(|p| p.name)
        {
            self.names.insert(old, name);
            self.names_changed = true;
        }
    }

    pub(super) fn decorate(&self, mut message: Arc<Message>) -> Arc<Message> {
        for index in 0..message.content.attachments.len() {
            let Attachment::File {
                file_id: Some(id),
                file,
                preview,
            } = &message.content.attachments[index]
            else {
                continue;
            };
            let cached = self.files.get(id).filter(|_| preview.is_none());
            let name = self
                .names
                .get(id)
                .filter(|_| file.as_ref().is_none_or(|f| f.name.is_none()));
            if (cached.is_some() || name.is_some())
                && let Attachment::File { file, preview, .. } =
                    &mut Arc::make_mut(&mut message).content.attachments[index]
            {
                if let Some(cached) = cached {
                    *preview = Some(cached.clone());
                }
                if let Some(name) = name {
                    file.get_or_insert_default().name = Some(name.to_string());
                }
            }
        }
        message
    }
}

impl App {
    pub(in crate::app) fn request_dot_previews(&mut self, tui: &tui::Tui) {
        if !self.dot_is_active() {
            return;
        }
        let thread = self.thread_views.current();
        let Some(room) =
            self.threads.dots.room.as_mut().filter(|r| {
                thread.chat_widget.dot_room.as_ref() == Some(&r.profile.messaging_room_id)
            })
        else {
            return;
        };
        let visible = match &mut self.overlay {
            Some(Overlay::Transcript(reader)) if thread.chat_widget.no_modal_or_popup_active() => {
                let mut files = reader.dot_view().visible_dot_files();
                if !reader.dot_panel.room.is_empty() {
                    files.extend(thread.transcript_view.visible_dot_files());
                }
                files
            }
            None if tui.is_owned_screen()
                && thread.chat_widget.no_modal_or_popup_active()
                && !self.conversation_frame.panel_covers_transcript() =>
            {
                thread.transcript_view.visible_dot_files()
            }
            _ => Vec::new(),
        };
        let cache = &mut room.previews;
        // Keep misses while they remain visible, without consuming the raster budget.
        if cache.failed.len() > MAX_PREVIEWS {
            cache.failed.retain(|id| visible.contains(id));
        }
        let visible = visible
            .into_iter()
            .filter(|id| !cache.failed.contains(id))
            .unique()
            .take(MAX_PREVIEWS)
            .collect::<Vec<_>>();
        cache.jobs.retain(|id, _| visible.contains(id));
        cache.deadlines.retain(|id, retry| {
            cache.jobs.contains_key(id)
                || retry
                    .borrow()
                    .is_some_and(|after| !after.remaining_delay().is_zero())
        });
        for id in visible {
            if cache.files.contains_key(&id) {
                cache.order.retain(|key| key != &id);
                cache.order.push_back(id);
                continue;
            }
            if cache.jobs.len() >= 2 || cache.jobs.contains_key(&id) {
                continue;
            }
            let client = room.client.clone();
            let decoder = self.threads.dots.decoder.clone();
            let key = room.profile.messaging_room_id.clone();
            let tx = self.app_event_tx.clone();
            let job = Uuid::new_v4();
            let file = id.clone();
            let retry = cache.deadlines.entry(id.clone()).or_default().clone();
            let task = tokio::spawn(async move {
                let preview = client.download_preview(&key, &file, &decoder, &retry).await;
                tx.send(AppEvent::Dot(Event::FilePreview(job, file, preview)));
            });
            cache.jobs.insert(id, (job, AbortOnDropHandle::new(task)));
        }
    }

    pub(super) fn finish_dot_preview(
        &mut self,
        tui: &mut tui::Tui,
        job: Uuid,
        id: String,
        preview: Option<ReceivedFile>,
    ) {
        let Some(room) = self.threads.dots.room.as_mut().filter(|r| {
            self.thread_views.current().chat_widget.dot_room.as_ref()
                == Some(&r.profile.messaging_room_id)
                && r.previews
                    .jobs
                    .get(&id)
                    .is_some_and(|(active, _)| *active == job)
        }) else {
            return;
        };
        let pixels = match preview {
            Some(ReceivedFile::Image(image)) => Some(image),
            Some(ReceivedFile::Label(name)) => {
                room.previews.names.insert(id.clone(), name.into());
                room.previews.names_changed = true;
                None
            }
            None => None,
        };
        room.previews.insert(id, pixels);
        self.paint_dot_messages(tui, /*history_page*/ false);
    }
}

impl Room {
    /// Bound both uploaded and downloaded labels by the history still held in this room.
    pub(super) fn prune_preview_names(&mut self) {
        if !std::mem::take(&mut self.previews.names_changed) {
            return;
        }
        let missing: HashSet<_> = self
            .messages
            .iter()
            .chain(self.reply_histories.iter().flat_map(|h| h.replies.values()))
            .flat_map(|m| &m.content.attachments)
            .filter_map(|attachment| match attachment {
                Attachment::File {
                    file_id: Some(id),
                    file,
                    ..
                } if file.as_ref().is_none_or(|f| f.name.is_none()) => Some(id.as_str()),
                _ => None,
            })
            .collect();
        self.previews
            .names
            .retain(|id, _| missing.contains(id.as_str()));
    }
}

pub(super) fn caption(draft: &UserMessage) -> String {
    let mut text = draft.text.clone();
    if draft.local_images.is_empty() {
        return text;
    }
    for element in draft.text_elements.iter().rev() {
        let range = element.byte_range.start..element.byte_range.end;
        if let Some(label) = text.get(range.clone())
            && draft
                .local_images
                .iter()
                .any(|image| image.placeholder == label)
        {
            text.replace_range(range, "");
        }
    }
    text.trim().to_owned()
}

pub(super) fn attachments(
    draft: &UserMessage,
    pasted: &crate::clipboard_paste::PastedImages,
) -> Vec<Attachment> {
    draft
        .local_images
        .iter()
        .map(|image| Attachment::File {
            file_id: None,
            preview: None,
            file: Some(FileInfo {
                mime_type: None,
                name: pasted.filename(&image.path),
            }),
        })
        .collect()
}

impl sending::Retry {
    pub(super) async fn upload_images(
        &mut self,
        client: &Client,
        key: &str,
        tx: &crate::app_event_sender::AppEventSender,
        generation: Uuid,
        attempt: Uuid,
        decoder: Option<&crate::dot::transport::PreviewDecoder>,
    ) -> anyhow::Result<()> {
        if !self.draft.local_images.is_empty() {
            self.report_progress(tx, generation, attempt, /*completed*/ 0)
                .await?;
        }
        for (i, img) in self.draft.local_images.iter().enumerate() {
            // Early pixels attach to the pending send. Late pixels can still find
            // the confirmed file after the pending message is gone.
            let (file_id, uploaded) = tokio::sync::oneshot::channel();
            let on_preview = decoder.map(|decoder| {
                let tx = tx.clone();
                (decoder, move |pixels| {
                    tx.send(AppEvent::Dot(Event::UploadPreview {
                        generation,
                        attempt,
                        index: i,
                        uploaded,
                        pixels,
                    }));
                })
            });
            client
                .upload_image(
                    key,
                    (&img.path, tx.pasted_images.filename(&img.path)),
                    i,
                    &mut self.images,
                    &mut self.request,
                    on_preview,
                )
                .await
                .map_err(|e| anyhow::anyhow!("Could not upload image {}: {e}", i + 1))?;
            let _ = file_id.send(self.images[i].id.clone());
            self.report_progress(tx, generation, attempt, i + 1).await?;
        }
        Ok(())
    }

    async fn report_progress(
        &self,
        tx: &crate::app_event_sender::AppEventSender,
        generation: Uuid,
        attempt: Uuid,
        completed: usize,
    ) -> anyhow::Result<()> {
        // Persist each completed prefix for retry. In particular the final ID
        // must survive a reconnect after the POST but before its response.
        let (saved, confirmed) = tokio::sync::oneshot::channel();
        tx.send(AppEvent::Dot(Event::ImageUploadProgress {
            generation,
            attempt,
            request: self.request,
            images: self.images.clone(),
            completed,
            saved,
        }));
        confirmed
            .await
            .map_err(|_| anyhow::anyhow!("Dot send cancelled"))
    }
}

impl sending::PendingSend {
    pub(super) fn uploading(&self) -> Option<String> {
        let count = self.retry.draft.local_images.len();
        match self.completed {
            None if count > 0 => Some("Queued".into()),
            Some(done) if done < count => Some(format!("Uploading image {} of {count}…", done + 1)),
            None | Some(_) => None,
        }
    }

    pub(super) fn update_upload(
        &mut self,
        request: Uuid,
        images: Vec<UploadedImage>,
        completed: usize,
        previews: &mut Previews,
    ) {
        if let Some(index) = completed.checked_sub(1)
            && let Attachment::File {
                preview: Some(preview),
                ..
            } = &self.message.content.attachments[index]
        {
            previews.insert(images[index].id.clone(), Some(preview.clone()));
        }
        self.completed = Some(completed);
        self.retry.request = request;
        self.retry.images = images;
        if completed == self.retry.draft.local_images.len() {
            self.retry.unverified_images = false;
            Arc::make_mut(&mut self.message).request_id = Some(request.to_string());
        }
    }
}
#[cfg(test)]
#[path = "images_tests.rs"]
mod tests;
