#![cfg(test)]
//! Validate terminal dimensions before allocating a preview raster.

use super::checked_pixels;
use pretty_assertions::assert_eq;

#[test]
fn cell_dimensions_bound_preview_work() {
    assert_eq!(
        checked_pixels(/*width*/ 256, /*height*/ 256),
        Some((256, 256))
    );
    for (width, height) in [(0, 20), (10, 0), (257, 256), (u16::MAX, u16::MAX)] {
        assert_eq!(checked_pixels(width, height), None);
    }
}
