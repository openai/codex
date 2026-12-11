//! Share immutable UI Tree content while keeping layout reuse local to each surface.

use super::LayoutTree;
use super::PreparedNode;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::layout::Size;
use ratatui::style::Style;
use std::cell::Cell;
use std::cell::Ref;
use std::cell::RefCell;
use std::sync::Arc;
use syntect::highlighting::Theme;

#[derive(Debug)]
pub(crate) struct PreparedUiTree {
    pub(super) root: Option<Arc<PreparedNode>>,
    measured: Cell<Option<(Size, Size)>>,
    retained: RefCell<Option<(Size, LayoutTree)>>,
}

impl Clone for PreparedUiTree {
    fn clone(&self) -> Self {
        Self {
            root: self.root.clone(),
            measured: Cell::default(),
            retained: RefCell::default(),
        }
    }
}

impl PartialEq for PreparedUiTree {
    fn eq(&self, other: &Self) -> bool {
        self.root == other.root
    }
}

impl PreparedUiTree {
    pub(super) fn new(root: Option<PreparedNode>) -> Self {
        Self {
            root: root.map(Arc::new),
            measured: Cell::default(),
            retained: RefCell::default(),
        }
    }

    pub(crate) fn measure(&self, bounds: Size) -> Size {
        // A shorter paint may have replaced the layout with a clipped one.
        // Keep the last measurement without retaining a second set of runs.
        if let Some((previous, size)) = self.measured.get()
            && previous == bounds
        {
            return size;
        }
        let size = self.retained_layout(bounds).size;
        self.measured.set(Some((bounds, size)));
        size
    }

    pub(crate) fn render(
        &self,
        area: Rect,
        theme: &Theme,
        buf: &mut Buffer,
        plain_style: Option<Style>,
    ) {
        let area = area.intersection(buf.area);
        self.retained_layout(area.as_size())
            .paint(area, theme, buf, plain_style);
    }

    fn retained_layout(&self, bounds: Size) -> Ref<'_, LayoutTree> {
        // A shorter viewport can reuse this layout only if all its rows fit.
        // Expansion can expose clipped content, so recompute in that direction.
        if self
            .retained
            .borrow()
            .as_ref()
            .is_none_or(|(previous, layout)| {
                previous.width != bounds.width
                    || bounds.height < layout.size.height
                    || bounds.height > previous.height
            })
        {
            self.retained.replace(Some((bounds, self.layout(bounds))));
        }
        Ref::map(self.retained.borrow(), |entry| {
            let Some((_, layout)) = entry else {
                unreachable!("layout cache was populated");
            };
            layout
        })
    }
}
