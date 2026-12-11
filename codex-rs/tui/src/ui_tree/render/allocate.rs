//! Main-axis sizes are resolved before child layout. Freeze items at their
//! floor and round cumulative edges, so a final odd cell cannot disappear.

#[derive(Clone, Copy, Debug)]
pub(super) struct Item {
    pub(super) basis: u64,
    pub(super) minimum: u64,
    pub(super) grow: u64,
    pub(super) inset: u64,
    pub(super) proportional: bool,
}

pub(super) fn allocate(items: &[Item], room: usize, containing: usize) -> Vec<usize> {
    // Gaps reduce the distribution pool, never the intrinsic size of a fixed item.
    let cap = containing.saturating_add(1);
    let bounded = |n: u64| n.min(cap as u64) as usize;
    let initial = items.iter().fold(0usize, |sum, item| {
        sum.saturating_add(bounded(item.basis.max(item.minimum)))
    });
    let shrinking = initial > room;
    if shrinking && !items.iter().any(|item| item.proportional) {
        // Ordinary rows historically fill children in order after reserving
        // each minimum. Keep that rule unless the author requests flex sizing.
        let reserved = items
            .iter()
            .map(|item| bounded(item.minimum))
            .sum::<usize>();
        let mut spare = room.saturating_sub(reserved);
        return items
            .iter()
            .map(|item| {
                let floor = bounded(item.minimum);
                let extra = spare.min(bounded(item.basis).saturating_sub(floor));
                spare -= extra;
                floor + extra
            })
            .collect();
    }
    let mut sizes = Vec::with_capacity(items.len());
    let mut pool = room;
    let mut pending = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let floor = bounded(item.minimum);
        let base = bounded(item.basis.max(item.minimum));
        let inset = bounded(item.inset).min(floor);
        let weight = if shrinking {
            if base > floor {
                item.basis.saturating_sub(item.inset)
            } else {
                0
            }
        } else {
            item.grow
        };
        if weight == 0 {
            sizes.push(base);
            pool = pool.saturating_sub(base);
        } else {
            pool = pool.saturating_sub(inset);
            sizes.push(inset);
            pending.push((i, u128::from(weight), floor - inset));
        }
    }
    while !pending.is_empty() {
        let weight: u128 = pending.iter().map(|(_, weight, _)| weight).sum();
        let before = pending.len();
        let available = pool;
        pending.retain(|&(index, w, floor)| {
            if floor as u128 * weight > available as u128 * w {
                sizes[index] += floor;
                pool = pool.saturating_sub(floor);
                false
            } else {
                true
            }
        });
        if before == pending.len() {
            let mut consumed = 0;
            let mut previous = 0;
            for (index, w, _) in pending {
                consumed += w;
                let position = ((consumed * pool as u128 + weight / 2) / weight) as usize;
                sizes[index] += position - previous;
                previous = position;
            }
            break;
        }
    }
    sizes
}

#[cfg(test)]
#[path = "allocate_tests.rs"]
mod tests;
