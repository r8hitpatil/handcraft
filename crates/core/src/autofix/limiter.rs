//! Keeps auto mode from fighting typing or burning battery.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::inference::ApiFailure;

/// Minimum time between two auto requests.
pub const MIN_REQUEST_INTERVAL: Duration = Duration::from_millis(1_500);

/// Most requests allowed in any rolling minute.
pub const MAX_REQUESTS_PER_MINUTE: usize = 12;

/// Spacing and per-minute cap for auto requests.
#[derive(Debug)]
pub struct RateLimiter {
    min_interval: Duration,
    max_per_minute: usize,
    history: VecDeque<Instant>,
}

impl Default for RateLimiter {
    fn default() -> Self {
        Self::new(MIN_REQUEST_INTERVAL, MAX_REQUESTS_PER_MINUTE)
    }
}

impl RateLimiter {
    /// Creates a limiter.
    pub fn new(min_interval: Duration, max_per_minute: usize) -> Self {
        Self {
            min_interval,
            max_per_minute,
            history: VecDeque::new(),
        }
    }

    /// Returns `Ok(())` and records the request, or `Err(wait)` with how long to wait.
    pub fn try_acquire(&mut self, now: Instant) -> Result<(), Duration> {
        while self
            .history
            .front()
            .is_some_and(|t| now.duration_since(*t) >= Duration::from_secs(60))
        {
            self.history.pop_front();
        }
        if let Some(last) = self.history.back() {
            let since = now.duration_since(*last);
            if since < self.min_interval {
                return Err(self.min_interval - since);
            }
        }
        if self.history.len() >= self.max_per_minute
            && let Some(oldest) = self.history.front()
        {
            return Err(Duration::from_secs(60).saturating_sub(now.duration_since(*oldest)));
        }
        self.history.push_back(now);
        Ok(())
    }
}

/// Back-off after API failures: 5 s, 15 s, 60 s, then parked until the person types again.
#[derive(Debug, Default)]
pub struct Backoff {
    step: usize,
    until: Option<Instant>,
    parked: bool,
    fatal: bool,
}

const STEPS: [Duration; 3] = [
    Duration::from_secs(5),
    Duration::from_secs(15),
    Duration::from_secs(60),
];

impl Backoff {
    /// Records a failure and schedules the next allowed attempt.
    pub fn on_failure(&mut self, now: Instant, failure: ApiFailure) {
        if matches!(
            failure,
            ApiFailure::KeyRejected | ApiFailure::ModelNotFound | ApiFailure::InsecureUrl
        ) {
            // Retrying cannot help until settings change.
            self.fatal = true;
            return;
        }
        match STEPS.get(self.step) {
            Some(wait) => {
                self.until = Some(now + *wait);
                self.step += 1;
            }
            None => self.parked = true,
        }
    }

    /// Clears transient failures after a successful request.
    pub fn on_success(&mut self) {
        self.step = 0;
        self.until = None;
        self.parked = false;
    }

    /// Called when the person starts typing again: a parked back-off gets one more try.
    pub fn on_user_activity(&mut self) {
        if self.parked {
            self.parked = false;
            self.step = STEPS.len() - 1;
            self.until = None;
        }
    }

    /// Called when API settings change.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Whether a request may be sent now.
    pub fn allows(&self, now: Instant) -> bool {
        !self.fatal && !self.parked && self.until.is_none_or(|u| now >= u)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_are_spaced_apart() {
        let mut l = RateLimiter::default();
        let t0 = Instant::now();
        assert!(l.try_acquire(t0).is_ok());
        assert!(l.try_acquire(t0 + Duration::from_millis(500)).is_err());
        assert!(l.try_acquire(t0 + Duration::from_millis(1_600)).is_ok());
    }

    #[test]
    fn per_minute_cap_is_enforced_and_expires() {
        let mut l = RateLimiter::new(Duration::from_millis(10), 3);
        let t0 = Instant::now();
        for i in 0..3 {
            assert!(l.try_acquire(t0 + Duration::from_millis(100 * i)).is_ok());
        }
        assert!(l.try_acquire(t0 + Duration::from_secs(5)).is_err());
        assert!(l.try_acquire(t0 + Duration::from_secs(61)).is_ok());
    }

    #[test]
    fn backoff_grows_then_parks_and_wakes_on_typing() {
        let mut b = Backoff::default();
        let t0 = Instant::now();
        b.on_failure(t0, ApiFailure::Offline);
        assert!(!b.allows(t0 + Duration::from_secs(1)));
        assert!(b.allows(t0 + Duration::from_secs(6)));
        b.on_failure(t0, ApiFailure::Offline);
        b.on_failure(t0, ApiFailure::Offline);
        b.on_failure(t0, ApiFailure::Offline);
        assert!(!b.allows(t0 + Duration::from_secs(600)), "parked");
        b.on_user_activity();
        assert!(b.allows(t0 + Duration::from_secs(600)));
        b.on_success();
        assert!(b.allows(t0));
    }

    #[test]
    fn rejected_key_stops_retries_until_reset() {
        let mut b = Backoff::default();
        b.on_failure(Instant::now(), ApiFailure::KeyRejected);
        b.on_user_activity();
        assert!(!b.allows(Instant::now() + Duration::from_secs(9_999)));
        b.reset();
        assert!(b.allows(Instant::now()));
    }

    #[test]
    fn model_not_found_stops_retries_until_reset() {
        let mut b = Backoff::default();
        b.on_failure(Instant::now(), ApiFailure::ModelNotFound);
        b.on_user_activity();
        assert!(!b.allows(Instant::now() + Duration::from_secs(9_999)));
        b.reset();
        assert!(b.allows(Instant::now()));
    }
}
