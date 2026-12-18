//! SQLite-backed implementation of [`CacheStore`].

use std::path::Path;
use std::sync::Arc;

use rusqlite::{OptionalExtension, Row};

use crate::db::{Db, append_suffix};

use super::error::CacheError;
use super::store::{CacheEntryRow, CacheStore, CacheUsage, NewCacheEntry};

/// [`CacheStore`] implementation backed by SQLite via [`Db`].
#[derive(Debug, Clone)]
pub struct SqliteCacheStore {
    db: Arc<Db>,
}

impl SqliteCacheStore {
    /// Creates a new [`SqliteCacheStore`] sharing `db`.
    pub fn new(db: Arc<Db>) -> Self {
        Self { db }
    }
}

impl CacheStore for SqliteCacheStore {
    fn get(&self, cache_key: &str) -> Result<Option<CacheEntryRow>, CacheError> {
        self.db.with_conn(|conn| {
            conn.query_row(
                "
                SELECT id, cache_key, action, model_id, template_version,
                       payload, input_chars, hit_count, created_at, last_used_at, marked
                FROM cache_entry
                WHERE cache_key = ?1;
                ",
                [cache_key],
                map_row,
            )
            .optional()
            .map_err(CacheError::from)
        })
    }

    fn upsert(&self, entry: &NewCacheEntry<'_>) -> Result<i64, CacheError> {
        self.db.with_conn(|conn| {
            let id: i64 = conn.query_row(
                "
                INSERT INTO cache_entry (
                    cache_key, action, model_id, template_version,
                    payload, input_chars, hit_count, created_at, last_used_at
                )
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7, ?7)
                ON CONFLICT(cache_key) DO UPDATE SET
                    action = excluded.action,
                    model_id = excluded.model_id,
                    template_version = excluded.template_version,
                    payload = excluded.payload,
                    input_chars = excluded.input_chars,
                    last_used_at = excluded.last_used_at
                RETURNING id;
                ",
                rusqlite::params![
                    entry.cache_key,
                    entry.action,
                    entry.model_id,
                    entry.template_version,
                    entry.payload,
                    entry.input_chars,
                    entry.now,
                ],
                |row| row.get(0),
            )?;
            Ok(id)
        })
    }

    fn list_page(&self, offset: u64, limit: u64) -> Result<Vec<CacheEntryRow>, CacheError> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let offset = i64::try_from(offset).unwrap_or(i64::MAX);
        self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "
                SELECT id, cache_key, action, model_id, template_version,
                       payload, input_chars, hit_count, created_at, last_used_at, marked
                FROM cache_entry
                ORDER BY last_used_at DESC, id DESC
                LIMIT ?1 OFFSET ?2;
                ",
            )?;
            let rows = stmt.query_map(rusqlite::params![limit, offset], map_row)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    fn delete(&self, id: i64) -> Result<bool, CacheError> {
        self.db.with_conn(|conn| {
            let changed = conn.execute("DELETE FROM cache_entry WHERE id = ?1;", [id])?;
            Ok(changed > 0)
        })
    }

    fn set_marked(&self, id: i64, marked: bool) -> Result<(), CacheError> {
        let val = i64::from(marked);
        self.db.with_conn(|conn| {
            conn.execute(
                "UPDATE cache_entry SET marked = ?2 WHERE id = ?1;",
                rusqlite::params![id, val],
            )?;
            Ok(())
        })
    }

    fn delete_marked(&self) -> Result<u64, CacheError> {
        self.db.with_conn(|conn| {
            let changed = conn.execute("DELETE FROM cache_entry WHERE marked = 1;", [])?;
            Ok(u64::try_from(changed).unwrap_or(0))
        })
    }

    fn clear(&self) -> Result<(), CacheError> {
        self.db.with_conn(|conn| {
            conn.execute("DELETE FROM cache_entry;", [])?;
            conn.execute_batch(
                "
                PRAGMA wal_checkpoint(TRUNCATE);
                VACUUM;
                PRAGMA wal_checkpoint(TRUNCATE);
                ",
            )?;
            Ok(())
        })
    }

    fn usage(&self) -> Result<CacheUsage, CacheError> {
        let entry_count: u64 = self.db.with_conn(|conn| {
            let count: i64 =
                conn.query_row("SELECT COUNT(*) FROM cache_entry;", [], |row| row.get(0))?;
            Ok::<_, CacheError>(u64::try_from(count).unwrap_or(0))
        })?;

        let (db_bytes, wal_bytes) = match self.db.path() {
            Some(path) => {
                let db_len = file_len_or_zero(path)?;
                let wal_len = file_len_or_zero(&append_suffix(path, "-wal"))?;
                (db_len, wal_len)
            }
            None => (0, 0),
        };

        Ok(CacheUsage {
            entry_count,
            db_bytes,
            wal_bytes,
            total_bytes: db_bytes.saturating_add(wal_bytes),
        })
    }

    fn warm_index(&self) -> Result<usize, CacheError> {
        self.db.with_conn(|conn| {
            let count: i64 =
                conn.query_row("SELECT COUNT(cache_key) FROM cache_entry;", [], |row| {
                    row.get(0)
                })?;
            Ok(usize::try_from(count).unwrap_or(usize::MAX))
        })
    }

    fn touch(&self, id: i64, now: i64) -> Result<(), CacheError> {
        self.db.with_conn(|conn| {
            conn.execute(
                "
                UPDATE cache_entry
                SET hit_count = hit_count + 1,
                    last_used_at = ?2
                WHERE id = ?1;
                ",
                rusqlite::params![id, now],
            )?;
            Ok(())
        })
    }
}

fn map_row(row: &Row<'_>) -> rusqlite::Result<CacheEntryRow> {
    let template_version: i64 = row.get(4)?;
    let input_chars: i64 = row.get(6)?;
    let hit_count: i64 = row.get(7)?;
    let marked: i64 = row.get(10)?;
    Ok(CacheEntryRow {
        id: row.get(0)?,
        cache_key: row.get(1)?,
        action: row.get(2)?,
        model_id: row.get(3)?,
        template_version: u32::try_from(template_version).unwrap_or(0),
        payload: row.get(5)?,
        input_chars: u32::try_from(input_chars).unwrap_or(0),
        hit_count: u64::try_from(hit_count).unwrap_or(0),
        created_at: row.get(8)?,
        last_used_at: row.get(9)?,
        marked: marked != 0,
    })
}

fn file_len_or_zero(path: &Path) -> Result<u64, std::io::Error> {
    match std::fs::metadata(path) {
        Ok(meta) => Ok(meta.len()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::temp_dir;

    fn sample_entry<'a>(key: &'a str, payload: &'a [u8], now: i64) -> NewCacheEntry<'a> {
        NewCacheEntry {
            cache_key: key,
            action: "fix",
            model_id: "qwen2.5-1.5b",
            template_version: 3,
            payload,
            input_chars: 42,
            now,
        }
    }

    #[test]
    fn upsert_then_get() {
        let db = Arc::new(Db::open_in_memory().expect("open in-memory db"));
        let store = SqliteCacheStore::new(db);

        let id = store
            .upsert(&sample_entry("key-1", b"encrypted-a", 1_000))
            .expect("upsert");
        assert!(id > 0);

        let row = store
            .get("key-1")
            .expect("get")
            .expect("entry should exist");
        assert_eq!(row.id, id);
        assert_eq!(row.cache_key, "key-1");
        assert_eq!(row.action, "fix");
        assert_eq!(row.model_id, "qwen2.5-1.5b");
        assert_eq!(row.template_version, 3);
        assert_eq!(row.payload, b"encrypted-a");
        assert_eq!(row.input_chars, 42);
        assert_eq!(row.hit_count, 0);
        assert_eq!(row.created_at, 1_000);
        assert_eq!(row.last_used_at, 1_000);

        store.touch(id, 2_000).expect("touch");
        let touched = store.get("key-1").expect("get").expect("exists");
        assert_eq!(touched.hit_count, 1);
        assert_eq!(touched.last_used_at, 2_000);

        assert!(store.get("missing").expect("get missing").is_none());
    }

    #[test]
    fn upsert_replaces_payload() {
        let db = Arc::new(Db::open_in_memory().expect("open in-memory db"));
        let store = SqliteCacheStore::new(db);

        let id1 = store
            .upsert(&sample_entry("key-1", b"first", 100))
            .expect("first upsert");
        let id2 = store
            .upsert(&sample_entry("key-1", b"second", 200))
            .expect("second upsert");

        assert_eq!(id1, id2);
        let row = store.get("key-1").expect("get").expect("exists");
        assert_eq!(row.payload, b"second");
        assert_eq!(row.created_at, 100);
        assert_eq!(row.last_used_at, 200);
        assert_eq!(store.list_page(0, 10).expect("list").len(), 1);
    }

    #[test]
    fn delete_returns_false_for_missing() {
        let db = Arc::new(Db::open_in_memory().expect("open in-memory db"));
        let store = SqliteCacheStore::new(db);

        assert!(!store.delete(999).expect("delete missing"));

        let id = store
            .upsert(&sample_entry("key-1", b"payload", 100))
            .expect("upsert");
        assert!(store.delete(id).expect("delete existing"));
        assert!(!store.delete(id).expect("delete again"));
    }

    #[test]
    fn clear_empties_and_shrinks_file() {
        let dir = temp_dir("cache-clear");
        let db_path = dir.join("handcraft.db");
        let db = Arc::new(Db::open(&db_path).expect("open db"));
        let store = SqliteCacheStore::new(db);

        let big_payload = vec![0xAB; 4096];
        for i in 0..100 {
            let key = format!("key-{i}");
            store
                .upsert(&sample_entry(&key, &big_payload, 1_000 + i))
                .expect("upsert");
        }

        let before = store.usage().expect("usage before clear");
        assert_eq!(before.entry_count, 100);
        assert!(before.total_bytes > 100_000);

        store.clear().expect("clear");

        let after = store.usage().expect("usage after clear");
        assert_eq!(after.entry_count, 0);
        assert!(
            after.total_bytes < before.total_bytes,
            "expected total_bytes ({}) < before ({})",
            after.total_bytes,
            before.total_bytes
        );

        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn usage_counts_wal() {
        let dir = temp_dir("cache-wal");
        let db_path = dir.join("handcraft.db");
        let db = Arc::new(Db::open(&db_path).expect("open db"));
        let store = SqliteCacheStore::new(db);

        let payload = vec![0xCD; 2048];
        for i in 0..20 {
            let key = format!("wal-key-{i}");
            store
                .upsert(&sample_entry(&key, &payload, 500 + i))
                .expect("upsert");
        }

        let usage = store.usage().expect("usage");
        assert_eq!(usage.entry_count, 20);
        assert!(usage.db_bytes > 0);
        assert!(usage.wal_bytes > 0, "expected non-zero WAL bytes");
        assert_eq!(usage.total_bytes, usage.db_bytes + usage.wal_bytes);

        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn warm_index_counts_rows() {
        let db = Arc::new(Db::open_in_memory().expect("open in-memory db"));
        let store = SqliteCacheStore::new(db);

        assert_eq!(store.warm_index().expect("warm empty"), 0);

        for i in 0..3 {
            let key = format!("warm-{i}");
            store
                .upsert(&sample_entry(&key, b"payload", 100 + i))
                .expect("upsert");
        }

        assert_eq!(store.warm_index().expect("warm populated"), 3);
    }
}
