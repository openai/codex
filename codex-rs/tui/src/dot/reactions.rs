//! Offer common reactions first and search Unicode names, emoji, and GitHub shortcodes.
use super::Event;
use super::transport::Message;
use crate::app_event::AppEvent;
use crate::bottom_pane::SelectionItem;
use crate::bottom_pane::SelectionViewParams;
use crate::bottom_pane::TextArea;
use crate::bottom_pane::ViewPresentation;
use crate::keymap::RuntimeKeymap;
use crate::render::renderable::Renderable;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Stylize;
use ratatui::text::Line;
use ratatui::widgets::Paragraph;
use ratatui::widgets::Wrap;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use uuid::Uuid;

pub(crate) const PICKER_ID: &str = "dot-reaction";
pub(crate) const LATEST_HINT: &str = "+ react to latest";

/// The dialog keeps its target while incoming edits update just the preview.
pub(crate) struct Target {
    pub(crate) id: Arc<str>,
    pub(crate) from_composer: bool,
    header: RefCell<Paragraph<'static>>,
}

impl Target {
    pub(crate) fn update(&self, message: Option<&Message>) {
        let preview = message.map_or_else(
            || "Message unavailable".to_owned(),
            |m| {
                crate::text_formatting::truncate_text(
                    &m.content.preview_text(),
                    /*max_graphemes*/ 52,
                )
            },
        );
        *self.header.borrow_mut() = Paragraph::new(vec![
            Line::from("React to message".bold()),
            Line::from(preview.dim()),
        ])
        .wrap(Wrap { trim: false });
    }
}

impl Renderable for Rc<Target> {
    fn render(&self, area: Rect, buf: &mut Buffer) {
        self.header.borrow().render(area, buf);
    }
    fn desired_height(&self, width: u16) -> u16 {
        self.header.borrow().desired_height(width)
    }
}

const CHOICES: &[(&str, &str, &str)] = &[
    ("👍", "Thumbs up", "like yes approve"),
    ("❤️", "Heart", "love"),
    ("🙌", "Raised hands", "hooray yay celebrate"),
    ("😂", "Laugh", "funny joy tears"),
    ("😢", "Cry", "sad crying"),
    ("😮", "Surprise", "wow surprised"),
    ("🫡", "Salute", "saluting face"),
];

impl Message {
    pub(crate) fn set_reaction(&mut self, actor: &str, emoji: Option<&str>) {
        let reactions = self.reactions.get_or_insert_with(Default::default);
        if let Some(emoji) = emoji {
            reactions.insert(actor.into(), emoji.into());
        } else {
            reactions.remove(actor);
        }
    }
}

pub(crate) fn picker(
    generation: Uuid,
    message: &Message,
    viewer: &str,
    unconfirmed: bool,
    keys: &RuntimeKeymap,
    vim_enabled: bool,
    from_composer: bool,
) -> (SelectionViewParams, std::rc::Weak<Target>) {
    let id: Arc<str> = message.id.as_str().into();
    let current = message
        .reactions
        .as_ref()
        .and_then(|r| r.get(viewer))
        .map(String::as_str);
    let choice = |emoji: &str, name: &str, aliases: &str| {
        let selected = current == Some(emoji);
        let reaction = (!emoji.is_empty() && (!selected || unconfirmed)).then(|| emoji.to_owned());
        let id = id.clone();
        let mut search = format!("{emoji} {name} {aliases}");
        if let Some(info) = emojis::get(emoji) {
            search.push(' ');
            search.push_str(info.name());
            for alias in info.shortcodes() {
                search.push_str(&format!(" :{alias}:"));
            }
        }
        SelectionItem {
            name: if emoji.is_empty() {
                name.into()
            } else {
                format!("{emoji}  {name}")
            },
            search_value: Some(search),
            description: selected.then(|| {
                if unconfirmed {
                    "Retry delivery".into()
                } else {
                    "Remove".into()
                }
            }),
            is_current: selected,
            dismiss_on_select: true,
            actions: vec![Box::new(move |tx| {
                tx.send(AppEvent::Dot(Event::React(
                    generation,
                    id.to_string(),
                    reaction.clone(),
                )))
            })],
            ..Default::default()
        }
    };
    let mut common = CHOICES.to_vec();
    if let Some(current) = current {
        if let Some(info) = emojis::get(current)
            && !common.iter().any(|c| c.0 == current)
        {
            common.insert(0, (current, info.name(), ""));
        }
        common.push(("", "Remove my reaction", "clear delete"));
    }
    let suggestions = || {
        common
            .iter()
            .map(|&(e, name, aliases)| choice(e, name, aliases))
            .collect::<Vec<_>>()
    };
    let items = suggestions();
    let mut search_items = suggestions();
    for emoji in emojis::iter() {
        let variants = emoji.skin_tones().into_iter().flatten().skip(1);
        for entry in std::iter::once(emoji).chain(variants) {
            if !common.iter().any(|c| c.0 == entry.as_str()) {
                search_items.push(choice(entry.as_str(), entry.name(), ""));
            }
        }
    }
    let mut input = TextArea::new_single_line();
    input.set_keymap_bindings(keys);
    input.set_vim_enabled(vim_enabled);
    input.enter_vim_insert_mode();
    let target = Rc::new(Target {
        id,
        from_composer,
        header: RefCell::default(),
    });
    target.update(Some(message));
    let weak = Rc::downgrade(&target);
    let view = SelectionViewParams {
        view_id: Some(PICKER_ID),
        presentation: ViewPresentation::Centered,
        picker_surface: crate::bottom_pane::PickerSurface::Panel,
        footer_hint: Some(
            crate::bottom_pane::popup_consts::picker_hint_line_for_keymap(&keys.list),
        ),
        header: Box::new(target),
        initial_selected_idx: items.iter().position(|item| item.is_current && unconfirmed),
        items,
        search_items,
        is_searchable: true,
        auto_number_shortcuts: false,
        search_editor: Some(Box::new(input)),
        search_placeholder: Some("Search or paste emoji".into()),
        ..Default::default()
    };
    (view, weak)
}
