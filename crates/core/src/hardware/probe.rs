//! Hardware probe types, trait, and SQLite profile persistence.

use std::path::Path;
use std::sync::Arc;

use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::db::Db;

/// Errors raised while probing hardware or persisting the hardware profile.
#[derive(Debug, Error)]
pub enum HardwareError {
    /// OS hardware probe failed.
    #[error("Hardware probe failed: {0}")]
    Probe(String),

    /// Database operation on `hardware_profile` failed.
    #[error("Hardware profile storage failed: {0}")]
    Db(#[from] rusqlite::Error),
}

/// Snapshot of host hardware capabilities reported by an OS [`HardwareProbe`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HardwareInfo {
    /// Total physical RAM in MiB.
    pub total_ram_mb: u64,
    /// Currently available physical RAM in MiB.
    pub avail_ram_mb: u64,
    /// Number of physical CPU cores.
    pub physical_cores: u32,
    /// Number of logical CPU cores (threads).
    pub logical_cores: u32,
    /// Human-readable CPU brand string.
    pub cpu_brand: String,
    /// Whether the CPU supports AVX2.
    pub has_avx2: bool,
    /// Whether the CPU supports FMA.
    pub has_fma: bool,
    /// Whether the CPU supports F16C.
    pub has_f16c: bool,
    /// Detected GPU adapter names, preferred adapter first (discrete before integrated).
    pub gpu_names: Vec<String>,
    /// Free disk space in bytes on the volume containing `data_dir`.
    pub free_disk_bytes: u64,
}

/// OS-specific hardware probe implemented in `handcraft-os`.
pub trait HardwareProbe: Send + Sync {
    /// Probes CPU, memory, GPU, and free disk space on the volume containing `data_dir`.
    fn probe(&self, data_dir: &Path) -> Result<HardwareInfo, HardwareError>;
}

/// Persisted hardware profile row stored in the SQLite `hardware_profile` table.
#[derive(Debug, Clone, PartialEq)]
pub struct HardwareProfile {
    /// Total physical RAM in MiB.
    pub ram_total_mb: u64,
    /// Physical CPU core count.
    pub cpu_cores: u32,
    /// Whether the CPU supports AVX2.
    pub has_avx2: bool,
    /// Measured sustained memory bandwidth in GB/s.
    pub mem_bandwidth_gbps: f64,
    /// Unix timestamp (seconds) when the profile was measured.
    pub measured_at: i64,
}

impl HardwareProfile {
    /// Builds a [`HardwareProfile`] from a probed [`HardwareInfo`] and memory benchmark result.
    pub fn from_probe(info: &HardwareInfo, mem_bandwidth_gbps: f64, measured_at: i64) -> Self {
        Self {
            ram_total_mb: info.total_ram_mb,
            cpu_cores: info.physical_cores,
            has_avx2: info.has_avx2,
            mem_bandwidth_gbps,
            measured_at,
        }
    }
}

/// SQLite-backed store operating on the singleton `hardware_profile` row (`id = 1`).
#[derive(Debug, Clone)]
pub struct HardwareProfileStore {
    db: Arc<Db>,
}

impl HardwareProfileStore {
    /// Creates a new [`HardwareProfileStore`] sharing `db`.
    pub fn new(db: Arc<Db>) -> Self {
        Self { db }
    }

    /// Saves (inserts or replaces) the singleton `hardware_profile` row (`id = 1`).
    pub fn save(&self, profile: &HardwareProfile) -> Result<(), HardwareError> {
        let ram_total_mb = i64::try_from(profile.ram_total_mb).unwrap_or(i64::MAX);
        let cpu_cores = i64::from(profile.cpu_cores);
        let has_avx2 = i64::from(profile.has_avx2);

        self.db.with_conn(|conn| {
            conn.execute(
                "
                INSERT INTO hardware_profile (
                    id, ram_total_mb, cpu_cores, has_avx2, mem_bandwidth_gbps, measured_at
                )
                VALUES (1, ?1, ?2, ?3, ?4, ?5)
                ON CONFLICT(id) DO UPDATE SET
                    ram_total_mb = excluded.ram_total_mb,
                    cpu_cores = excluded.cpu_cores,
                    has_avx2 = excluded.has_avx2,
                    mem_bandwidth_gbps = excluded.mem_bandwidth_gbps,
                    measured_at = excluded.measured_at;
                ",
                rusqlite::params![
                    ram_total_mb,
                    cpu_cores,
                    has_avx2,
                    profile.mem_bandwidth_gbps,
                    profile.measured_at,
                ],
            )?;
            Ok(())
        })
    }

    /// Loads the singleton `hardware_profile` row, or `None` if not yet measured.
    pub fn load(&self) -> Result<Option<HardwareProfile>, HardwareError> {
        self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "
                SELECT ram_total_mb, cpu_cores, has_avx2, mem_bandwidth_gbps, measured_at
                FROM hardware_profile
                WHERE id = 1;
                ",
            )?;
            let row = stmt
                .query_row([], |row| {
                    let ram_total_mb: i64 = row.get(0)?;
                    let cpu_cores: i64 = row.get(1)?;
                    let has_avx2: i64 = row.get(2)?;
                    let mem_bandwidth_gbps: f64 = row.get(3)?;
                    let measured_at: i64 = row.get(4)?;

                    Ok(HardwareProfile {
                        ram_total_mb: u64::try_from(ram_total_mb).unwrap_or(0),
                        cpu_cores: u32::try_from(cpu_cores).unwrap_or(0),
                        has_avx2: has_avx2 != 0,
                        mem_bandwidth_gbps,
                        measured_at,
                    })
                })
                .optional()?;
            Ok(row)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_store() -> HardwareProfileStore {
        let db = Arc::new(Db::open_in_memory().expect("open in-memory db"));
        HardwareProfileStore::new(db)
    }

    #[test]
    fn load_returns_none_when_empty() {
        let store = test_store();
        assert_eq!(store.load().expect("load"), None);
    }

    #[test]
    fn save_and_load_round_trips_and_overwrites_singleton() {
        let store = test_store();
        let first = HardwareProfile {
            ram_total_mb: 8192,
            cpu_cores: 4,
            has_avx2: true,
            mem_bandwidth_gbps: 18.5,
            measured_at: 1_700_000_000,
        };
        store.save(&first).expect("save first");
        assert_eq!(store.load().expect("load first"), Some(first));

        let updated = HardwareProfile {
            ram_total_mb: 16384,
            cpu_cores: 8,
            has_avx2: false,
            mem_bandwidth_gbps: 32.25,
            measured_at: 1_700_000_100,
        };
        store.save(&updated).expect("save updated");
        assert_eq!(store.load().expect("load updated"), Some(updated));
    }
}
