#![cfg(test)]
//! A stale startup reply must not release the fallback exit wait.

use super::find_device_status;
use pretty_assertions::assert_eq;

#[test]
fn only_a_complete_device_status_ends_the_drain() {
    for status in [b"\x1b[0n", b"\x1b[3n"] {
        let mut input = b"\x1b[?1;2c\x1b[6;8R\x1b[<35;26;8M".to_vec();
        for &byte in status {
            assert_eq!(find_device_status(&input), None);
            input.push(byte);
        }
        assert_eq!(find_device_status(&input), Some(()));
    }
}
