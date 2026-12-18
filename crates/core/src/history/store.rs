//! Persistence trait and row types for fix history.

use crate::cache::CacheError;

/// Source of a recorded text replacement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistorySource {
    /// Applied automatically after a typing pause.
    Auto,
    /// Applied manually via popup or hotkey.
    Manual,
}

impl HistorySource {
    /// Database representation of the source.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Manual => "manual",
        }
    }
}

/// A single persisted row in the `fix_history` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryEntryRow {
    /// Database row identifier.
    pub id: i64,
    /// Unix timestamp (seconds) when the replacement was applied.
    pub created_at: i64,
    /// Source (`auto` or `manual`).
    pub source: String,
    /// Foreground process name.
    pub process_name: String,
    /// Model identifier that produced the replacement.
    pub model_id: String,
    /// Encrypted JSON payload `{original, fixed}`.
    pub payload: Vec<u8>,
    /// Number of changed words between original and fixed text.
    pub changed_words: u32,
    /// Whether the user reverted this edit.
    pub reverted: bool,
    /// Whether the user marked this row for deletion.
    pub marked: bool,
}

/// Input parameters for inserting a [`HistoryEntryRow`].
#[derive(Debug, Clone, Copy)]
pub struct NewHistoryEntry<'a> {
    /// Unix timestamp (seconds).
    pub created_at: i64,
    /// Source (`auto` or `manual`).
    pub source: &'a str,
    /// Foreground process name.
    pub process_name: &'a str,
    /// Model identifier.
    pub model_id: &'a str,
    /// Encrypted JSON payload.
    pub payload: &'a [u8],
    /// Number of changed words.
    pub changed_words: u32,
}

/// Storage usage statistics for fix history.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HistoryUsage {
    /// Number of entries currently stored in `fix_history`.
    pub entry_count: u64,
    /// Sum of `length(payload)` bytes across `fix_history`.
    pub payload_bytes: u64,
}

/// Persistence interface for encrypted fix history.
pub trait HistoryStore: Send + Sync {
    /// Inserts a history entry and returns its row `id`.
    fn add(&self, entry: &NewHistoryEntry<'_>) -> Result<i64, CacheError>;

    /// Lists a page of history entries ordered by newest first.
    fn list_page(&self, offset: u64, limit: u64) -> Result<Vec<HistoryEntryRow>, CacheError>;

    /// Fetches a single history entry by row `id`.
    fn get(&self, id: i64) -> Result<Option<HistoryEntryRow>, CacheError>;

    /// Deletes a history entry by row `id`, returning `true` if it existed.
    fn delete(&self, id: i64) -> Result<bool, CacheError>;

    /// Deletes all marked history entries and returns the number deleted.
    fn delete_marked(&self) -> Result<u64, CacheError>;

    /// Sets or clears the `marked` flag for row `id`.
    fn set_marked(&self, id: i64, marked: bool) -> Result<(), CacheError>;

    /// Sets or clears the `reverted` flag for row `id`.
    fn set_reverted(&self, id: i64, reverted: bool) -> Result<(), CacheError>;

    /// Removes all history entries and shrinks the database file on disk.
    fn clear(&self) -> Result<(), CacheError>;

    /// Returns entry count and logical payload byte usage.
    fn usage(&self) -> Result<HistoryUsage, CacheError>;
}
