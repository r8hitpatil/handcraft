//! Auto mode: silently fix the sentence you just wrote, on the active engine.

pub mod controller;
pub mod limiter;
pub mod pause;
pub mod rules;
pub mod sentence;
pub mod spell;
pub mod trust;

pub use controller::{AutoDeps, AutoFixController, StatusSink};
pub use limiter::{Backoff, RateLimiter};
pub use pause::{DEFAULT_PAUSE, PauseDetector, PauseEvent, SENTENCE_END_PAUSE};
pub use rules::{AppRules, AutoStatus, Refusal};
pub use sentence::{
    MAX_AUTO_SENTENCE_CHARS, SentenceError, SentenceSpan, current_sentence, slice_utf16,
};
pub use spell::{
    MAX_UNDERLINE_MISSPELLINGS, Misspelling, find_misspellings, find_misspellings_with_caret,
};
pub use trust::{AutoDecision, changed_word_ranges, changed_words, decide};
