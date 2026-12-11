//! Compare cached probes with fresh measurements and count layout work.

use super::super::PreparedUiTree;
use super::super::layout_node;
use super::Constraints;
use super::Height;
use super::LayoutPass;
use ratatui::layout::Size;

thread_local! {
    static VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(crate) fn record_visit() {
    VISITS.set(VISITS.get() + 1);
}

pub(crate) fn counted<T>(run: impl FnOnce() -> T) -> (T, usize) {
    VISITS.set(0);
    let result = run();
    (result, VISITS.get())
}

// Reuse a real pass across both increasing and decreasing caps. A normal
// measure-then-render test starts a fresh pass each time and misses stale hits.
impl PreparedUiTree {
    pub(crate) fn probes_match_fresh(&self, bounds: Size) -> bool {
        let Some(root) = self.root.as_deref() else {
            return true;
        };
        let shared = LayoutPass::default();
        let measure = |pass: &LayoutPass, limit| {
            let constraints = Constraints {
                pass,
                cells: usize::from(bounds.width),
                visible: usize::from(bounds.width),
                in_aligned_row: false,
                fill_background: false,
                height: Height::Measure,
            };
            layout_node(root, constraints, limit, &mut |_, _| {})
        };
        let cap = usize::from(bounds.height);
        [cap, cap + 4, 1, cap, usize::MAX]
            .into_iter()
            .all(|limit| measure(&shared, limit) == measure(&LayoutPass::default(), limit))
    }
}
