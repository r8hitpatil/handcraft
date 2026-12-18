//! Encrypted suggestion cache service.

use std::fmt::Write as _;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::action::AssistRequest;
use crate::constant::{MAX_SUGGESTIONS, TEMPLATE_VERSION};
use crate::secret_vault::{CACHE_MASTER_KEY_NAME, MASTER_KEY_LEN, SecretVault};

use super::crypto::{KEY_LEN, derive_enc_key, open, seal};
use super::error::CacheError;
use super::key::lookup_hash;
use super::store::{CacheStore, CacheUsage, NewCacheEntry};

/// Domain-separation prefix for deriving the cache lookup HMAC key.
const LOOKUP_KEY_DOMAIN: &[u8] = b"handcraft-lookup-v1";

/// Maximum number of characters included in [`CacheRow::preview_60`].
const PREVIEW_MAX_CHARS: usize = 60;

/// Decrypted summary row for displaying cached entries in the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheRow {
    /// Database row identifier.
    pub id: i64,
    /// Unix timestamp (seconds) when the entry was first created.
    pub created_at: i64,
    /// Writing action name (`fix`, `rewrite`, or `improve_prompt`).
    pub action: String,
    /// Model identifier that produced the cached suggestions.
    pub model_id: String,
    /// First 60 characters of the primary cached suggestion.
    pub preview_60: String,
    /// Whether this entry is marked for deletion.
    pub marked: bool,
}

/// Service interface for the encrypted local suggestion cache.
pub trait CacheService: Send + Sync {
    /// Looks up cached suggestions for `request` and `model_id`.
    ///
    /// On a hit, updates `hit_count` and `last_used_at` and returns the
    /// decrypted suggestions. If the stored row cannot be decrypted, deletes
    /// the row and returns `Ok(None)` (cache miss).
    fn lookup(
        &self,
        request: &AssistRequest,
        model_id: &str,
    ) -> Result<Option<Vec<String>>, CacheError>;

    /// Adds a suggestion for `request` and `model_id`.
    ///
    /// Merges with any existing suggestions, deduplicates, caps at
    /// [`MAX_SUGGESTIONS`], encrypts the payload, and upserts the row.
    fn add_suggestion(
        &self,
        request: &AssistRequest,
        model_id: &str,
        suggestion: &str,
    ) -> Result<(), CacheError>;

    /// Lists a page of cached entries with decrypted 60-character previews.
    ///
    /// Rows that cannot be decrypted are deleted and omitted from the result.
    fn list_page(&self, offset: u64, limit: u64) -> Result<Vec<CacheRow>, CacheError>;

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
}

#[derive(Clone, Zeroize, ZeroizeOnDrop)]
struct CacheKeys {
    lookup_key: [u8; KEY_LEN],
    enc_key: [u8; KEY_LEN],
}

/// Default [`CacheService`] backed by a [`CacheStore`] and [`SecretVault`].
pub struct DefaultCacheService {
    store: Arc<dyn CacheStore>,
    vault: Arc<dyn SecretVault>,
    keys: Mutex<Option<CacheKeys>>,
}

impl DefaultCacheService {
    /// Creates a new [`DefaultCacheService`] using `store` and `vault`.
    pub fn new(store: Arc<dyn CacheStore>, vault: Arc<dyn SecretVault>) -> Self {
        Self {
            store,
            vault,
            keys: Mutex::new(None),
        }
    }

    fn keys(&self) -> Result<CacheKeys, CacheError> {
        let mut guard = match self.keys.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(cached) = guard.as_ref() {
            return Ok(cached.clone());
        }

        let key_missing = self
            .vault
            .get(CACHE_MASTER_KEY_NAME)
            .map_err(|err| CacheError::Key(err.to_string()))?
            .is_none();
        if key_missing {
            // Rows sealed with the lost key can never be read again.
            tracing::warn!("cache master key missing; clearing cache and creating a new key");
            self.store.clear()?;
        }

        let mut master_key = self
            .vault
            .get_or_create_key()
            .map_err(|err| CacheError::Key(err.to_string()))?;
        let derived = CacheKeys {
            lookup_key: derive_lookup_key(&master_key),
            enc_key: derive_enc_key(&master_key),
        };
        master_key.zeroize();

        *guard = Some(derived.clone());
        Ok(derived)
    }
}

impl CacheService for DefaultCacheService {
    fn lookup(
        &self,
        request: &AssistRequest,
        model_id: &str,
    ) -> Result<Option<Vec<String>>, CacheError> {
        let keys = self.keys()?;
        let cache_key = compute_cache_key(&keys.lookup_key, request, model_id);

        let Some(row) = self.store.get(&cache_key)? else {
            return Ok(None);
        };

        let Ok(suggestions) = decrypt_suggestions(&keys.enc_key, &row.payload, &cache_key) else {
            tracing::warn!(
                entry_id = row.id,
                "cache entry could not be decrypted; deleting"
            );
            self.store.delete(row.id)?;
            return Ok(None);
        };

        self.store.touch(row.id, unix_now_secs())?;
        Ok(Some(suggestions))
    }

    fn add_suggestion(
        &self,
        request: &AssistRequest,
        model_id: &str,
        suggestion: &str,
    ) -> Result<(), CacheError> {
        let keys = self.keys()?;
        let cache_key = compute_cache_key(&keys.lookup_key, request, model_id);

        let mut suggestions = match self.store.get(&cache_key)? {
            Some(row) => match decrypt_suggestions(&keys.enc_key, &row.payload, &cache_key) {
                Ok(existing) => {
                    if existing.len() >= MAX_SUGGESTIONS || existing.iter().any(|s| s == suggestion)
                    {
                        return Ok(());
                    }
                    existing
                }
                Err(_) => Vec::new(),
            },
            None => Vec::new(),
        };

        suggestions.push(suggestion.to_owned());

        let plaintext = serde_json::to_vec(&suggestions)
            .map_err(|err| CacheError::Io(std::io::Error::other(err)))?;
        let blob = seal(&keys.enc_key, &plaintext, cache_key.as_bytes())
            .map_err(|err| CacheError::Io(std::io::Error::other(err)))?;

        let entry = NewCacheEntry {
            cache_key: &cache_key,
            action: request.action.as_str(),
            model_id,
            template_version: TEMPLATE_VERSION,
            payload: &blob,
            input_chars: u32::try_from(request.text.char_len()).unwrap_or(u32::MAX),
            now: unix_now_secs(),
        };
        self.store.upsert(&entry)?;
        Ok(())
    }

    fn list_page(&self, offset: u64, limit: u64) -> Result<Vec<CacheRow>, CacheError> {
        let rows = self.store.list_page(offset, limit)?;
        if rows.is_empty() {
            return Ok(Vec::new());
        }

        let keys = self.keys()?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let Ok(suggestions) = decrypt_suggestions(&keys.enc_key, &row.payload, &row.cache_key)
            else {
                tracing::warn!(
                    entry_id = row.id,
                    "cache entry could not be decrypted during listing; deleting"
                );
                self.store.delete(row.id)?;
                continue;
            };

            let preview = suggestions
                .first()
                .map(|s| make_preview_60(s))
                .unwrap_or_default();

            out.push(CacheRow {
                id: row.id,
                created_at: row.created_at,
                action: row.action,
                model_id: row.model_id,
                preview_60: preview,
                marked: row.marked,
            });
        }
        Ok(out)
    }

    fn delete(&self, id: i64) -> Result<bool, CacheError> {
        self.store.delete(id)
    }

    fn set_marked(&self, id: i64, marked: bool) -> Result<(), CacheError> {
        self.store.set_marked(id, marked)
    }

    fn delete_marked(&self) -> Result<u64, CacheError> {
        self.store.delete_marked()
    }

    fn clear(&self) -> Result<(), CacheError> {
        self.store.clear()
    }

    fn usage(&self) -> Result<CacheUsage, CacheError> {
        self.store.usage()
    }
}

fn derive_lookup_key(master_key: &[u8; MASTER_KEY_LEN]) -> [u8; KEY_LEN] {
    let mut hasher = Sha256::new();
    hasher.update(LOOKUP_KEY_DOMAIN);
    hasher.update(master_key);
    hasher.finalize().into()
}

fn compute_cache_key(
    lookup_key: &[u8; KEY_LEN],
    request: &AssistRequest,
    model_id: &str,
) -> String {
    let digest = lookup_hash(
        lookup_key,
        request.action,
        request.instruction.as_ref().map(|t| t.expose()),
        request.text.expose(),
        model_id,
        TEMPLATE_VERSION,
    );
    hex_encode(&digest)
}

fn decrypt_suggestions(
    enc_key: &[u8; KEY_LEN],
    blob: &[u8],
    cache_key: &str,
) -> Result<Vec<String>, ()> {
    let plaintext = open(enc_key, blob, cache_key.as_bytes()).map_err(|_| ())?;
    serde_json::from_slice::<Vec<String>>(&plaintext).map_err(|_| ())
}

fn make_preview_60(s: &str) -> String {
    let single_line: String = s
        .chars()
        .map(|c| if c == '\r' || c == '\n' { ' ' } else { c })
        .collect();
    let trimmed = single_line.trim();
    if trimmed.chars().count() <= PREVIEW_MAX_CHARS {
        return trimmed.to_owned();
    }
    let mut out: String = trimmed.chars().take(PREVIEW_MAX_CHARS - 1).collect();
    out.push('…');
    out
}

fn hex_encode(bytes: &[u8; 32]) -> String {
    let mut out = String::with_capacity(64);
    for b in bytes {
        // Intentionally ignore: writing to an in-memory String is infallible.
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn unix_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}
