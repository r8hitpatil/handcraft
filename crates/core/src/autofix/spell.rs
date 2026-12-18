//! Local, instant spelling-mistake finder for red underlines (never calls any API).

use crate::fastpath::{WordLookup, find_protected_spans};

/// Maximum number of misspelled words underlined at once.
pub const MAX_UNDERLINE_MISSPELLINGS: usize = 50;

/// A misspelled word span in UTF-16 code units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Misspelling {
    /// Inclusive start offset in UTF-16 code units.
    pub start_utf16: usize,
    /// Exclusive end offset in UTF-16 code units.
    pub end_utf16: usize,
}

/// Finds up to [`MAX_UNDERLINE_MISSPELLINGS`] misspelled words in `text`.
pub fn find_misspellings(text: &str, words: &dyn WordLookup) -> Vec<Misspelling> {
    find_misspellings_with_caret(text, usize::MAX, words)
}

/// Finds up to [`MAX_UNDERLINE_MISSPELLINGS`] misspelled words in `text`, skipping the word
/// that currently contains `caret_utf16`.
pub fn find_misspellings_with_caret(
    text: &str,
    caret_utf16: usize,
    words: &dyn WordLookup,
) -> Vec<Misspelling> {
    let protected = find_protected_spans(text);
    let chars: Vec<(char, usize)> = {
        let mut out = Vec::with_capacity(text.len());
        let mut utf16 = 0usize;
        for c in text.chars() {
            out.push((c, utf16));
            utf16 += c.len_utf16();
        }
        out
    };
    let total_utf16 = chars.last().map_or(0, |&(c, o)| o + c.len_utf16());

    let mut out = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        let (c, _) = chars[i];
        if !(c.is_ascii_alphabetic() || c == '\'') {
            i += 1;
            continue;
        }
        let raw_start = i;
        while i < chars.len() && (chars[i].0.is_ascii_alphabetic() || chars[i].0 == '\'') {
            i += 1;
        }
        let raw_end = i;

        // Skip words touching digits (e.g. "v2", "123abc", "item1").
        let prev_digit = raw_start > 0 && chars[raw_start - 1].0.is_ascii_digit();
        let next_digit = raw_end < chars.len() && chars[raw_end].0.is_ascii_digit();
        if prev_digit || next_digit {
            continue;
        }

        // Trim leading/trailing apostrophes.
        let mut start = raw_start;
        let mut end = raw_end;
        while start < end && chars[start].0 == '\'' {
            start += 1;
        }
        while end > start && chars[end - 1].0 == '\'' {
            end -= 1;
        }
        if end.saturating_sub(start) < 2 {
            continue;
        }

        // Skip protected spans (URLs, emails, code, etc.).
        if protected.iter().any(|p| p.start < end && start < p.end) {
            continue;
        }

        let start_utf16 = chars[start].1;
        let end_utf16 = chars.get(end).map_or(total_utf16, |&(_, o)| o);

        // Skip the word the caret is currently inside or immediately after.
        if caret_utf16 >= start_utf16 && caret_utf16 <= end_utf16 {
            continue;
        }

        let word: String = chars[start..end].iter().map(|&(ch, _)| ch).collect();
        let letters = word.chars().filter(|ch| ch.is_ascii_alphabetic()).count();
        if letters == 0 {
            continue;
        }
        // Skip ALL-CAPS words (acronyms).
        if word
            .chars()
            .filter(|ch| ch.is_ascii_alphabetic())
            .all(|ch| ch.is_ascii_uppercase())
        {
            continue;
        }

        let lower = word.to_ascii_lowercase();
        if !words.is_known(&lower) {
            out.push(Misspelling {
                start_utf16,
                end_utf16,
            });
            if out.len() >= MAX_UNDERLINE_MISSPELLINGS {
                break;
            }
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    struct StubDict(HashSet<&'static str>);

    impl WordLookup for StubDict {
        fn is_known(&self, lowercase_word: &str) -> bool {
            self.0.contains(lowercase_word)
        }
    }

    fn dict() -> StubDict {
        StubDict(["this", "is", "a", "of", "the", "system", "test", "hello"].into())
    }

    #[test]
    fn finds_misspellings_and_skips_protected_caps_digits_short_and_caret() {
        let d = dict();
        let text = "this is a tset of NASA v2 x https://exmaple.com/tset sytem";
        // Caret at the end (inside "sytem"): "sytem" is skipped, only "tset" is returned.
        let caret_end = text.encode_utf16().count();
        let res = find_misspellings_with_caret(text, caret_end, &d);
        assert_eq!(res.len(), 1);
        assert_eq!(&text[res[0].start_utf16..res[0].end_utf16], "tset");

        // With caret elsewhere, both "tset" and "sytem" are returned.
        let res2 = find_misspellings(text, &d);
        assert_eq!(res2.len(), 2);
    }

    #[test]
    fn caps_results_at_fifty() {
        let d = dict();
        let text = vec!["zzzzq"; 80].join(" ");
        let res = find_misspellings(&text, &d);
        assert_eq!(res.len(), MAX_UNDERLINE_MISSPELLINGS);
    }
}
