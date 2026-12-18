//! Tracing initialization with daily-rolling file logs and optional stderr output.

use std::path::Path;

use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// Maximum number of daily log files retained in `<data_dir>/logs/`.
const MAX_LOG_FILES: usize = 5;

/// Guard that flushes buffered log records when dropped.
pub struct LogGuard {
    _file_guard: Option<WorkerGuard>,
}

/// Initializes `tracing` with an `EnvFilter` (defaulting to `"info"`), `.with_target(false)`,
/// optional stderr output, and a daily-rolling file appender in `<data_dir>/logs/`.
///
/// Double-initialization errors are ignored so tests and repeated calls are safe.
pub fn init_tracing(data_dir: &Path, to_stderr: bool) -> LogGuard {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,handcraft_core::autofix=debug"));

    let log_dir = data_dir.join("logs");
    let file_appender = RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix("handcraft")
        .filename_suffix("log")
        .max_log_files(MAX_LOG_FILES)
        .build(&log_dir);

    let (file_layer, file_guard) = match file_appender {
        Ok(appender) => {
            let (non_blocking, guard) = tracing_appender::non_blocking(appender);
            let layer = tracing_subscriber::fmt::layer()
                .with_target(false)
                .with_ansi(false)
                .with_writer(non_blocking);
            (Some(layer), Some(guard))
        }
        Err(_) => (None, None),
    };

    let stderr_layer = to_stderr.then(|| {
        tracing_subscriber::fmt::layer()
            .with_target(false)
            .with_writer(std::io::stderr)
    });

    // Intentionally ignore: double-initialization in tests or repeated calls is harmless.
    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(stderr_layer)
        .with(file_layer)
        .try_init();

    LogGuard {
        _file_guard: file_guard,
    }
}
