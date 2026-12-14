//! The pace of the requests to third-party services (source plugins, MangaUpdates): at most one a second from the whole
//! client, whatever service they go to, so that none is flooded; each may ask for a slower pace of its own.

use std::time::{Duration, Instant};

use tokio::sync::Mutex;

/// The least time between two requests to third-party services.
pub const MIN_INTERVAL: Duration = Duration::from_secs(1);

/// How long to wait before a request, the last one having been sent `since` ago.
fn delay(since: Option<Duration>, interval: Duration) -> Duration {
    since.map_or(Duration::ZERO, |since| interval.saturating_sub(since))
}

/// Waits for the turn of a request; the requests waiting go in the order they asked.
pub async fn turn() {
    static LAST: Mutex<Option<Instant>> = Mutex::const_new(None);
    let mut last = LAST.lock().await;
    tokio::time::sleep(delay(last.map(|last| last.elapsed()), MIN_INTERVAL)).await;
    *last = Some(Instant::now());
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{MIN_INTERVAL, delay};

    #[test]
    fn requests_are_a_second_apart() {
        assert_eq!(delay(None, MIN_INTERVAL), Duration::ZERO);
        assert_eq!(
            delay(Some(Duration::from_millis(300)), MIN_INTERVAL),
            Duration::from_millis(700)
        );
        assert_eq!(delay(Some(Duration::from_secs(2)), MIN_INTERVAL), Duration::ZERO);
    }
}
