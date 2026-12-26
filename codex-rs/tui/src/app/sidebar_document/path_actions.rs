//! File actions belong to the painted tab. Dropping its receiver cancels a pending handoff.

use super::App;
use super::AppServerSession;
use super::DocumentSource;
use super::PaneFocus;
use super::SidebarContent;
use super::desktop_request::DesktopPreview;
use super::desktop_request::DesktopRequest;
use crate::clipboard_copy::CopyFormat;
use crate::clipboard_copy::CopyStatus;
use crate::clipboard_copy::worker::CopyResult;
use crate::footer_hint::Hint;
use crate::footer_hint::HintFocus;
use crate::key_hint::KeyBindingListExt;
use crate::key_hint::plain;
use crate::keymap::KeymapContext;
use crate::keymap::ListAction;
use crate::keymap::RuntimeKeymap;
use crate::keymap::bindings_for_action;
use crate::sidebar_chooser;
use crate::sidebar_file::Action;
use crate::sidebar_file::LocalFile;
use crate::tui::FrameRequester;
use crate::tui::Tui;
use codex_utils_path_uri::PathUri;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyEventKind;
use ratatui::layout::Rect;
use ratatui::text::Line;
use std::time::Duration;
use std::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app) enum FileAction {
    Desktop(LocalFile, Action),
    OpenEntry(usize),
    Back,
    CopyPath,
    TogglePath,
}

impl FileAction {
    pub(super) fn path_key(key: KeyEvent) -> Option<Self> {
        if key.kind != KeyEventKind::Press {
            return None;
        }
        if plain(KeyCode::Char('c')).is_press(key) {
            Some(Self::CopyPath)
        } else if plain(KeyCode::Char('p')).is_press(key) {
            Some(Self::TogglePath)
        } else {
            None
        }
    }
}

#[derive(Default)]
pub(in crate::app) struct PathActions {
    pub(in crate::app) scroll: Option<usize>,
    feedback: Option<CopyFeedback>,
    local_file: Option<LocalFile>,
    awaiting_paint: bool,
    pub(in crate::app) desktop: DesktopRequest,
    pub(in crate::app) targets: Vec<(FileAction, Rect)>,
}

enum CopyFeedback {
    Pending {
        id: u64,
        reveal: bool,
    },
    Finished {
        message: &'static str,
        expires_at: Instant,
    },
}

pub(super) fn available(keymap: &RuntimeKeymap) -> impl Fn(KeyCode) -> bool + '_ {
    move |code| {
        let relevant = |context| matches!(context, KeymapContext::Global | KeymapContext::Pager);
        !matches!(code, KeyCode::Char('o' | 'f'))
            || (!crate::keymap::keymap_action_ids().any(|id| {
                relevant(id.context)
                    && bindings_for_action(keymap, id.context.config_name(), id.action)
                        .is_some_and(|keys| keys.contains(&plain(code)))
            }) && !keymap.chords.bindings.iter().any(|binding| {
                relevant(binding.action.context) && binding.chord.prefix == plain(code)
            }))
    }
}

impl App {
    pub(in crate::app) fn handle_file_action(
        &mut self,
        tui: &mut Tui,
        server: &AppServerSession,
        choice: FileAction,
    ) {
        let Some(parent) = self.sidebar_parent() else {
            return;
        };
        let tx = self.app_event_tx.clone();
        let pane = self.sidebar_mut();
        let Some(content @ SidebarContent::Document(id)) = pane.visible_content() else {
            return;
        };
        let Some(doc) = pane.documents.get_mut(&id) else {
            return;
        };
        if !doc.path_actions_available()
            || (doc.path_actions.scroll.is_some()
                && matches!(
                    choice,
                    FileAction::Desktop(..) | FileAction::OpenEntry(_) | FileAction::Back
                ))
            || doc.backend != server.backend_id()
        {
            return;
        }
        match choice {
            FileAction::OpenEntry(_) | FileAction::Back => {
                match doc.navigate(choice, &mut pane.opened_files) {
                    Ok(true) => {
                        doc.subscribe(id, parent, server, tx);
                        pane.tabs_revision += 1;
                    }
                    Ok(false) => return,
                    Err(error) => {
                        self.chat_widget.add_error_message(error.to_string());
                        return;
                    }
                }
            }
            FileAction::CopyPath => {
                let result = tui.copy_transcript_selection(
                    &doc.path.inferred_native_path_string(),
                    CopyFormat::PlainText,
                );
                doc.path_actions.copy_result(&result);
            }
            FileAction::TogglePath => {
                if doc.path_actions.scroll.is_some() {
                    doc.path_actions.dismiss();
                } else {
                    doc.path_actions.scroll = Some(0);
                }
            }
            FileAction::Desktop(file, action) => {
                let DocumentSource::File {
                    thread,
                    ref original_path,
                    cloud_root: None,
                } = doc.source
                else {
                    return;
                };
                let path = doc.path.clone();
                let original = original_path.clone();
                if doc.path_actions.local_file != Some(file)
                    || doc.path_actions.desktop.is_pending()
                    || !self.can_open_on_desktop(server, thread)
                {
                    return;
                }
                let Some(doc) = self.sidebar_mut().active_document() else {
                    return;
                };
                let preview = DesktopPreview {
                    file,
                    #[cfg(target_os = "macos")]
                    selected_entry: doc.directory().and_then(|dir| {
                        dir.visible_entry(dir.choice).map(|(_, name)| name.clone())
                    }),
                };
                doc.path_actions.desktop = DesktopRequest::start(
                    tui,
                    server,
                    thread,
                    original,
                    path,
                    Some(preview),
                    action,
                );
            }
        }
        self.sidebar_mut().show(content, PaneFocus::Sidebar);
        tui.frame_requester().schedule_frame();
    }
}

impl PathActions {
    pub(in crate::app) fn set_local_file(&mut self, file: Option<LocalFile>) {
        // A refresh can end Find while the terminal still shows its input field.
        // Never interpret a queued query character as a shortcut for unseen content.
        self.awaiting_paint = file.is_some();
        if self.local_file != file {
            self.desktop = DesktopRequest::Idle;
            self.local_file = file;
        }
    }

    pub(super) fn desktop_actions(&self) -> impl Iterator<Item = (char, &'static str, FileAction)> {
        self.local_file
            .filter(|_| !self.desktop.is_pending() && self.scroll.is_none())
            .into_iter()
            .flat_map(|file| {
                file.actions()
                    .map(move |(ch, label, action)| (ch, label, FileAction::Desktop(file, action)))
            })
    }

    pub(in crate::app) fn can_reveal_folder(&self) -> bool {
        !self.awaiting_paint
            && self.local_file.is_some_and(LocalFile::is_folder)
            && self.desktop_actions().next().is_some()
    }

    pub(in crate::app) fn desktop_key(
        &self,
        key: KeyEvent,
        keymap: &RuntimeKeymap,
    ) -> Option<FileAction> {
        if self.awaiting_paint
            || key.kind != KeyEventKind::Press
            || (self.local_file.is_some_and(LocalFile::is_folder)
                && keymap.list.action_for(key).is_some())
        {
            return None;
        }
        self.desktop_actions().find_map(|(ch, _, action)| {
            let pressed = if self.local_file.is_some_and(LocalFile::is_folder) {
                keymap.list.reveal_in_file_manager.is_pressed(key)
            } else {
                plain(KeyCode::Char(ch)).is_press(key) && available(keymap)(key.code)
            };
            pressed.then_some(action)
        })
    }

    pub(super) fn dismiss(&mut self) {
        self.scroll = None;
        if let Some(CopyFeedback::Pending { reveal, .. }) = &mut self.feedback {
            *reveal = false;
        }
    }

    pub(in crate::app) fn finish_copy(&mut self, completion: &(u64, CopyResult), visible: bool) {
        if matches!(self.feedback, Some(CopyFeedback::Pending { id, .. }) if id == completion.0) {
            if visible {
                self.copy_result(&completion.1);
            } else {
                self.feedback = None;
            }
        }
    }

    fn copy_result(&mut self, result: &CopyResult) {
        let (message, reveal) = match result {
            Ok(CopyStatus::Pending(id)) => {
                self.feedback = Some(CopyFeedback::Pending {
                    id: *id,
                    reveal: true,
                });
                return;
            }
            Ok(CopyStatus::Busy) if matches!(self.feedback, Some(CopyFeedback::Pending { .. })) => {
                return;
            }
            Ok(CopyStatus::Confirmed) => ("Path copied", false),
            Ok(CopyStatus::Unconfirmed) => ("Copy unconfirmed", true),
            Ok(CopyStatus::Busy) => ("Clipboard busy", true),
            Err(_) => ("Could not copy path", true),
        };
        if reveal
            && !matches!(
                self.feedback,
                Some(CopyFeedback::Pending { reveal: false, .. })
            )
        {
            self.scroll.get_or_insert(0);
        }
        self.feedback = Some(CopyFeedback::Finished {
            message,
            expires_at: Instant::now() + Duration::from_secs(/*secs*/ 5),
        });
    }

    pub(super) fn scroll_path(&mut self, area: Rect, path: &PathUri, action: ListAction) {
        if let Some(top) = &mut self.scroll {
            *top = sidebar_chooser::scroll_file_path(
                sidebar_chooser::file_path_areas(area)[0],
                &path.inferred_native_path_string(),
                *top,
                action,
            );
        }
    }

    pub(super) fn footer_limit(&self) -> u16 {
        // Room for both path controls when the desktop actions wrap.
        if self.local_file.is_some() { 4 } else { 2 }
    }

    pub(super) fn footer_lines(
        &mut self,
        base: Vec<Hint<FileAction>>,
        area: Rect,
        max_rows: usize,
        keymap: &RuntimeKeymap,
        available: impl Fn(KeyCode) -> bool,
        focus: HintFocus,
    ) -> Vec<Line<'static>> {
        let mut base = base.into_iter().peekable();
        let back = base.next_if(|hint| {
            matches!(
                hint,
                Hint::Button {
                    action: FileAction::Back,
                    ..
                }
            )
        });
        let feedback = self.feedback_hint().map(Hint::Status);
        // A long error needs its own row. Temporarily replace the close hint so
        // both path buttons still fit at the minimum sidebar width.
        let close = base.next().filter(|_| self.desktop.error().is_none());
        let button = |key, label, action| Hint::Button {
            key,
            label,
            action,
            before_focus: true,
        };
        let desktop = self.desktop_actions().map(|(ch, label, action)| {
            let key = if self.local_file.is_some_and(LocalFile::is_folder) {
                keymap
                    .primary_hint(KeymapContext::List, "reveal_in_file_manager")
                    .map(crate::key_hint::ShortcutHint::display_label)
            } else {
                available(KeyCode::Char(ch)).then(|| ch.to_string())
            };
            button(key, label, action)
        });
        let showing = self.scroll.is_some();
        let copy = ('c', "copy path", FileAction::CopyPath);
        let path_labels = if showing {
            [('p', "hide path", FileAction::TogglePath), copy]
        } else {
            [copy, ('p', "show path", FileAction::TogglePath)]
        };
        let paths = path_labels
            .into_iter()
            .filter(|(ch, _, _)| available(KeyCode::Char(*ch)))
            .map(|(ch, label, action)| {
                let key = if showing && ch == 'p' {
                    format!("p/{}", plain(KeyCode::Esc).display_label())
                } else {
                    ch.to_string()
                };
                if self.local_file.is_some() {
                    button(Some(key), label, action)
                } else {
                    Hint::Key(key, label.into())
                }
            });
        let (status, tail) = if showing || self.local_file.is_some() {
            (feedback, None)
        } else {
            (None, feedback)
        };
        let hints = back
            .into_iter()
            .chain(close)
            .chain(status)
            .chain(desktop)
            .chain(paths)
            .chain(tail)
            .chain(base);
        let rows = focus.render_hints(hints, area.width, max_rows);
        let y = area.bottom() - rows.len() as u16;
        for (index, row) in rows.iter().enumerate() {
            for (span, choice) in &row.targets {
                let x = area.x + span.start;
                let target = Rect::new(x, y + index as u16, span.end - span.start, 1);
                self.targets.push((*choice, target));
            }
        }
        rows.into_iter().map(|row| row.line).collect()
    }

    pub(super) fn begin_frame(&mut self, frames: &FrameRequester) {
        self.targets.clear();
        self.awaiting_paint = false;
        let now = Instant::now();
        self.desktop.advance(now, frames);
        if let Some(CopyFeedback::Finished { expires_at, .. }) = self.feedback {
            if expires_at <= now {
                self.feedback = None;
            } else {
                frames.schedule_frame_in(expires_at - now);
            }
        }
    }

    fn feedback_hint(&self) -> Option<Line<'static>> {
        if let Some(error) = self.desktop.error() {
            return Some(error.into());
        }
        let message = match &self.feedback {
            Some(CopyFeedback::Pending { .. }) => "Copying path…",
            Some(CopyFeedback::Finished { message, .. }) => *message,
            None => match self.desktop {
                DesktopRequest::Idle => return None,
                DesktopRequest::Pending { .. } => return Some("Opening…".into()),
                DesktopRequest::Finished { .. } => "Request sent",
            },
        };
        Some(Line::from(message).style(crate::style::secondary_text_style()))
    }
}

#[cfg(test)]
#[path = "path_actions_tests.rs"]
mod tests;
