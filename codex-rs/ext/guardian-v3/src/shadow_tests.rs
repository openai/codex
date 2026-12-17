#![cfg(test)]

use super::*;
use pretty_assertions::assert_eq;

#[test]
fn increasing_the_split_keeps_roots_already_in_the_persistent_cohort() {
    // Fixed roots on opposite sides of the ten percent boundary.
    let roots = [
        "019abcde-1234-7000-8000-000000000035",
        "019abcde-1234-7000-8000-000000000014",
    ];
    let enrollment = |persistent: Option<u8>| {
        let split = persistent.map(|persistent| GuardianV3ShadowVariantSplit {
            dedicated_turn: 100 - persistent,
            persistent,
        });
        roots.map(|root| Enrollment::new(root, split).variant)
    };
    use ShadowVariant::DedicatedTurn;
    use ShadowVariant::Persistent;
    assert_eq!(enrollment(None), [DedicatedTurn, DedicatedTurn]);
    assert_eq!(enrollment(Some(0)), [DedicatedTurn, DedicatedTurn]);
    assert_eq!(enrollment(Some(10)), [Persistent, DedicatedTurn]);
    assert_eq!(enrollment(Some(11)), [Persistent, Persistent]);
    assert_eq!(enrollment(Some(100)), [Persistent, Persistent]);
}
