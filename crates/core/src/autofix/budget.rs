//! Rolling-hour budget cap for cloud auto-mode requests.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Default maximum cloud auto-mode checks per rolling hour.
pub const DEFAULT_API_CHECKS_PER_HOUR: u16 = 120;

/// Minimum user-configurable cap per hour.
pub const MIN_API_CHECKS_PER_HOUR: u16 = 20;

/// Maximum user-configurable cap per hour.
pub const MAX_API_CHECKS_PER_HOUR: u16 = 600;

const WINDOW: Duration = Duration::from_secs(3_600);

/// Returned when the rolling-hour budget is exhausted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BudgetWait(pub Duration);

/// Rolling-hour counter and cap for automatic cloud checks.
#[derive(Debug, Default)]
pub struct ApiBudget {
    timestamps: VecDeque<Instant>,
}

impl ApiBudget {
    /// Creates an empty budget tracker.
    pub fn new() -> Self {
        Self::default()
    }

    fn prune(&mut self, now: Instant) {
        while self
            .timestamps
            .front()
            .is_some_and(|t| now.duration_since(*t) >= WINDOW)
        {
            self.timestamps.pop_front();
        }
    }

    /// Attempts to consume one check against `cap` in the current rolling hour.
    pub fn try_acquire(&mut self, now: Instant, cap: u16) -> Result<(), BudgetWait> {
        self.prune(now);
        let limit = usize::from(cap.clamp(MIN_API_CHECKS_PER_HOUR, MAX_API_CHECKS_PER_HOUR));
        if self.timestamps.len() >= limit
            && let Some(oldest) = self.timestamps.front()
        {
            return Err(BudgetWait(
                WINDOW.saturating_sub(now.duration_since(*oldest)),
            ));
        }
        self.timestamps.push_back(now);
        Ok(())
    }

    /// Returns how many checks were recorded in the current rolling hour.
    pub fn used_in_last_hour(&mut self, now: Instant) -> usize {
        self.prune(now);
        self.timestamps.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_cap_and_resets_after_rolling_hour() {
        let mut b = ApiBudget::new();
        let t0 = Instant::now();
        for i in 0..20 {
            assert!(b.try_acquire(t0 + Duration::from_secs(i), 20).is_ok());
        }
        assert_eq!(b.used_in_last_hour(t0 + Duration::from_secs(20)), 20);
        assert!(b.try_acquire(t0 + Duration::from_secs(30), 20).is_err());

        // After 1 hour from t0, the oldest slot frees up.
        assert!(b.try_acquire(t0 + Duration::from_secs(3_600), 20).is_ok());
        assert_eq!(b.used_in_last_hour(t0 + Duration::from_secs(3_600)), 20);
    }

    #[test]
    fn clamps_cap_to_valid_range() {
        let mut b = ApiBudget::new();
        let t0 = Instant::now();
        for i in 0..20 {
            assert!(b.try_acquire(t0 + Duration::from_millis(i), 5).is_ok());
        }
        assert!(b.try_acquire(t0 + Duration::from_millis(25), 5).is_err());
    }
}
