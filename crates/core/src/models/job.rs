//! Persistence for model download jobs backed by the SQLite `download_job` table.

use std::path::PathBuf;
use std::sync::Arc;

use rusqlite::{OptionalExtension, Row};
use serde::{Deserialize, Serialize};

use crate::db::Db;

use super::error::ModelError;

/// Lifecycle state of a persisted model download job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadStatus {
    /// Queued and not yet started.
    Pending,
    /// Actively downloading into a `.part` file.
    Downloading,
    /// Cancelled or interrupted; `.part` file is kept for resume.
    Paused,
    /// Download finished; verifying size and SHA-256 before finalizing.
    Verifying,
    /// Verified, renamed to final `.gguf`, and recorded in `installed_model`.
    Completed,
    /// Failed with an error (e.g. checksum mismatch or untrusted URL).
    Failed,
}

impl DownloadStatus {
    /// Returns the SQLite / serialized snake_case string for this status.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Downloading => "downloading",
            Self::Paused => "paused",
            Self::Verifying => "verifying",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }

    /// Parses a SQLite status string into a [`DownloadStatus`].
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "pending" => Some(Self::Pending),
            "downloading" => Some(Self::Downloading),
            "paused" => Some(Self::Paused),
            "verifying" => Some(Self::Verifying),
            "completed" => Some(Self::Completed),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }
}

/// Row in the SQLite `download_job` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadJob {
    /// Catalog model ID.
    pub model_id: String,
    /// Pinned Hugging Face download URL.
    pub url: String,
    /// Filesystem path to the `.part` file.
    pub part_path: PathBuf,
    /// Expected total file size in bytes.
    pub total_bytes: u64,
    /// Bytes currently downloaded into `part_path`.
    pub downloaded_bytes: u64,
    /// Current job status.
    pub status: DownloadStatus,
    /// Optional error message when paused or failed.
    pub error_message: Option<String>,
    /// Unix timestamp (seconds) of the last update.
    pub updated_at: i64,
}

/// SQLite-backed store operating on the `download_job` table.
#[derive(Debug, Clone)]
pub struct SqliteDownloadJobStore {
    db: Arc<Db>,
}

impl SqliteDownloadJobStore {
    /// Creates a new [`SqliteDownloadJobStore`] sharing `db`.
    pub fn new(db: Arc<Db>) -> Self {
        Self { db }
    }

    /// Inserts or replaces a download job row.
    pub fn upsert(&self, job: &DownloadJob) -> Result<(), ModelError> {
        let total_bytes = i64::try_from(job.total_bytes).unwrap_or(i64::MAX);
        let downloaded_bytes = i64::try_from(job.downloaded_bytes).unwrap_or(i64::MAX);
        let part_path = job.part_path.to_string_lossy();

        self.db.with_conn(|conn| {
            conn.execute(
                "
                INSERT INTO download_job (
                    model_id, url, part_path, total_bytes, downloaded_bytes,
                    status, error_message, updated_at
                )
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                ON CONFLICT(model_id) DO UPDATE SET
                    url = excluded.url,
                    part_path = excluded.part_path,
                    total_bytes = excluded.total_bytes,
                    downloaded_bytes = excluded.downloaded_bytes,
                    status = excluded.status,
                    error_message = excluded.error_message,
                    updated_at = excluded.updated_at;
                ",
                rusqlite::params![
                    job.model_id,
                    job.url,
                    part_path.as_ref(),
                    total_bytes,
                    downloaded_bytes,
                    job.status.as_str(),
                    job.error_message.as_deref(),
                    job.updated_at,
                ],
            )?;
            Ok(())
        })
    }

    /// Updates status, downloaded byte count, error message, and timestamp for `model_id`.
    pub fn update_status(
        &self,
        model_id: &str,
        status: DownloadStatus,
        downloaded_bytes: u64,
        error_message: Option<&str>,
        updated_at: i64,
    ) -> Result<(), ModelError> {
        let downloaded_i64 = i64::try_from(downloaded_bytes).unwrap_or(i64::MAX);
        self.db.with_conn(|conn| {
            let changed = conn.execute(
                "
                UPDATE download_job
                SET status = ?1,
                    downloaded_bytes = ?2,
                    error_message = ?3,
                    updated_at = ?4
                WHERE model_id = ?5;
                ",
                rusqlite::params![
                    status.as_str(),
                    downloaded_i64,
                    error_message,
                    updated_at,
                    model_id,
                ],
            )?;
            if changed == 0 {
                return Err(ModelError::NotFound(model_id.to_string()));
            }
            Ok(())
        })
    }

    /// Updates only the downloaded byte counter and timestamp, leaving status untouched.
    pub fn update_progress(
        &self,
        model_id: &str,
        downloaded_bytes: u64,
        updated_at: i64,
    ) -> Result<(), ModelError> {
        let downloaded_i64 = i64::try_from(downloaded_bytes).unwrap_or(i64::MAX);
        self.db.with_conn(|conn| {
            conn.execute(
                "
                UPDATE download_job
                SET downloaded_bytes = ?1,
                    updated_at = ?2
                WHERE model_id = ?3;
                ",
                rusqlite::params![downloaded_i64, updated_at, model_id],
            )?;
            Ok(())
        })
    }

    /// Fetches a download job by `model_id`, if present.
    pub fn get(&self, model_id: &str) -> Result<Option<DownloadJob>, ModelError> {
        self.db.with_conn(|conn| {
            conn.query_row(
                "
                SELECT model_id, url, part_path, total_bytes, downloaded_bytes,
                       status, error_message, updated_at
                FROM download_job
                WHERE model_id = ?1;
                ",
                [model_id],
                map_row,
            )
            .optional()
            .map_err(ModelError::from)
        })
    }

    /// Lists all download jobs ordered by most recently updated.
    pub fn list(&self) -> Result<Vec<DownloadJob>, ModelError> {
        self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "
                SELECT model_id, url, part_path, total_bytes, downloaded_bytes,
                       status, error_message, updated_at
                FROM download_job
                ORDER BY updated_at DESC, model_id ASC;
                ",
            )?;
            let rows = stmt.query_map([], map_row)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    /// Lists jobs that were pending or interrupted while downloading (`pending` or `downloading`).
    pub fn list_pending(&self) -> Result<Vec<DownloadJob>, ModelError> {
        self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "
                SELECT model_id, url, part_path, total_bytes, downloaded_bytes,
                       status, error_message, updated_at
                FROM download_job
                WHERE status IN ('pending', 'downloading')
                ORDER BY updated_at ASC, model_id ASC;
                ",
            )?;
            let rows = stmt.query_map([], map_row)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    /// Deletes a download job row by `model_id`, returning `true` if a row was removed.
    pub fn delete(&self, model_id: &str) -> Result<bool, ModelError> {
        self.db.with_conn(|conn| {
            let changed =
                conn.execute("DELETE FROM download_job WHERE model_id = ?1;", [model_id])?;
            Ok(changed > 0)
        })
    }
}

fn map_row(row: &Row<'_>) -> Result<DownloadJob, rusqlite::Error> {
    let part_path_str: String = row.get(2)?;
    let total_i64: i64 = row.get(3)?;
    let downloaded_i64: i64 = row.get(4)?;
    let status_str: String = row.get(5)?;
    let status = DownloadStatus::parse(&status_str).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            5,
            rusqlite::types::Type::Text,
            format!("invalid download_job status: {status_str}").into(),
        )
    })?;

    Ok(DownloadJob {
        model_id: row.get(0)?,
        url: row.get(1)?,
        part_path: PathBuf::from(part_path_str),
        total_bytes: u64::try_from(total_i64).unwrap_or(0),
        downloaded_bytes: u64::try_from(downloaded_i64).unwrap_or(0),
        status,
        error_message: row.get(6)?,
        updated_at: row.get(7)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_job_crud_and_pending_filter() {
        let db = Arc::new(Db::open_in_memory().expect("open in-memory db"));
        let store = SqliteDownloadJobStore::new(db);

        let job = DownloadJob {
            model_id: "m1".to_string(),
            url:
                "https://huggingface.co/x/y/resolve/0123456789abcdef0123456789abcdef01234567/m.gguf"
                    .to_string(),
            part_path: PathBuf::from("models/m.gguf.part"),
            total_bytes: 1000,
            downloaded_bytes: 0,
            status: DownloadStatus::Pending,
            error_message: None,
            updated_at: 100,
        };
        store.upsert(&job).expect("upsert");

        assert_eq!(store.list_pending().expect("pending").len(), 1);

        store
            .update_status("m1", DownloadStatus::Paused, 400, Some("paused"), 200)
            .expect("pause");
        assert!(store.list_pending().expect("none pending").is_empty());

        let fetched = store.get("m1").expect("get").expect("some");
        assert_eq!(fetched.status, DownloadStatus::Paused);
        assert_eq!(fetched.downloaded_bytes, 400);
        assert_eq!(fetched.error_message.as_deref(), Some("paused"));

        assert!(store.delete("m1").expect("delete"));
        assert!(!store.delete("m1").expect("delete again"));
    }
}
