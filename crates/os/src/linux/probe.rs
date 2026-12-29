//! Linux hardware probe via `/proc/meminfo`, `/proc/cpuinfo`, and `df`.

use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::process::Command;

use handcraft_core::hardware::{HardwareError, HardwareInfo, HardwareProbe};

/// Probes CPU, RAM, and disk space on Linux.
#[derive(Debug, Default)]
pub struct LinuxHardwareProbe;

impl LinuxHardwareProbe {
    /// Creates a new [`LinuxHardwareProbe`].
    pub fn new() -> Self {
        Self
    }
}

impl HardwareProbe for LinuxHardwareProbe {
    fn probe(&self, data_dir: &Path) -> Result<HardwareInfo, HardwareError> {
        let (total_ram_mb, avail_ram_mb) = read_meminfo()?;
        let cpu = read_cpuinfo()?;
        let free_disk_bytes = read_free_disk_bytes(data_dir)?;

        Ok(HardwareInfo {
            total_ram_mb,
            avail_ram_mb,
            physical_cores: cpu.physical_cores,
            logical_cores: cpu.logical_cores,
            cpu_brand: cpu.brand,
            has_avx2: cpu.has_avx2,
            has_fma: cpu.has_fma,
            has_f16c: cpu.has_f16c,
            gpu_names: Vec::new(),
            free_disk_bytes,
        })
    }
}

struct CpuSummary {
    physical_cores: u32,
    logical_cores: u32,
    brand: String,
    has_avx2: bool,
    has_fma: bool,
    has_f16c: bool,
}

fn read_meminfo() -> Result<(u64, u64), HardwareError> {
    let content = fs::read_to_string("/proc/meminfo")
        .map_err(|err| HardwareError::Probe(format!("failed to read /proc/meminfo: {err}")))?;
    let mut total_kb: u64 = 0;
    let mut avail_kb: u64 = 0;

    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total_kb = parse_meminfo_kb(rest);
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            avail_kb = parse_meminfo_kb(rest);
        }
    }

    Ok((total_kb / 1024, avail_kb / 1024))
}

fn parse_meminfo_kb(rest: &str) -> u64 {
    rest.split_whitespace()
        .next()
        .and_then(|num| num.parse::<u64>().ok())
        .unwrap_or(0)
}

fn read_cpuinfo() -> Result<CpuSummary, HardwareError> {
    let content = fs::read_to_string("/proc/cpuinfo")
        .map_err(|err| HardwareError::Probe(format!("failed to read /proc/cpuinfo: {err}")))?;

    let mut logical_cores: u32 = 0;
    let mut physical_ids: HashSet<(u32, u32)> = HashSet::new();
    let mut current_phys: Option<u32> = None;
    let mut current_core: Option<u32> = None;
    let mut brand = String::new();
    let mut has_avx2 = false;
    let mut has_fma = false;
    let mut has_f16c = false;

    for line in content.lines() {
        if line.trim().is_empty() {
            if let (Some(p), Some(c)) = (current_phys.take(), current_core.take()) {
                physical_ids.insert((p, c));
            }
            continue;
        }
        if let Some((key, value)) = line.split_once(':') {
            let key = key.trim();
            let value = value.trim();
            match key {
                "processor" => logical_cores = logical_cores.saturating_add(1),
                "model name" if brand.is_empty() => brand = value.to_owned(),
                "physical id" => current_phys = value.parse::<u32>().ok(),
                "core id" => current_core = value.parse::<u32>().ok(),
                "flags" => {
                    for flag in value.split_whitespace() {
                        match flag {
                            "avx2" => has_avx2 = true,
                            "fma" => has_fma = true,
                            "f16c" => has_f16c = true,
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
    }
    if let (Some(p), Some(c)) = (current_phys, current_core) {
        physical_ids.insert((p, c));
    }

    let physical_cores = if physical_ids.is_empty() {
        logical_cores.max(1)
    } else {
        u32::try_from(physical_ids.len()).unwrap_or(logical_cores.max(1))
    };

    Ok(CpuSummary {
        physical_cores,
        logical_cores: logical_cores.max(1),
        brand,
        has_avx2,
        has_fma,
        has_f16c,
    })
}

fn read_free_disk_bytes(data_dir: &Path) -> Result<u64, HardwareError> {
    let target = if data_dir.exists() {
        data_dir
    } else {
        Path::new("/")
    };
    let output = Command::new("df")
        .args(["-B1", "--output=avail"])
        .arg(target)
        .output()
        .map_err(|err| HardwareError::Probe(format!("df failed: {err}")))?;

    if !output.status.success() {
        return Err(HardwareError::Probe("df returned non-zero status".into()));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let avail = stdout
        .lines()
        .nth(1)
        .and_then(|line| line.trim().parse::<u64>().ok())
        .ok_or_else(|| HardwareError::Probe("could not parse df output".into()))?;

    Ok(avail)
}
