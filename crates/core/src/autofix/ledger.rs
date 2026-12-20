//! In-memory LRU ledger of hashes of units already handled by auto mode.
//!
//! Only hashes of whitespace-normalized text are stored; never persisted and never logged as text.

use std::collections::VecDeque;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use super::sentence::{MAX_AUTO_SENTENCE_CHARS, SentenceSpan, Unit, slice_utf16, split_units};
use super::trigger::{MIN_UNIT_CHARS, MIN_UNIT_WORDS};

/// Default capacity of [`VerifiedLedger`].
pub const DEFAULT_LEDGER_CAPACITY: usize = 256;

/// Hashes whitespace-normalized unit text.
pub fn hash_unit(text: &str) -> u64 {
    let mut h = DefaultHasher::new();
    for (idx, word) in text.split_whitespace().enumerate() {
        if idx > 0 {
            0xFFu8.hash(&mut h);
        }
        word.hash(&mut h);
    }
    h.finish()
}

/// Bounded in-memory LRU of unit hashes that auto mode has already handled.
#[derive(Debug)]
pub struct VerifiedLedger {
    capacity: usize,
    entries: VecDeque<u64>,
}

impl Default for VerifiedLedger {
    fn default() -> Self {
        Self::new(DEFAULT_LEDGER_CAPACITY)
    }
}

impl VerifiedLedger {
    /// Creates a ledger with at most `capacity` entries.
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            entries: VecDeque::with_capacity(capacity.min(DEFAULT_LEDGER_CAPACITY)),
        }
    }

    /// Returns `true` if `unit_text` (whitespace-normalized) is in the ledger.
    pub fn contains(&self, unit_text: &str) -> bool {
        let h = hash_unit(unit_text);
        self.entries.contains(&h)
    }

    /// Inserts `unit_text` into the ledger, refreshing its LRU position.
    pub fn insert(&mut self, unit_text: &str) {
        let h = hash_unit(unit_text);
        if let Some(pos) = self.entries.iter().position(|&x| x == h) {
            self.entries.remove(pos);
        } else if self.entries.len() >= self.capacity {
            self.entries.pop_front();
        }
        self.entries.push_back(h);
    }

    /// Returns references to units not yet in the ledger.
    ///
    /// Incomplete trailing units are excluded unless `include_trailing` is `true`.
    pub fn dirty<'a>(&self, units: &'a [Unit], include_trailing: bool) -> Vec<&'a Unit> {
        units
            .iter()
            .filter(|u| (u.complete || include_trailing) && !self.contains(&u.text))
            .collect()
    }
}

/// Splits `paragraph` into units, filters out ledger hits (and below-minimum units in cloud mode),
/// and coalesces contiguous dirty units up to [`MAX_AUTO_SENTENCE_CHARS`].
pub fn select_dirty_span(
    paragraph: &str,
    ledger: &VerifiedLedger,
    include_trailing: bool,
    cloud: bool,
) -> Result<(SentenceSpan, Vec<String>), &'static str> {
    let units = split_units(paragraph);
    if units.is_empty() {
        return Err("sentence_empty");
    }

    let mut dirty_indices: Vec<usize> = Vec::new();
    for (idx, u) in units.iter().enumerate() {
        if !u.complete && !include_trailing {
            continue;
        }
        if ledger.contains(&u.text) {
            continue;
        }
        if cloud
            && (u.text.split_whitespace().count() < MIN_UNIT_WORDS
                || u.text.chars().count() < MIN_UNIT_CHARS)
        {
            continue;
        }
        dirty_indices.push(idx);
    }

    let Some(&first_idx) = dirty_indices.first() else {
        return Err("seen_before");
    };
    let first = &units[first_idx];
    if first.text.chars().count() > MAX_AUTO_SENTENCE_CHARS {
        return Err("unit_too_long");
    }

    let mut end_utf16 = first.end_utf16;
    let mut prev_idx = first_idx;
    let mut unit_texts = vec![first.text.clone()];

    for &idx in dirty_indices.iter().skip(1) {
        if idx != prev_idx + 1 {
            break;
        }
        let next_unit = &units[idx];
        let Some(candidate) = slice_utf16(paragraph, first.start_utf16, next_unit.end_utf16) else {
            break;
        };
        if candidate.chars().count() > MAX_AUTO_SENTENCE_CHARS {
            break;
        }
        end_utf16 = next_unit.end_utf16;
        prev_idx = idx;
        unit_texts.push(next_unit.text.clone());
    }

    let text =
        slice_utf16(paragraph, first.start_utf16, end_utf16).unwrap_or_else(|| first.text.clone());
    Ok((
        SentenceSpan {
            start_utf16: first.start_utf16,
            end_utf16,
            text,
        },
        unit_texts,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(text: &str, complete: bool) -> Unit {
        Unit {
            start_utf16: 0,
            end_utf16: text.encode_utf16().count(),
            text: text.to_string(),
            complete,
        }
    }

    #[test]
    fn normalizes_whitespace_when_hashing() {
        let mut ledger = VerifiedLedger::default();
        ledger.insert("Hello   world.");
        assert!(ledger.contains("Hello world."));
        assert!(ledger.contains("  Hello\tworld.  "));
        assert!(!ledger.contains("Hello world!"));
    }

    #[test]
    fn evicts_oldest_when_over_capacity_and_refreshes_on_reinsert() {
        let mut ledger = VerifiedLedger::new(2);
        ledger.insert("one");
        ledger.insert("two");
        // Refresh "one" so "two" becomes the oldest.
        ledger.insert("one");
        ledger.insert("three");
        assert!(ledger.contains("one"));
        assert!(!ledger.contains("two"));
        assert!(ledger.contains("three"));
    }

    #[test]
    fn dirty_filters_seen_and_optionally_trailing_incomplete() {
        let mut ledger = VerifiedLedger::default();
        ledger.insert("First sentence.");
        let units = vec![
            unit("First sentence.", true),
            unit("Second sentence.", true),
            unit("Third partial", false),
        ];
        let d_no_trail = ledger.dirty(&units, false);
        assert_eq!(d_no_trail.len(), 1);
        assert_eq!(d_no_trail[0].text, "Second sentence.");

        let d_with_trail = ledger.dirty(&units, true);
        assert_eq!(d_with_trail.len(), 2);
        assert_eq!(d_with_trail[0].text, "Second sentence.");
        assert_eq!(d_with_trail[1].text, "Third partial");
    }
}
