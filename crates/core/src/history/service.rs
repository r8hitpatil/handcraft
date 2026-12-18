//! Encrypted fix history service.

use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::cache::CacheError;
use crate::cache::crypto::{KEY_LEN, derive_enc_key, open, seal};
use crate::secret_vault::{CACHE_MASTER_KEY_NAME, SecretVault};

use super::store::{HistorySource, HistoryStore, HistoryUsage, NewHistoryEntry};

/// Maximum number of characters included in history preview strings.
const PREVIEW_MAX_CHARS: usize = 60;

/// Serialized plaintext payload stored encrypted inside `fix_history.payload`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HistoryPayload {
    /// Original text before replacement.
    pub original: String,
    /// Fixed text after replacement.
    pub fixed: String,
}

/// Decrypted summary row for displaying fix history in the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryRow {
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
    /// First 60 characters of the original text.
    pub original_preview: String,
    /// First 60 characters of the fixed text.
    pub fixed_preview: String,
    /// Full decrypted original text.
    pub original: String,
    /// Full decrypted fixed text.
    pub fixed: String,
    /// Number of changed words.
    pub changed_words: u32,
    /// Whether this edit was reverted.
    pub reverted: bool,
    /// Whether this entry is marked for deletion.
    pub marked: bool,
}

/// Service interface for encrypted fix history.
pub trait HistoryService: Send + Sync {
    /// Encrypts and records a replacement, returning its row `id`.
    fn add(
        &self,
        source: HistorySource,
        process_name: &str,
        model_id: &str,
        original: &str,
        fixed: &str,
        changed_words: u32,
    ) -> Result<i64, CacheError>;

    /// Lists a page of decrypted history entries.
    fn list_page(&self, offset: u64, limit: u64) -> Result<Vec<HistoryRow>, CacheError>;

    /// Fetches and decrypts a single history entry by row `id`.
    fn get(&self, id: i64) -> Result<Option<HistoryRow>, CacheError>;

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

#[derive(Clone, Zeroize, ZeroizeOnDrop)]
struct HistoryKey {
    enc_key: [u8; KEY_LEN],
}

/// Default [`HistoryService`] backed by a [`HistoryStore`] and [`SecretVault`].
pub struct DefaultHistoryService {
    store: Arc<dyn HistoryStore>,
    vault: Arc<dyn SecretVault>,
    key: Mutex<Option<HistoryKey>>,
}

impl DefaultHistoryService {
    /// Creates a new [`DefaultHistoryService`] using `store` and `vault`.
    pub fn new(store: Arc<dyn HistoryStore>, vault: Arc<dyn SecretVault>) -> Self {
        Self {
            store,
            vault,
            key: Mutex::new(None),
        }
    }

    fn enc_key(&self) -> Result<[u8; KEY_LEN], CacheError> {
        let mut guard = match self.key.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(cached) = guard.as_ref() {
            return Ok(cached.enc_key);
        }

        let key_missing = self
            .vault
            .get(CACHE_MASTER_KEY_NAME)
            .map_err(|err| CacheError::Key(err.to_string()))?
            .is_none();
        if key_missing {
            tracing::warn!("vault master key missing; clearing history and creating a new key");
            self.store.clear()?;
        }

        let mut master_key = self
            .vault
            .get_or_create_key()
            .map_err(|err| CacheError::Key(err.to_string()))?;
        let enc_key = derive_enc_key(&master_key);
        master_key.zeroize();

        *guard = Some(HistoryKey { enc_key });
        Ok(enc_key)
    }
}

impl HistoryService for DefaultHistoryService {
    fn add(
        &self,
        source: HistorySource,
        process_name: &str,
        model_id: &str,
        original: &str,
        fixed: &str,
        changed_words: u32,
    ) -> Result<i64, CacheError> {
        let enc_key = self.enc_key()?;
        let now = unix_now_secs();
        let source_str = source.as_str();
        let payload = HistoryPayload {
            original: original.to_owned(),
            fixed: fixed.to_owned(),
        };
        let plaintext = serde_json::to_vec(&payload)
            .map_err(|err| CacheError::Io(std::io::Error::other(err)))?;
        let aad = format_aad(now, source_str, process_name, model_id);
        let blob = seal(&enc_key, &plaintext, aad.as_bytes())
            .map_err(|err| CacheError::Io(std::io::Error::other(err)))?;

        let entry = NewHistoryEntry {
            created_at: now,
            source: source_str,
            process_name,
            model_id,
            payload: &blob,
            changed_words,
        };
        self.store.add(&entry)
    }

    fn list_page(&self, offset: u64, limit: u64) -> Result<Vec<HistoryRow>, CacheError> {
        let rows = self.store.list_page(offset, limit)?;
        if rows.is_empty() {
            return Ok(Vec::new());
        }

        let enc_key = self.enc_key()?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let aad = format_aad(
                row.created_at,
                &row.source,
                &row.process_name,
                &row.model_id,
            );
            let Ok(payload) = decrypt_payload(row.id, &enc_key, &row.payload, aad.as_bytes())
            else {
                tracing::warn!(
                    entry_id = row.id,
                    "history entry could not be decrypted during listing; deleting"
                );
                self.store.delete(row.id)?;
                continue;
            };
            out.push(HistoryRow {
                id: row.id,
                created_at: row.created_at,
                source: row.source,
                process_name: row.process_name,
                model_id: row.model_id,
                original_preview: make_preview_60(&payload.original),
                fixed_preview: make_preview_60(&payload.fixed),
                original: payload.original,
                fixed: payload.fixed,
                changed_words: row.changed_words,
                reverted: row.reverted,
                marked: row.marked,
            });
        }
        Ok(out)
    }

    fn get(&self, id: i64) -> Result<Option<HistoryRow>, CacheError> {
        let Some(row) = self.store.get(id)? else {
            return Ok(None);
        };
        let enc_key = self.enc_key()?;
        let aad = format_aad(
            row.created_at,
            &row.source,
            &row.process_name,
            &row.model_id,
        );
        let Ok(payload) = decrypt_payload(row.id, &enc_key, &row.payload, aad.as_bytes()) else {
            self.store.delete(row.id)?;
            return Ok(None);
        };
        Ok(Some(HistoryRow {
            id: row.id,
            created_at: row.created_at,
            source: row.source,
            process_name: row.process_name,
            model_id: row.model_id,
            original_preview: make_preview_60(&payload.original),
            fixed_preview: make_preview_60(&payload.fixed),
            original: payload.original,
            fixed: payload.fixed,
            changed_words: row.changed_words,
            reverted: row.reverted,
            marked: row.marked,
        }))
    }

    fn delete(&self, id: i64) -> Result<bool, CacheError> {
        self.store.delete(id)
    }

    fn delete_marked(&self) -> Result<u64, CacheError> {
        self.store.delete_marked()
    }

    fn set_marked(&self, id: i64, marked: bool) -> Result<(), CacheError> {
        self.store.set_marked(id, marked)
    }

    fn set_reverted(&self, id: i64, reverted: bool) -> Result<(), CacheError> {
        self.store.set_reverted(id, reverted)
    }

    fn clear(&self) -> Result<(), CacheError> {
        self.store.clear()
    }

    fn usage(&self) -> Result<HistoryUsage, CacheError> {
        self.store.usage()
    }
}

fn format_aad(created_at: i64, source: &str, process_name: &str, model_id: &str) -> String {
    format!("history:{created_at}:{source}:{process_name}:{model_id}")
}

fn decrypt_payload(
    id: i64,
    enc_key: &[u8; KEY_LEN],
    blob: &[u8],
    aad: &[u8],
) -> Result<HistoryPayload, CacheError> {
    let plaintext = open(enc_key, blob, aad).map_err(|_| CacheError::Decrypt(id))?;
    serde_json::from_slice(&plaintext).map_err(|_| CacheError::Decrypt(id))
}

fn make_preview_60(text: &str) -> String {
    let collapsed: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let prefix: String = chars.by_ref().take(PREVIEW_MAX_CHARS).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

fn unix_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}
