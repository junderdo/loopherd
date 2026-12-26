//! What authorities that turned this process's clients away told them, so
//! that none connects again before it may (D502). Kept by pairing for the
//! whole process, since many callers make a client anew for each request.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::client::Certificate;
use crate::herd_log::LogError;

/// How long a client whose account is suspended waits before it asks again.
pub const SUSPENDED_WAIT: Duration = Duration::from_secs(60);
/// The wait of a paused service that names none, as in a bare close code.
const PAUSED_WAIT_MS: u64 = 30_000;
const PAUSED_MIN_WAIT_MS: u64 = 1_000;
const PAUSED_MAX_WAIT_MS: u64 = 300_000;

/// One device of one authority.
#[derive(Clone, PartialEq, Eq)]
pub struct Pairing {
    pub host_port: String,
    pub certificate: Certificate,
    pub token: String,
}

struct Told {
    pairing: Pairing,
    error: LogError,
    until: Instant,
}

static TOLD: Mutex<Vec<Told>> = Mutex::new(vec![]);

/// The wait a paused service's `retry_after_ms` asks for, kept in bounds.
pub fn paused_wait_ms(asked: Option<u64>) -> u64 {
    asked
        .unwrap_or(PAUSED_WAIT_MS)
        .clamp(PAUSED_MIN_WAIT_MS, PAUSED_MAX_WAIT_MS)
}

impl Pairing {
    /// The answer that turned this pairing away, while its wait lasts. The
    /// wait it names is still the whole one, counted from when it came.
    pub fn told(&self) -> Option<LogError> {
        let told = TOLD.lock().unwrap();
        let now = Instant::now();
        let mut current = told.iter().filter(|told| told.until > now);
        current
            .find(|told| told.pairing == *self)
            .map(|told| told.error.clone())
    }

    /// Keeps `error` for this pairing if it turned it away.
    pub fn heed(&self, error: &LogError, suspended_wait: Duration) {
        let wait = match error {
            LogError::AccountSuspended { .. } => suspended_wait,
            LogError::ServicePaused { retry_after_ms, .. } => {
                Duration::from_millis(*retry_after_ms)
            }
            _ => return,
        };
        let now = Instant::now();
        let mut told = TOLD.lock().unwrap();
        told.retain(|told| told.until > now && told.pairing != *self);
        told.push(Told {
            pairing: self.clone(),
            error: error.clone(),
            until: now + wait,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_paused_service_is_waited_for_between_1_s_and_5_minutes_and_30_s_when_it_names_no_wait() {
        let waits = [None, Some(0), Some(45_000), Some(u64::MAX)].map(paused_wait_ms);
        assert_eq!(waits, [30_000, 1_000, 45_000, 300_000]);
    }
}
