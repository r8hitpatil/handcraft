//! Automatic and manual storage cleanup for `cache_entry` and `fix_history`.

use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::OptionalExtension;

use crate::db::{Db, DbError};

/// Options controlling a storage cleanup pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CleanOptions {
    /// Whether automatic over-limit deletion is enabled.
    pub auto_clean: bool,
    /// Combined logical payload limit in bytes (e.g. `30 * 1024 * 1024`).
    pub limit_bytes: u64,
    /// When `true`, never delete unmarked rows even if storage stays over `limit_bytes`.
    pub only_marked: bool,
    /// Delete `fix_history` rows older than this many days (`0` = never).
    pub history_max_days: u16,
}

/// Summary of a storage cleanup run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CleanReport {
    /// Total number of rows deleted across both tables.
    pub deleted_rows: u64,
    /// Total logical payload bytes removed.
    pub deleted_bytes: u64,
    /// Remaining logical payload bytes across both tables.
    pub remaining_bytes: u64,
    /// Whether `VACUUM` ran after deleting more than 1 MiB.
    pub vacuumed: bool,
    /// `true` when `only_marked` is enabled and unmarked rows still keep total size over limit.
    pub over_limit_unmarked_only: bool,
}

/// Returns `(cache_payload_bytes, history_payload_bytes)`.
pub fn logical_storage_bytes(db: &Db) -> Result<(u64, u64), DbError> {
    db.with_conn(|conn| {
        let cache_b: i64 = conn.query_row(
            "SELECT COALESCE(SUM(length(payload)), 0) FROM cache_entry;",
            [],
            |r| r.get(0),
        )?;
        let hist_b: i64 = conn.query_row(
            "SELECT COALESCE(SUM(length(payload)), 0) FROM fix_history;",
            [],
            |r| r.get(0),
        )?;
        Ok((
            u64::try_from(cache_b).unwrap_or(0),
            u64::try_from(hist_b).unwrap_or(0),
        ))
    })
}

/// Runs one storage cleanup pass against `db`.
pub fn clean_storage(db: &Db, opts: CleanOptions) -> Result<CleanReport, DbError> {
    clean_storage_at(db, opts, unix_now_secs())
}

fn clean_storage_at(db: &Db, opts: CleanOptions, now_secs: i64) -> Result<CleanReport, DbError> {
    let mut deleted_rows: u64 = 0;
    let mut deleted_bytes: u64 = 0;

    // 1. Prune history older than history_max_days.
    if opts.history_max_days > 0 {
        let max_age_secs = i64::from(opts.history_max_days).saturating_mul(86_400);
        let cutoff = now_secs.saturating_sub(max_age_secs);
        let (rows, bytes) = db.with_conn(|conn| {
            let bytes: i64 = conn.query_row(
                "SELECT COALESCE(SUM(length(payload)), 0) FROM fix_history WHERE created_at < ?1;",
                [cutoff],
                |r| r.get(0),
            )?;
            let changed =
                conn.execute("DELETE FROM fix_history WHERE created_at < ?1;", [cutoff])?;
            Ok::<_, DbError>((
                u64::try_from(changed).unwrap_or(0),
                u64::try_from(bytes).unwrap_or(0),
            ))
        })?;
        deleted_rows += rows;
        deleted_bytes += bytes;
    }

    let (cache_b, hist_b) = logical_storage_bytes(db)?;
    let mut current_bytes = cache_b.saturating_add(hist_b);

    // 2. Enforce combined limit.
    if opts.auto_clean && current_bytes > opts.limit_bytes {
        // 2a. Marked items first (both tables).
        let (m_rows, m_bytes) = db.with_conn(|conn| {
            let cb: i64 = conn.query_row(
                "SELECT COALESCE(SUM(length(payload)), 0) FROM cache_entry WHERE marked = 1;",
                [],
                |r| r.get(0),
            )?;
            let hb: i64 = conn.query_row(
                "SELECT COALESCE(SUM(length(payload)), 0) FROM fix_history WHERE marked = 1;",
                [],
                |r| r.get(0),
            )?;
            let cr = conn.execute("DELETE FROM cache_entry WHERE marked = 1;", [])?;
            let hr = conn.execute("DELETE FROM fix_history WHERE marked = 1;", [])?;
            Ok::<_, DbError>((
                u64::try_from(cr + hr).unwrap_or(0),
                u64::try_from(cb + hb).unwrap_or(0),
            ))
        })?;
        deleted_rows += m_rows;
        deleted_bytes += m_bytes;
        current_bytes = current_bytes.saturating_sub(m_bytes);

        // 2b. Unless only_marked, prune oldest rows in batches of 50 until <= 80% of limit.
        let target_bytes = opts.limit_bytes.saturating_mul(80) / 100;
        if !opts.only_marked {
            while current_bytes > target_bytes {
                let (b_rows, b_bytes) = db.with_conn(|conn| {
                    let oldest_cache: Option<i64> = conn
                        .query_row(
                            "SELECT last_used_at FROM cache_entry ORDER BY last_used_at ASC, id ASC LIMIT 1;",
                            [],
                            |r| r.get(0),
                        )
                        .optional()?;
                    let oldest_hist: Option<i64> = conn
                        .query_row(
                            "SELECT created_at FROM fix_history ORDER BY created_at ASC, id ASC LIMIT 1;",
                            [],
                            |r| r.get(0),
                        )
                        .optional()?;

                    let prune_cache = match (oldest_cache, oldest_hist) {
                        (Some(c), Some(h)) => c <= h,
                        (Some(_), None) => true,
                        (None, Some(_)) => false,
                        (None, None) => return Ok::<_, DbError>((0u64, 0u64)),
                    };

                    if prune_cache {
                        let bytes: i64 = conn.query_row(
                            "SELECT COALESCE(SUM(length(payload)), 0) FROM cache_entry WHERE id IN (SELECT id FROM cache_entry ORDER BY last_used_at ASC, id ASC LIMIT 50);",
                            [],
                            |r| r.get(0),
                        )?;
                        let rows = conn.execute(
                            "DELETE FROM cache_entry WHERE id IN (SELECT id FROM cache_entry ORDER BY last_used_at ASC, id ASC LIMIT 50);",
                            [],
                        )?;
                        Ok((
                            u64::try_from(rows).unwrap_or(0),
                            u64::try_from(bytes).unwrap_or(0),
                        ))
                    } else {
                        let bytes: i64 = conn.query_row(
                            "SELECT COALESCE(SUM(length(payload)), 0) FROM fix_history WHERE id IN (SELECT id FROM fix_history ORDER BY created_at ASC, id ASC LIMIT 50);",
                            [],
                            |r| r.get(0),
                        )?;
                        let rows = conn.execute(
                            "DELETE FROM fix_history WHERE id IN (SELECT id FROM fix_history ORDER BY created_at ASC, id ASC LIMIT 50);",
                            [],
                        )?;
                        Ok((
                            u64::try_from(rows).unwrap_or(0),
                            u64::try_from(bytes).unwrap_or(0),
                        ))
                    }
                })?;

                if b_rows == 0 {
                    break;
                }
                deleted_rows += b_rows;
                deleted_bytes += b_bytes;
                current_bytes = current_bytes.saturating_sub(b_bytes);
            }
        }
    }

    // 3. Reclaim disk space when > 1 MiB was removed.
    let mut vacuumed = false;
    if deleted_bytes > 1_048_576 {
        db.with_conn(|conn| {
            conn.execute_batch(
                "
                PRAGMA wal_checkpoint(TRUNCATE);
                VACUUM;
                PRAGMA wal_checkpoint(TRUNCATE);
                ",
            )?;
            Ok::<_, DbError>(())
        })?;
        vacuumed = true;
    }

    let (c_after, h_after) = logical_storage_bytes(db)?;
    let remaining_bytes = c_after.saturating_add(h_after);
    let over_limit_unmarked_only =
        opts.auto_clean && opts.only_marked && remaining_bytes > opts.limit_bytes;

    tracing::info!(
        deleted_rows,
        deleted_bytes,
        remaining_bytes,
        vacuumed,
        "storage cleanup complete"
    );

    Ok(CleanReport {
        deleted_rows,
        deleted_bytes,
        remaining_bytes,
        vacuumed,
        over_limit_unmarked_only,
    })
}

fn unix_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::temp_dir;

    fn seed_cache(db: &Db, idx: i64, ts: i64, payload_len: usize, marked: bool) {
        let payload = vec![b'x'; payload_len];
        let key = format!("k-{idx}");
        let m = i64::from(marked);
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO cache_entry (cache_key, action, model_id, template_version, payload, input_chars, hit_count, created_at, last_used_at, marked)
                 VALUES (?1, 'fix', 'm', 1, ?2, 10, 0, ?3, ?3, ?4);",
                rusqlite::params![key, payload, ts, m],
            )?;
            Ok::<_, DbError>(())
        })
        .expect("seed cache");
    }

    fn seed_history(db: &Db, ts: i64, payload_len: usize, marked: bool) {
        let payload = vec![b'y'; payload_len];
        let m = i64::from(marked);
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO fix_history (created_at, source, process_name, model_id, payload, changed_words, reverted, marked)
                 VALUES (?1, 'auto', 'notepad.exe', 'm', ?2, 1, 0, ?3);",
                rusqlite::params![ts, payload, m],
            )?;
            Ok::<_, DbError>(())
        })
        .expect("seed history");
    }

    #[test]
    fn cleans_below_80_percent_and_deletes_marked_first() {
        let dir = temp_dir("cleaner-limit");
        let db = Db::open(dir.join("handcraft.db")).expect("open db");
        let limit = 1_048_576u64; // 1 MB test limit

        // 1.3 MB total: 10 x 100 KB unmarked + 3 x 100 KB marked (even newer timestamps)
        for i in 0..10 {
            seed_cache(&db, i, 1_000 + i, 100_000, false);
        }
        for i in 0..3 {
            seed_history(&db, 5_000 + i, 100_000, true);
        }

        let report = clean_storage_at(
            &db,
            CleanOptions {
                auto_clean: true,
                limit_bytes: limit,
                only_marked: false,
                history_max_days: 0,
            },
            10_000,
        )
        .expect("clean");

        assert!(report.remaining_bytes <= limit * 80 / 100);
        // All marked history rows were removed first, leaving 0 marked rows.
        let marked_left: i64 = db
            .with_conn(|c| {
                c.query_row(
                    "SELECT COUNT(*) FROM fix_history WHERE marked = 1;",
                    [],
                    |r| r.get(0),
                )
            })
            .expect("count");
        assert_eq!(marked_left, 0);

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_marked_mode_never_deletes_unmarked_rows() {
        let dir = temp_dir("cleaner-marked-only");
        let db = Db::open(dir.join("handcraft.db")).expect("open db");
        let limit = 1_048_576u64;

        for i in 0..12 {
            seed_cache(&db, i, 1_000 + i, 100_000, false);
        }
        seed_history(&db, 2_000, 100_000, true);

        let report = clean_storage_at(
            &db,
            CleanOptions {
                auto_clean: true,
                limit_bytes: limit,
                only_marked: true,
                history_max_days: 0,
            },
            10_000,
        )
        .expect("clean");

        assert!(report.over_limit_unmarked_only);
        let unmarked_left: i64 = db
            .with_conn(|c| c.query_row("SELECT COUNT(*) FROM cache_entry;", [], |r| r.get(0)))
            .expect("count");
        assert_eq!(unmarked_left, 12);

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
