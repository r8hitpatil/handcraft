//! OS-specific adapters implementing traits from `handcraft-core`.
//!
//! All `#[cfg(target_os)]` code in Handcraft lives in this crate.

use std::path::Path;
use std::sync::Arc;

use handcraft_core::autostart::Autostart;
use handcraft_core::bridge::TextBridge;
use handcraft_core::hardware::HardwareProbe;
use handcraft_core::secret_vault::SecretVault;

pub mod data_dir;
pub mod error;
pub mod shell;

#[cfg(target_os = "windows")]
pub mod windows;

#[cfg(target_os = "macos")]
pub mod macos;

#[cfg(target_os = "linux")]
pub mod linux;

pub use data_dir::resolve_data_dir;
pub use error::OsError;

/// Applies Windows 11 acrylic backdrop to `hwnd`, returning `false` if unsupported.
pub fn apply_acrylic(hwnd: isize) -> bool {
    #[cfg(target_os = "windows")]
    {
        windows::backdrop::apply_acrylic(hwnd)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = hwnd;
        false
    }
}

/// Removes the hidden Win32 title bar styles from a frameless popup window.
pub fn remove_caption(hwnd: isize) {
    #[cfg(target_os = "windows")]
    {
        windows::backdrop::remove_caption(hwnd);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = hwnd;
    }
}

/// Returns `true` when the OS prefers reduced motion.
pub fn prefers_reduced_motion() -> bool {
    #[cfg(target_os = "windows")]
    {
        windows::backdrop::prefers_reduced_motion()
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// Bundle of OS-specific adapters for the current platform.
pub struct Adapters {
    /// Text capture and replacement bridge.
    pub bridge: Arc<dyn TextBridge>,
    /// OS login autostart manager.
    pub autostart: Arc<dyn Autostart>,
    /// OS secret vault for cache master key.
    pub vault: Arc<dyn SecretVault>,
    /// Configures a `std::process::Command` for background execution.
    pub configure_command: fn(&mut std::process::Command, bool),
    /// Configures a `tokio::process::Command` for background execution.
    pub configure_tokio_command: fn(&mut tokio::process::Command, bool),
    /// OS hardware probe for CPU, RAM, GPU, and disk space.
    pub probe: Option<Arc<dyn HardwareProbe>>,
}

/// Builds the adapter set for the current OS.
pub fn adapters(data_dir: &Path) -> Result<Adapters, OsError> {
    #[cfg(target_os = "windows")]
    {
        windows::adapters(data_dir)
    }

    #[cfg(target_os = "macos")]
    {
        macos::adapters(data_dir)
    }

    #[cfg(target_os = "linux")]
    {
        linux::adapters(data_dir)
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        let _ = data_dir;
        Err(OsError::UnsupportedPlatform)
    }
}
