#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod bootstrap;
mod hotkey;
mod ui;

use std::path::PathBuf;
use std::process::ExitCode;
use std::rc::Rc;
use std::time::Instant;

use slint::ComponentHandle;

use crate::bootstrap::instance::SingleInstanceLock;
use crate::bootstrap::logging::init_tracing;
use crate::bootstrap::runtime::{AppCommand, BackgroundRuntime};
use crate::bootstrap::state::AppState;

slint::include_modules!();

#[derive(Debug, PartialEq, Eq)]
enum CliAction {
    Run(CliOptions),
    Help,
    Version,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct CliOptions {
    start_in_tray: bool,
    after_install: bool,
    data_dir: Option<PathBuf>,
    use_model: Option<PathBuf>,
}

fn parse_args<I, S>(args: I) -> Result<CliAction, String>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut opts = CliOptions::default();
    let mut iter = args.into_iter().map(Into::into);
    // Skip argv[0].
    let _ = iter.next();

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--help" | "-h" => return Ok(CliAction::Help),
            "--version" | "-V" => return Ok(CliAction::Version),
            "--tray" => opts.start_in_tray = true,
            "--after-install" => opts.after_install = true,
            "--data-dir" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "missing path after --data-dir".to_string())?;
                if val.is_empty() {
                    return Err("--data-dir requires a non-empty path".to_string());
                }
                opts.data_dir = Some(PathBuf::from(val));
            }
            "--use-model" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "missing path after --use-model".to_string())?;
                if val.is_empty() {
                    return Err("--use-model requires a non-empty path".to_string());
                }
                opts.use_model = Some(PathBuf::from(val));
            }
            other => {
                if let Some(val) = other.strip_prefix("--data-dir=") {
                    if val.is_empty() {
                        return Err("--data-dir requires a non-empty path".to_string());
                    }
                    opts.data_dir = Some(PathBuf::from(val));
                } else if let Some(val) = other.strip_prefix("--use-model=") {
                    if val.is_empty() {
                        return Err("--use-model requires a non-empty path".to_string());
                    }
                    opts.use_model = Some(PathBuf::from(val));
                } else {
                    return Err(format!("unknown argument: {other}"));
                }
            }
        }
    }

    Ok(CliAction::Run(opts))
}

fn print_help() {
    println!(
        "\
Handcraft {} — Private, offline writing assistant

USAGE:
    handcraft [OPTIONS]

OPTIONS:
    --tray                Start minimized to the system tray
    --after-install       Open the setup wizard after installation
    --data-dir <PATH>     Override the application data directory
    --use-model <PATH>    Import and activate a local .gguf model on startup
    -V, --version         Print version information
    -h, --help            Print this help message",
        env!("CARGO_PKG_VERSION")
    );
}

/// On Windows, the release binary uses `windows_subsystem = \"windows\"`, which
/// detaches from the parent console. Re-attach for CLI/headless output.
fn attach_parent_console_if_needed(is_gui: bool) {
    #[cfg(windows)]
    if !is_gui {
        unsafe {
            use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
            // Intentionally ignore: fails if launched without a parent console (e.g. Task Scheduler).
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
    #[cfg(not(windows))]
    let _ = is_gui;
}

fn main() -> ExitCode {
    let started_at = Instant::now();

    let opts = match parse_args(std::env::args_os().map(|s| s.to_string_lossy().into_owned())) {
        Ok(CliAction::Help) => {
            attach_parent_console_if_needed(false);
            print_help();
            return ExitCode::SUCCESS;
        }
        Ok(CliAction::Version) => {
            attach_parent_console_if_needed(false);
            println!("handcraft {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Ok(CliAction::Run(opts)) => opts,
        Err(err) => {
            attach_parent_console_if_needed(false);
            eprintln!("error: {err}");
            eprintln!("Try 'handcraft --help' for more information.");
            return ExitCode::from(2);
        }
    };

    let data_dir = match opts.data_dir {
        Some(dir) => dir,
        None => match handcraft_os::resolve_data_dir() {
            Ok(dir) => dir,
            Err(err) => {
                eprintln!("failed to resolve data directory: {err}");
                return ExitCode::FAILURE;
            }
        },
    };

    let _instance_lock = match SingleInstanceLock::try_acquire(&data_dir) {
        Ok(Some(lock)) => lock,
        Ok(None) => return ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("failed to acquire single-instance lock: {err}");
            return ExitCode::FAILURE;
        }
    };

    let _log_guard = init_tracing(&data_dir, cfg!(debug_assertions));
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        data_dir = %data_dir.display(),
        start_in_tray = opts.start_in_tray,
        "starting handcraft"
    );

    let adapters = match handcraft_os::adapters(&data_dir) {
        Ok(adapters) => adapters,
        Err(err) => {
            tracing::error!(error = %err, "failed to initialize OS adapters");
            eprintln!("failed to initialize OS adapters: {err}");
            return ExitCode::FAILURE;
        }
    };

    let state = match AppState::build(data_dir, adapters) {
        Ok(state) => state,
        Err(err) => {
            tracing::error!(error = %err, "failed to build application state");
            eprintln!("failed to build application state: {err}");
            return ExitCode::FAILURE;
        }
    };

    // Without a usable OpenGL 3 driver (virtual machines, remote desktops, build servers)
    // draw with the software renderer instead of failing to start.
    if !handcraft_os::shell::opengl_usable() {
        tracing::warn!("no usable OpenGL driver; using the software renderer");
        let selected = slint::BackendSelector::new()
            .backend_name("winit".into())
            .renderer_name("software".into())
            .select();
        if let Err(err) = selected {
            tracing::warn!(error = %err, "could not select the software renderer");
        }
    }

    let window = match MainWindow::new() {
        Ok(win) => win,
        Err(err) => {
            tracing::error!(error = %err, "failed to create main window");
            eprintln!("failed to create main window: {err}");
            return ExitCode::FAILURE;
        }
    };

    let popup = match PopupWindow::new() {
        Ok(win) => win,
        Err(err) => {
            tracing::error!(error = %err, "failed to create popup window");
            eprintln!("failed to create popup window: {err}");
            return ExitCode::FAILURE;
        }
    };

    let pill_win = match PillWindow::new() {
        Ok(win) => win,
        Err(err) => {
            tracing::error!(error = %err, "failed to create pill window");
            eprintln!("failed to create pill window: {err}");
            return ExitCode::FAILURE;
        }
    };
    let stitch_win = match StitchWindow::new() {
        Ok(win) => win,
        Err(err) => {
            tracing::error!(error = %err, "failed to create stitch window");
            eprintln!("failed to create stitch window: {err}");
            return ExitCode::FAILURE;
        }
    };
    let underline_win = match UnderlineWindow::new() {
        Ok(win) => win,
        Err(err) => {
            tracing::error!(error = %err, "failed to create underline window");
            eprintln!("failed to create underline window: {err}");
            return ExitCode::FAILURE;
        }
    };
    let setup_win = match SetupWindow::new() {
        Ok(win) => win,
        Err(err) => {
            tracing::error!(error = %err, "failed to create setup window");
            eprintln!("failed to create setup window: {err}");
            return ExitCode::FAILURE;
        }
    };

    let state_for_ui = std::sync::Arc::clone(&state);
    let weak_for_rt = window.as_weak();
    let weak_popup_for_rt = popup.as_weak();
    let tray_slot = ui::TraySlot::default();
    let tray_for_rt = tray_slot.clone();
    let rt = match BackgroundRuntime::start(state, move |st, cmd| {
        ui::dispatch_command(
            st,
            weak_for_rt.clone(),
            weak_popup_for_rt.clone(),
            tray_for_rt.clone(),
            cmd,
        )
    }) {
        Ok(rt) => Rc::new(rt),
        Err(err) => {
            tracing::error!(error = %err, "failed to start background runtime");
            eprintln!("failed to start background runtime: {err}");
            return ExitCode::FAILURE;
        }
    };

    if let Some(model_path) = opts.use_model {
        rt.send(AppCommand::ImportAndActivateModel { path: model_path });
    }

    let windows = ui::GuiWindows {
        main: window,
        popup,
        pill: pill_win,
        stitch: stitch_win,
        underline: underline_win,
        setup: setup_win,
    };
    if let Err(err) = ui::run_gui(
        state_for_ui,
        windows,
        &rt,
        &tray_slot,
        opts.start_in_tray,
        opts.after_install,
        started_at,
    ) {
        tracing::error!(error = %err, "window event loop error");
        eprintln!("window event loop error: {err}");
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{CliAction, CliOptions, parse_args};

    #[test]
    fn parse_args_supports_all_documented_flags() {
        let parsed = parse_args([
            "handcraft",
            "--tray",
            "--data-dir",
            "C:\\temp\\hc",
            "--use-model=C:\\models\\test.gguf",
        ])
        .expect("parse valid args");

        assert_eq!(
            parsed,
            CliAction::Run(CliOptions {
                start_in_tray: true,
                after_install: false,
                data_dir: Some(PathBuf::from("C:\\temp\\hc")),
                use_model: Some(PathBuf::from("C:\\models\\test.gguf")),
            })
        );
    }

    #[test]
    fn parse_args_handles_help_and_version() {
        assert_eq!(
            parse_args(["handcraft", "--help"]).expect("help"),
            CliAction::Help
        );
        assert_eq!(
            parse_args(["handcraft", "--version"]).expect("version"),
            CliAction::Version
        );
    }

    #[test]
    fn parse_args_rejects_unknown_flags_and_missing_values() {
        assert!(parse_args(["handcraft", "--unknown"]).is_err());
        assert!(parse_args(["handcraft", "--data-dir"]).is_err());
        assert!(parse_args(["handcraft", "--use-model="]).is_err());
    }
}
