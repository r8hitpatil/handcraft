//! SQLite database connection, pragmas, schema migrations, and corruption recovery.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::Connection;
use thiserror::Error;

/// Current SQLite schema version (`PRAGMA user_version`).
pub const SCHEMA_VERSION: u32 = 2;

/// Errors raised while opening, checking, or migrating the SQLite database.
#[derive(Debug, Error)]
pub enum DbError {
    /// SQLite returned an error.
    #[error("Database error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    /// Filesystem I/O error while preparing or recovering the database file.
    #[error("Database file error: {0}")]
    Io(#[from] std::io::Error),

    /// Database integrity check failed and could not be recovered.
    #[error("Database integrity check failed: {0}")]
    Corrupt(String),

    /// Database file was created by a newer schema version than this build supports.
    #[error("Unsupported database schema version {found} (max supported: {supported}).")]
    UnsupportedVersion {
        /// Schema version found in the database file.
        found: u32,
        /// Highest schema version supported by this build.
        supported: u32,
    },
}

/// Thread-safe handle to a single SQLite connection.
pub struct Db {
    conn: Mutex<Connection>,
    path: Option<PathBuf>,
}

impl std::fmt::Debug for Db {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Db").field("path", &self.path).finish()
    }
}

impl Db {
    /// Opens (or creates) a file-backed SQLite database at `path`.
    ///
    /// Applies WAL/safety pragmas, runs `PRAGMA quick_check` (renaming a
    /// corrupt file to `<path>.corrupt.<timestamp>` and recreating a fresh
    /// database), and runs any pending schema migrations.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, DbError> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }

        let existed = path.exists();
        let conn = match open_and_check(&path) {
            Ok(conn) => conn,
            Err(err) if existed => {
                tracing::warn!(
                    path = %path.display(),
                    error = %err,
                    "database failed open or quick_check; quarantining corrupt file"
                );
                quarantine_corrupt_file(&path)?;
                open_and_check(&path)?
            }
            Err(err) => return Err(err),
        };

        migrate(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
            path: Some(path),
        })
    }

    /// Opens an in-memory SQLite database with pragmas and schema v1 applied.
    pub fn open_in_memory() -> Result<Self, DbError> {
        let conn = Connection::open_in_memory()?;
        apply_pragmas(&conn)?;
        migrate(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
            path: None,
        })
    }

    /// Returns the filesystem path of this database, or `None` for in-memory databases.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Executes `f` with exclusive access to the underlying [`Connection`].
    ///
    /// Recovers from a poisoned mutex rather than panicking.
    pub fn with_conn<F, T, E>(&self, f: F) -> Result<T, E>
    where
        F: FnOnce(&mut Connection) -> Result<T, E>,
    {
        let mut guard = match self.conn.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        f(&mut guard)
    }
}

fn open_and_check(path: &Path) -> Result<Connection, DbError> {
    let conn = Connection::open(path)?;
    apply_pragmas(&conn)?;
    verify_quick_check(&conn)?;
    Ok(conn)
}

fn apply_pragmas(conn: &Connection) -> Result<(), rusqlite::Error> {
    conn.execute_batch(
        "
        PRAGMA journal_mode = WAL;
        PRAGMA synchronous = NORMAL;
        PRAGMA busy_timeout = 5000;
        PRAGMA foreign_keys = ON;
        ",
    )
}

fn verify_quick_check(conn: &Connection) -> Result<(), DbError> {
    let mut stmt = conn.prepare("PRAGMA quick_check;")?;
    let mut rows = stmt.query([])?;
    let mut messages = Vec::new();
    while let Some(row) = rows.next()? {
        let msg: String = row.get(0)?;
        messages.push(msg);
    }

    if messages.len() == 1 && messages[0].eq_ignore_ascii_case("ok") {
        Ok(())
    } else {
        Err(DbError::Corrupt(messages.join("; ")))
    }
}

fn quarantine_corrupt_file(path: &Path) -> Result<(), std::io::Error> {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let mut quarantine = append_suffix(path, &format!(".corrupt.{ts}"));
    if quarantine.exists() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        quarantine = append_suffix(path, &format!(".corrupt.{ts}.{nanos}"));
    }

    std::fs::rename(path, &quarantine)?;

    // Remove stale WAL/SHM sidecars so SQLite does not replay them onto the fresh DB.
    for suffix in ["-wal", "-shm"] {
        let sidecar = append_suffix(path, suffix);
        if sidecar.exists() {
            // Intentionally ignore: sidecar cleanup is best-effort after main file rename.
            let _ = std::fs::remove_file(sidecar);
        }
    }

    Ok(())
}

pub(crate) fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os: OsString = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn migrate(conn: &Connection) -> Result<(), DbError> {
    let version: u32 = conn.query_row("PRAGMA user_version;", [], |row| row.get(0))?;
    if version > SCHEMA_VERSION {
        return Err(DbError::UnsupportedVersion {
            found: version,
            supported: SCHEMA_VERSION,
        });
    }

    if version < 1 {
        conn.execute_batch(SCHEMA_V1)?;
    }

    if version < 2 {
        conn.execute_batch(SCHEMA_V2)?;
    }

    Ok(())
}

const SCHEMA_V1: &str = "
BEGIN;

CREATE TABLE IF NOT EXISTS cache_entry (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    cache_key TEXT NOT NULL UNIQUE,
    action TEXT NOT NULL CHECK (action IN ('fix', 'rewrite', 'improve_prompt')),
    model_id TEXT NOT NULL,
    template_version INTEGER NOT NULL,
    payload BLOB NOT NULL,
    input_chars INTEGER NOT NULL DEFAULT 0,
    hit_count INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    last_used_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_cache_entry_last_used
    ON cache_entry(last_used_at);

CREATE INDEX IF NOT EXISTS idx_cache_entry_created_at
    ON cache_entry(created_at);

CREATE TABLE IF NOT EXISTS setting (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS installed_model (
    model_id TEXT PRIMARY KEY,
    file_path TEXT NOT NULL,
    sha256 TEXT NOT NULL,
    size_bytes INTEGER NOT NULL,
    installed_at INTEGER NOT NULL,
    is_active INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS download_job (
    model_id TEXT PRIMARY KEY,
    url TEXT NOT NULL,
    part_path TEXT NOT NULL,
    total_bytes INTEGER NOT NULL,
    downloaded_bytes INTEGER NOT NULL DEFAULT 0,
    status TEXT NOT NULL CHECK (status IN ('pending', 'downloading', 'paused', 'verifying', 'completed', 'failed')),
    error_message TEXT,
    updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS hardware_profile (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    ram_total_mb INTEGER NOT NULL,
    cpu_cores INTEGER NOT NULL,
    has_avx2 INTEGER NOT NULL,
    mem_bandwidth_gbps REAL NOT NULL,
    measured_at INTEGER NOT NULL
);

PRAGMA user_version = 1;

COMMIT;
";

const SCHEMA_V2: &str = "
BEGIN;

CREATE TABLE IF NOT EXISTS fix_history (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    created_at INTEGER NOT NULL,
    source TEXT NOT NULL CHECK (source IN ('auto','manual')),
    process_name TEXT NOT NULL,
    model_id TEXT NOT NULL,
    payload BLOB NOT NULL,
    changed_words INTEGER NOT NULL,
    reverted INTEGER NOT NULL DEFAULT 0,
    marked INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX IF NOT EXISTS idx_fix_history_created
    ON fix_history(created_at);

ALTER TABLE cache_entry ADD COLUMN marked INTEGER NOT NULL DEFAULT 0;

PRAGMA user_version = 2;

COMMIT;
";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::temp_dir;

    #[test]
    fn migration_sets_user_version_2() {
        let dir = temp_dir("db-migrate");
        let db_path = dir.join("handcraft.db");
        let db = Db::open(&db_path).expect("open db");

        let version: u32 = db
            .with_conn(|conn| conn.query_row("PRAGMA user_version;", [], |row| row.get(0)))
            .expect("query user_version");
        assert_eq!(version, 2);

        let expected_tables = [
            "cache_entry",
            "setting",
            "installed_model",
            "download_job",
            "hardware_profile",
            "fix_history",
        ];
        for table in expected_tables {
            let exists: bool = db
                .with_conn(|conn| {
                    conn.query_row(
                        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1);",
                        [table],
                        |row| row.get(0),
                    )
                })
                .expect("query sqlite_master");
            assert!(exists, "missing table {table}");
        }

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_db_is_renamed_and_recreated() {
        let dir = temp_dir("db-corrupt");
        let db_path = dir.join("handcraft.db");
        std::fs::write(&db_path, b"this is definitely not a valid sqlite file")
            .expect("seed corrupt");

        let db = Db::open(&db_path).expect("recreate after corrupt");
        let version: u32 = db
            .with_conn(|conn| conn.query_row("PRAGMA user_version;", [], |row| row.get(0)))
            .expect("query user_version");
        assert_eq!(version, 2);

        let corrupt_files: Vec<_> = std::fs::read_dir(&dir)
            .expect("read dir")
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".corrupt."))
            .collect();
        assert_eq!(corrupt_files.len(), 1);

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrates_v1_database_to_v2() {
        let dir = temp_dir("db-migrate-v1-v2");
        let db_path = dir.join("handcraft.db");
        {
            let conn = Connection::open(&db_path).expect("create v1 db");
            conn.execute_batch(SCHEMA_V1).expect("apply v1 schema");
            let v: u32 = conn
                .query_row("PRAGMA user_version;", [], |row| row.get(0))
                .expect("query v1");
            assert_eq!(v, 1);
        }

        let db = Db::open(&db_path).expect("migrate v1 db to v2");
        let version: u32 = db
            .with_conn(|conn| conn.query_row("PRAGMA user_version;", [], |row| row.get(0)))
            .expect("query v2");
        assert_eq!(version, 2);

        let has_fix_history: bool = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'fix_history');",
                    [],
                    |row| row.get(0),
                )
            })
            .expect("check fix_history");
        assert!(has_fix_history);

        let has_marked_col: bool = db
            .with_conn(|conn| {
                let mut stmt = conn.prepare("PRAGMA table_info(cache_entry);")?;
                let mut rows = stmt.query([])?;
                while let Some(row) = rows.next()? {
                    let name: String = row.get(1)?;
                    if name == "marked" {
                        return Ok::<bool, rusqlite::Error>(true);
                    }
                }
                Ok::<bool, rusqlite::Error>(false)
            })
            .expect("check cache_entry.marked");
        assert!(has_marked_col);

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
