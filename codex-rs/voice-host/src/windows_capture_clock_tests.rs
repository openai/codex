#![cfg(test)]

use super::super::CaptureBoundary;
use super::*;
use pretty_assertions::assert_eq;

#[test]
fn stalled_endpoint_clock_admits_fresh_packets_after_unmute() {
    let clock = CaptureClock {
        frequency: 3_000_000,
    };
    let mut boundary = CaptureBoundary::default();
    let origin = StreamInstant::from_millis(990);
    let mut accepts_at = |generation, ticks, capture_ns| {
        let packet = InputStreamTimestamp {
            callback: StreamInstant::ZERO,
            capture: StreamInstant::from_nanos(capture_ns),
        };
        let Some(timestamp) = clock.timestamp_at(packet, ticks) else {
            return false;
        };
        boundary.accepts(
            generation,
            timestamp.callback.checked_duration_since(origin).unwrap(),
            timestamp.capture.checked_duration_since(origin).unwrap(),
        )
    };
    let mut accepts = |generation, now_ms: u64, capture_ms: u64| {
        accepts_at(generation, now_ms * 3_000, capture_ms * 1_000_000)
    };
    assert!(!accepts(0, 1000, 990));
    assert!(!accepts(0, 1010, 1000));
    assert!(accepts(0, 1020, 1010));
    assert!(!accepts(0, 1030, 9000));
    assert!(accepts(0, 1040, 1030));
    // The next unmuted generation initially receives a backlog.
    assert!(!accepts(2, 2000, 1500));
    assert!(!accepts(2, 2010, 1600));
    assert!(!accepts(2, 2020, 2009));
    assert!(accepts(2, 2030, 2010));

    // At 3 MHz, tick 9_000_001 sets the unmute cutoff at 3_000_000_333 ns.
    assert!(!accepts(4, 2990, 2980));
    assert!(!accepts_at(4, 9_000_001, 2_990_000_000));
    assert!(!accepts_at(4, 9_030_000, 3_000_000_300));
    assert!(accepts_at(4, 9_060_000, 3_000_000_400));
}

#[test]
fn keeps_later_endpoint_time_for_unmute_cutoff() {
    let clock = CaptureClock { frequency: 1_000 };
    let packet = InputStreamTimestamp {
        callback: StreamInstant::from_millis(1100),
        capture: StreamInstant::from_millis(990),
    };
    assert_eq!(clock.timestamp_at(packet, 1000), Some(packet));
}
