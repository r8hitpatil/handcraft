//! Decides whether a model result may be applied silently.

use crate::fastpath::contains_all_protected_spans;
use crate::prompt::postprocess::levenshtein_chars;

/// Most characters (as a share of the longer text) auto mode may change on its own.
pub const AUTO_MAX_EDIT_RATIO: f64 = 0.55;

/// Most words auto mode may change on its own.
pub const AUTO_MAX_CHANGED_WORDS: usize = 8;

/// What to do with a result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoDecision {
    /// The text is already fine.
    LooksGood,
    /// Safe to replace silently.
    Apply {
        /// Number of words that differ.
        changed_words: usize,
    },
    /// Valid, but too big or risky to apply without the person's say-so.
    Suggest {
        /// Number of words that differ.
        changed_words: usize,
    },
}

/// Counts words that differ between `a` and `b` (longest common subsequence of words).
pub fn changed_words(a: &str, b: &str) -> usize {
    let aw: Vec<&str> = a.split_whitespace().collect();
    let bw: Vec<&str> = b.split_whitespace().collect();
    let mut dp = vec![vec![0usize; bw.len() + 1]; aw.len() + 1];
    for i in 1..=aw.len() {
        for j in 1..=bw.len() {
            dp[i][j] = if aw[i - 1] == bw[j - 1] {
                dp[i - 1][j - 1] + 1
            } else {
                dp[i - 1][j].max(dp[i][j - 1])
            };
        }
    }
    aw.len().max(bw.len()) - dp[aw.len()][bw.len()]
}

fn word_utf16_tokens(text: &str) -> Vec<(&str, usize, usize)> {
    let mut out = Vec::new();
    let mut utf16 = 0usize;
    let mut start_byte = None;
    let mut start_utf16 = 0usize;
    for (idx, c) in text.char_indices() {
        if c.is_whitespace() {
            if let Some(sb) = start_byte.take() {
                out.push((&text[sb..idx], start_utf16, utf16));
            }
        } else if start_byte.is_none() {
            start_byte = Some(idx);
            start_utf16 = utf16;
        }
        utf16 += c.len_utf16();
    }
    if let Some(sb) = start_byte {
        out.push((&text[sb..], start_utf16, utf16));
    }
    out
}

/// Half-open UTF-16 range `(start, end)`.
pub type Utf16Range = (usize, usize);

/// Returns `(orig_ranges_utf16, fixed_ranges_utf16)` for words that differ between `original`
/// and `fixed` using the same word-level LCS as [`changed_words`].
pub fn changed_word_ranges(original: &str, fixed: &str) -> (Vec<Utf16Range>, Vec<Utf16Range>) {
    let aw = word_utf16_tokens(original);
    let bw = word_utf16_tokens(fixed);
    let mut dp = vec![vec![0usize; bw.len() + 1]; aw.len() + 1];
    for i in 1..=aw.len() {
        for j in 1..=bw.len() {
            dp[i][j] = if aw[i - 1].0 == bw[j - 1].0 {
                dp[i - 1][j - 1] + 1
            } else {
                dp[i - 1][j].max(dp[i][j - 1])
            };
        }
    }
    let mut orig_matched = vec![false; aw.len()];
    let mut fixed_matched = vec![false; bw.len()];
    let (mut i, mut j) = (aw.len(), bw.len());
    while i > 0 && j > 0 {
        if aw[i - 1].0 == bw[j - 1].0 {
            orig_matched[i - 1] = true;
            fixed_matched[j - 1] = true;
            i -= 1;
            j -= 1;
        } else if dp[i - 1][j] >= dp[i][j - 1] {
            i -= 1;
        } else {
            j -= 1;
        }
    }
    let orig_ranges = aw
        .iter()
        .enumerate()
        .filter(|(idx, _)| !orig_matched[*idx])
        .map(|(_, &(_, s, e))| (s, e))
        .collect();
    let fixed_ranges = bw
        .iter()
        .enumerate()
        .filter(|(idx, _)| !fixed_matched[*idx])
        .map(|(_, &(_, s, e))| (s, e))
        .collect();
    (orig_ranges, fixed_ranges)
}

/// Compares the original text with the engine's result.
pub fn decide(original: &str, fixed: &str) -> AutoDecision {
    let original = original.trim();
    let fixed = fixed.trim();
    if original == fixed || original.split_whitespace().eq(fixed.split_whitespace()) {
        return AutoDecision::LooksGood;
    }
    let words = changed_words(original, fixed);
    let orig_word_count = original.split_whitespace().count();
    let max_changed_words = AUTO_MAX_CHANGED_WORDS.max(orig_word_count * 70 / 100);
    let longest = original.chars().count().max(fixed.chars().count()).max(1);
    let edit_ratio = levenshtein_chars(original, fixed) as f64 / longest as f64;
    let len_ratio = fixed.chars().count() as f64 / original.chars().count().max(1) as f64;

    let safe = edit_ratio <= AUTO_MAX_EDIT_RATIO
        && words <= max_changed_words
        && (0.6..=1.8).contains(&len_ratio)
        && fixed.matches('\n').count() == original.matches('\n').count()
        && contains_all_protected_spans(original, fixed);

    if safe {
        AutoDecision::Apply {
            changed_words: words.max(1),
        }
    } else {
        AutoDecision::Suggest {
            changed_words: words.max(1),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_text_looks_good() {
        assert_eq!(
            decide("Hello there.", " Hello there. "),
            AutoDecision::LooksGood
        );
    }

    #[test]
    fn small_typo_fix_is_applied() {
        assert_eq!(
            decide(
                "i recieved your mesage yesterday",
                "I received your message yesterday"
            ),
            AutoDecision::Apply { changed_words: 3 }
        );
    }

    #[test]
    fn big_rewrite_is_only_suggested() {
        let d = decide(
            "write email to manager asking for 2 days leave next week",
            "Dear Manager, I would like to request two days of leave starting next week. Thank you.",
        );
        assert!(matches!(d, AutoDecision::Suggest { .. }));
    }

    #[test]
    fn dropping_a_url_is_only_suggested() {
        let d = decide(
            "see https://example.com/a?b=1 for detials",
            "see the site for details",
        );
        assert!(matches!(d, AutoDecision::Suggest { .. }), "{d:?}");
    }

    #[test]
    fn word_diff_counts_replacements_and_insertions() {
        assert_eq!(changed_words("a b c", "a x c"), 1);
        assert_eq!(changed_words("a b c", "a b c d"), 1);
        assert_eq!(changed_words("", ""), 0);
    }

    #[test]
    fn long_typo_heavy_paragraph_is_applied() {
        let orig = "The quick brown fox jumps over the lazy dog while typing \
            teh mesage yesterdy becuase recieveing emails from freinds is \
            improtant for everyon working on this projct today and tomorow \
            with careful attention to all the small details we wrote here.";
        let fixed = "The quick brown fox jumps over the lazy dog while typing \
            the message yesterday because receiving emails from friends is \
            important for everyone working on this project today and tomorrow \
            with careful attention to all the small details we wrote here.";
        assert_eq!(
            decide(orig, fixed),
            AutoDecision::Apply { changed_words: 10 }
        );
    }

    #[test]
    fn changed_word_ranges_returns_differing_utf16_spans() {
        let (orig, fixed) =
            changed_word_ranges("i recieved your mesage", "I received your message");
        assert_eq!(orig, vec![(0, 1), (2, 10), (16, 22)]);
        assert_eq!(fixed, vec![(0, 1), (2, 10), (16, 23)]);
    }
}
