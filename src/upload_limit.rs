//! How many chapters the Komga migration sends at once: what the user asks for, else what gives the best throughput,
//! found by trying more, then fewer, and measuring what came through.

use std::time::{Duration, Instant};

const START: usize = 4;
/// Each chapter on its way is held whole in memory, so more is only for a user who asks for it.
const MAX: usize = 16;
/// A measure lasts at least this long, and at least `WINDOW_ROUNDS` chapters for each one sent at once: chapters are
/// of all sizes.
const MIN_WINDOW: Duration = Duration::from_secs(15);
const WINDOW_ROUNDS: usize = 2;
/// How much faster another limit must be to be kept; less is noise.
const MIN_GAIN: f64 = 1.1;
/// How long a limit is kept before others are tried again: the network and the servers change over a long migration.
const HOLD: Duration = Duration::from_secs(180);

/// How the sending of a chapter ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// With the size of its file in Komga.
    Sent(usize),
    /// It would fail as well alone.
    Failed,
    /// A server did not keep up, or could not be reached.
    Overloaded,
}

pub struct UploadLimit {
    limit: usize,
    /// `None` when the user chose the limit.
    search: Option<Search>,
}

struct Search {
    phase: Phase,
    /// The chapters still to end before measuring, as many as were on their way when the limit changed.
    settling: usize,
    started: Instant,
    chapters: usize,
    bytes: usize,
}

#[derive(Clone, Copy)]
enum Phase {
    /// Measuring the limit the others are compared with.
    Baseline,
    /// Trying a limit against the best one so far and its bytes a second.
    Trying {
        upwards: bool,
        /// A limit tried in this direction was already better.
        gained: bool,
        best: usize,
        rate: f64,
    },
    Holding {
        until: Instant,
    },
}

impl UploadLimit {
    /// `None` adjusts it along the way.
    pub fn new(fixed: Option<usize>, now: Instant) -> Self {
        match fixed {
            Some(limit) => Self {
                limit: limit.max(1),
                search: None,
            },
            None => Self {
                limit: START,
                search: Some(Search {
                    phase: Phase::Baseline,
                    settling: 0,
                    started: now,
                    chapters: 0,
                    bytes: 0,
                }),
            },
        }
    }

    pub fn get(&self) -> usize {
        self.limit
    }

    /// A chapter ended, leaving `running` others on their way.
    pub fn record(&mut self, outcome: Outcome, running: usize, now: Instant) {
        let Some(search) = &mut self.search else {
            return;
        };
        if search.settling > 0 {
            search.settling -= 1;
            if search.settling == 0 {
                search.measure_from(now);
            }
            return;
        }
        if outcome == Outcome::Overloaded {
            search.phase = Phase::Holding { until: now + HOLD };
            self.change((self.limit / 2).max(1), running, now);
            return;
        }
        if let Phase::Holding { until } = search.phase {
            if now >= until {
                search.phase = Phase::Baseline;
                search.measure_from(now);
            }
            return;
        }
        search.chapters += 1;
        if let Outcome::Sent(bytes) = outcome {
            search.bytes += bytes;
        }
        let elapsed = now - search.started;
        if elapsed < MIN_WINDOW || search.chapters < WINDOW_ROUNDS * self.limit {
            return;
        }
        let measured = search.bytes as f64 / elapsed.as_secs_f64();
        let (phase, limit) = next(search.phase, self.limit, measured, now);
        search.phase = phase;
        self.change(limit, running, now);
    }

    fn change(&mut self, limit: usize, running: usize, now: Instant) {
        if let Some(search) = &mut self.search {
            search.settling = if limit == self.limit { 0 } else { running };
            search.measure_from(now);
        }
        if limit != self.limit {
            tracing::info!("sending {limit} chapters at once, {} before", self.limit);
            self.limit = limit;
        }
    }
}

impl Search {
    fn measure_from(&mut self, now: Instant) {
        self.started = now;
        self.chapters = 0;
        self.bytes = 0;
    }
}

/// What to do, and the limit to do it with, once `limit` gave `measured` bytes a second.
fn next(phase: Phase, limit: usize, measured: f64, now: Instant) -> (Phase, usize) {
    let hold = Phase::Holding { until: now + HOLD };
    let (upwards, gained, best, rate) = match phase {
        Phase::Holding { .. } => return (phase, limit),
        Phase::Baseline => (limit < MAX, false, limit, measured),
        Phase::Trying { upwards, rate, .. } if measured > rate * MIN_GAIN => (upwards, true, limit, measured),
        // More did not help from the start: fewer may.
        Phase::Trying {
            upwards: true,
            gained: false,
            best,
            rate,
        } => (false, false, best, rate),
        Phase::Trying { best, .. } => return (hold, best),
    };
    let tried = if upwards { more(best) } else { fewer(best) };
    if tried == best {
        return (hold, best);
    }
    let phase = Phase::Trying {
        upwards,
        gained,
        best,
        rate,
    };
    (phase, tried)
}

fn more(limit: usize) -> usize {
    (limit + (limit / 2).max(1)).min(MAX)
}

fn fewer(limit: usize) -> usize {
    (limit * 2 / 3).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sends chapters for `time` through servers giving `rate(limit)` bytes a second in all; the limits gone through.
    fn send(limit: &mut UploadLimit, now: &mut Instant, time: Duration, rate: impl Fn(usize) -> f64) -> Vec<usize> {
        const CHAPTER: usize = 1_000_000;
        let end = *now + time;
        let mut limits = vec![limit.get()];
        while *now < end {
            let current = limit.get();
            *now += Duration::from_secs_f64(CHAPTER as f64 / rate(current));
            limit.record(Outcome::Sent(CHAPTER), current - 1, *now);
            if limit.get() != current {
                limits.push(limit.get());
            }
        }
        limits
    }

    const CLIMB: Duration = Duration::from_secs(150);

    #[test]
    fn it_climbs_while_more_is_faster() {
        let mut now = Instant::now();
        let mut limit = UploadLimit::new(None, now);
        let limits = send(&mut limit, &mut now, CLIMB, |limit| limit.min(9) as f64 * 1e6);
        assert_eq!(limits, [4, 6, 9, 13, 9]);
    }

    #[test]
    fn it_stops_at_the_most() {
        let mut now = Instant::now();
        let mut limit = UploadLimit::new(None, now);
        let limits = send(&mut limit, &mut now, CLIMB, |limit| limit as f64 * 1e6);
        assert_eq!(limits, [4, 6, 9, 13, 16]);
    }

    #[test]
    fn it_goes_down_when_fewer_is_faster() {
        let mut now = Instant::now();
        let mut limit = UploadLimit::new(None, now);
        let limits = send(&mut limit, &mut now, CLIMB, |limit| 8e6 / limit as f64);
        assert_eq!(limits, [4, 6, 2, 1]);
    }

    #[test]
    fn it_keeps_its_start_when_nothing_is_faster() {
        let mut now = Instant::now();
        let mut limit = UploadLimit::new(None, now);
        let limits = send(&mut limit, &mut now, CLIMB, |_| 4e6);
        assert_eq!(limits, [4, 6, 2, 4]);
    }

    #[test]
    fn it_tries_again_after_a_while() {
        let mut now = Instant::now();
        let mut limit = UploadLimit::new(None, now);
        send(&mut limit, &mut now, CLIMB, |_| 4e6);
        assert_eq!(limit.get(), 4);
        send(&mut limit, &mut now, HOLD + CLIMB, |limit| limit as f64 * 1e6);
        assert_eq!(limit.get(), MAX);
    }

    #[test]
    fn an_overload_halves_it_once() {
        let now = Instant::now();
        let mut limit = UploadLimit::new(None, now);
        for running in [3, 2, 1] {
            limit.record(Outcome::Overloaded, running, now);
        }
        assert_eq!(limit.get(), 2, "the chapters sent along fail for the same reason");
    }

    #[test]
    fn a_chapter_that_fails_alone_does_not_lower_it() {
        let now = Instant::now();
        let mut limit = UploadLimit::new(None, now);
        limit.record(Outcome::Failed, 3, now);
        assert_eq!(limit.get(), START);
    }

    #[test]
    fn the_choice_of_the_user_is_kept() {
        let mut now = Instant::now();
        let mut limit = UploadLimit::new(Some(20), now);
        assert_eq!(send(&mut limit, &mut now, CLIMB, |limit| limit as f64 * 1e6), [20]);
        limit.record(Outcome::Overloaded, 19, now);
        assert_eq!(limit.get(), 20);
        assert_eq!(UploadLimit::new(Some(0), now).get(), 1);
    }
}
