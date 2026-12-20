//! Auto mode: silently fix the sentence you just wrote, on the active engine.

pub mod budget;
pub mod controller;
pub mod field_view;
pub mod gate;
pub mod ledger;
pub mod limiter;
pub mod pause;
pub mod rules;
pub mod sentence;
pub mod spell;
pub mod trigger;
pub mod trust;

pub use budget::{
    ApiBudget, BudgetWait, DEFAULT_API_CHECKS_PER_HOUR, MAX_API_CHECKS_PER_HOUR,
    MIN_API_CHECKS_PER_HOUR,
};
pub use controller::{AutoDeps, AutoFixController, StatusSink};
pub use gate::{GateOutcome, evaluate as evaluate_gate};
pub use ledger::VerifiedLedger;
pub use limiter::{Backoff, RateLimiter};
pub use pause::{DEFAULT_PAUSE, PauseDetector, PauseEvent};
pub use rules::{AppRules, AutoStatus, Refusal};
pub use sentence::{
    MAX_AUTO_SENTENCE_CHARS, SentenceError, SentenceSpan, Unit, current_sentence, slice_utf16,
    split_units,
};
pub use spell::{
    MAX_UNDERLINE_MISSPELLINGS, Misspelling, find_misspellings, find_misspellings_with_caret,
};
pub use trust::{AutoDecision, changed_word_ranges, changed_words, decide};
