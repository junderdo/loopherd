//! How a command that sends a whole herd splits its events into batches, and
//! when it may send each.

use std::time::{Duration, Instant};

use crate::herd_log::Write;

/// The most events sent together, which a cloud authority takes at once (D458).
pub const LARGEST_BATCH: usize = 20;
/// The most bytes sent together, but for one larger event: what a new
/// connection carries in one go. Where a batch arrives in one go, an authority
/// that refuses an event in it as too fast refuses the ones after it too.
const LARGEST_BATCH_BYTES: usize = 12 * 1024;

/// The time a sender goes by.
pub trait Clock {
    fn now(&self) -> Instant;
    fn sleep(&self, wait: Duration);
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn sleep(&self, wait: Duration) {
        std::thread::sleep(wait);
    }
}

/// How many of `writes` go next, at most `most`.
pub fn next_batch(writes: &[Write], most: usize) -> usize {
    let mut bytes = 0;
    let fits = writes.iter().take(most).take_while(|write| {
        bytes += write.id.len() + write.body.to_string().len();
        bytes <= LARGEST_BATCH_BYTES
    });
    fits.count().max(1)
}

/// When the next events may go, so that an authority which limits how fast a
/// herd is written to refuses none of them.
pub struct Pace {
    /// How long the authority takes over one event; `None` while nothing says it limits them.
    each: Option<Duration>,
    /// When it is done with every event sent so far.
    clear: Instant,
}

impl Pace {
    /// A cloud authority's 20 a second (D458), less a twentieth for what others write there meanwhile.
    const EACH: Duration = Duration::from_micros(52_632);
    const SLOWEST: Duration = Duration::from_secs(1);

    /// The pace of a cloud authority, counting on nothing it may take at once from `now`.
    pub fn of_cloud(now: Instant) -> Pace {
        Pace {
            each: Some(Pace::EACH),
            clear: now,
        }
    }

    /// As fast as the answers come, until one says that is too fast.
    pub fn until_refused(now: Instant) -> Pace {
        Pace {
            each: None,
            clear: now,
        }
    }

    /// Counts `events` as sent next, and returns how long to wait first.
    pub fn next(&mut self, events: usize, now: Instant) -> Duration {
        let Some(each) = self.each else {
            return Duration::ZERO;
        };
        // What it would have taken in a longer pause is lost.
        let pause = each * LARGEST_BATCH as u32;
        let since = now.checked_sub(pause).unwrap_or(now);
        self.clear = self.clear.max(since) + each * events as u32;
        self.clear.saturating_duration_since(now)
    }

    /// Goes slower, as the authority refused an event as too fast at `now`.
    pub fn refused(&mut self, now: Instant) {
        self.each = Some(match self.each {
            None => Pace::EACH,
            Some(each) => (each * 5 / 4).min(Pace::SLOWEST),
        });
        self.clear = now;
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn writes(sizes: &[usize]) -> Vec<Write> {
        let write = |size: &usize| Write {
            id: "w".into(),
            body: json!("x".repeat(*size)),
        };
        sizes.iter().map(write).collect()
    }

    #[test]
    fn a_batch_is_as_many_events_as_go_out_together_and_at_least_one() {
        assert_eq!(next_batch(&writes(&[10; 30]), LARGEST_BATCH), 20);
        assert_eq!(next_batch(&writes(&[10; 30]), 1), 1);
        assert_eq!(next_batch(&writes(&[5000, 5000, 5000]), LARGEST_BATCH), 2);
        assert_eq!(next_batch(&writes(&[60_000, 10]), LARGEST_BATCH), 1);
    }

    #[test]
    fn a_clouds_pace_stays_under_20_a_second_and_slows_once_refused() {
        let start = Instant::now();
        let mut pace = Pace::of_cloud(start);
        let second = pace.next(19, start);
        assert!((1.0..1.01).contains(&second.as_secs_f64()), "{second:?}");
        // A long pause makes up for one batch, not more.
        let later = start + Duration::from_secs(60);
        assert_eq!(pace.next(LARGEST_BATCH, later), Duration::ZERO);
        assert!(pace.next(LARGEST_BATCH, later) > Duration::from_secs(1));

        pace.refused(later);
        assert!(pace.next(19, later) > second);
    }

    #[test]
    fn a_pace_of_an_authority_that_refused_nothing_waits_for_nothing_until_it_does() {
        let start = Instant::now();
        let mut pace = Pace::until_refused(start);
        assert_eq!(pace.next(500, start), Duration::ZERO);
        pace.refused(start);
        assert!(pace.next(19, start) > Duration::from_millis(900));
    }
}
