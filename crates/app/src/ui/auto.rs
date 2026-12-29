//! Auto mode on the background runtime: the typing-pause poller and its commands.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use handcraft_core::assist::AssistService;
use handcraft_core::autofix::controller::VisualCue;
use handcraft_core::autofix::pause::{self, SHORT_PAUSE};
use handcraft_core::autofix::{
    AutoDeps, AutoFixController, AutoStatus, PauseDetector, PauseEvent,
    find_misspellings_with_caret,
};
use handcraft_core::bridge::ScreenRect;
use handcraft_core::inference::{EngineStatus, RuntimeParams};
use handcraft_core::prefs::Prefs;
use handcraft_core::sound::Cue;
use slint::Weak;

use crate::MainWindow;
use crate::bootstrap::state::AppState;
use crate::ui::toast::{ToastKind, show_toast};
use crate::ui::{pill, underline};

static SLOW_UNDERLINE_APPS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

fn slow_underline_apps() -> &'static Mutex<HashSet<String>> {
    SLOW_UNDERLINE_APPS.get_or_init(|| Mutex::new(HashSet::new()))
}

/// How often the poller looks at the idle time while auto mode is on.
const POLL_ACTIVE: Duration = Duration::from_millis(250);
/// How often it wakes up while auto mode is off.
const POLL_OFF: Duration = Duration::from_secs(1);
/// How long our own paste or undo keystrokes are ignored.
const OWN_INPUT_WINDOW_MS: u64 = 900;

fn needs_setup(state: &AppState) -> bool {
    !state.readiness().is_ready()
}

/// Pushes preferences and the engine kind to the pill.
pub fn publish_prefs(state: &AppState) {
    let prefs = state.prefs_now();
    let readiness = state.readiness();
    let provider_name = match &readiness {
        handcraft_core::engine_config::Readiness::Api { provider } => (*provider).to_string(),
        _ => String::new(),
    };
    underline::post_prefs(&prefs);
    pill::post_prefs(
        prefs,
        readiness.is_cloud(),
        !readiness.is_ready(),
        provider_name,
    );
}

/// Builds the controller and starts the typing-pause poller. Runs inside the tokio runtime.
pub fn start(state: Arc<AppState>, main: Weak<MainWindow>) {
    let handle = tokio::runtime::Handle::current();

    let st_ready = Arc::clone(&state);
    let st_prefs = Arc::clone(&state);
    let st_loaded = Arc::clone(&state);
    let st_warm = Arc::clone(&state);
    let st_model = Arc::clone(&state);
    let assist: Arc<dyn AssistService> = state.assist.clone();
    let state_for_status = Arc::clone(&state);
    let main_for_status = main.clone();
    let deps = AutoDeps {
        bridge: Arc::clone(&state.bridge),
        assist,
        readiness: Arc::new(move || st_ready.readiness()),
        prefs: Arc::new(move || st_prefs.prefs_now()),
        engine_loaded: Arc::new(move || {
            matches!(st_loaded.engine.status(), EngineStatus::Ready { .. })
        }),
        warm: Arc::new(move || {
            let st = Arc::clone(&st_warm);
            handle.spawn(async move { warm_local_model(&st).await });
        }),
        status: Arc::new(move |status: AutoStatus, anchor| {
            if matches!(status, AutoStatus::Fixed { .. }) {
                state_for_status.record_storage_write_and_maybe_clean();
                underline::post_hide();
                let state_refresh = Arc::clone(&state_for_status);
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    refresh_underlines(state_refresh).await;
                });
            }
            if !matches!(status, AutoStatus::Checking | AutoStatus::WakingUp) {
                underline::post_indicator(None, "none", 0.0);
                push_api_usage(&state_for_status, &main_for_status);
            }
            pill::post_status(status, anchor);
        }),
        visual: Some(Arc::new(|cue| match cue {
            VisualCue::Preview { anchor, rects } => {
                let typed = rects
                    .into_iter()
                    .map(|(r, is_spell)| (r, if is_spell { "spell" } else { "grammar" }))
                    .collect();
                underline::post_typed_underlines(anchor, typed);
            }
            VisualCue::FlashGreen { anchor, rects } => {
                underline::post_green_flash(anchor, rects);
            }
        })),
        history: Some(Arc::clone(&state.history)),
        model_id: Some(Arc::new(move || st_model.current_model_id())),
    };
    let controller = AutoFixController::new(deps);
    // Intentionally ignore: a second start keeps the first controller.
    let _ = state.auto.set(Arc::clone(&controller));
    publish_prefs(&state);

    let st_clean = Arc::clone(&state);
    tokio::task::spawn_blocking(move || {
        if let Err(err) = st_clean.run_storage_cleanup() {
            tracing::warn!(error = %err, "startup storage cleanup failed");
        }
    });

    tokio::spawn(async move {
        poll_typing(state, controller).await;
    });
}

async fn warm_local_model(state: &AppState) {
    let Some(cfg) = state.active_model_config() else {
        return;
    };
    let params = RuntimeParams {
        prefix_dir: state.data_dir.join("prefixes"),
        ..RuntimeParams::default()
    };
    if let Err(err) = state.engine.ensure_loaded(&cfg, params).await {
        tracing::warn!(error = %err, "could not wake the local model");
    }
}

/// Notice text when auto mode is turned on or off.
pub fn auto_mode_notice(enabled: bool) -> &'static str {
    if enabled {
        "Auto mode ON · fixes when you pause typing"
    } else {
        "Auto mode OFF · nothing will be auto-fixed"
    }
}

/// Notice text when auto mode is paused or resumed for one app.
pub fn app_pause_notice(app: &str, paused: bool, auto_enabled: bool) -> String {
    if paused {
        format!("Paused in {app} · other apps still auto-fix")
    } else if auto_enabled {
        format!("Resumed in {app}")
    } else {
        format!("Resumed in {app} · auto mode is OFF")
    }
}

async fn poll_typing(state: Arc<AppState>, controller: Arc<AutoFixController>) {
    let mut detector = PauseDetector::default();
    let mut typing = false;
    let mut autooff_shown = false;
    let mut paused_burst_checked = false;
    let mut paused_in_app = false;
    let mut cached_focus_rect: Option<ScreenRect> = None;
    let mut last_focus_probe = Instant::now() - Duration::from_secs(10);
    loop {
        let prefs = state.prefs_now();
        let enabled = prefs.auto_enabled;
        tokio::time::sleep(if enabled { POLL_ACTIVE } else { POLL_OFF }).await;
        if state.input_is_ours() {
            continue;
        }
        let Some(idle) = state.bridge.idle_millis() else {
            // No idle probe on this platform: auto mode cannot tell when typing stops.
            tokio::time::sleep(Duration::from_secs(30)).await;
            continue;
        };
        if !enabled {
            paused_burst_checked = false;
            paused_in_app = false;
            if typing {
                typing = false;
                pill::post_typing(false);
                underline::post_indicator(None, "none", 0.0);
            }
            if idle < SHORT_PAUSE.as_millis() as u64 && !autooff_shown {
                autooff_shown = true;
                let bridge = Arc::clone(&state.bridge);
                let rules = prefs.rules.clone();
                if let Ok(Ok(snap)) =
                    tokio::task::spawn_blocking(move || bridge.snapshot_field()).await
                    && !snap.read_only
                    && rules.check(&snap.process_name, false).is_ok()
                {
                    pill::post_auto_off();
                }
            } else if idle >= 4_000 {
                autooff_shown = false;
            }
            continue;
        }
        autooff_shown = false;
        // Look up the focused app once per typing burst to detect paused apps.
        if idle < SHORT_PAUSE.as_millis() as u64 {
            if !paused_burst_checked {
                paused_burst_checked = true;
                let bridge = Arc::clone(&state.bridge);
                let blocked = prefs.rules.blocked.clone();
                paused_in_app = if let Ok(Ok(snap)) =
                    tokio::task::spawn_blocking(move || bridge.snapshot_field()).await
                {
                    blocked
                        .iter()
                        .any(|b| b.eq_ignore_ascii_case(&snap.process_name))
                } else {
                    false
                };
                if paused_in_app {
                    if typing {
                        typing = false;
                        pill::post_typing(false);
                        underline::post_indicator(None, "none", 0.0);
                    }
                    pill::post_paused_here();
                }
            }
        } else if idle >= 4_000 {
            paused_burst_checked = false;
            paused_in_app = false;
        }
        if paused_in_app {
            if typing {
                typing = false;
                pill::post_typing(false);
                underline::post_indicator(None, "none", 0.0);
            }
            continue;
        }
        let long_pause = Duration::from_millis(u64::from(prefs.auto_pause_ms.clamp(1_500, 10_000)));
        let idle_dur = Duration::from_millis(idle);
        match detector.observe(idle_dur, long_pause) {
            PauseEvent::Active => {
                controller.on_activity();
                underline::post_hide();
                if prefs.typing_anim_enabled
                    && last_focus_probe.elapsed() >= Duration::from_millis(500)
                {
                    last_focus_probe = Instant::now();
                    let bridge = Arc::clone(&state.bridge);
                    if let Ok(rect) = tokio::task::spawn_blocking(move || bridge.focus_rect()).await
                    {
                        cached_focus_rect = rect;
                    }
                }
                if prefs.typing_anim_enabled {
                    underline::post_indicator(cached_focus_rect, "typing", 0.0);
                }
                if !typing {
                    typing = true;
                    pill::post_typing(true);
                }
            }
            PauseEvent::ShortPause => {
                typing = false;
                pill::post_typing(false);
                if cached_focus_rect.is_none()
                    && last_focus_probe.elapsed() >= Duration::from_millis(500)
                {
                    last_focus_probe = Instant::now();
                    let bridge = Arc::clone(&state.bridge);
                    if let Ok(rect) = tokio::task::spawn_blocking(move || bridge.focus_rect()).await
                    {
                        cached_focus_rect = rect;
                    }
                }
                let prog = pause::progress(idle_dur, long_pause);
                pill::post_countdown(prog);
                underline::post_indicator(cached_focus_rect, "loading", prog);
                let s = Arc::clone(&state);
                tokio::spawn(async move { refresh_underlines(s).await });
            }
            PauseEvent::Settle => {
                let c = Arc::clone(&controller);
                tokio::spawn(async move { c.on_settle_at(idle_dur).await });
            }
            PauseEvent::Prepare => {
                let c = Arc::clone(&controller);
                tokio::spawn(async move { c.prepare().await });
            }
            PauseEvent::Paused => {
                typing = false;
                pill::post_typing(false);
                underline::post_indicator(cached_focus_rect, "loading", 1.0);
                let c = Arc::clone(&controller);
                tokio::spawn(async move { c.on_pause_at(idle_dur).await });
            }
            PauseEvent::Quiet => {
                if detector.is_pending() && idle_dur >= SHORT_PAUSE && idle_dur < long_pause {
                    let prog = pause::progress(idle_dur, long_pause);
                    pill::post_countdown(prog);
                    underline::post_indicator(cached_focus_rect, "loading", prog);
                }
            }
        }
    }
}

/// Undoes the last automatic fix (hotkey or the Undo chip).
pub async fn handle_undo(state: Arc<AppState>) {
    let Some(auto) = state.auto.get() else {
        return;
    };
    state.ignore_input_for(OWN_INPUT_WINDOW_MS);
    if auto.undo_last().await {
        pill::post_cue(Cue::Undo, false);
    }
}

/// Restores the original text of the last fix (Ctrl+Alt+O or the Original chip).
pub async fn handle_restore_original(state: Arc<AppState>) {
    let Some(auto) = state.auto.get() else {
        return;
    };
    state.ignore_input_for(OWN_INPUT_WINDOW_MS);
    if auto.restore_original().await {
        pill::post_cue(Cue::Undo, false);
    }
}

/// Re-applies the last fix after restoring the original text.
pub async fn handle_reapply_last(state: Arc<AppState>) {
    let Some(auto) = state.auto.get() else {
        return;
    };
    state.ignore_input_for(OWN_INPUT_WINDOW_MS);
    auto.reapply_last().await;
}

/// Accepts the suggestion waiting in the pill.
pub async fn handle_accept(state: Arc<AppState>) {
    let Some(auto) = state.auto.get() else {
        return;
    };
    state.ignore_input_for(OWN_INPUT_WINDOW_MS);
    auto.accept_suggestion().await;
}

/// Pauses or resumes auto mode for the app currently being typed in.
pub async fn handle_pause_current_app(state: Arc<AppState>, main: Weak<MainWindow>) {
    let bridge = Arc::clone(&state.bridge);
    let snapshot = tokio::task::spawn_blocking(move || bridge.snapshot_field()).await;
    let process = match snapshot {
        Ok(Ok(s)) => s.process_name,
        _ => {
            pill::post_info("Click in a text box first".to_string());
            return;
        }
    };
    if process.is_empty() {
        return;
    }
    let mut prefs = state.prefs_now();
    let lower = process.to_ascii_lowercase();
    let message = if let Some(i) = prefs
        .rules
        .blocked
        .iter()
        .position(|b| b.eq_ignore_ascii_case(&lower))
    {
        prefs.rules.blocked.remove(i);
        app_pause_notice(&process, false, prefs.auto_enabled)
    } else {
        prefs.rules.blocked.push(lower);
        app_pause_notice(&process, true, prefs.auto_enabled)
    };
    state.set_prefs(prefs.clone());
    publish_prefs(&state);
    push_prefs(&main, &prefs);
    pill::post_info(message);
}

/// Hides or shows the pill.
pub async fn handle_toggle_pill(state: Arc<AppState>, main: Weak<MainWindow>) {
    let mut prefs = state.prefs_now();
    prefs.pill_hidden = !prefs.pill_hidden;
    let hidden = prefs.pill_hidden;
    state.set_prefs(prefs.clone());
    pill::post_visibility(hidden);
    push_prefs(&main, &prefs);
}

/// Saves preferences edited in Settings.
pub async fn handle_save_prefs(state: Arc<AppState>, prefs: Prefs) {
    let use_gpu = prefs.use_gpu;
    state.set_prefs(prefs);
    publish_prefs(&state);
    apply_worker_preference(&state, use_gpu).await;
}

/// Points the local worker at the GPU or CPU build according to the saved preference.
///
/// Re-resolving to the build that is already active is a cheap no-op, so this is safe
/// to run on every save.
async fn apply_worker_preference(state: &AppState, use_gpu: bool) {
    let prefer_gpu = use_gpu && state.has_discrete_gpu;
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let Some(exe_dir) = exe.parent() else {
        return;
    };
    if let Err(err) = state
        .worker
        .reselect_worker(exe_dir, crate::bootstrap::state::cpu_has_avx2(), prefer_gpu)
        .await
    {
        tracing::warn!(
            error = %err,
            prefer_gpu,
            "failed to switch the local worker build"
        );
    }
}

/// Runs storage cleanup on demand and pushes updated usage to Settings.
pub async fn handle_clean_storage_now(state: Arc<AppState>, main: Weak<MainWindow>) {
    let st = Arc::clone(&state);
    let res = tokio::task::spawn_blocking(move || st.run_storage_cleanup()).await;
    match res {
        Ok(Ok(report)) => {
            push_storage_status(&state, &main);
            let mb = report.deleted_bytes as f64 / (1024.0 * 1024.0);
            show_toast(
                &main,
                format!("Cleaned {} items ({mb:.1} MB)", report.deleted_rows),
                ToastKind::Success,
            );
        }
        Ok(Err(err)) => show_toast(&main, err.to_string(), ToastKind::Error),
        Err(err) => tracing::error!(error = %err, "clean storage task panicked"),
    }
}

/// Pushes live storage usage and over-limit warning to Settings.
pub fn push_storage_status(state: &AppState, weak: &Weak<MainWindow>) {
    let prefs = state.prefs_now();
    let (cache_b, hist_b) =
        handcraft_core::storage_cleaner::logical_storage_bytes(&state.db).unwrap_or((0, 0));
    let limit_mb = prefs.storage_limit_mb.clamp(20, 50);
    let limit_bytes = u64::from(limit_mb) * 1024 * 1024;
    let over_limit = prefs.clean_only_marked && cache_b.saturating_add(hist_b) > limit_bytes;
    let cache_mb = cache_b as f64 / (1024.0 * 1024.0);
    let hist_mb = hist_b as f64 / (1024.0 * 1024.0);
    let text = format!("Cache {cache_mb:.1} MB · History {hist_mb:.1} MB · Limit {limit_mb} MB");
    let weak = weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(win) = weak.upgrade() {
            win.set_storage_usage_text(text.into());
            win.set_storage_over_limit_warning(over_limit);
        }
    });
}

async fn set_auto_enabled(state: &AppState, main: &Weak<MainWindow>, enabled: bool) {
    let mut prefs = state.prefs_now();
    prefs.auto_enabled = enabled;
    state.set_prefs(prefs.clone());
    publish_prefs(state);
    push_prefs(main, &prefs);
}

/// Enables auto mode from the pill's "Auto ○" chip and persists the preference.
pub async fn handle_enable_auto_mode(state: Arc<AppState>, main: Weak<MainWindow>) {
    set_auto_enabled(&state, &main, true).await;
    pill::post_auto_mode(true, auto_mode_notice(true).to_string());
}

/// Toggles auto mode on or off (`Ctrl+Alt+A`).
pub async fn handle_toggle_auto(state: Arc<AppState>, main: Weak<MainWindow>) {
    let next = !state.prefs_now().auto_enabled;
    set_auto_enabled(&state, &main, next).await;
    pill::post_auto_mode(next, auto_mode_notice(next).to_string());
}

static LAST_ENGINE_TOGGLE: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();

/// Switches the active engine between API and Local (`Ctrl+Alt+E`).
pub async fn handle_toggle_engine(state: Arc<AppState>, main: Weak<MainWindow>) {
    let now = Instant::now();
    let gate = LAST_ENGINE_TOGGLE.get_or_init(|| Mutex::new(None));
    {
        let mut guard = match gate.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if guard.is_some_and(|prev| now.duration_since(prev) < Duration::from_millis(800)) {
            return;
        }
        *guard = Some(now);
    }

    use handcraft_core::engine_config::{EngineChoice, Readiness, ToggleRefusal, toggle_target};
    let local_available = state.active_model_config().is_some();
    let api_available = state.engine_cfg.api_config().ok().flatten().is_some();
    let current = match state.readiness() {
        Readiness::Api { .. } => EngineChoice::Api,
        _ => EngineChoice::Local,
    };

    let target = match toggle_target(current, local_available, api_available) {
        Ok(t) => t,
        Err(ToggleRefusal::NoApi) => {
            pill::post_info("No API set up. Open Settings.".to_string());
            return;
        }
        Err(ToggleRefusal::NoLocal) => {
            pill::post_info("No local model installed.".to_string());
            return;
        }
        Err(ToggleRefusal::NothingAvailable) => {
            pill::post_info("No API or local model set up.".to_string());
            return;
        }
    };

    if let Err(err) = state.engine_cfg.set_choice(target) {
        tracing::warn!(error = %err, "failed to save engine choice");
        return;
    }
    let readiness = state.apply_engine_choice().await;
    if let Some(auto) = state.auto.get() {
        auto.reset_backoff();
    }
    publish_prefs(&state);
    crate::ui::settings::push_api_state(&state, &main);

    match target {
        EngineChoice::Local => {
            let loaded = matches!(state.engine.status(), EngineStatus::Ready { .. });
            if !loaded {
                pill::post_info("Local - warming up".to_string());
                let st = Arc::clone(&state);
                tokio::spawn(async move {
                    warm_local_model(&st).await;
                    pill::post_info("Local - nothing leaves this PC".to_string());
                });
            } else {
                pill::post_info("Local - nothing leaves this PC".to_string());
            }
        }
        EngineChoice::Api => {
            let prefs = state.prefs_now();
            if !prefs.api_auto_opt_in {
                pill::post_info("API on - turn on auto checks for the API in Settings".to_string());
            } else {
                let provider = match readiness {
                    Readiness::Api { provider } => provider,
                    _ => "API",
                };
                pill::post_info(format!("API on - text you fix is sent to {provider}"));
            }
        }
    }
}

/// Shows the setup card's recommendation.
pub async fn handle_prepare_setup(state: Arc<AppState>) {
    if let Some((_, label)) = crate::ui::models::recommended_model(&state).await {
        pill::post_recommendation(label);
    }
}

/// Downloads the recommended model, makes it active and closes the setup card.
pub async fn handle_download_recommended(state: Arc<AppState>, main: Weak<MainWindow>) {
    let Some((id, label)) = crate::ui::models::recommended_model(&state).await else {
        pill::post_setup_busy(false, String::new());
        return;
    };
    let weak_start = main.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(win) = weak_start.upgrade() {
            win.set_setup_download_progress(0.0);
            win.set_setup_downloading(true);
        }
    });
    pill::post_setup_busy(true, format!("Downloading {label}. You can keep working."));
    let downloaded =
        crate::ui::models::handle_download_model(Arc::clone(&state), main.clone(), id.clone())
            .await;
    if !downloaded {
        pill::post_setup_busy(false, String::new());
        let weak_end = main.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(win) = weak_end.upgrade() {
                win.set_setup_download_progress(0.0);
                win.set_setup_downloading(false);
            }
        });
        return;
    }
    crate::ui::models::handle_use_model(Arc::clone(&state), main.clone(), id, true).await;
    if let Some(auto) = state.auto.get() {
        auto.reset_backoff();
    }
    publish_prefs(&state);
    pill::post_setup_busy(false, String::new());
    let ready = state.readiness().is_ready();
    let weak_end = main.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(win) = weak_end.upgrade() {
            win.set_setup_download_progress(0.0);
            win.set_setup_downloading(false);
            win.set_setup_engine_ready(ready);
        }
    });
    if needs_setup(&state) {
        show_toast(&main, "The model is not ready yet.", ToastKind::Error);
    }
}

/// Pushes live API usage counters to Settings.
pub fn push_api_usage(state: &AppState, weak: &Weak<MainWindow>) {
    let prefs = state.prefs_now();
    let cap = prefs.api_checks_per_hour;
    let this_hour = state
        .auto
        .get()
        .map_or(0, |auto| auto.api_checks_this_hour());
    let since_start = state.switch.api_usage().requests_started;
    let text = format!("This hour: {this_hour} of {cap} checks. Since start: {since_start}");
    let weak = weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(win) = weak.upgrade() {
            win.set_api_usage_text(text.into());
        }
    });
}

/// Shows the stored preferences in the Settings page.
pub fn push_prefs(weak: &Weak<MainWindow>, prefs: &Prefs) {
    let weak = weak.clone();
    let prefs = prefs.clone();
    // Intentionally ignore: UI event loop may have already exited during shutdown.
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(win) = weak.upgrade() {
            win.set_auto_enabled(prefs.auto_enabled);
            win.set_auto_pause_sec(prefs.auto_pause_ms as f32 / 1000.0);
            win.set_underline_spelling(prefs.underline_spelling);
            win.set_typing_anim_enabled(prefs.typing_anim_enabled);
            win.set_typing_style(i32::from(prefs.typing_style));
            win.set_typing_opacity(f32::from(prefs.typing_opacity));
            win.set_loading_style(i32::from(prefs.loading_style));
            win.set_loading_opacity(f32::from(prefs.loading_opacity));
            win.set_preview_changes(prefs.preview_changes);
            win.set_preview_ms(f32::from(prefs.preview_ms));
            win.set_api_auto_opt_in(prefs.api_auto_opt_in);
            win.set_api_mode_index(match prefs.api_mode {
                handcraft_core::prefs::ApiMode::Smart => 0,
                handcraft_core::prefs::ApiMode::Economy => 1,
            });
            win.set_api_checks_per_hour(f32::from(prefs.api_checks_per_hour));
            win.set_api_all_apps(prefs.rules.api_all_apps);
            win.set_api_allowed_apps(prefs.rules.api_allowed.join(", ").into());
            win.set_blocked_apps(prefs.rules.blocked.join(", ").into());
            win.set_pill_hidden(prefs.pill_hidden);
            win.set_use_gpu(prefs.use_gpu);
            win.set_sound_enabled(prefs.sound_enabled);
            win.set_ui_sounds(prefs.ui_sounds);
            win.set_hover_sounds(prefs.hover_sounds);
            win.set_sound_volume(f32::from(prefs.sound_volume));
            win.set_accent_index(pill::index_of_accent(prefs.accent));
            win.set_storage_auto_clean(prefs.storage_auto_clean);
            win.set_storage_limit_mb(f32::from(prefs.storage_limit_mb.clamp(20, 50)));
            win.set_clean_mode_index(if prefs.clean_only_marked { 1 } else { 0 });
            win.set_history_max_days_index(match prefs.history_max_days {
                7 => 1,
                30 => 2,
                90 => 3,
                _ => 0,
            });
        }
    });
}

/// Reads the Settings page into [`Prefs`] (keeps fields the page does not show).
pub fn prefs_from_window(win: &MainWindow, current: &Prefs) -> Prefs {
    use handcraft_core::autofix::AppRules;
    let mut p = current.clone();
    p.auto_enabled = win.get_auto_enabled();
    p.auto_pause_ms = (win.get_auto_pause_sec() * 1000.0)
        .round()
        .clamp(1_500.0, 10_000.0) as u32;
    p.underline_spelling = win.get_underline_spelling();
    p.typing_anim_enabled = win.get_typing_anim_enabled();
    p.typing_style = win.get_typing_style().clamp(0, 11) as u8;
    p.typing_opacity = win.get_typing_opacity().clamp(10.0, 100.0).round() as u8;
    p.loading_style = win.get_loading_style().clamp(0, 11) as u8;
    p.loading_opacity = win.get_loading_opacity().clamp(30.0, 100.0).round() as u8;
    p.preview_changes = win.get_preview_changes();
    p.preview_ms = win.get_preview_ms().clamp(0.0, 1500.0).round() as u16;
    p.api_auto_opt_in = win.get_api_auto_opt_in();
    p.api_mode = if win.get_api_mode_index() == 1 {
        handcraft_core::prefs::ApiMode::Economy
    } else {
        handcraft_core::prefs::ApiMode::Smart
    };
    p.api_checks_per_hour = win.get_api_checks_per_hour().round().clamp(
        f32::from(handcraft_core::autofix::MIN_API_CHECKS_PER_HOUR),
        f32::from(handcraft_core::autofix::MAX_API_CHECKS_PER_HOUR),
    ) as u16;
    p.rules.api_all_apps = win.get_api_all_apps();
    p.rules.api_allowed = AppRules::parse_list(win.get_api_allowed_apps().as_str());
    p.rules.blocked = AppRules::parse_list(win.get_blocked_apps().as_str());
    p.pill_hidden = win.get_pill_hidden();
    p.use_gpu = win.get_use_gpu();
    p.sound_enabled = win.get_sound_enabled();
    p.ui_sounds = win.get_ui_sounds();
    p.hover_sounds = win.get_hover_sounds();
    p.sound_volume = win.get_sound_volume().clamp(0.0, 100.0).round() as u8;
    p.accent = pill::accent_from_index(win.get_accent_index());
    p.storage_auto_clean = win.get_storage_auto_clean();
    p.storage_limit_mb = win.get_storage_limit_mb().round().clamp(20.0, 50.0) as u8;
    p.clean_only_marked = win.get_clean_mode_index() == 1;
    p.history_max_days = match win.get_history_max_days_index() {
        1 => 7,
        2 => 30,
        3 => 90,
        _ => 0,
    };
    p
}

async fn refresh_underlines(state: Arc<AppState>) {
    let prefs = state.prefs_now();
    if !prefs.auto_enabled || !prefs.underline_spelling {
        underline::post_hide();
        return;
    }
    let Some(words) = state.assist.word_lookup() else {
        return;
    };
    let started = Instant::now();
    let snap_res = if let Some(auto) = state.auto.get() {
        auto.snapshot_for_underlines().await
    } else {
        let bridge = Arc::clone(&state.bridge);
        tokio::task::spawn_blocking(move || bridge.snapshot_field())
            .await
            .unwrap_or(Err(handcraft_core::bridge::BridgeError::Os(
                "snapshot task failed".to_string(),
            )))
    };
    let Ok(snapshot) = snap_res else {
        underline::post_hide();
        return;
    };
    if snapshot.read_only
        || snapshot.process_name.is_empty()
        || prefs.rules.check(&snapshot.process_name, false).is_err()
    {
        underline::post_hide();
        return;
    }
    if slow_underline_apps()
        .lock()
        .map(|g| g.contains(&snapshot.process_name))
        .unwrap_or(false)
    {
        return;
    }
    let Some(anchor) = snapshot.anchor else {
        underline::post_hide();
        return;
    };
    let misses = find_misspellings_with_caret(
        snapshot.paragraph.expose(),
        snapshot.caret_utf16,
        words.as_ref(),
    );
    if misses.is_empty() {
        underline::post_hide();
        return;
    }
    let ranges: Vec<(usize, usize)> = misses
        .into_iter()
        .map(|m| (m.start_utf16, m.end_utf16))
        .collect();
    let bridge = Arc::clone(&state.bridge);
    let Ok(Ok(rects)) = tokio::task::spawn_blocking(move || bridge.word_rects(&ranges)).await
    else {
        underline::post_hide();
        return;
    };
    let ms = started.elapsed().as_millis() as u64;
    tracing::debug!(ms, count = rects.len(), "underline: refreshed");
    if ms >= 60
        && let Ok(mut g) = slow_underline_apps().lock()
    {
        g.insert(snapshot.process_name);
    }
    underline::post_underlines(anchor, rects);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_mode_notice_texts_match_spec() {
        assert_eq!(
            auto_mode_notice(true),
            "Auto mode ON · fixes when you pause typing"
        );
        assert_eq!(
            auto_mode_notice(false),
            "Auto mode OFF · nothing will be auto-fixed"
        );
    }

    #[test]
    fn app_pause_notice_texts_match_spec() {
        assert_eq!(
            app_pause_notice("WINWORD.EXE", true, true),
            "Paused in WINWORD.EXE · other apps still auto-fix"
        );
        assert_eq!(
            app_pause_notice("WINWORD.EXE", false, true),
            "Resumed in WINWORD.EXE"
        );
        assert_eq!(
            app_pause_notice("WINWORD.EXE", false, false),
            "Resumed in WINWORD.EXE · auto mode is OFF"
        );
    }
}
