//! Windows hardware probe using `windows-sys` and x86 CPU feature detection.

use std::path::Path;
use std::ptr;

use handcraft_core::hardware::{HardwareError, HardwareInfo, HardwareProbe};
use windows_sys::Win32::Foundation::{
    ERROR_INSUFFICIENT_BUFFER, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS, GetLastError,
};
use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_SZ, RegCloseKey, RegEnumKeyExW, RegOpenKeyExW,
    RegQueryValueExW,
};
use windows_sys::Win32::System::SystemInformation::{
    GROUP_AFFINITY, GetLogicalProcessorInformationEx, GlobalMemoryStatusEx, MEMORYSTATUSEX,
    RelationProcessorCore, SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX,
};

const CPU_REG_SUBKEY: &str = "HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\0";
const DISPLAY_CLASS_SUBKEY: &str =
    "SYSTEM\\CurrentControlSet\\Control\\Class\\{4d36e968-e325-11ce-bfc1-08002be10318}";
const BASIC_DISPLAY_ADAPTER: &str = "Microsoft Basic Display Adapter";

struct HKeyGuard(HKEY);

impl Drop for HKeyGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // Intentionally ignore: best-effort handle cleanup on drop.
            let _ = unsafe { RegCloseKey(self.0) };
        }
    }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Windows implementation of [`HardwareProbe`].
#[derive(Debug, Clone, Default)]
pub struct WindowsHardwareProbe;

impl WindowsHardwareProbe {
    /// Creates a new [`WindowsHardwareProbe`].
    pub fn new() -> Self {
        Self
    }
}

impl HardwareProbe for WindowsHardwareProbe {
    fn probe(&self, data_dir: &Path) -> Result<HardwareInfo, HardwareError> {
        let (total_ram_mb, avail_ram_mb) = probe_memory()?;
        let (physical_cores, logical_cores) = probe_cpu_cores()?;
        let cpu_brand = probe_cpu_brand();
        let (has_avx2, has_fma, has_f16c) = probe_cpu_features();
        let gpu_names = probe_gpu_names();
        let free_disk_bytes = probe_free_disk_bytes(data_dir)?;

        Ok(HardwareInfo {
            total_ram_mb,
            avail_ram_mb,
            physical_cores,
            logical_cores,
            cpu_brand,
            has_avx2,
            has_fma,
            has_f16c,
            gpu_names,
            free_disk_bytes,
        })
    }
}

fn probe_memory() -> Result<(u64, u64), HardwareError> {
    // SAFETY: MEMORYSTATUSEX is a plain C struct; dwLength is set before calling GlobalMemoryStatusEx.
    let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    status.dwLength = u32::try_from(std::mem::size_of::<MEMORYSTATUSEX>())
        .map_err(|_| HardwareError::Probe("MEMORYSTATUSEX size overflow".to_string()))?;

    // SAFETY: `status` is valid and properly initialized.
    let ok = unsafe { GlobalMemoryStatusEx(&mut status) };
    if ok == 0 {
        // SAFETY: Reading thread-local Win32 last error immediately after failure.
        let err = unsafe { GetLastError() };
        return Err(HardwareError::Probe(format!(
            "GlobalMemoryStatusEx failed with error {err}"
        )));
    }

    const MIB: u64 = 1024 * 1024;
    Ok((status.ullTotalPhys / MIB, status.ullAvailPhys / MIB))
}

fn probe_cpu_cores() -> Result<(u32, u32), HardwareError> {
    let mut len: u32 = 0;
    // SAFETY: Querying required buffer size by passing a null buffer pointer.
    let ok = unsafe {
        GetLogicalProcessorInformationEx(RelationProcessorCore, ptr::null_mut(), &mut len)
    };
    if ok == 0 {
        // SAFETY: Reading thread-local Win32 last error immediately after failure.
        let err = unsafe { GetLastError() };
        if err != ERROR_INSUFFICIENT_BUFFER {
            return Err(HardwareError::Probe(format!(
                "GetLogicalProcessorInformationEx size query failed with error {err}"
            )));
        }
    }

    if len == 0 {
        let fallback = fallback_logical_cores();
        return Ok((fallback, fallback));
    }

    // Allocate as `Vec<u64>` to guarantee 8-byte alignment for SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX.
    let byte_len = len as usize;
    let word_len = byte_len.div_ceil(std::mem::size_of::<u64>());
    let mut buf = vec![0u64; word_len];
    let mut returned_len = len;

    // SAFETY: `buf` is 8-byte aligned and large enough for `returned_len` bytes.
    let ok = unsafe {
        GetLogicalProcessorInformationEx(
            RelationProcessorCore,
            buf.as_mut_ptr()
                .cast::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX>(),
            &mut returned_len,
        )
    };
    if ok == 0 {
        // SAFETY: Reading thread-local Win32 last error immediately after failure.
        let err = unsafe { GetLastError() };
        return Err(HardwareError::Probe(format!(
            "GetLogicalProcessorInformationEx failed with error {err}"
        )));
    }

    let total_bytes = (returned_len as usize).min(word_len * std::mem::size_of::<u64>());
    let base = buf.as_ptr().cast::<u8>();
    let header_size = std::mem::size_of::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX>();

    let mut physical_cores = 0u32;
    let mut logical_cores = 0u32;
    let mut offset = 0usize;

    while offset + header_size <= total_bytes {
        // SAFETY: `offset + header_size <= total_bytes` and entries are 8-byte aligned.
        let entry = unsafe {
            &*base
                .add(offset)
                .cast::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX>()
        };
        let entry_size = entry.Size as usize;
        if entry_size == 0 || offset + entry_size > total_bytes {
            break;
        }

        if entry.Relationship == RelationProcessorCore {
            physical_cores = physical_cores.saturating_add(1);
            // SAFETY: `Relationship == RelationProcessorCore` selects the `Processor` union field.
            let proc_rel = unsafe { &entry.Anonymous.Processor };
            let group_count = proc_rel.GroupCount as usize;
            let extra_groups = group_count
                .saturating_sub(1)
                .saturating_mul(std::mem::size_of::<GROUP_AFFINITY>());
            if group_count > 0 && header_size.saturating_add(extra_groups) <= entry_size {
                // SAFETY: Bounds checked against `entry_size` above.
                let groups =
                    unsafe { std::slice::from_raw_parts(proc_rel.GroupMask.as_ptr(), group_count) };
                for group in groups {
                    logical_cores = logical_cores.saturating_add(group.Mask.count_ones());
                }
            }
        }

        offset += entry_size;
    }

    if physical_cores == 0 || logical_cores == 0 {
        let fallback = fallback_logical_cores();
        return Ok((physical_cores.max(1), logical_cores.max(fallback)));
    }

    Ok((physical_cores, logical_cores))
}

fn fallback_logical_cores() -> u32 {
    std::thread::available_parallelism()
        .map(|n| u32::try_from(n.get()).unwrap_or(u32::MAX))
        .unwrap_or(1)
}

fn probe_cpu_features() -> (bool, bool, bool) {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        (
            std::arch::is_x86_feature_detected!("avx2"),
            std::arch::is_x86_feature_detected!("fma"),
            std::arch::is_x86_feature_detected!("f16c"),
        )
    }

    #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
    {
        (false, false, false)
    }
}

fn probe_cpu_brand() -> String {
    let subkey = to_wide_null(CPU_REG_SUBKEY);
    let mut hkey: HKEY = ptr::null_mut();
    // SAFETY: Querying read-only HKLM processor description key.
    let status =
        unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, subkey.as_ptr(), 0, KEY_READ, &mut hkey) };
    if status != ERROR_SUCCESS {
        return "Unknown CPU".to_string();
    }
    let guard = HKeyGuard(hkey);
    read_reg_sz(guard.0, "ProcessorNameString").unwrap_or_else(|| "Unknown CPU".to_string())
}

fn probe_gpu_names() -> Vec<String> {
    let subkey = to_wide_null(DISPLAY_CLASS_SUBKEY);
    let mut hkey: HKEY = ptr::null_mut();
    // SAFETY: Querying read-only HKLM display adapter class key.
    let status =
        unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, subkey.as_ptr(), 0, KEY_READ, &mut hkey) };
    if status != ERROR_SUCCESS {
        return Vec::new();
    }
    let guard = HKeyGuard(hkey);

    let mut gpu_names: Vec<String> = Vec::new();
    let mut fallback: Option<String> = None;
    let mut index: u32 = 0;

    loop {
        let mut name_buf = [0u16; 256];
        let mut name_len = u32::try_from(name_buf.len()).unwrap_or(256);
        // SAFETY: `name_buf` is valid for `name_len` UTF-16 code units.
        let enum_status = unsafe {
            RegEnumKeyExW(
                guard.0,
                index,
                name_buf.as_mut_ptr(),
                &mut name_len,
                ptr::null(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        index = index.saturating_add(1);

        if enum_status == ERROR_NO_MORE_ITEMS {
            break;
        }
        if enum_status != ERROR_SUCCESS {
            continue;
        }

        let mut sub_hkey: HKEY = ptr::null_mut();
        // SAFETY: `name_buf` is NUL-terminated by `RegEnumKeyExW`.
        let open_status =
            unsafe { RegOpenKeyExW(guard.0, name_buf.as_ptr(), 0, KEY_READ, &mut sub_hkey) };
        if open_status != ERROR_SUCCESS {
            continue;
        }
        let sub_guard = HKeyGuard(sub_hkey);

        if let Some(desc) = read_reg_sz(sub_guard.0, "DriverDesc") {
            if desc.eq_ignore_ascii_case(BASIC_DISPLAY_ADAPTER) {
                if fallback.is_none() {
                    fallback = Some(desc);
                }
            } else if !gpu_names
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(&desc))
            {
                gpu_names.push(desc);
            }
        }
    }

    if gpu_names.is_empty() {
        return fallback.into_iter().collect();
    }
    sort_gpu_names(&mut gpu_names);
    gpu_names
}

/// Orders adapters so discrete GPUs come before integrated graphics, keeping
/// enumeration order for equal-priority adapters.
fn sort_gpu_names(gpu_names: &mut [String]) {
    gpu_names.sort_by_key(|name| {
        let lower = name.to_ascii_lowercase();
        if lower.contains("nvidia") {
            0
        } else if lower.contains("amd") || lower.contains("radeon") {
            1
        } else if lower.contains("intel") {
            3
        } else {
            2
        }
    });
}

fn read_reg_sz(hkey: HKEY, value_name: &str) -> Option<String> {
    let wide_name = to_wide_null(value_name);
    let mut reg_type: u32 = 0;
    let mut byte_len: u32 = 0;

    // SAFETY: Querying required byte length for `value_name`.
    let status = unsafe {
        RegQueryValueExW(
            hkey,
            wide_name.as_ptr(),
            ptr::null_mut(),
            &mut reg_type,
            ptr::null_mut(),
            &mut byte_len,
        )
    };
    if status != ERROR_SUCCESS || reg_type != REG_SZ || byte_len < 2 {
        return None;
    }

    let mut buf = vec![0u16; (byte_len as usize).div_ceil(2)];
    let mut actual_len = byte_len;
    // SAFETY: `buf` has capacity for `actual_len` bytes.
    let status = unsafe {
        RegQueryValueExW(
            hkey,
            wide_name.as_ptr(),
            ptr::null_mut(),
            &mut reg_type,
            buf.as_mut_ptr().cast::<u8>(),
            &mut actual_len,
        )
    };
    if status != ERROR_SUCCESS || reg_type != REG_SZ {
        return None;
    }

    let code_units = (actual_len as usize / 2).min(buf.len());
    buf.truncate(code_units);
    while buf.last() == Some(&0) {
        buf.pop();
    }

    let text = String::from_utf16_lossy(&buf).trim().to_string();
    if text.is_empty() { None } else { Some(text) }
}

fn probe_free_disk_bytes(data_dir: &Path) -> Result<u64, HardwareError> {
    let target = data_dir
        .ancestors()
        .find(|p| !p.as_os_str().is_empty() && p.exists())
        .unwrap_or(data_dir);
    let wide_path: Vec<u16> = target
        .as_os_str()
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

    let mut free_bytes: u64 = 0;
    // SAFETY: `wide_path` is NUL-terminated and `free_bytes` is a valid out pointer.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide_path.as_ptr(),
            &mut free_bytes,
            ptr::null_mut(),
            ptr::null_mut(),
        )
    };
    if ok == 0 {
        // SAFETY: Reading thread-local Win32 last error immediately after failure.
        let err = unsafe { GetLastError() };
        return Err(HardwareError::Probe(format!(
            "GetDiskFreeSpaceExW failed for '{}' with error {err}",
            target.display()
        )));
    }

    Ok(free_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sort_gpu_names_prefers_discrete_and_keeps_order() {
        let mut gpus = vec![
            "Intel(R) UHD Graphics".to_string(),
            "NVIDIA Quadro RTX 4000 with Max-Q Design".to_string(),
            "AMD Radeon RX 7600".to_string(),
            "NVIDIA GeForce RTX 4060".to_string(),
            "Mystery Display Adapter".to_string(),
        ];
        sort_gpu_names(&mut gpus);
        assert_eq!(
            gpus,
            vec![
                "NVIDIA Quadro RTX 4000 with Max-Q Design",
                "NVIDIA GeForce RTX 4060",
                "AMD Radeon RX 7600",
                "Mystery Display Adapter",
                "Intel(R) UHD Graphics",
            ]
        );
    }

    #[test]
    #[ignore = "probes live Windows hardware and prints HardwareInfo"]
    fn print_windows_hardware_info() {
        let probe = WindowsHardwareProbe::new();
        let temp = std::env::temp_dir();
        let info = probe.probe(&temp).expect("probe Windows hardware");
        println!("{info:#?}");
        assert!(info.total_ram_mb > 0);
        assert!(info.physical_cores > 0);
        assert!(info.logical_cores >= info.physical_cores);
        assert!(!info.cpu_brand.is_empty());
        assert!(info.free_disk_bytes > 0);
    }
}
