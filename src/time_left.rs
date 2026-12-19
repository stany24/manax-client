//! The estimated time left of the chapters a migration uploads, steady enough to be read.

use std::time::{Duration, Instant};

/// How long what was uploaded weighs on the pace: long enough to even it out, short enough to follow a change.
const MEMORY: Duration = Duration::from_secs(3 * 60);
/// Before both of these, the pace is not known.
const MIN_TIME: Duration = Duration::from_secs(60);
const MIN_CHAPTERS: usize = 10;
/// How long the estimate has to stay higher before more time is shown: a few slow chapters are no slowdown.
const RISE_AFTER: Duration = Duration::from_secs(60);

/// Counts bytes, not chapters: their sizes differ far too much.
#[derive(Default)]
pub struct TimeLeft {
    start: Option<Instant>,
    last: Option<Instant>,
    chapters: usize,
    bytes_left: u64,
    /// What was uploaded and in how many seconds, both fading with `MEMORY`.
    recent_bytes: f64,
    recent_seconds: f64,
    shown: i32,
    /// Since when the estimate is a step or more above what is shown.
    higher_since: Option<Instant>,
}

impl TimeLeft {
    pub fn start(bytes: u64, now: Instant) -> Self {
        Self {
            start: Some(now),
            last: Some(now),
            bytes_left: bytes,
            ..Self::default()
        }
    }

    /// A chapter was uploaded.
    pub fn uploaded(&mut self, bytes: u64, now: Instant) {
        let (Some(start), Some(last)) = (self.start, self.last.replace(now)) else {
            return;
        };
        let seconds = (now - last).as_secs_f64();
        let kept = (-seconds / MEMORY.as_secs_f64()).exp();
        self.recent_bytes = self.recent_bytes * kept + bytes as f64;
        self.recent_seconds = self.recent_seconds * kept + seconds;
        self.bytes_left = self.bytes_left.saturating_sub(bytes);
        self.chapters += 1;
        if self.chapters < MIN_CHAPTERS || now - start < MIN_TIME || self.recent_bytes <= 0.0 {
            return;
        }
        let minutes = self.bytes_left as f64 * self.recent_seconds / self.recent_bytes / 60.0;
        // What is shown only changes once it is off by a whole step.
        let shown = f64::from(self.shown);
        let off = minutes - shown;
        if off >= step(shown) && self.shown != 0 {
            let since = *self.higher_since.get_or_insert(now);
            if now - since < RISE_AFTER {
                return;
            }
        }
        if self.shown == 0 || off.abs() >= step(shown) {
            let step = step(minutes);
            self.shown = (((minutes / step).round() * step) as i32).max(1);
        }
        self.higher_since = None;
    }

    /// 0 while not known.
    pub fn minutes(&self) -> i32 {
        self.shown
    }
}

/// The longer, the coarser.
fn step(minutes: f64) -> f64 {
    match minutes {
        ..10.0 => 1.0,
        ..60.0 => 5.0,
        ..180.0 => 15.0,
        ..600.0 => 30.0,
        _ => 60.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: u64 = 1_000_000;

    /// What is shown after each chapter: its bytes and the seconds it took.
    fn shown(chapters: &[(u64, f64)]) -> Vec<i32> {
        let mut now = Instant::now();
        let mut left = TimeLeft::start(chapters.iter().map(|(bytes, _)| bytes).sum(), now);
        chapters
            .iter()
            .map(|&(bytes, seconds)| {
                now += Duration::from_secs_f64(seconds);
                left.uploaded(bytes, now);
                left.minutes()
            })
            .collect()
    }

    #[test]
    fn nothing_is_shown_before_the_pace_is_known() {
        let slow = shown(&[(MB, 30.0); 20]);
        assert_eq!(slow[8], 0, "too few chapters");
        assert_eq!(slow[9], 5);
        let fast = shown(&[(MB, 1.0); 200]);
        assert_eq!(fast[58], 0, "too early");
        assert_eq!(fast[59], 2);
        assert_eq!(TimeLeft::default().minutes(), 0);
    }

    #[test]
    fn chapters_of_any_size_count_down_and_hardly_go_back_up() {
        // Series of 50 chapters, small then ten times larger, each at 1 MB/s give or take a half.
        let chapters: Vec<(u64, f64)> = (0..2000_u64)
            .map(|index| {
                let size = if index / 50 % 2 == 0 { 3 } else { 30 };
                (size * MB, size as f64 * if index % 2 == 0 { 0.5 } else { 1.5 })
            })
            .collect();
        let shown = shown(&chapters);
        let known = &shown[shown.iter().position(|&minutes| minutes > 0).unwrap()..];
        let rises = known.windows(2).filter(|pair| pair[1] > pair[0]).count();
        assert!(rises <= 3, "{rises}");
        let changes = known.windows(2).filter(|pair| pair[0] != pair[1]).count();
        assert!(changes < 40, "{changes}");
        assert!((480..=600).contains(&known[0]), "{} of 550 minutes", known[0]);
        assert_eq!(known.last(), Some(&1));
    }

    #[test]
    fn a_lasting_change_of_pace_is_followed() {
        let mut chapters = vec![(MB, 1.0); 1800];
        chapters.extend([(MB, 4.0); 1800]);
        let shown = shown(&chapters);
        assert_eq!(shown[1799], 30);
        // 900 chapters of 4 s left.
        assert!((55..=65).contains(&shown[2699]), "{}", shown[2699]);
    }
}
