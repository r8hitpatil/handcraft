//! Encrypted fix history storage and service.

pub mod service;
pub mod sqlite;
pub mod store;

pub use crate::cache::CacheError as HistoryError;
pub use service::{DefaultHistoryService, HistoryPayload, HistoryRow, HistoryService};
pub use sqlite::SqliteHistoryStore;
pub use store::{HistoryEntryRow, HistorySource, HistoryStore, HistoryUsage, NewHistoryEntry};
