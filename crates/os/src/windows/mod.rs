//! Windows OS adapters.

use std::path::Path;
use std::sync::Arc;

pub mod activity;
pub mod autostart;
pub mod backdrop;
pub mod bridge;
pub mod clipboard;
pub mod focus;
pub mod input;
pub mod probe;
pub mod process;
pub mod shell;
pub mod uia;
pub mod vault;

pub use autostart::WindowsAutostart;
pub use bridge::WindowsTextBridge;
pub use probe::WindowsHardwareProbe;
pub use process::{
    BackgroundPriorityGuard, begin_background_priority, configure_background_command,
    configure_tokio_background_command, end_background_priority,
};
pub use vault::WindowsSecretVault;

use crate::{Adapters, OsError};

/// Builds the Windows adapter bundle.
pub(crate) fn adapters(_data_dir: &Path) -> Result<Adapters, OsError> {
    let bridge = Arc::new(WindowsTextBridge::new()?);
    let autostart = Arc::new(WindowsAutostart::new());
    let vault = Arc::new(WindowsSecretVault::new());
    let probe = Arc::new(WindowsHardwareProbe::new());
    Ok(Adapters {
        bridge,
        autostart,
        vault,
        configure_command: configure_background_command,
        configure_tokio_command: configure_tokio_background_command,
        probe: Some(probe),
    })
}
