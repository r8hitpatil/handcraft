//! SQLite-backed implementation of [`HistoryStore`].

use std::sync::Arc;

use rusqlite::{OptionalExtension, Row};

use crate::cache::CacheError;
use crate::db::Db;

use super::store::{HistoryEntryRow, HistoryStore, HistoryUsage, NewHistoryEntry};

/// [`HistoryStore`] implementation backed by SQLite via [`Db`].
#[derive(Debug, Clone)]
pub struct SqliteHistoryStore {
    db: Arc<Db>,
}

impl SqliteHistoryStore {
    /// Creates a new [`SqliteHistoryStore`] sharing `db`.
    pub fn new(db: Arc<Db>) -> Self {
        Self { db }
    }
}

impl HistoryStore for SqliteHistoryStore {
    fn add(&self, entry: &NewHistoryEntry<'_>) -> Result<i64, CacheError> {
        self.db.with_conn(|conn| {
            let id: i64 = conn.query_row(
                "
                INSERT INTO fix_history (
                    created_at, source, process_name, model_id,
                    payload, changed_words, reverted, marked
                )
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, 0)
                RETURNING id;
                ",
                rusqlite::params![
                    entry.created_at,
                    entry.source,
                    entry.process_name,
                    entry.model_id,
                    entry.payload,
                    entry.changed_words,
                ],
                |row| row.get(0),
            )?;
            Ok(id)
        })
    }

    fn list_page(&self, offset: u64, limit: u64) -> Result<Vec<HistoryEntryRow>, CacheError> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let offset = i64::try_from(offset).unwrap_or(i64::MAX);
        self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "
                SELECT id, created_at, source, process_name, model_id,
                       payload, changed_words, reverted, marked
                FROM fix_history
                ORDER BY created_at DESC, id DESC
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

    fn get(&self, id: i64) -> Result<Option<HistoryEntryRow>, CacheError> {
        self.db.with_conn(|conn| {
            conn.query_row(
                "
                SELECT id, created_at, source, process_name, model_id,
                       payload, changed_words, reverted, marked
                FROM fix_history
                WHERE id = ?1;
                ",
                [id],
                map_row,
            )
            .optional()
            .map_err(CacheError::from)
        })
    }

    fn delete(&self, id: i64) -> Result<bool, CacheError> {
        self.db.with_conn(|conn| {
            let changed = conn.execute("DELETE FROM fix_history WHERE id = ?1;", [id])?;
            Ok(changed > 0)
        })
    }

    fn delete_marked(&self) -> Result<u64, CacheError> {
        self.db.with_conn(|conn| {
            let changed = conn.execute("DELETE FROM fix_history WHERE marked = 1;", [])?;
            Ok(u64::try_from(changed).unwrap_or(0))
        })
    }

    fn set_marked(&self, id: i64, marked: bool) -> Result<(), CacheError> {
        let val = i64::from(marked);
        self.db.with_conn(|conn| {
            conn.execute(
                "UPDATE fix_history SET marked = ?2 WHERE id = ?1;",
                rusqlite::params![id, val],
            )?;
            Ok(())
        })
    }

    fn set_reverted(&self, id: i64, reverted: bool) -> Result<(), CacheError> {
        let val = i64::from(reverted);
        self.db.with_conn(|conn| {
            conn.execute(
                "UPDATE fix_history SET reverted = ?2 WHERE id = ?1;",
                rusqlite::params![id, val],
            )?;
            Ok(())
        })
    }

    fn clear(&self) -> Result<(), CacheError> {
        self.db.with_conn(|conn| {
            conn.execute("DELETE FROM fix_history;", [])?;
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

    fn usage(&self) -> Result<HistoryUsage, CacheError> {
        self.db.with_conn(|conn| {
            let (count, bytes): (i64, i64) = conn.query_row(
                "SELECT COUNT(*), COALESCE(SUM(length(payload)), 0) FROM fix_history;",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            Ok(HistoryUsage {
                entry_count: u64::try_from(count).unwrap_or(0),
                payload_bytes: u64::try_from(bytes).unwrap_or(0),
            })
        })
    }
}

fn map_row(row: &Row<'_>) -> rusqlite::Result<HistoryEntryRow> {
    let changed_words: i64 = row.get(6)?;
    let reverted: i64 = row.get(7)?;
    let marked: i64 = row.get(8)?;
    Ok(HistoryEntryRow {
        id: row.get(0)?,
        created_at: row.get(1)?,
        source: row.get(2)?,
        process_name: row.get(3)?,
        model_id: row.get(4)?,
        payload: row.get(5)?,
        changed_words: u32::try_from(changed_words).unwrap_or(0),
        reverted: reverted != 0,
        marked: marked != 0,
    })
}
