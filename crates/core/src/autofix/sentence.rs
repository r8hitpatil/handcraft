//! Finds the sentence the user just wrote inside a paragraph.
//!
//! Offsets are UTF-16 code units, because that is what Windows UI Automation counts.

use thiserror::Error;

/// Longest sentence auto mode will send to the engine.
pub const MAX_AUTO_SENTENCE_CHARS: usize = 400;

/// Longest whole-field text auto mode will send to the engine.
pub const MAX_AUTO_TEXT_CHARS: usize = 4_000;

/// The sentence found around the caret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SentenceSpan {
    /// Start offset in the paragraph, UTF-16 code units.
    pub start_utf16: usize,
    /// End offset (exclusive) in the paragraph, UTF-16 code units.
    pub end_utf16: usize,
    /// The sentence text without outer whitespace.
    pub text: String,
}

/// Why no sentence was returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum SentenceError {
    /// Nothing but whitespace before the caret.
    #[error("There is no sentence yet.")]
    Empty,
    /// The caret sits in the middle of a word the person is still typing.
    #[error("The last word is not finished.")]
    MidWord,
    /// The sentence is longer than auto mode handles.
    #[error("The sentence is too long for auto mode.")]
    TooLong,
}

fn is_terminator(c: char) -> bool {
    matches!(c, '.' | '!' | '?' | '…')
}

/// A character after which the typed word counts as finished.
fn finishes_word(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '.' | '!' | '?' | ',' | ';' | ':' | ')' | '"' | '\'' | '…'
        )
}

/// Returns the sentence the caret is in (or has just finished).
///
/// The caret must sit after whitespace or punctuation, so a half-typed word is never "fixed".
pub fn current_sentence(
    paragraph: &str,
    caret_utf16: usize,
) -> Result<SentenceSpan, SentenceError> {
    // (char, utf16 offset of the char)
    let mut chars: Vec<(char, usize)> = Vec::with_capacity(paragraph.len());
    let mut off = 0usize;
    for c in paragraph.chars() {
        chars.push((c, off));
        off += c.len_utf16();
    }
    let total_utf16 = off;

    // Index of the first char at or after the caret.
    let caret_idx = chars
        .iter()
        .position(|&(_, o)| o >= caret_utf16.min(total_utf16))
        .unwrap_or(chars.len());

    // Last non-whitespace char before the caret.
    let Some(last) = chars[..caret_idx]
        .iter()
        .rposition(|&(c, _)| !c.is_whitespace())
    else {
        return Err(SentenceError::Empty);
    };
    // The char directly before the caret must finish a word.
    if !finishes_word(chars[caret_idx - 1].0) {
        return Err(SentenceError::MidWord);
    }

    // Walk back to the start of this sentence.
    let mut start = 0usize;
    let mut i = last;
    while i > 0 {
        let prev = chars[i - 1].0;
        let here_is_ws = chars[i].0.is_whitespace();
        if prev == '\n' || (is_terminator(prev) && here_is_ws && i - 1 != last) {
            start = i;
            break;
        }
        // Terminator at `last` itself ends this sentence; look further back.
        i -= 1;
    }
    // Skip leading whitespace.
    while start < chars.len() && chars[start].0.is_whitespace() {
        start += 1;
    }
    if start > last {
        return Err(SentenceError::Empty);
    }

    // Walk forward to the end of this sentence.
    let mut end = last + 1;
    if !is_terminator(chars[last].0) {
        let mut j = last + 1;
        while j < chars.len() {
            let c = chars[j].0;
            if c == '\n' {
                break;
            }
            end = j + 1;
            if is_terminator(c) && chars.get(j + 1).is_none_or(|&(n, _)| n.is_whitespace()) {
                break;
            }
            j += 1;
        }
        // Do not keep trailing whitespace.
        while end > start && chars[end - 1].0.is_whitespace() {
            end -= 1;
        }
    }

    let text: String = chars[start..end].iter().map(|&(c, _)| c).collect();
    if text.chars().count() > MAX_AUTO_SENTENCE_CHARS {
        return Err(SentenceError::TooLong);
    }
    let start_utf16 = chars[start].1;
    let end_utf16 = chars.get(end).map_or(total_utf16, |&(_, o)| o);
    Ok(SentenceSpan {
        start_utf16,
        end_utf16,
        text,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at_end(s: &str) -> Result<SentenceSpan, SentenceError> {
        current_sentence(s, s.encode_utf16().count())
    }

    #[test]
    fn finds_the_sentence_just_finished() {
        let s = at_end("Hello there. i recieved your mesage yesterday. ").expect("span");
        assert_eq!(s.text, "i recieved your mesage yesterday.");
        assert_eq!(s.start_utf16, 13);
    }

    #[test]
    fn works_without_a_terminator_after_a_space() {
        let s = at_end("we was late becuase the bus ").expect("span");
        assert_eq!(s.text, "we was late becuase the bus");
        assert_eq!(s.start_utf16, 0);
    }

    #[test]
    fn mid_word_is_skipped() {
        assert_eq!(at_end("we was late becua"), Err(SentenceError::MidWord));
    }

    #[test]
    fn empty_and_whitespace_only_have_no_sentence() {
        assert_eq!(at_end(""), Err(SentenceError::Empty));
        assert_eq!(at_end("   \n  "), Err(SentenceError::Empty));
    }

    #[test]
    fn newline_is_a_boundary() {
        let s = at_end("first line\nsecond lien ").expect("span");
        assert_eq!(s.text, "second lien");
    }

    #[test]
    fn caret_in_the_middle_extends_to_the_end_of_that_sentence() {
        let p = "One two. Thre four five. Six.";
        let caret = "One two. Thre ".encode_utf16().count();
        let s = current_sentence(p, caret).expect("span");
        assert_eq!(s.text, "Thre four five.");
    }

    #[test]
    fn utf16_offsets_count_astral_characters_as_two() {
        let p = "😀 teh cat ";
        let s = at_end(p).expect("span");
        assert_eq!(s.start_utf16, 0);
        assert_eq!(s.text, "😀 teh cat");
        assert_eq!(s.end_utf16, "😀 teh cat".encode_utf16().count());
    }

    #[test]
    fn very_long_sentences_are_refused() {
        let long = format!("{} ", "word ".repeat(100));
        assert_eq!(at_end(&long), Err(SentenceError::TooLong));
    }

    #[test]
    fn decimals_do_not_split_sentences() {
        let s = at_end("The value is 3.5 percent ").expect("span");
        assert_eq!(s.text, "The value is 3.5 percent");
    }
}

/// Returns the part of `text` between two UTF-16 offsets, or `None` if either offset is
/// out of range or falls inside a surrogate pair.
pub fn slice_utf16(text: &str, start: usize, end: usize) -> Option<String> {
    if start > end {
        return None;
    }
    let mut off = 0usize;
    let mut out = String::new();
    let mut started = start == 0;
    for c in text.chars() {
        if off == start {
            started = true;
        }
        if off == end {
            return started.then_some(out);
        }
        if started {
            out.push(c);
        }
        off += c.len_utf16();
        if off > end {
            return None;
        }
    }
    if off == start {
        started = true;
    }
    (off == end && started).then_some(out)
}

/// A sentence-like unit inside a paragraph, with UTF-16 offsets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unit {
    /// Start offset in the paragraph, UTF-16 code units.
    pub start_utf16: usize,
    /// End offset (exclusive) in the paragraph, UTF-16 code units.
    pub end_utf16: usize,
    /// The unit text without outer whitespace.
    pub text: String,
    /// `true` if terminated by `.`, `!`, `?`, `…`, or a newline.
    pub complete: bool,
}

fn is_closing_punct(c: char) -> bool {
    matches!(c, '"' | '\'' | ')' | ']' | '»' | '”' | '’')
}

/// Splits `text` into sentence-like [`Unit`]s with exact UTF-16 offsets.
///
/// Reuses the same terminator rules (`.`, `!`, `?`, `…`, and `\n`) while preserving
/// decimals (`3.14`), abbreviations (`e.g.`), URLs, ellipsis, and trailing quotes/brackets.
pub fn split_units(text: &str) -> Vec<Unit> {
    let mut chars: Vec<(char, usize)> = Vec::with_capacity(text.len());
    let mut off = 0usize;
    for c in text.chars() {
        chars.push((c, off));
        off += c.len_utf16();
    }
    let total_utf16 = off;

    let mut units = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        while i < chars.len() && chars[i].0.is_whitespace() {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        let unit_start = i;
        let mut unit_end = chars.len();
        let mut complete = false;

        while i < chars.len() {
            let c = chars[i].0;
            if c == '\n' {
                unit_end = i;
                complete = true;
                i += 1;
                break;
            }
            if is_terminator(c) {
                let is_decimal = c == '.'
                    && i > 0
                    && chars[i - 1].0.is_ascii_digit()
                    && chars.get(i + 1).is_some_and(|&(n, _)| n.is_ascii_digit());
                let is_abbrev = c == '.'
                    && i >= 2
                    && chars[i - 1].0.is_ascii_alphabetic()
                    && chars[i - 2].0 == '.';
                if !is_decimal && !is_abbrev {
                    let mut k = i + 1;
                    while k < chars.len()
                        && (is_terminator(chars[k].0) || is_closing_punct(chars[k].0))
                    {
                        k += 1;
                    }
                    if k == chars.len() || chars[k].0.is_whitespace() {
                        unit_end = k;
                        complete = true;
                        i = k;
                        break;
                    }
                }
            }
            i += 1;
        }

        while unit_end > unit_start && chars[unit_end - 1].0.is_whitespace() {
            unit_end -= 1;
        }
        if unit_end > unit_start {
            let start_utf16 = chars[unit_start].1;
            let end_utf16 = chars.get(unit_end).map_or(total_utf16, |&(_, o)| o);
            let unit_text: String = chars[unit_start..unit_end]
                .iter()
                .map(|&(c, _)| c)
                .collect();
            units.push(Unit {
                start_utf16,
                end_utf16,
                text: unit_text,
                complete,
            });
        }
    }

    units
}

/// Returns `(prefix_len_utf16, original_mid, fixed_mid)` where only the middle differs,
/// backed off to whitespace boundaries so words are never split.
pub fn diff_middle(original: &str, fixed: &str) -> (usize, String, String) {
    if original == fixed {
        return (
            original.encode_utf16().count(),
            String::new(),
            String::new(),
        );
    }

    let mut prefix_bytes = 0usize;
    for (oc, fc) in original.chars().zip(fixed.chars()) {
        if oc != fc {
            break;
        }
        prefix_bytes += oc.len_utf8();
    }

    let orig_rest = &original[prefix_bytes..];
    let fixed_rest = &fixed[prefix_bytes..];
    let mut suffix_bytes = 0usize;
    for (oc, fc) in orig_rest.chars().rev().zip(fixed_rest.chars().rev()) {
        if oc != fc {
            break;
        }
        suffix_bytes += oc.len_utf8();
    }

    // Back off prefix to the nearest whitespace so a word is never split.
    while prefix_bytes > 0 {
        let Some(prev) = original[..prefix_bytes].chars().next_back() else {
            break;
        };
        let next_orig = original[prefix_bytes..].chars().next();
        let next_fixed = fixed[prefix_bytes..].chars().next();
        let at_word_boundary = prev.is_whitespace()
            || (next_orig.is_some_and(char::is_whitespace)
                && next_fixed.is_some_and(char::is_whitespace));
        if at_word_boundary {
            break;
        }
        prefix_bytes -= prev.len_utf8();
    }

    let mut orig_end = original.len() - suffix_bytes;
    let mut fixed_end = fixed.len() - suffix_bytes;
    // Ensure suffix doesn't overlap prefix_bytes and doesn't split a word at the right edge.
    while orig_end < original.len() && fixed_end < fixed.len() {
        let prev_orig = original[prefix_bytes..orig_end].chars().next_back();
        let prev_fixed = fixed[prefix_bytes..fixed_end].chars().next_back();
        let next_char = original[orig_end..].chars().next();
        let at_word_boundary = next_char.is_some_and(char::is_whitespace)
            || (prev_orig.is_none_or(char::is_whitespace)
                && prev_fixed.is_none_or(char::is_whitespace));
        if at_word_boundary {
            break;
        }
        if let Some(c) = next_char {
            orig_end += c.len_utf8();
            fixed_end += c.len_utf8();
        } else {
            break;
        }
    }

    let prefix_len_utf16 = original[..prefix_bytes].encode_utf16().count();
    (
        prefix_len_utf16,
        original[prefix_bytes..orig_end].to_string(),
        fixed[prefix_bytes..fixed_end].to_string(),
    )
}

#[cfg(test)]
mod slice_tests {
    use super::{diff_middle, slice_utf16, split_units};

    #[test]
    fn slices_by_utf16_offsets() {
        assert_eq!(slice_utf16("ab😀cd", 2, 4).as_deref(), Some("😀"));
        assert_eq!(slice_utf16("abc", 1, 3).as_deref(), Some("bc"));
        assert_eq!(slice_utf16("abc", 3, 3).as_deref(), Some(""));
        assert_eq!(slice_utf16("ab😀", 3, 4), None);
        assert_eq!(slice_utf16("abc", 2, 9), None);
    }

    #[test]
    fn split_units_handles_decimals_abbrevs_urls_ellipsis_quotes_emoji_and_crlf() {
        assert!(split_units("").is_empty());
        assert!(split_units("   \r\n\t ").is_empty());

        let u = split_units("Pi is 3.14 today. Use e.g. Rust or Go.");
        assert_eq!(u.len(), 2);
        assert_eq!(u[0].text, "Pi is 3.14 today.");
        assert!(u[0].complete);
        assert_eq!(u[1].text, "Use e.g. Rust or Go.");
        assert!(u[1].complete);

        let url = split_units("Visit https://example.com/a.b now. Next");
        assert_eq!(url.len(), 2);
        assert_eq!(url[0].text, "Visit https://example.com/a.b now.");
        assert!(url[0].complete);
        assert_eq!(url[1].text, "Next");
        assert!(!url[1].complete);

        let ell = split_units("Wait... what?! \"Hi!\" Then left.");
        assert_eq!(ell.len(), 4);
        assert_eq!(ell[0].text, "Wait...");
        assert_eq!(ell[1].text, "what?!");
        assert_eq!(ell[2].text, "\"Hi!\"");
        assert_eq!(ell[3].text, "Then left.");

        let emoji = split_units("😀 First. 🎉 Second");
        assert_eq!(emoji.len(), 2);
        assert_eq!(emoji[0].text, "😀 First.");
        assert_eq!(emoji[0].start_utf16, 0);
        assert_eq!(emoji[0].end_utf16, "😀 First.".encode_utf16().count());
        assert!(emoji[0].complete);
        assert_eq!(emoji[1].text, "🎉 Second");
        assert_eq!(emoji[1].start_utf16, "😀 First. ".encode_utf16().count());
        assert_eq!(
            emoji[1].end_utf16,
            "😀 First. 🎉 Second".encode_utf16().count()
        );
        assert!(!emoji[1].complete);

        let crlf = split_units("Line one\r\nLine two");
        assert_eq!(crlf.len(), 2);
        assert_eq!(crlf[0].text, "Line one");
        assert!(crlf[0].complete);
        assert_eq!(crlf[1].text, "Line two");
        assert!(!crlf[1].complete);
    }

    #[test]
    fn diff_middle_handles_all_positions_emoji_and_crlf() {
        // No change
        assert_eq!(
            diff_middle("hello world", "hello world"),
            (11, String::new(), String::new())
        );
        // Change at start
        assert_eq!(
            diff_middle("teh cat sat", "the cat sat"),
            (0, "teh".to_string(), "the".to_string())
        );
        // Change at end
        assert_eq!(
            diff_middle("the cat st", "the cat sat"),
            (8, "st".to_string(), "sat".to_string())
        );
        // Change in middle (backs off to word boundary)
        assert_eq!(
            diff_middle("the recieve cat", "the receive cat"),
            (4, "recieve".to_string(), "receive".to_string())
        );
        // Emoji / UTF-16 surrogate
        assert_eq!(
            diff_middle("😀 teh cat", "😀 the cat"),
            (3, "teh".to_string(), "the".to_string())
        );
        // CRLF line ending
        assert_eq!(
            diff_middle("line one\r\nteh two", "line one\r\nthe two"),
            (10, "teh".to_string(), "the".to_string())
        );
    }
}
