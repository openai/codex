//! Constraints describe a child's allocation in cells. Intrinsic height probes
//! share a cache within one cold layout, scoped to the immutable prepared tree.

use super::PreparedNode;
use std::cell::RefCell;
use std::collections::HashMap;

#[derive(Clone, Copy)]
pub(super) struct Constraints<'p> {
    pub(super) pass: &'p LayoutPass,
    pub(super) cells: usize,
    // Visible cells after ancestor offsets, before the local flex allocation.
    pub(super) visible: usize,
    pub(super) in_aligned_row: bool,
    pub(super) fill_background: bool,
    pub(super) height: Height,
}

#[derive(Clone, Copy)]
pub(super) enum Height {
    Measure,
    Grow(usize),
}

impl Height {
    pub(super) fn extra(self) -> usize {
        match self {
            Self::Grow(extra) => extra,
            Self::Measure => 0,
        }
    }

    // layout_visible reserves the last row to detect overflow. Gaps and stretched
    // space can push later content into that row, but cannot trigger an ellipsis alone.
    pub(super) fn spacing_limit(self, limit: usize) -> usize {
        match self {
            Self::Measure => limit,
            Self::Grow(_) => limit.saturating_sub(1),
        }
    }

    pub(super) fn with_extra(self, extra: usize) -> Self {
        match self {
            Self::Grow(_) => Self::Grow(extra),
            Self::Measure => Self::Measure,
        }
    }
}

#[derive(Hash, Eq, PartialEq)]
struct Probe {
    // Identity only. Nodes belong to a single immutable tree throughout this pass.
    node: *const PreparedNode,
    cells: usize,
    visible: usize,
    aligned: bool,
    fill: bool,
}

#[derive(Default)]
pub(super) struct LayoutPass {
    #[cfg(test)]
    pub(super) trace: RefCell<super::trace::Trace>,
    heights: RefCell<HashMap<Probe, (usize, usize)>>,
}

impl LayoutPass {
    pub(super) fn measure(
        &self,
        node: &PreparedNode,
        constraints: Constraints<'_>,
        limit: usize,
        compute: impl FnOnce() -> usize,
    ) -> usize {
        let probe = Probe {
            node: std::ptr::from_ref(node),
            cells: constraints.cells,
            visible: constraints.visible,
            aligned: constraints.in_aligned_row,
            fill: constraints.fill_background,
        };
        if let Some(&(cap, height)) = self.heights.borrow().get(&probe)
            && (limit <= cap || height < cap)
        {
            // When the old result hit its cap it is a lower bound. A complete
            // result can answer every subsequent cap at the same allocation.
            return height.min(limit);
        }
        // Recursive calls can add entries, so no borrow crosses compute().
        let height = compute();
        self.heights.borrow_mut().insert(probe, (limit, height));
        height
    }
}

#[cfg(test)]
#[path = "constraints_tests.rs"]
mod tests;
#[cfg(test)]
pub(crate) use tests::counted;
#[cfg(test)]
pub(super) use tests::record_visit;
