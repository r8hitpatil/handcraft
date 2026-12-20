//! Pure trigger policy deciding when auto mode may start a check.
//!
//! Local mode keeps speculative background preparation so low-end CPUs feel responsive.
//! Cloud mode never starts on bare hesitation: it waits for either a completed sentence
//! that has settled, or the user's configured pause on unchecked text.

use std::time::Duration;

/// Idle time after a completed sentence before cloud auto mode may check.
pub const CLOUD_SETTLE_AFTER_SENTENCE: Duration = Duration::from_millis(1_200);

/// Minimum number of words in a unit before cloud auto mode sends a request.
pub const MIN_UNIT_WORDS: usize = 3;

/// Minimum number of characters in a unit before cloud auto mode sends a request.
pub const MIN_UNIT_CHARS: usize = 12;

/// Minimum allowed user pause setting for cloud auto mode.
pub const CLOUD_PAUSE_MIN: Duration = Duration::from_millis(1_500);

/// Maximum allowed user pause setting for cloud auto mode.
pub const CLOUD_PAUSE_MAX: Duration = Duration::from_millis(10_000);

/// Whether auto mode should wait or start a check now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    /// Keep waiting; do not start a request yet.
    Wait,
    /// Start a check now.
    Check,
}

/// Inputs to [`decide`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TriggerInput {
    /// `true` when the active engine is a third-party cloud API.
    pub cloud: bool,
    /// `true` for the early `Prepare` pause event, `false` for `Paused`.
    pub is_prepare: bool,
    /// Time elapsed since the last user input.
    pub idle: Duration,
    /// User's configured pause duration.
    pub user_pause: Duration,
    /// Whether the last non-space character ended a sentence (`.`, `!`, `?`, `…`, or newline).
    pub ended_sentence: bool,
    /// Whether there is at least one unchecked/dirty complete unit (or changed text).
    pub has_dirty_complete_unit: bool,
    /// Word count of the candidate unit.
    pub unit_words: usize,
    /// Character count of the candidate unit.
    pub unit_chars: usize,
}

/// Decides whether auto mode may start a check now.
pub fn decide(input: TriggerInput) -> Trigger {
    if !input.cloud {
        // Local mode keeps today's behavior, including speculative Prepare.
        return Trigger::Check;
    }
    if input.is_prepare {
        return Trigger::Wait;
    }
    if !input.has_dirty_complete_unit {
        return Trigger::Wait;
    }
    if input.unit_words < MIN_UNIT_WORDS || input.unit_chars < MIN_UNIT_CHARS {
        return Trigger::Wait;
    }
    let pause = input.user_pause.clamp(CLOUD_PAUSE_MIN, CLOUD_PAUSE_MAX);
    if (input.ended_sentence && input.idle >= CLOUD_SETTLE_AFTER_SENTENCE) || input.idle >= pause {
        Trigger::Check
    } else {
        Trigger::Wait
    }
}

/// Returns `true` if `text` ends with a sentence terminator (`.`, `!`, `?`, `…`)
/// or a newline (ignoring trailing spaces/tabs).
pub fn ends_with_sentence_boundary(text: &str) -> bool {
    let trimmed = text.trim_end_matches([' ', '\t', '\r']);
    if trimmed.ends_with('\n') {
        return true;
    }
    trimmed
        .chars()
        .next_back()
        .is_some_and(|c| matches!(c, '.' | '!' | '?' | '…'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cloud_input() -> TriggerInput {
        TriggerInput {
            cloud: true,
            is_prepare: false,
            idle: Duration::from_millis(5_000),
            user_pause: Duration::from_millis(5_000),
            ended_sentence: true,
            has_dirty_complete_unit: true,
            unit_words: 5,
            unit_chars: 25,
        }
    }

    #[test]
    fn local_engine_allows_prepare_and_pause() {
        let mut inp = cloud_input();
        inp.cloud = false;
        inp.is_prepare = true;
        inp.unit_words = 1;
        inp.unit_chars = 3;
        assert_eq!(decide(inp), Trigger::Check);

        inp.is_prepare = false;
        assert_eq!(decide(inp), Trigger::Check);
    }

    #[test]
    fn cloud_never_starts_on_prepare() {
        let mut inp = cloud_input();
        inp.is_prepare = true;
        assert_eq!(decide(inp), Trigger::Wait);
    }

    #[test]
    fn cloud_waits_when_no_dirty_complete_unit() {
        let mut inp = cloud_input();
        inp.has_dirty_complete_unit = false;
        assert_eq!(decide(inp), Trigger::Wait);
    }

    #[test]
    fn cloud_enforces_minimum_words_and_chars() {
        let mut inp = cloud_input();
        inp.unit_words = MIN_UNIT_WORDS - 1;
        assert_eq!(decide(inp), Trigger::Wait);

        inp.unit_words = MIN_UNIT_WORDS;
        inp.unit_chars = MIN_UNIT_CHARS - 1;
        assert_eq!(decide(inp), Trigger::Wait);

        inp.unit_chars = MIN_UNIT_CHARS;
        assert_eq!(decide(inp), Trigger::Check);
    }

    #[test]
    fn cloud_checks_after_sentence_settle_time() {
        let mut inp = cloud_input();
        inp.ended_sentence = true;
        inp.idle = Duration::from_millis(1_199);
        assert_eq!(decide(inp), Trigger::Wait);

        inp.idle = CLOUD_SETTLE_AFTER_SENTENCE;
        assert_eq!(decide(inp), Trigger::Check);
    }

    #[test]
    fn cloud_without_sentence_end_waits_for_clamped_user_pause() {
        let mut inp = cloud_input();
        inp.ended_sentence = false;
        inp.idle = Duration::from_millis(4_999);
        assert_eq!(decide(inp), Trigger::Wait);

        inp.idle = Duration::from_millis(5_000);
        assert_eq!(decide(inp), Trigger::Check);

        // User pause below 1.5s is clamped up to 1.5s.
        inp.user_pause = Duration::from_millis(500);
        inp.idle = Duration::from_millis(1_499);
        assert_eq!(decide(inp), Trigger::Wait);
        inp.idle = CLOUD_PAUSE_MIN;
        assert_eq!(decide(inp), Trigger::Check);

        // User pause above 10s is clamped down to 10s.
        inp.user_pause = Duration::from_secs(30);
        inp.idle = Duration::from_millis(9_999);
        assert_eq!(decide(inp), Trigger::Wait);
        inp.idle = CLOUD_PAUSE_MAX;
        assert_eq!(decide(inp), Trigger::Check);
    }

    #[test]
    fn sentence_boundary_detection() {
        assert!(ends_with_sentence_boundary("Hello world. "));
        assert!(ends_with_sentence_boundary("Hello world!"));
        assert!(ends_with_sentence_boundary("Hello world?"));
        assert!(ends_with_sentence_boundary("Hello world…\t"));
        assert!(ends_with_sentence_boundary("First line\n"));
        assert!(!ends_with_sentence_boundary("Hello world"));
        assert!(!ends_with_sentence_boundary("   "));
    }
}
