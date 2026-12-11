#![cfg(test)]

use super::Item;
use super::allocate;
use pretty_assertions::assert_eq;

#[test]
fn rounds_cumulative_edges_and_freezes_minima() {
    let fields = [
        Item {
            basis: 0,
            minimum: 0,
            grow: 1,
            inset: 0,
            proportional: true,
        },
        Item {
            basis: 0,
            minimum: 0,
            grow: 1,
            inset: 0,
            proportional: true,
        },
    ];
    assert_eq!(allocate(&fields, /*room*/ 5, /*containing*/ 5), [3, 2]);
    let framed = [
        Item {
            basis: 0,
            minimum: 5,
            grow: 1,
            inset: 2,
            proportional: true,
        },
        Item {
            basis: 0,
            minimum: 0,
            grow: 3,
            inset: 0,
            proportional: true,
        },
    ];
    assert_eq!(allocate(&framed, /*room*/ 9, /*containing*/ 9), [5, 4]);
    let shrink = [
        Item {
            basis: 40,
            minimum: 2,
            grow: 0,
            inset: 0,
            proportional: true,
        },
        Item {
            basis: 10,
            minimum: 3,
            grow: 0,
            inset: 0,
            proportional: true,
        },
    ];
    assert_eq!(allocate(&shrink, /*room*/ 10, /*containing*/ 10), [7, 3]);
}
