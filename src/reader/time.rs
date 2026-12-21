//! The time spent reading a chapter.

use std::time::{Duration, Instant};

/// How long without input before the reader is no longer counted as reading.
const IDLE_AFTER: Duration = Duration::from_secs(30);

/// The time spent reading a chapter that was not reported yet.
#[derive(Default)]
pub(super) struct ReadingTime {
    pub(super) counted: Duration,
    /// While the chapter is shown: up to when the time is counted, and the last input.
    clock: Option<(Instant, Instant)>,
}

impl ReadingTime {
    /// The chapter is shown, which counts as an input.
    pub(super) fn start(&mut self, now: Instant) {
        self.clock.get_or_insert((now, now));
    }

    pub(super) fn input(&mut self, now: Instant) {
        self.settle(now);
        if let Some((_, input)) = &mut self.clock {
            *input = now;
        }
    }

    /// The chapter is no longer shown.
    pub(super) fn stop(&mut self, now: Instant) {
        self.settle(now);
        self.clock = None;
    }

    pub(super) fn settle(&mut self, now: Instant) {
        if let Some((since, input)) = &mut self.clock {
            self.counted += now.min(*input + IDLE_AFTER).saturating_duration_since(*since);
            *since = now;
        }
    }

    /// The whole seconds to report; the rest is kept for the next report.
    pub(super) fn take(&mut self) -> u32 {
        let seconds = self.counted.as_secs();
        self.counted -= Duration::from_secs(seconds);
        u32::try_from(seconds).unwrap_or(u32::MAX)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    #[test]
    fn reading_stops_without_input_and_resumes_with_it() {
        let start = Instant::now();
        let mut reading = ReadingTime::default();
        reading.start(start);
        reading.input(start + secs(20));
        // Idle from 50 s on.
        reading.input(start + secs(200));
        reading.settle(start + secs(210));
        assert_eq!(reading.take(), 60);
        reading.stop(start + secs(300));
        assert_eq!(reading.take(), 20);
        // Not shown: neither time nor input counts.
        reading.input(start + secs(400));
        reading.settle(start + secs(410));
        assert_eq!(reading.take(), 0);
    }

    #[test]
    fn parts_of_a_second_are_kept() {
        let start = Instant::now();
        let mut reading = ReadingTime::default();
        reading.start(start);
        reading.settle(start + Duration::from_millis(1600));
        assert_eq!(reading.take(), 1);
        reading.settle(start + Duration::from_millis(2100));
        assert_eq!(reading.take(), 1);
    }
}
