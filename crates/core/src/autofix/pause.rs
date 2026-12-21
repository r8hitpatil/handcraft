//! Detects "the person stopped typing" from nothing but the time since their last input.
//!
//! No keystrokes are ever observed, only how long ago the last input happened.

use std::time::Duration;

use super::trigger::CLOUD_SETTLE_AFTER_SENTENCE;

/// Default pause before a check (600-900 ms range; this is the middle).
pub const DEFAULT_PAUSE: Duration = Duration::from_millis(750);

/// Short pause after typing stops (used to refresh local spelling underlines).
pub const SHORT_PAUSE: Duration = Duration::from_millis(700);

/// Settle pause after typing stops (a cloud engine may check a just-finished sentence).
pub const SETTLE_PAUSE: Duration = CLOUD_SETTLE_AFTER_SENTENCE;

/// Prepare pause after typing stops (starts the fix request quietly in the background).
pub const PREPARE_PAUSE: Duration = Duration::from_millis(1_500);

/// What the poller learned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PauseEvent {
    /// Input happened recently; nothing to do.
    Active,
    /// Input stopped for [`SHORT_PAUSE`]: refresh local underlines (fires once per burst).
    ShortPause,
    /// Input stopped for [`SETTLE_PAUSE`]: a cloud engine may check a finished sentence.
    Settle,
    /// Input stopped for [`PREPARE_PAUSE`]: start the fix request quietly in the background.
    Prepare,
    /// Input stopped for long enough: check the text now (fires once per burst).
    Paused,
    /// Nothing has happened and nothing is pending.
    Quiet,
}

/// Fires [`PauseEvent::ShortPause`], [`PauseEvent::Settle`], [`PauseEvent::Prepare`], and
/// [`PauseEvent::Paused`] once each after a burst of input.
#[derive(Debug, Default)]
pub struct PauseDetector {
    short_pending: bool,
    settle_pending: bool,
    prepare_pending: bool,
    long_pending: bool,
}

impl PauseDetector {
    /// Feeds the time since the last input. `long` is the quiet time required for [`PauseEvent::Paused`].
    pub fn observe(&mut self, idle: Duration, long: Duration) -> PauseEvent {
        let long = long.max(SHORT_PAUSE);
        if idle < SHORT_PAUSE {
            self.short_pending = true;
            self.settle_pending = long > SETTLE_PAUSE;
            self.prepare_pending = long > PREPARE_PAUSE;
            self.long_pending = true;
            return PauseEvent::Active;
        }
        if idle < long {
            if self.short_pending {
                self.short_pending = false;
                return PauseEvent::ShortPause;
            }
            if self.settle_pending && idle >= SETTLE_PAUSE {
                self.settle_pending = false;
                return PauseEvent::Settle;
            }
            if self.prepare_pending && idle >= PREPARE_PAUSE {
                self.prepare_pending = false;
                return PauseEvent::Prepare;
            }
            return PauseEvent::Quiet;
        }
        if self.long_pending {
            self.short_pending = false;
            self.settle_pending = false;
            self.prepare_pending = false;
            self.long_pending = false;
            return PauseEvent::Paused;
        }
        PauseEvent::Quiet
    }

    /// Whether a burst is waiting for its long pause.
    pub fn is_pending(&self) -> bool {
        self.long_pending
    }
}

/// Returns countdown progress in `0.0..=1.0` between [`SHORT_PAUSE`] and `long`.
pub fn progress(idle: Duration, long: Duration) -> f32 {
    if idle <= SHORT_PAUSE || long <= SHORT_PAUSE {
        return 0.0;
    }
    if idle >= long {
        return 1.0;
    }
    let span = (long - SHORT_PAUSE).as_secs_f32();
    let elapsed = (idle - SHORT_PAUSE).as_secs_f32();
    (elapsed / span).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fires_once_per_burst() {
        let mut d = PauseDetector::default();
        let p = DEFAULT_PAUSE;
        assert_eq!(d.observe(Duration::from_secs(30), p), PauseEvent::Quiet);
        assert_eq!(d.observe(Duration::from_millis(100), p), PauseEvent::Active);
        assert_eq!(d.observe(Duration::from_millis(500), p), PauseEvent::Active);
        assert_eq!(
            d.observe(Duration::from_millis(710), p),
            PauseEvent::ShortPause
        );
        assert_eq!(d.observe(Duration::from_millis(800), p), PauseEvent::Paused);
        assert_eq!(
            d.observe(Duration::from_millis(1_050), p),
            PauseEvent::Quiet
        );
        assert_eq!(d.observe(Duration::from_millis(50), p), PauseEvent::Active);
        assert!(d.is_pending());
    }

    #[test]
    fn fires_short_and_long_pause_per_burst() {
        let mut d = PauseDetector::default();
        let long = Duration::from_millis(5_000);
        assert_eq!(
            d.observe(Duration::from_millis(100), long),
            PauseEvent::Active
        );
        assert_eq!(
            d.observe(Duration::from_millis(700), long),
            PauseEvent::ShortPause
        );
        assert_eq!(
            d.observe(Duration::from_millis(2_000), long),
            PauseEvent::Settle
        );
        assert_eq!(
            d.observe(Duration::from_millis(2_250), long),
            PauseEvent::Prepare
        );
        assert_eq!(
            d.observe(Duration::from_millis(3_000), long),
            PauseEvent::Quiet
        );
        assert!(d.is_pending());
        assert_eq!(
            d.observe(Duration::from_millis(5_000), long),
            PauseEvent::Paused
        );
        assert!(!d.is_pending());
        assert_eq!(
            d.observe(Duration::from_millis(5_500), long),
            PauseEvent::Quiet
        );
    }

    #[test]
    fn fires_settle_once_between_short_pause_and_prepare() {
        let mut d = PauseDetector::default();
        let long = Duration::from_millis(5_000);
        assert_eq!(
            d.observe(Duration::from_millis(100), long),
            PauseEvent::Active
        );
        assert_eq!(
            d.observe(Duration::from_millis(750), long),
            PauseEvent::ShortPause
        );
        assert_eq!(
            d.observe(Duration::from_millis(1_000), long),
            PauseEvent::Quiet
        );
        assert_eq!(d.observe(SETTLE_PAUSE, long), PauseEvent::Settle);
        assert_eq!(
            d.observe(Duration::from_millis(1_450), long),
            PauseEvent::Quiet
        );
        assert_eq!(d.observe(PREPARE_PAUSE, long), PauseEvent::Prepare);
        // New typing re-arms it for the next burst.
        assert_eq!(
            d.observe(Duration::from_millis(50), long),
            PauseEvent::Active
        );
        assert_eq!(
            d.observe(Duration::from_millis(750), long),
            PauseEvent::ShortPause
        );
        assert_eq!(d.observe(SETTLE_PAUSE, long), PauseEvent::Settle);
    }

    #[test]
    fn fires_settle_before_the_shortest_user_pause() {
        let mut d = PauseDetector::default();
        let long = Duration::from_millis(1_500);
        assert_eq!(
            d.observe(Duration::from_millis(100), long),
            PauseEvent::Active
        );
        assert_eq!(
            d.observe(Duration::from_millis(750), long),
            PauseEvent::ShortPause
        );
        assert_eq!(d.observe(SETTLE_PAUSE, long), PauseEvent::Settle);
        assert_eq!(d.observe(long, long), PauseEvent::Paused);
    }

    #[test]
    fn no_settle_when_the_long_pause_is_shorter() {
        let mut d = PauseDetector::default();
        let long = Duration::from_millis(1_000);
        assert_eq!(
            d.observe(Duration::from_millis(100), long),
            PauseEvent::Active
        );
        assert_eq!(
            d.observe(Duration::from_millis(750), long),
            PauseEvent::ShortPause
        );
        assert_eq!(d.observe(long, long), PauseEvent::Paused);
        assert_eq!(d.observe(SETTLE_PAUSE, long), PauseEvent::Quiet);
    }

    #[test]
    fn progress_interpolates_between_short_and_long() {
        let long = Duration::from_millis(5_000);
        assert_eq!(progress(Duration::from_millis(500), long), 0.0);
        assert_eq!(progress(SHORT_PAUSE, long), 0.0);
        assert_eq!(progress(long, long), 1.0);
        let mid = progress(Duration::from_millis(2_850), long);
        assert!((mid - 0.5).abs() < 0.01, "mid={mid}");
    }
}
