#![cfg(test)]

use super::*;

#[test]
fn only_current_completed_launches_evict_ready_helpers() {
    let mut slots = Slots {
        ready: LruCache::new(NonZeroUsize::MIN),
        pending: LruCache::new(NonZeroUsize::MIN),
    };
    let warm = slots.get(&1).expect("warm");
    slots.admit(&1).expect("admit");
    let cold = slots.get(&2).expect("cold");
    assert!(slots.get(&3).is_none());
    assert!(Arc::ptr_eq(
        &cold,
        &slots.get(&2).expect("same cold launch")
    ));
    assert!(slots.checkout(&1, &warm).is_none());
    assert!(Arc::ptr_eq(&warm, &slots.get(&1).expect("still warm")));

    drop(cold);
    slots.checkout(&1, &warm).expect("checkout");
    assert!(slots.ready.is_empty());
    assert!(slots.get(&3).is_none());
    assert!(Arc::ptr_eq(&warm, &slots.get(&1).expect("active")));
    slots.admit(&1).expect("admit");
    let other = slots.get(&3).expect("new launch");
    assert!(slots.admit(&3).is_none());
    assert!(Arc::ptr_eq(&warm, &slots.get(&1).expect("queued reader")));
    drop(warm);
    slots.admit(&3).expect("evict idle slot");
    assert!(Arc::ptr_eq(&other, &slots.get(&3).expect("ready")));
}
