//! A pending image keeps its insertion boundary while later typing remains editable.
//! Disjoint edits shift a reserved image range or recalled slash. An overlapping edit retires it.

use super::*;
use tokio_util::sync::CancellationToken;

#[derive(Debug)]
pub(super) struct PasteAnchor {
    cancel: CancellationToken,
    _cancel: tokio_util::sync::DropGuard,
    range: Range<usize>,
}

// An edit that starts at an empty anchor leaves it just before the edited text.
fn edit_offset(tracked: &Range<usize>, edit: &Range<usize>, inserted: usize) -> Option<isize> {
    if tracked.end <= edit.start {
        Some(0)
    } else {
        (edit.end <= tracked.start).then_some(inserted as isize - edit.len() as isize)
    }
}

impl TextArea {
    /// Restore the newer caret and mouse gesture if delivery edits a disjoint range.
    /// Return the insertion point for the next image, independent of the restored caret.
    pub(crate) fn insert_image_at(&mut self, target: EditTarget, label: &str) -> EditTarget {
        let end = target.start() + label.len();
        let current = self.edit_target();
        let delta =
            edit_offset(&current.range, &target.range, label.len()).filter(|_| current != target);
        let cursor = self.cursor_pos;
        let selection = self.mouse_selection.take();
        self.insert_element_at_target(target, label);
        if let Some(delta) = delta {
            self.set_cursor(cursor.saturating_add_signed(delta));
            self.mouse_selection = selection;
            self.shift_selection_origin(/*from*/ 0, delta);
        }
        EditTarget { range: end..end }
    }

    pub(crate) fn reserve_image_paste(&mut self, cancel: CancellationToken) {
        self.paste_anchor = Some(PasteAnchor {
            _cancel: cancel.clone().drop_guard(),
            cancel,
            range: self.edit_target().range,
        });
    }

    pub(crate) fn pending_image_target(&self) -> Option<EditTarget> {
        let anchor = self.paste_anchor.as_ref()?;
        let range = self.expand_range_to_element_boundaries(anchor.range.clone());
        (!anchor.cancel.is_cancelled() && range == anchor.range).then_some(EditTarget { range })
    }

    pub(super) fn edit_anchors(&mut self, range: Range<usize>, inserted: usize) {
        self.literal_slash = self.literal_slash.and_then(|slash| {
            edit_offset(&(slash..slash + 1), &range, inserted)
                .map(|delta| slash.saturating_add_signed(delta))
        });
        let Some(anchor) = &mut self.paste_anchor else {
            return;
        };
        if let Some(delta) = edit_offset(&anchor.range, &range, inserted) {
            anchor.range = anchor.range.start.saturating_add_signed(delta)
                ..anchor.range.end.saturating_add_signed(delta);
        } else {
            self.paste_anchor = None;
        }
    }
}
