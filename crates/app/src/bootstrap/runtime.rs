//! Dedicated background OS thread running a tokio `current_thread` runtime.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use tokio::sync::{mpsc, watch};

use super::state::AppState;

/// Interval between periodic idle-unload checks in [`BackgroundRuntime`].
const IDLE_CHECK_INTERVAL: Duration = Duration::from_secs(30);

/// Commands dispatched from the Slint UI thread to the background runtime.
#[derive(Debug, Clone)]
pub enum AppCommand {
    /// Load persisted settings and reconcile OS autostart state.
    LoadSettings,
    /// Enable or disable launching Handcraft on OS login (`--tray`).
    SetRunOnStartup {
        /// Desired autostart state.
        enabled: bool,
    },
    /// Connects a third-party API provider and unloads the local model.
    ConnectApi {
        /// Provider index from the Settings UI ComboBox.
        provider_index: i32,
        /// Custom OpenAI-compatible base URL (when provider_index == 6).
        base_url: String,
        /// Secret API key.
        api_key: String,
        /// Model identifier.
        model: String,
    },
    /// Tests a third-party API key and endpoint without switching modes.
    TestApi {
        /// Provider index from the Settings UI ComboBox.
        provider_index: i32,
        /// Custom OpenAI-compatible base URL (when provider_index == 6).
        base_url: String,
        /// Secret API key.
        api_key: String,
        /// Model identifier.
        model: String,
    },
    /// Updates the model name for an already-connected API provider using the vault key.
    UpdateModel {
        /// Provider index from the Settings UI ComboBox.
        provider_index: i32,
        /// Custom OpenAI-compatible base URL (when provider_index == 6).
        base_url: String,
        /// Model identifier.
        model: String,
    },
    /// Disconnects the third-party API provider and returns to local mode.
    DisconnectApi,
    /// Asks the connected API to recommend a low-RAM local model.
    RecommendLocalViaApi,
    /// Import a local `.gguf` file and mark it as the active model.
    ImportAndActivateModel {
        /// Path to the local `.gguf` file.
        path: PathBuf,
    },
    /// Warm the cache index after startup (with `INDEX_WARM_DELAY` on `--tray`).
    WarmStartup {
        /// Whether the app started in tray mode.
        start_in_tray: bool,
    },
    /// Global hotkey was pressed by the user.
    HotkeyPressed,
    /// User clicked Use/Copy on the Quick-fix card.
    UseQuickFix,
    /// User clicked Use/Copy on AI suggestion card `index`.
    UseSuggestion {
        /// Zero-based suggestion card index.
        index: usize,
    },
    /// Popup window was closed or cancelled.
    ClosePopup,
    /// Typing in the instruction box cancels any running assist request.
    CancelAssist,
    /// Submit a rewrite instruction from the popup instruction box.
    SubmitInstruction {
        /// Rewrite instruction text.
        instruction: String,
    },
    /// Run `ImprovePrompt` on the captured text.
    ImprovePrompt,
    /// Generate the next batch of suggestions up to `MAX_SUGGESTIONS`.
    MoreSuggestions,
    /// Load a page of cached entries.
    LoadCachePage {
        /// Zero-based page index.
        page: usize,
    },
    /// Delete a single cached entry by row ID.
    DeleteCacheEntry {
        /// Row ID to delete.
        id: i64,
        /// Current page index to refresh.
        page: usize,
    },
    /// Mark or unmark a cache entry.
    SetCacheMarked {
        /// Row ID.
        id: i64,
        /// Marked state.
        marked: bool,
        /// Current page index.
        page: usize,
    },
    /// Mark or unmark all cache entries on the current page.
    SelectCachePageMarked {
        /// Marked state.
        marked: bool,
        /// Current page index.
        page: usize,
    },
    /// Delete all marked cache entries.
    DeleteMarkedCache {
        /// Current page index.
        page: usize,
    },
    /// Clear all cached entries.
    ClearAllCache,
    /// Load a page of fix history entries.
    LoadHistoryPage {
        /// Zero-based page index.
        page: usize,
    },
    /// Delete a single history entry.
    DeleteHistoryEntry {
        /// Row ID to delete.
        id: i32,
        /// Current page index.
        page: usize,
    },
    /// Mark or unmark a history entry.
    SetHistoryMarked {
        /// Row ID.
        id: i32,
        /// Marked state.
        marked: bool,
        /// Current page index.
        page: usize,
    },
    /// Mark or unmark all history entries on the current page.
    SelectHistoryPageMarked {
        /// Marked state.
        marked: bool,
        /// Current page index.
        page: usize,
    },
    /// Delete all marked history entries.
    DeleteMarkedHistory {
        /// Current page index.
        page: usize,
    },
    /// Clear all history entries.
    ClearAllHistory,
    /// Copy history text to the clipboard.
    CopyHistoryText {
        /// Text to copy.
        text: String,
    },
    /// Run storage cleanup immediately and update the Settings usage readout.
    CleanStorageNow,
    /// Load setup wizard recommendations, changelog, and readiness.
    LoadSetupPage,
    /// Run a live Fix pass inside the setup wizard's "Try it" step.
    TrySetupFix {
        /// Sample text from the embedded editor.
        text: String,
    },
    /// Finish the setup wizard, persist prefs + autostart + done version.
    FinishSetup {
        /// Whether to start with Windows.
        autostart: bool,
        /// Preferences configured in the wizard.
        prefs: Box<handcraft_core::prefs::Prefs>,
    },
    /// Open the main window directly on the Setup wizard page.
    OpenMainSetup,
    /// Load hardware info, recommendation, and model list.
    LoadModelsPage,
    /// Run the memory bandwidth speed test.
    RunSpeedTest,
    /// Download or resume a catalog model.
    DownloadModel {
        /// Catalog model ID.
        model_id: String,
    },
    /// Pause an active model download.
    PauseDownload {
        /// Catalog model ID.
        model_id: String,
    },
    /// Cancel an active or paused model download and remove its partial file.
    CancelDownload {
        /// Catalog model ID.
        model_id: String,
    },
    /// Activate a downloaded or imported model.
    UseModel {
        /// Model ID.
        model_id: String,
        /// Whether the user confirmed an override warning.
        confirmed_override: bool,
    },
    /// Delete or remove a model.
    DeleteModel {
        /// Model ID.
        model_id: String,
    },
    /// Open a file dialog to import a local GGUF model.
    ImportGgufDialog,
    /// Periodically check whether the inference worker has exceeded `WORKER_IDLE_TIMEOUT`.
    CheckIdleUnload,
    /// Starts auto mode (called once the windows exist).
    StartAuto,
    /// Undo the last automatic fix.
    UndoAuto,
    /// Restore the original text of the last fix.
    RestoreOriginal,
    /// Re-apply the last fix after restoring the original text.
    ReapplyLast,
    /// Accept the suggestion waiting in the pill.
    AcceptSuggestion,
    /// A suggestion appeared or went away (the Tab shortcut follows it).
    SuggestionVisible(bool),
    /// Pause or resume auto mode in the app being typed in.
    PauseCurrentApp,
    /// Switch the active engine between API and Local (`Ctrl+Alt+E`).
    ToggleEngine,
    /// Turn auto mode on or off (`Ctrl+Alt+A`).
    ToggleAuto,
    /// Hide or show the pill.
    TogglePill,
    /// Save preferences edited in Settings.
    SavePrefs(Box<handcraft_core::prefs::Prefs>),
    /// Persist one hotkey binding; roll back to `rollback` on failure.
    SaveHotkey {
        action: handcraft_core::hotkeys::HotkeyAction,
        binding: Option<handcraft_core::hotkeys::Binding>,
        rollback: Option<handcraft_core::hotkeys::Binding>,
    },
    /// Persist a swap of two hotkey bindings; roll back on failure.
    SaveHotkeySwap {
        a: handcraft_core::hotkeys::HotkeyAction,
        b: handcraft_core::hotkeys::HotkeyAction,
        new_a: Option<handcraft_core::hotkeys::Binding>,
        new_b: Option<handcraft_core::hotkeys::Binding>,
        old_a: Option<handcraft_core::hotkeys::Binding>,
        old_b: Option<handcraft_core::hotkeys::Binding>,
    },
    /// Persist all hotkey bindings after Reset all; roll back on failure.
    SaveAllHotkeys {
        bindings: Vec<(
            handcraft_core::hotkeys::HotkeyAction,
            Option<handcraft_core::hotkeys::Binding>,
        )>,
        old_bindings: Vec<(
            handcraft_core::hotkeys::HotkeyAction,
            Option<handcraft_core::hotkeys::Binding>,
        )>,
    },
    /// Turn auto mode on from the pill's "Auto ○" chip.
    EnableAutoMode,
    /// Look up the recommended model for the setup card.
    #[allow(dead_code)]
    PrepareSetupCard,
    /// Download the recommended model and make it active.
    DownloadRecommended,
    /// Request graceful shutdown of the background runtime.
    Shutdown,
}

/// Handle to the dedicated background runtime thread.
pub struct BackgroundRuntime {
    tx: mpsc::UnboundedSender<AppCommand>,
    shutdown_tx: watch::Sender<bool>,
    thread: Option<JoinHandle<()>>,
}

impl BackgroundRuntime {
    /// Starts the dedicated background OS thread with a `current_thread` tokio runtime.
    pub fn start<F>(state: Arc<AppState>, on_command: F) -> Result<Self, std::io::Error>
    where
        F: Fn(Arc<AppState>, AppCommand) -> Pin<Box<dyn Future<Output = ()> + Send>>
            + Send
            + Sync
            + 'static,
    {
        let (tx, mut rx) = mpsc::unbounded_channel::<AppCommand>();
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let thread = std::thread::Builder::new()
            .name("handcraft-rt".to_string())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(err) => {
                        tracing::error!(error = %err, "failed to build tokio runtime");
                        return;
                    }
                };

                rt.block_on(async move {
                    let handler = Arc::new(on_command);
                    let mut idle_tick = tokio::time::interval(IDLE_CHECK_INTERVAL);
                    idle_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                    loop {
                        tokio::select! {
                            maybe_cmd = rx.recv() => match maybe_cmd {
                                Some(AppCommand::Shutdown) | None => break,
                                Some(cmd) => {
                                    let st = Arc::clone(&state);
                                    let h = Arc::clone(&handler);
                                    tokio::spawn(async move {
                                        h(st, cmd).await;
                                    });
                                }
                            },
                            _ = idle_tick.tick() => {
                                let st = Arc::clone(&state);
                                let h = Arc::clone(&handler);
                                tokio::spawn(async move {
                                    h(st, AppCommand::CheckIdleUnload).await;
                                });
                            }
                            changed = shutdown_rx.changed() => {
                                if changed.is_err() || *shutdown_rx.borrow() {
                                    break;
                                }
                            }
                        }
                    }
                });
            })?;

        Ok(Self {
            tx,
            shutdown_tx,
            thread: Some(thread),
        })
    }

    /// Sends a command to the background runtime.
    pub fn send(&self, cmd: AppCommand) {
        // Intentionally ignore: channel only closes during shutdown.
        let _ = self.tx.send(cmd);
    }

    /// Returns a cloneable sender handle for non-blocking event callbacks.
    pub fn sender(&self) -> mpsc::UnboundedSender<AppCommand> {
        self.tx.clone()
    }

    /// Signals shutdown and joins the background runtime thread.
    pub fn shutdown(&mut self) {
        // Intentionally ignore: receiver may have already exited.
        let _ = self.shutdown_tx.send(true);
        // Intentionally ignore: channel only closes during shutdown.
        let _ = self.tx.send(AppCommand::Shutdown);
        if let Some(handle) = self.thread.take() {
            // Intentionally ignore: avoid panicking if background thread panicked.
            let _ = handle.join();
        }
    }
}

impl Drop for BackgroundRuntime {
    fn drop(&mut self) {
        self.shutdown();
    }
}
