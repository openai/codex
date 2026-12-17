//! WASAPI GetBuffer dates the first captured frame in performance counter time.
//! Sample the same clock after observing the microphone generation. CPAL's
//! callback time comes from a separate reading of the endpoint's audio clock.

use cpal::InputStreamTimestamp;
use cpal::StreamInstant;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn QueryPerformanceFrequency(frequency: *mut i64) -> i32;
    fn QueryPerformanceCounter(counter: *mut i64) -> i32;
}

pub(super) struct CaptureClock {
    frequency: u64,
}

impl CaptureClock {
    pub(super) fn new() -> Result<Self, cpal::Error> {
        let mut frequency = 0;
        // SAFETY: The out parameter points to a writable LARGE_INTEGER.
        if unsafe { QueryPerformanceFrequency(&mut frequency) } == 0 || frequency <= 0 {
            return Err(cpal::Error::with_message(
                cpal::ErrorKind::UnsupportedOperation,
                "microphone performance counter unavailable",
            ));
        }
        Ok(Self {
            frequency: frequency as u64,
        })
    }

    pub(super) fn timestamp(&self, packet: InputStreamTimestamp) -> Option<InputStreamTimestamp> {
        let mut ticks = 0;
        // SAFETY: The out parameter points to a writable LARGE_INTEGER.
        if unsafe { QueryPerformanceCounter(&mut ticks) } == 0 {
            return None;
        }
        self.timestamp_at(packet, u64::try_from(ticks).ok()?)
    }

    fn timestamp_at(
        &self,
        packet: InputStreamTimestamp,
        ticks: u64,
    ) -> Option<InputStreamTimestamp> {
        let nanos = u128::from(ticks) * 1_000_000_000 / u128::from(self.frequency);
        let now = StreamInstant::from_nanos(u64::try_from(nanos).ok()?);
        // A stalled endpoint clock can predate even the first packet.
        // Never move the unmute cutoff earlier than the endpoint reported.
        let callback = packet.callback.max(now);
        (packet.capture <= callback).then_some(InputStreamTimestamp { callback, ..packet })
    }
}

#[cfg(test)]
#[path = "windows_capture_clock_tests.rs"]
mod tests;
