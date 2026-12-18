//! Persistence trait and row types for the suggestion cache.

use super::error::CacheError;

/// A single persisted row in the `cache_entry` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheEntryRow {
    /// Database row identifier.
    pub id: i64,
    /// Deterministic lookup key (e.g. SHA-256 hex of normalized request).
    pub cache_key: String,
    /// Action name (`fix`, `rewrite`, or `improve_prompt`).
    pub action: String,
    /// Model identifier that produced the cached suggestions.
    pub model_id: String,
    /// Prompt/sampling template version.
    pub template_version: u32,
    /// Encrypted serialized suggestion payload.
    pub payload: Vec<u8>,
    /// Character count of the original input text.
    pub input_chars: u32,
    /// Number of cache hits recorded for this entry.
    pub hit_count: u64,
    /// Unix timestamp (seconds) when the entry was first created.
    pub created_at: i64,
    /// Unix timestamp (seconds) when the entry was last accessed.
    pub last_used_at: i64,
    /// Whether the user marked this entry for deletion.
    pub marked: bool,
}

/// Input parameters for inserting or updating a [`CacheEntryRow`].
#[derive(Debug, Clone, Copy)]
pub struct NewCacheEntry<'a> {
    /// Deterministic lookup key.
    pub cache_key: &'a str,
    /// Action name (`fix`, `rewrite`, or `improve_prompt`).
    pub action: &'a str,
    /// Model identifier that produced the cached suggestions.
    pub model_id: &'a str,
    /// Prompt/sampling template version.
    pub template_version: u32,
    /// Encrypted serialized suggestion payload.
    pub payload: &'a [u8],
    /// Character count of the original input text.
    pub input_chars: u32,
    /// Unix timestamp (seconds) for `created_at` / `last_used_at`.
    pub now: i64,
}

/// Storage usage statistics for the suggestion cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CacheUsage {
    /// Number of entries currently stored in `cache_entry`.
    pub entry_count: u64,
    /// Size of the main SQLite database file in bytes (`0` for in-memory).
    pub db_bytes: u64,
    /// Size of the SQLite WAL file (`-wal`) in bytes (`0` if absent or in-memory).
    pub wal_bytes: u64,
    /// Total on-disk bytes (`db_bytes + wal_bytes`).
    pub total_bytes: u64,
}

/// Persistence interface for the encrypted suggestion cache.
pub trait CacheStore: Send + Sync {
    /// Looks up a cached entry by its deterministic `cache_key`.
    fn get(&self, cache_key: &str) -> Result<Option<CacheEntryRow>, CacheError>;

    /// Inserts or replaces a cached entry and returns its row `id`.
    fn upsert(&self, entry: &NewCacheEntry<'_>) -> Result<i64, CacheError>;

    /// Lists a page of cached entries ordered by most recently used first.
    fn list_page(&self, offset: u64, limit: u64) -> Result<Vec<CacheEntryRow>, CacheError>;

    /// Deletes a cached entry by row `id`, returning `true` if it existed.
    fn delete(&self, id: i64) -> Result<bool, CacheError>;

    /// Sets or clears the `marked` flag for row `id`.
    fn set_marked(&self, id: i64, marked: bool) -> Result<(), CacheError>;

    /// Deletes all marked cache entries and returns the number deleted.
    fn delete_marked(&self) -> Result<u64, CacheError>;

    /// Removes all cached entries and shrinks the database file on disk.
    fn clear(&self) -> Result<(), CacheError>;

    /// Returns entry count and on-disk byte usage (including WAL).
    fn usage(&self) -> Result<CacheUsage, CacheError>;

    /// Touches the `cache_entry` index at startup and returns the row count.
    fn warm_index(&self) -> Result<usize, CacheError>;

    /// Increments `hit_count` and updates `last_used_at` for row `id`.
    fn touch(&self, id: i64, now: i64) -> Result<(), CacheError>;
}
