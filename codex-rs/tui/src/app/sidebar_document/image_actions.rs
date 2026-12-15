//! The image placeholder and its inline controls occupy only the space left
//! above the existing footer. Extra height stays below the buttons.

use super::FileAction;
use super::PathActions;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui::widgets::Widget;

const MESSAGE: &str = "Image preview unavailable in this terminal";
const SHORT_MESSAGE: &str = "Image preview unavailable";
const BUTTON_WIDTH: u16 = 21;

pub(super) fn paint(area: Rect, buf: &mut Buffer, actions: Option<&mut PathActions>) {
    if area.is_empty() {
        return;
    }
    let width = usize::from(area.width);
    // Keep "in this terminal" together instead of stranding the last word.
    let lines = if width >= MESSAGE.len() {
        textwrap::wrap(MESSAGE, width)
    } else if area.height == 1 {
        textwrap::wrap(SHORT_MESSAGE, width)
    } else {
        textwrap::wrap(MESSAGE, width.min(SHORT_MESSAGE.len()))
    };
    let mut buttons = actions
        .as_deref()
        .into_iter()
        .flat_map(PathActions::desktop_actions)
        .collect::<Vec<_>>();
    let spare = usize::from(area.height).saturating_sub(lines.len() + buttons.len());
    if area.width < BUTTON_WIDTH || spare == 0 {
        buttons.clear();
    }
    // Give the message up to two blank lines on either side. Never vertically
    // center the block or split an action across rows.
    let between = u16::from(buttons.len() > 1 && spare >= 3);
    let padding = (spare.min(5) as u16 - between).min(4);
    let mut y = area.y + padding / 2;
    for line in lines {
        if y == area.bottom() {
            return;
        }
        Line::from(line).centered().render(
            Rect {
                y,
                height: 1,
                ..area
            },
            buf,
        );
        y += 1;
    }

    let Some(actions) = actions else { return };
    y += padding.div_ceil(2);
    for (_, label, action) in buttons {
        let x = area.x + (area.width - BUTTON_WIDTH) / 2;
        let target = Rect::new(x, y, BUTTON_WIDTH, 1);
        let style = match action {
            FileAction::Desktop(_, crate::sidebar_file::Action::Open) => {
                crate::style::selection_style()
            }
            _ => crate::style::user_message_style(),
        };
        let mut title = label.to_owned();
        if let Some(initial) = title.get_mut(..1) {
            initial.make_ascii_uppercase();
        }
        buf.set_style(target, style.bold());
        Line::from(title).centered().render(target, buf);
        actions.targets.push((action, target));
        y += 1 + between;
    }
}
