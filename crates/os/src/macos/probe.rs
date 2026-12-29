//! macOS hardware probe adapter using `sysctl` and `df`.

use std::path::Path;
use std::process::Command;

use handcraft_core::hardware::{HardwareError, HardwareInfo, HardwareProbe};

/// Probes CPU, RAM, and disk space on macOS.
#[derive(Debug, Default, Clone)]
pub struct MacosHardwareProbe;

impl MacosHardwareProbe {
    /// Creates a new [`MacosHardwareProbe`].
    pub fn new() -> Self {
        Self
    }
}

impl HardwareProbe for MacosHardwareProbe {
    fn probe(&self, data_dir: &Path) -> Result<HardwareInfo, HardwareError> {
        let total_bytes = sysctl_u64("hw.memsize")?;
        let total_ram_mb = total_bytes / (1024 * 1024);
        let physical_cores = sysctl_u32("hw.physicalcpu").unwrap_or(1);
        let logical_cores = sysctl_u32("hw.logicalcpu").unwrap_or(physical_cores);
        let cpu_brand = sysctl_string("machdep.cpu.brand_string")
            .unwrap_or_else(|_| "Apple Silicon".to_owned());
        let has_avx2 = sysctl_u32("hw.optional.avx2_0").unwrap_or(0) != 0;
        let has_fma = sysctl_u32("hw.optional.fma").unwrap_or(0) != 0;
        let has_f16c = sysctl_u32("hw.optional.f16c").unwrap_or(0) != 0;
        let free_disk_bytes = df_free_bytes(data_dir).unwrap_or(0);

        Ok(HardwareInfo {
            total_ram_mb,
            avail_ram_mb: total_ram_mb / 2,
            physical_cores,
            logical_cores,
            cpu_brand,
            has_avx2,
            has_fma,
            has_f16c,
            gpu_names: Vec::new(),
            free_disk_bytes,
        })
    }
}

fn sysctl_string(key: &str) -> Result<String, HardwareError> {
    let output = Command::new("sysctl")
        .args(["-n", key])
        .output()
        .map_err(|err| HardwareError::Probe(format!("sysctl {key}: {err}")))?;
    if !output.status.success() {
        return Err(HardwareError::Probe(format!(
            "sysctl {key} failed with status {}",
            output.status
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn sysctl_u64(key: &str) -> Result<u64, HardwareError> {
    let raw = sysctl_string(key)?;
    raw.parse::<u64>()
        .map_err(|err| HardwareError::Probe(format!("sysctl {key} parse error: {err}")))
}

fn sysctl_u32(key: &str) -> Result<u32, HardwareError> {
    let raw = sysctl_string(key)?;
    raw.parse::<u32>()
        .map_err(|err| HardwareError::Probe(format!("sysctl {key} parse error: {err}")))
}

fn df_free_bytes(path: &Path) -> Result<u64, HardwareError> {
    let target = if path.exists() {
        path
    } else {
        path.parent().unwrap_or_else(|| Path::new("/"))
    };
    let output = Command::new("df")
        .arg("-k")
        .arg(target)
        .output()
        .map_err(|err| HardwareError::Probe(format!("df failed: {err}")))?;
    if !output.status.success() {
        return Err(HardwareError::Probe("df returned non-zero".to_owned()));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let data_line = stdout
        .lines()
        .nth(1)
        .ok_or_else(|| HardwareError::Probe("df output missing data line".to_owned()))?;
    let avail_kb_str = data_line
        .split_whitespace()
        .nth(3)
        .ok_or_else(|| HardwareError::Probe("df output missing avail column".to_owned()))?;
    let avail_kb = avail_kb_str
        .parse::<u64>()
        .map_err(|err| HardwareError::Probe(format!("df avail parse error: {err}")))?;
    Ok(avail_kb.saturating_mul(1024))
}
