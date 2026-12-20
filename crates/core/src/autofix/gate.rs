//! Pure Tier-0 local gate deciding whether a cloud API call is needed.

use crate::fastpath::gate::quick_fix_text;
use crate::fastpath::{TextLanguage, WordLookup, language_gate};
use crate::prefs::ApiMode;
use crate::text::UserText;

use super::spell::find_misspellings;
use super::trust::{AutoDecision, decide};

/// Outcome of the Tier-0 local gate for a cloud auto-mode unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateOutcome {
    /// Call the cloud engine.
    CallEngine,
    /// Apply the local quick-fix without calling the cloud engine.
    ApplyLocally(String),
    /// Skip the unit and mark it verified in the ledger.
    Skip(&'static str),
}

/// Evaluates local Tier-0 checks (language gate, spelling, QuickFix) against `api_mode`.
pub fn evaluate(unit_text: &str, api_mode: ApiMode, words: &dyn WordLookup) -> GateOutcome {
    let ut = UserText::new(unit_text.to_string());
    if language_gate(&ut, words) == TextLanguage::NotEnglish {
        return GateOutcome::Skip("not_english");
    }
    if api_mode == ApiMode::Smart {
        return GateOutcome::CallEngine;
    }

    let has_misspelling = !find_misspellings(unit_text, words).is_empty();
    let quick_fix = quick_fix_text(unit_text, words);
    if !has_misspelling && quick_fix.is_none() {
        return GateOutcome::Skip("economy_clean");
    }

    if let Some(qf) = quick_fix
        && matches!(decide(unit_text, &qf), AutoDecision::Apply { .. })
        && find_misspellings(&qf, words).is_empty()
    {
        return GateOutcome::ApplyLocally(qf);
    }

    GateOutcome::CallEngine
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestWords;
    impl WordLookup for TestWords {
        fn is_known(&self, w: &str) -> bool {
            matches!(
                w,
                "this"
                    | "sentence"
                    | "is"
                    | "has"
                    | "clean"
                    | "and"
                    | "fine"
                    | "received"
                    | "the"
                    | "message"
            )
        }
    }

    #[test]
    fn non_english_is_skipped_in_both_modes() {
        assert_eq!(
            evaluate("नमस्ते दुनिया", ApiMode::Smart, &TestWords),
            GateOutcome::Skip("not_english")
        );
        assert_eq!(
            evaluate("नमस्ते दुनिया", ApiMode::Economy, &TestWords),
            GateOutcome::Skip("not_english")
        );
    }

    #[test]
    fn smart_mode_calls_engine_for_english() {
        assert_eq!(
            evaluate(
                "This sentence is clean and fine.",
                ApiMode::Smart,
                &TestWords
            ),
            GateOutcome::CallEngine
        );
    }

    #[test]
    fn economy_mode_skips_clean_text() {
        assert_eq!(
            evaluate(
                "This sentence is clean and fine.",
                ApiMode::Economy,
                &TestWords
            ),
            GateOutcome::Skip("economy_clean")
        );
    }

    #[test]
    fn economy_mode_applies_trusted_quick_fix_locally() {
        let dict = crate::fastpath::SpellbookWordLookup::load().expect("dict");
        let out = evaluate("teh sentence is clean.", ApiMode::Economy, &dict);
        assert_eq!(
            out,
            GateOutcome::ApplyLocally("the sentence is clean.".to_string())
        );
    }

    #[test]
    fn economy_mode_calls_engine_when_misspelling_cannot_be_fixed_locally() {
        let out = evaluate(
            "This sentence has zzzqwertx and is fine.",
            ApiMode::Economy,
            &TestWords,
        );
        assert_eq!(out, GateOutcome::CallEngine);
    }
}
