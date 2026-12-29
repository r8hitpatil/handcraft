//! Slint UI event loop, system tray wiring, and command dispatch.

pub mod auto;
pub mod cache;
pub mod history;
pub mod models;
pub mod pill;
pub mod popup;
pub mod settings;
pub mod setup;
pub mod toast;
pub mod underline;

use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use handcraft_core::inference::EngineStatus;
use handcraft_core::sound::{Cue, cached_ui_wav};
use slint::winit_030::winit::event::{ElementState, WindowEvent};
use slint::winit_030::winit::keyboard::{KeyCode, PhysicalKey};
use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::winit_030::{EventResult, WinitWindowAccessor};
use slint::{CloseRequestResponse, ComponentHandle, ModelRc, VecModel, Weak};

use crate::bootstrap::runtime::{AppCommand, BackgroundRuntime};
use crate::bootstrap::state::AppState;
use crate::hotkey::{
    self, ApplyOutcome, Binding, HotkeyAction, HotkeyHandle, register_global_hotkey,
};
use crate::ui::toast::{ToastKind, show_toast};
use crate::{
    AppTray, HotkeyRowItem, MainWindow, PillWindow, PopupWindow, SetupWindow, SoundFx,
    StitchWindow, UnderlineWindow,
};

/// Shared handle allowing background tasks to update the system tray status line.
#[derive(Clone, Default)]
pub struct TraySlot {
    inner: Arc<Mutex<Option<TrayState>>>,
}

struct TrayState {
    weak: Weak<AppTray>,
    hotkey_available: bool,
}

impl TraySlot {
    /// Records the active [`AppTray`] handle and whether the global hotkey registered.
    pub fn set(&self, weak: Weak<AppTray>, hotkey_available: bool) {
        let mut guard = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        *guard = Some(TrayState {
            weak,
            hotkey_available,
        });
    }

    /// Updates the tray status line to reflect `status` when the hotkey is available.
    pub fn update_for_engine(&self, status: &EngineStatus) {
        let guard = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let Some(tray) = guard.as_ref() else {
            return;
        };
        if !tray.hotkey_available {
            return;
        }
        let weak = tray.weak.clone();
        let line = format_tray_status(status);
        // Intentionally ignore: UI event loop may have already exited during shutdown.
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(tray) = weak.upgrade() {
                tray.set_status_line(line.into());
            }
        });
    }

    /// Updates the tray's "Auto mode: On/Off" item.
    pub fn update_auto_enabled(&self, enabled: bool) {
        let guard = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let Some(tray) = guard.as_ref() else {
            return;
        };
        let weak = tray.weak.clone();
        // Intentionally ignore: UI event loop may have already exited during shutdown.
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(tray) = weak.upgrade() {
                tray.set_auto_enabled(enabled);
            }
        });
    }
}

/// Formats the system tray status line for an [`EngineStatus`].
pub fn format_tray_status(status: &EngineStatus) -> String {
    match status {
        EngineStatus::Unloaded => "Model unloaded".to_string(),
        EngineStatus::Loading => "Loading model…".to_string(),
        EngineStatus::Ready { model_id } => format!("Ready · {model_id}"),
        EngineStatus::Busy => "Working…".to_string(),
        EngineStatus::Failed(_) => "Model error".to_string(),
    }
}

/// Dispatches an [`AppCommand`] to the appropriate feature handler.
pub fn dispatch_command(
    state: Arc<AppState>,
    main_weak: Weak<MainWindow>,
    popup_weak: Weak<PopupWindow>,
    tray_slot: TraySlot,
    cmd: AppCommand,
) -> Pin<Box<dyn Future<Output = ()> + Send>> {
    Box::pin(async move {
        match cmd {
            AppCommand::LoadSettings => settings::handle_load_settings(state, main_weak).await,
            AppCommand::SetRunOnStartup { enabled } => {
                settings::handle_set_run_on_startup(state, main_weak, enabled).await;
            }
            AppCommand::ImportAndActivateModel { path } => {
                settings::handle_import_and_activate_model(state, main_weak, path).await;
            }
            AppCommand::WarmStartup { start_in_tray } => {
                popup::handle_warm_startup(state, start_in_tray).await;
            }
            AppCommand::HotkeyPressed => {
                popup::handle_hotkey_pressed(Arc::clone(&state), popup_weak).await;
                tray_slot.update_for_engine(&state.engine.status());
            }
            AppCommand::UseQuickFix => {
                popup::handle_use_suggestion(state, main_weak, popup_weak, true, 0).await;
            }
            AppCommand::UseSuggestion { index } => {
                popup::handle_use_suggestion(state, main_weak, popup_weak, false, index).await;
            }
            AppCommand::ClosePopup => {
                popup::handle_close_popup(state, popup_weak).await;
            }
            AppCommand::CancelAssist => {
                popup::handle_cancel_assist(state, popup_weak).await;
            }
            AppCommand::SubmitInstruction { instruction } => {
                popup::handle_submit_instruction(state, popup_weak, instruction).await;
            }
            AppCommand::ImprovePrompt => {
                popup::handle_improve_prompt(state, popup_weak).await;
            }
            AppCommand::MoreSuggestions => {
                popup::handle_more_suggestions(state, popup_weak).await;
            }
            AppCommand::LoadCachePage { page } => {
                cache::handle_load_cache_page(state, main_weak, page).await;
            }
            AppCommand::DeleteCacheEntry { id, page } => {
                cache::handle_delete_cache_entry(state, main_weak, id, page).await;
            }
            AppCommand::SetCacheMarked { id, marked, page } => {
                cache::handle_set_cache_marked(state, main_weak, id, marked, page).await;
            }
            AppCommand::SelectCachePageMarked { marked, page } => {
                cache::handle_select_cache_page_marked(state, main_weak, marked, page).await;
            }
            AppCommand::DeleteMarkedCache { page } => {
                cache::handle_delete_marked_cache(state, main_weak, page).await;
            }
            AppCommand::ClearAllCache => {
                cache::handle_clear_all_cache(state, main_weak).await;
            }
            AppCommand::LoadHistoryPage { page } => {
                history::handle_load_history_page(state, main_weak, page).await;
            }
            AppCommand::DeleteHistoryEntry { id, page } => {
                history::handle_delete_history_entry(state, main_weak, id, page).await;
            }
            AppCommand::SetHistoryMarked { id, marked, page } => {
                history::handle_set_history_marked(state, main_weak, id, marked, page).await;
            }
            AppCommand::SelectHistoryPageMarked { marked, page } => {
                history::handle_select_history_page_marked(state, main_weak, marked, page).await;
            }
            AppCommand::DeleteMarkedHistory { page } => {
                history::handle_delete_marked_history(state, main_weak, page).await;
            }
            AppCommand::ClearAllHistory => {
                history::handle_clear_all_history(state, main_weak).await;
            }
            AppCommand::CopyHistoryText { text } => {
                history::handle_copy_history_text(state, main_weak, text).await;
            }
            AppCommand::CleanStorageNow => {
                auto::handle_clean_storage_now(state, main_weak).await;
            }
            AppCommand::LoadSetupPage => {
                setup::handle_load_setup_page(state, main_weak).await;
            }
            AppCommand::TrySetupFix { text } => {
                setup::handle_try_setup_fix(state, main_weak, text).await;
            }
            AppCommand::FinishSetup { autostart, prefs } => {
                setup::handle_finish_setup(state, main_weak, autostart, *prefs).await;
            }
            AppCommand::OpenMainSetup => {
                setup::handle_load_setup_page(Arc::clone(&state), main_weak.clone()).await;
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(win) = main_weak.upgrade() {
                        win.set_active_tab("setup".into());
                        win.set_setup_step(1);
                        let _ = win.show();
                        win.set_acrylic(apply_window_glass(win.window()));
                        win.set_window_active(true);
                    }
                });
            }
            AppCommand::LoadModelsPage => {
                models::handle_load_models_page(state, main_weak).await;
            }
            AppCommand::RunSpeedTest => {
                models::handle_run_speed_test(state, main_weak).await;
            }
            AppCommand::DownloadModel { model_id } => {
                models::handle_download_model(state, main_weak, model_id).await;
            }
            AppCommand::PauseDownload { model_id } => {
                models::handle_pause_download(state, main_weak, model_id).await;
            }
            AppCommand::CancelDownload { model_id } => {
                models::handle_cancel_download(state, main_weak, model_id).await;
            }
            AppCommand::UseModel {
                model_id,
                confirmed_override,
            } => {
                models::handle_use_model(state, main_weak, model_id, confirmed_override).await;
            }
            AppCommand::DeleteModel { model_id } => {
                models::handle_delete_model(state, main_weak, model_id).await;
            }
            AppCommand::ImportGgufDialog => {
                models::handle_import_gguf_dialog(state, main_weak).await;
            }
            AppCommand::CheckIdleUnload => {
                state.engine.unload_if_idle().await;
                tray_slot.update_for_engine(&state.engine.status());
            }
            AppCommand::Shutdown => {}
            AppCommand::StartAuto => auto::start(state, main_weak),
            AppCommand::UndoAuto => auto::handle_undo(state).await,
            AppCommand::RestoreOriginal => auto::handle_restore_original(state).await,
            AppCommand::ReapplyLast => auto::handle_reapply_last(state).await,
            AppCommand::AcceptSuggestion => auto::handle_accept(state).await,
            AppCommand::SuggestionVisible(on) => {
                // Intentionally ignore: the event loop may already be shutting down.
                let _ = slint::invoke_from_event_loop(move || {
                    crate::hotkey::set_accept_shortcut(on);
                });
            }
            AppCommand::PauseCurrentApp => auto::handle_pause_current_app(state, main_weak).await,
            AppCommand::ToggleEngine => auto::handle_toggle_engine(state, main_weak).await,
            AppCommand::ToggleAuto => {
                auto::handle_toggle_auto(Arc::clone(&state), main_weak).await;
                tray_slot.update_auto_enabled(state.prefs_now().auto_enabled);
            }
            AppCommand::TogglePill => auto::handle_toggle_pill(state, main_weak).await,
            AppCommand::SavePrefs(prefs) => {
                let enabled = prefs.auto_enabled;
                auto::handle_save_prefs(Arc::clone(&state), *prefs).await;
                auto::push_storage_status(&state, &main_weak);
                tray_slot.update_auto_enabled(enabled);
            }
            AppCommand::SaveHotkey {
                action,
                binding,
                rollback,
            } => {
                let settings = Arc::clone(&state.settings);
                let b_save = binding.clone();
                let res = tokio::task::spawn_blocking(move || {
                    handcraft_core::hotkeys::save_binding(
                        settings.as_ref(),
                        action,
                        b_save.as_ref(),
                    )
                })
                .await;
                let failed = !matches!(res, Ok(Ok(())));
                if failed {
                    tracing::warn!(action = action.id(), "failed to save hotkey; rolling back");
                    let weak = main_weak.clone();
                    // Intentionally ignore: event loop may have exited.
                    let _ = slint::invoke_from_event_loop(move || {
                        hotkey::rollback_binding(action, rollback);
                        if let Some(win) = weak.upgrade() {
                            push_hotkeys(&win);
                        }
                    });
                }
            }
            AppCommand::SaveHotkeySwap {
                a,
                b,
                new_a,
                new_b,
                old_a,
                old_b,
            } => {
                let settings = Arc::clone(&state.settings);
                let res = tokio::task::spawn_blocking(move || {
                    handcraft_core::hotkeys::save_binding(settings.as_ref(), a, new_a.as_ref())
                        .and_then(|()| {
                            handcraft_core::hotkeys::save_binding(
                                settings.as_ref(),
                                b,
                                new_b.as_ref(),
                            )
                        })
                })
                .await;
                if !matches!(res, Ok(Ok(()))) {
                    tracing::warn!("failed to save swapped hotkeys; rolling back");
                    let weak = main_weak.clone();
                    // Intentionally ignore: event loop may have exited.
                    let _ = slint::invoke_from_event_loop(move || {
                        hotkey::rollback_swap(a, b, old_a, old_b);
                        if let Some(win) = weak.upgrade() {
                            push_hotkeys(&win);
                        }
                    });
                }
            }
            AppCommand::SaveAllHotkeys {
                bindings,
                old_bindings,
            } => {
                let settings = Arc::clone(&state.settings);
                let res = tokio::task::spawn_blocking(move || {
                    for (action, binding) in bindings {
                        handcraft_core::hotkeys::save_binding(
                            settings.as_ref(),
                            action,
                            binding.as_ref(),
                        )?;
                    }
                    Ok::<(), handcraft_core::settings::SettingsError>(())
                })
                .await;
                if !matches!(res, Ok(Ok(()))) {
                    tracing::warn!("failed to save reset hotkeys; rolling back");
                    let weak = main_weak.clone();
                    // Intentionally ignore: event loop may have exited.
                    let _ = slint::invoke_from_event_loop(move || {
                        hotkey::rollback_all(old_bindings);
                        if let Some(win) = weak.upgrade() {
                            push_hotkeys(&win);
                        }
                    });
                }
            }
            AppCommand::EnableAutoMode => {
                auto::handle_enable_auto_mode(Arc::clone(&state), main_weak).await;
                tray_slot.update_auto_enabled(state.prefs_now().auto_enabled);
            }
            AppCommand::PrepareSetupCard => auto::handle_prepare_setup(state).await,
            AppCommand::DownloadRecommended => {
                auto::handle_download_recommended(state, main_weak).await;
            }
            AppCommand::ConnectApi {
                provider_index,
                base_url,
                api_key,
                model,
            } => {
                settings::handle_connect_api(
                    state,
                    main_weak,
                    provider_index,
                    base_url,
                    api_key,
                    model,
                )
                .await;
            }
            AppCommand::TestApi {
                provider_index,
                base_url,
                api_key,
                model,
            } => {
                settings::handle_test_api(
                    state,
                    main_weak,
                    provider_index,
                    base_url,
                    api_key,
                    model,
                )
                .await;
            }
            AppCommand::UpdateModel {
                provider_index,
                base_url,
                model,
            } => {
                settings::handle_update_model(state, main_weak, provider_index, base_url, model)
                    .await;
            }
            AppCommand::DisconnectApi => {
                settings::handle_disconnect_api(state, main_weak).await;
            }
            AppCommand::RecommendLocalViaApi => {
                settings::handle_recommend_local(state, main_weak).await;
            }
        }
    })
}

/// Runs the Slint GUI event loop, wiring `MainWindow`, `PopupWindow`, `AppTray`, and global hotkey.
/// Every window the app owns.
pub struct GuiWindows {
    /// Main settings window.
    pub main: MainWindow,
    /// Hotkey popup card.
    pub popup: PopupWindow,
    /// The floating pill.
    pub pill: PillWindow,
    /// The in-field stitch overlay.
    pub stitch: StitchWindow,
    /// The spelling/grammar underline overlay.
    pub underline: UnderlineWindow,
    /// The first-run setup card.
    pub setup: SetupWindow,
}

pub fn run_gui(
    state: Arc<AppState>,
    windows: GuiWindows,
    rt: &Rc<BackgroundRuntime>,
    tray_slot: &TraySlot,
    start_in_tray: bool,
    after_install: bool,
    started_at: Instant,
) -> Result<(), slint::PlatformError> {
    let GuiWindows {
        main: window,
        popup,
        pill: pill_win,
        stitch: stitch_win,
        underline: underline_win,
        setup: setup_win,
    } = windows;
    underline::install(underline_win);
    window.set_app_version(env!("CARGO_PKG_VERSION").into());
    wire_callbacks(&window, &popup, rt, &state);
    {
        let weak_main = window.as_weak();
        let weak_api = window.as_weak();
        pill::install(
            Arc::clone(&state),
            rt,
            pill_win,
            stitch_win,
            setup_win,
            move || {
                if let Some(win) = weak_main.upgrade() {
                    // Intentionally ignore: showing a window cannot recover if the platform fails.
                    let _ = win.show();
                }
            },
            move || {
                if let Some(win) = weak_api.upgrade() {
                    win.set_active_tab("settings".into());
                    // Intentionally ignore: showing a window cannot recover if the platform fails.
                    let _ = win.show();
                }
            },
        );
    }

    let _hotkey = match register_global_hotkey(rt, state.settings.as_ref()) {
        Ok(handle) => {
            if let Some(notice) = handle.failed_notice() {
                pill::post_info(notice);
            }
            Some(handle)
        }
        Err(err) => {
            tracing::warn!(error = %err, "global hotkey registration failed");
            show_toast(&window.as_weak(), err.clone(), ToastKind::Error);
            pill::post_info(err);
            None
        }
    };
    push_hotkeys(&window);

    // Capture physical key presses while recording a hotkey (Valorant-style, no hook).
    {
        let weak_hk = window.as_weak();
        let rt_hk = Rc::clone(rt);
        window
            .window()
            .on_winit_window_event(move |_winit_win, event| {
                if !hotkey::is_recording() {
                    return EventResult::Propagate;
                }
                match event {
                    WindowEvent::ModifiersChanged(mods) => {
                        let s = mods.state();
                        hotkey::update_held_modifiers(
                            s.control_key(),
                            s.alt_key(),
                            s.shift_key(),
                            s.super_key(),
                        );
                        if let Some(win) = weak_hk.upgrade() {
                            push_hotkeys(&win);
                        }
                        EventResult::PreventDefault
                    }
                    WindowEvent::Focused(false) => {
                        hotkey::cancel_recording(Some(
                            "Nothing recorded. That shortcut may belong to another app."
                                .to_string(),
                        ));
                        if let Some(win) = weak_hk.upgrade() {
                            push_hotkeys(&win);
                        }
                        EventResult::PreventDefault
                    }
                    WindowEvent::CloseRequested => {
                        hotkey::cancel_recording(None);
                        if let Some(win) = weak_hk.upgrade() {
                            push_hotkeys(&win);
                        }
                        EventResult::Propagate
                    }
                    WindowEvent::KeyboardInput { event, .. }
                        if event.state == ElementState::Pressed && !event.repeat =>
                    {
                        if let PhysicalKey::Code(code) = event.physical_key {
                            if code == KeyCode::Escape {
                                hotkey::cancel_recording(None);
                                if let Some(win) = weak_hk.upgrade() {
                                    push_hotkeys(&win);
                                }
                                return EventResult::PreventDefault;
                            }
                            if hotkey::is_modifier_key(code) {
                                return EventResult::PreventDefault;
                            }
                            if let Some(key_name) = hotkey::physical_key_to_name(code) {
                                let (ctrl, alt, shift, win_mod) = hotkey::held_modifiers();
                                let binding = Binding {
                                    ctrl,
                                    alt,
                                    shift,
                                    win: win_mod,
                                    key: key_name,
                                };
                                if let Some(outcome) = hotkey::finish_recording(binding) {
                                    handle_hotkey_outcome(outcome, &rt_hk);
                                }
                                if let Some(win) = weak_hk.upgrade() {
                                    push_hotkeys(&win);
                                }
                            }
                        }
                        EventResult::PreventDefault
                    }
                    _ => EventResult::Propagate,
                }
            });
    }

    let tray = match AppTray::new() {
        Ok(tray) => {
            let failed_tray = _hotkey.as_ref().and_then(HotkeyHandle::failed_tray_status);
            tray_slot.set(
                tray.as_weak(),
                _hotkey.as_ref().is_some_and(HotkeyHandle::any_active),
            );
            if _hotkey.is_none() {
                tray.set_status_line("Hotkey unavailable".into());
            } else if let Some(msg) = failed_tray {
                tray.set_status_line(msg.into());
            } else {
                tray.set_status_line("Model unloaded".into());
            }
            let weak_open = window.as_weak();
            tray.on_open_window(move || {
                if let Some(win) = weak_open.upgrade() {
                    // Intentionally ignore: showing a window cannot recover if platform fails.
                    let _ = win.show();
                    win.set_acrylic(apply_window_glass(win.window()));
                    win.set_window_active(true);
                }
            });
            tray.set_auto_enabled(state.prefs_now().auto_enabled);
            let rt_auto = Rc::clone(rt);
            tray.on_toggle_auto(move || rt_auto.send(AppCommand::ToggleAuto));
            let rt_pill = Rc::clone(rt);
            tray.on_toggle_pill(move || rt_pill.send(AppCommand::TogglePill));
            tray.on_quit_app(|| {
                // Intentionally ignore: quit_event_loop only fails if no loop is running.
                let _ = slint::quit_event_loop();
            });
            Some(tray)
        }
        Err(err) => {
            tracing::warn!(error = %err, "failed to create system tray icon");
            None
        }
    };

    tracing::info!(
        tray_ready_ms = u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX),
        tray_available = tray.is_some(),
        hotkey_available = _hotkey.is_some(),
        "tray_ready"
    );

    let weak_close = window.as_weak();
    window.window().on_close_requested(move || {
        hotkey::cancel_recording(None);
        if let Some(win) = weak_close.upgrade() {
            push_hotkeys(&win);
            win.set_window_active(false);
            // Intentionally ignore: hiding the window is best-effort on close request.
            let _ = win.hide();
        }
        CloseRequestResponse::HideWindow
    });

    let weak_popup_close = popup.as_weak();
    let rt_popup_close = Rc::clone(rt);
    popup.window().on_close_requested(move || {
        if let Some(win) = weak_popup_close.upgrade() {
            // Intentionally ignore: hiding popup on close request.
            let _ = win.hide();
        }
        rt_popup_close.send(AppCommand::ClosePopup);
        CloseRequestResponse::HideWindow
    });

    // winit restores the hidden Win32 caption styles after the first open, so strip them again on relevant events.
    let weak_popup_cap = popup.as_weak();
    popup
        .window()
        .on_winit_window_event(move |_winit_win, event| {
            if matches!(
                event,
                WindowEvent::RedrawRequested | WindowEvent::Focused(_) | WindowEvent::Resized(_)
            ) && let Some(win) = weak_popup_cap.upgrade()
            {
                remove_window_caption(win.window());
            }
            EventResult::Propagate
        });

    rt.send(AppCommand::LoadSettings);
    rt.send(AppCommand::StartAuto);
    rt.send(AppCommand::LoadModelsPage);
    rt.send(AppCommand::WarmStartup { start_in_tray });

    let reduced = handcraft_os::prefers_reduced_motion();
    window.global::<SoundFx>().set_reduced_motion(reduced);
    popup.global::<SoundFx>().set_reduced_motion(reduced);

    let st_sound_main = Arc::clone(&state);
    window.global::<SoundFx>().on_play(move |kind| {
        play_ui_sound(&st_sound_main, kind.as_str());
    });
    let st_sound_popup = Arc::clone(&state);
    popup.global::<SoundFx>().on_play(move |kind| {
        play_ui_sound(&st_sound_popup, kind.as_str());
    });

    // Pause animated background timers when MainWindow is minimized or unfocused.
    let active_timer = slint::Timer::default();
    let weak_active = window.as_weak();
    active_timer.start(
        slint::TimerMode::Repeated,
        std::time::Duration::from_millis(400),
        move || {
            let Some(win) = weak_active.upgrade() else {
                return;
            };
            let is_active = win.window().is_visible()
                && win
                    .window()
                    .with_winit_window(|w| w.has_focus() && !w.is_minimized().unwrap_or(false))
                    .unwrap_or(true);
            if win.get_window_active() != is_active {
                win.set_window_active(is_active);
            }
        },
    );

    let stored_done = state
        .prefs
        .setup_done_version()
        .ok()
        .flatten()
        .unwrap_or_default();
    let is_update = !stored_done.is_empty() && stored_done != env!("CARGO_PKG_VERSION");
    let show_setup =
        after_install || stored_done != env!("CARGO_PKG_VERSION") || !state.readiness().is_ready();

    if show_setup {
        window.set_active_tab("setup".into());
        window.set_setup_is_update(is_update);
        window.set_setup_step(if is_update { 0 } else { 1 });
        rt.send(AppCommand::LoadSetupPage);
    }

    if !start_in_tray || show_setup {
        window.show()?;
        window.set_acrylic(apply_window_glass(window.window()));
        window.set_window_active(true);
    }

    slint::run_event_loop_until_quit()?;
    drop(active_timer);
    drop(tray);
    Ok(())
}

fn window_hwnd(window: &slint::Window) -> Option<isize> {
    window
        .with_winit_window(|w| match w.window_handle().ok()?.as_raw() {
            RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
            _ => None,
        })
        .flatten()
}

/// Applies Windows 11 acrylic backdrop to a Slint window, returning `false` on fallback.
pub fn apply_window_glass(window: &slint::Window) -> bool {
    window_hwnd(window).is_some_and(handcraft_os::apply_acrylic)
}

/// Removes the hidden Win32 title bar styles from a Slint popup window.
pub fn remove_window_caption(window: &slint::Window) {
    if let Some(hwnd) = window_hwnd(window) {
        handcraft_os::remove_caption(hwnd);
    }
}

fn play_ui_sound(state: &AppState, kind: &str) {
    let prefs = state.prefs_now();
    if !prefs.sound_enabled || !prefs.ui_sounds || prefs.sound_volume == 0 {
        return;
    }
    let cue = match kind {
        "click" => Cue::UiClick,
        "tab" => Cue::UiTab,
        "toggle-on" => Cue::UiToggle { on: true },
        "toggle-off" => Cue::UiToggle { on: false },
        "hover" => {
            if !prefs.hover_sounds {
                return;
            }
            Cue::UiHover
        }
        "open" => Cue::UiOpen,
        _ => return,
    };
    let wav = cached_ui_wav(cue, prefs.sound_volume);
    handcraft_os::shell::play_wav(Arc::new(wav));
}

fn wire_callbacks(
    window: &MainWindow,
    popup: &PopupWindow,
    rt: &Rc<BackgroundRuntime>,
    state: &Arc<AppState>,
) {
    {
        let rt = Rc::clone(rt);
        let weak = window.as_weak();
        let state = Arc::clone(state);
        window.on_prefs_changed(move || {
            if let Some(win) = weak.upgrade() {
                let prefs = auto::prefs_from_window(&win, &state.prefs_now());
                rt.send(AppCommand::SavePrefs(Box::new(prefs)));
            }
        });
    }
    {
        let rt = Rc::clone(rt);
        let weak = window.as_weak();
        let state = Arc::clone(state);
        window.on_save_prefs(move || {
            if let Some(win) = weak.upgrade() {
                let prefs = auto::prefs_from_window(&win, &state.prefs_now());
                rt.send(AppCommand::SavePrefs(Box::new(prefs)));
                win.set_settings_dirty(false);
                toast::show_toast(&weak, "Settings saved", toast::ToastKind::Success);
            }
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        window.on_discard_prefs(move || {
            auto::push_prefs(&weak, &state.prefs_now());
            if let Some(win) = weak.upgrade() {
                win.set_settings_dirty(false);
            }
        });
    }
    {
        let rt = Rc::clone(rt);
        let weak = window.as_weak();
        let state = Arc::clone(state);
        window.on_api_consent_accepted(move || {
            let mut prefs = state.prefs_now();
            prefs.api_auto_opt_in = true;
            prefs.rules.api_all_apps = true;
            rt.send(AppCommand::SavePrefs(Box::new(prefs.clone())));
            auto::push_prefs(&weak, &prefs);
        });
    }
    {
        let rt = Rc::clone(rt);
        window.on_toggle_run_on_startup(move |enabled| {
            rt.send(AppCommand::SetRunOnStartup { enabled });
        });
    }
    {
        let rt = Rc::clone(rt);
        window.on_connect_api(move |provider_index, base_url, api_key, model| {
            rt.send(AppCommand::ConnectApi {
                provider_index,
                base_url: base_url.to_string(),
                api_key: api_key.to_string(),
                model: model.to_string(),
            });
        });
    }
    {
        let rt = Rc::clone(rt);
        window.on_test_api(move |provider_index, base_url, api_key, model| {
            rt.send(AppCommand::TestApi {
                provider_index,
                base_url: base_url.to_string(),
                api_key: api_key.to_string(),
                model: model.to_string(),
            });
        });
    }
    {
        let rt = Rc::clone(rt);
        window.on_update_model(move |provider_index, base_url, model| {
            rt.send(AppCommand::UpdateModel {
                provider_index,
                base_url: base_url.to_string(),
                model: model.to_string(),
            });
        });
    }
    {
        let rt = Rc::clone(rt);
        window.on_disconnect_api(move || {
            rt.send(AppCommand::DisconnectApi);
        });
    }
    {
        let rt = Rc::clone(rt);
        window.on_recommend_local_via_api(move || {
            rt.send(AppCommand::RecommendLocalViaApi);
        });
    }
    {
        let rt = Rc::clone(rt);
        popup.on_close_requested(move || {
            rt.send(AppCommand::ClosePopup);
        });
    }
    {
        let weak = popup.as_weak();
        popup.on_drag_moved(move |dx, dy| {
            if let Some(p) = weak.upgrade() {
                let win = p.window();
                let scale = win.scale_factor();
                let pos = win.position();
                win.set_position(slint::PhysicalPosition::new(
                    pos.x + (dx * scale).round() as i32,
                    pos.y + (dy * scale).round() as i32,
                ));
            }
        });
    }
    {
        let rt = Rc::clone(rt);
        popup.on_use_quick_fix(move || {
            rt.send(AppCommand::UseQuickFix);
        });
    }
    {
        let rt = Rc::clone(rt);
        popup.on_use_suggestion(move |idx| {
            if let Ok(index) = usize::try_from(idx) {
                rt.send(AppCommand::UseSuggestion { index });
            }
        });
    }
    {
        let rt = Rc::clone(rt);
        popup.on_instruction_edited(move |_| {
            rt.send(AppCommand::CancelAssist);
        });
    }
    {
        let rt = Rc::clone(rt);
        popup.on_submit_instruction(move |instruction| {
            rt.send(AppCommand::SubmitInstruction {
                instruction: instruction.to_string(),
            });
        });
    }
    {
        let rt = Rc::clone(rt);
        popup.on_improve_prompt_clicked(move || {
            rt.send(AppCommand::ImprovePrompt);
        });
    }
    {
        let rt = Rc::clone(rt);
        popup.on_more_clicked(move || {
            rt.send(AppCommand::MoreSuggestions);
        });
    }
    {
        let rt = Rc::clone(rt);
        let weak_main = window.as_weak();
        popup.on_open_models_clicked(move || {
            if let Some(win) = weak_main.upgrade() {
                win.set_active_tab("models".into());
                let _ = win.show();
            }
            rt.send(AppCommand::LoadModelsPage);
        });
    }
    {
        let rt = Rc::clone(rt);
        let weak_main = window.as_weak();
        window.on_refresh_cache(move || {
            let page = weak_main
                .upgrade()
                .and_then(|w| usize::try_from(w.get_cache_page()).ok())
                .unwrap_or(0);
            rt.send(AppCommand::LoadCachePage { page });
        });
    }
    {
        let rt = Rc::clone(rt);
        let weak_main = window.as_weak();
        window.on_prev_cache_page(move || {
            let page = weak_main
                .upgrade()
                .and_then(|w| usize::try_from(w.get_cache_page()).ok())
                .unwrap_or(0)
                .saturating_sub(1);
            rt.send(AppCommand::LoadCachePage { page });
        });
    }
    {
        let rt = Rc::clone(rt);
        let weak_main = window.as_weak();
        window.on_next_cache_page(move || {
            let page = weak_main
                .upgrade()
                .and_then(|w| usize::try_from(w.get_cache_page()).ok())
                .unwrap_or(0)
                .saturating_add(1);
            rt.send(AppCommand::LoadCachePage { page });
        });
    }
    {
        let rt = Rc::clone(rt);
        let weak_main = window.as_weak();
        window.on_delete_cache_entry(move |id| {
            let page = weak_main
                .upgrade()
                .and_then(|w| usize::try_from(w.get_cache_page()).ok())
                .unwrap_or(0);
            rt.send(AppCommand::DeleteCacheEntry {
                id: i64::from(id),
                page,
            });
        });
    }
    {
        let rt = Rc::clone(rt);
        window.on_clear_all_cache(move || {
            rt.send(AppCommand::ClearAllCache);
        });
    }
    {
        let rt = Rc::clone(rt);
        let weak_main = window.as_weak();
        window.on_set_cache_marked(move |id, marked| {
            let page = weak_main
                .upgrade()
                .and_then(|w| usize::try_from(w.get_cache_page()).ok())
                .unwrap_or(0);
            rt.send(AppCommand::SetCacheMarked {
                id: i64::from(id),
                marked,
                page,
            });
        });
    }
    {
        let rt = Rc::clone(rt);
        let weak_main = window.as_weak();
        window.on_select_cache_page_marked(move |marked| {
            let page = weak_main
                .upgrade()
                .and_then(|w| usize::try_from(w.get_cache_page()).ok())
                .unwrap_or(0);
            rt.send(AppCommand::SelectCachePageMarked { marked, page });
        });
    }
    {
        let rt = Rc::clone(rt);
        let weak_main = window.as_weak();
        window.on_delete_marked_cache(move || {
            let page = weak_main
                .upgrade()
                .and_then(|w| usize::try_from(w.get_cache_page()).ok())
                .unwrap_or(0);
            rt.send(AppCommand::DeleteMarkedCache { page });
        });
    }
    {
        let rt = Rc::clone(rt);
        let weak_main = window.as_weak();
        window.on_refresh_history(move || {
            let page = weak_main
                .upgrade()
                .and_then(|w| usize::try_from(w.get_history_page()).ok())
                .unwrap_or(0);
            rt.send(AppCommand::LoadHistoryPage { page });
        });
    }
    {
        let rt = Rc::clone(rt);
        let weak_main = window.as_weak();
        window.on_prev_history_page(move || {
            let page = weak_main
                .upgrade()
                .and_then(|w| usize::try_from(w.get_history_page()).ok())
                .unwrap_or(0)
                .saturating_sub(1);
            rt.send(AppCommand::LoadHistoryPage { page });
        });
    }
    {
        let rt = Rc::clone(rt);
        let weak_main = window.as_weak();
        window.on_next_history_page(move || {
            let page = weak_main
                .upgrade()
                .and_then(|w| usize::try_from(w.get_history_page()).ok())
                .unwrap_or(0)
                .saturating_add(1);
            rt.send(AppCommand::LoadHistoryPage { page });
        });
    }
    {
        let rt = Rc::clone(rt);
        let weak_main = window.as_weak();
        window.on_delete_history_entry(move |id| {
            let page = weak_main
                .upgrade()
                .and_then(|w| usize::try_from(w.get_history_page()).ok())
                .unwrap_or(0);
            rt.send(AppCommand::DeleteHistoryEntry { id, page });
        });
    }
    {
        let rt = Rc::clone(rt);
        let weak_main = window.as_weak();
        window.on_set_history_marked(move |id, marked| {
            let page = weak_main
                .upgrade()
                .and_then(|w| usize::try_from(w.get_history_page()).ok())
                .unwrap_or(0);
            rt.send(AppCommand::SetHistoryMarked { id, marked, page });
        });
    }
    {
        let rt = Rc::clone(rt);
        let weak_main = window.as_weak();
        window.on_select_history_page_marked(move |marked| {
            let page = weak_main
                .upgrade()
                .and_then(|w| usize::try_from(w.get_history_page()).ok())
                .unwrap_or(0);
            rt.send(AppCommand::SelectHistoryPageMarked { marked, page });
        });
    }
    {
        let rt = Rc::clone(rt);
        let weak_main = window.as_weak();
        window.on_delete_marked_history(move || {
            let page = weak_main
                .upgrade()
                .and_then(|w| usize::try_from(w.get_history_page()).ok())
                .unwrap_or(0);
            rt.send(AppCommand::DeleteMarkedHistory { page });
        });
    }
    {
        let rt = Rc::clone(rt);
        window.on_clear_all_history(move || {
            rt.send(AppCommand::ClearAllHistory);
        });
    }
    {
        let rt = Rc::clone(rt);
        window.on_copy_history_text(move |text| {
            rt.send(AppCommand::CopyHistoryText {
                text: text.to_string(),
            });
        });
    }
    {
        let rt = Rc::clone(rt);
        window.on_clean_storage_now(move || {
            rt.send(AppCommand::CleanStorageNow);
        });
    }
    {
        let rt = Rc::clone(rt);
        window.on_setup_download_recommended(move || {
            rt.send(AppCommand::DownloadRecommended);
        });
    }
    {
        let rt = Rc::clone(rt);
        window.on_setup_try_fix(move |text| {
            rt.send(AppCommand::TrySetupFix {
                text: text.to_string(),
            });
        });
    }
    {
        let rt = Rc::clone(rt);
        let weak_main = window.as_weak();
        let state = Arc::clone(state);
        window.on_setup_finish(move || {
            if let Some(win) = weak_main.upgrade() {
                let prefs = auto::prefs_from_window(&win, &state.prefs_now());
                let autostart = win.get_run_on_startup();
                rt.send(AppCommand::FinishSetup {
                    autostart,
                    prefs: Box::new(prefs),
                });
            }
        });
    }
    {
        let weak_main = window.as_weak();
        window.on_setup_skip(move || {
            if let Some(win) = weak_main.upgrade() {
                win.set_active_tab("models".into());
            }
        });
    }
    {
        let rt = Rc::clone(rt);
        let weak_main = window.as_weak();
        window.on_run_setup_again(move || {
            if let Some(win) = weak_main.upgrade() {
                win.set_active_tab("setup".into());
                win.set_setup_is_update(false);
                win.set_setup_step(1);
                rt.send(AppCommand::LoadSetupPage);
            }
        });
    }
    {
        let rt = Rc::clone(rt);
        window.on_refresh_models(move || {
            rt.send(AppCommand::LoadModelsPage);
        });
    }
    {
        let rt = Rc::clone(rt);
        let weak_main = window.as_weak();
        window.on_use_recommended_model(move || {
            if let Some(win) = weak_main.upgrade() {
                let id = win.get_models_recommended_id().to_string();
                if !id.is_empty() {
                    rt.send(AppCommand::UseModel {
                        model_id: id,
                        confirmed_override: true,
                    });
                }
            }
        });
    }
    {
        let rt = Rc::clone(rt);
        window.on_run_speed_test(move || {
            rt.send(AppCommand::RunSpeedTest);
        });
    }
    {
        let rt = Rc::clone(rt);
        window.on_download_model(move |id| {
            rt.send(AppCommand::DownloadModel {
                model_id: id.to_string(),
            });
        });
    }
    {
        let rt = Rc::clone(rt);
        window.on_pause_download(move |id| {
            rt.send(AppCommand::PauseDownload {
                model_id: id.to_string(),
            });
        });
    }
    {
        let rt = Rc::clone(rt);
        window.on_cancel_download(move |id| {
            rt.send(AppCommand::CancelDownload {
                model_id: id.to_string(),
            });
        });
    }
    {
        let rt = Rc::clone(rt);
        window.on_use_model(move |id| {
            rt.send(AppCommand::UseModel {
                model_id: id.to_string(),
                confirmed_override: false,
            });
        });
    }
    {
        let rt = Rc::clone(rt);
        window.on_confirm_override_model(move |id| {
            rt.send(AppCommand::UseModel {
                model_id: id.to_string(),
                confirmed_override: true,
            });
        });
    }
    {
        let rt = Rc::clone(rt);
        window.on_delete_model(move |id| {
            rt.send(AppCommand::DeleteModel {
                model_id: id.to_string(),
            });
        });
    }
    {
        let rt = Rc::clone(rt);
        window.on_import_gguf(move || {
            rt.send(AppCommand::ImportGgufDialog);
        });
    }
    {
        let weak_main = window.as_weak();
        window.on_hotkey_edit(move |id| {
            if let Some(action) = action_from_id(id.as_str()) {
                hotkey::begin_recording(action);
                if let Some(win) = weak_main.upgrade() {
                    push_hotkeys(&win);
                }
            }
        });
    }
    {
        let weak_main = window.as_weak();
        window.on_hotkey_cancel(move || {
            hotkey::cancel_recording(None);
            if let Some(win) = weak_main.upgrade() {
                push_hotkeys(&win);
            }
        });
    }
    {
        let rt = Rc::clone(rt);
        let weak_main = window.as_weak();
        window.on_hotkey_clear(move |id| {
            if let Some(action) = action_from_id(id.as_str()) {
                if let Some(outcome) = hotkey::apply_binding(action, None) {
                    handle_hotkey_outcome(outcome, &rt);
                }
                if let Some(win) = weak_main.upgrade() {
                    push_hotkeys(&win);
                }
            }
        });
    }
    {
        let rt = Rc::clone(rt);
        let weak_main = window.as_weak();
        window.on_hotkey_reset(move |id| {
            if let Some(action) = action_from_id(id.as_str()) {
                if let Some(outcome) = hotkey::apply_binding(action, Some(action.default_binding()))
                {
                    handle_hotkey_outcome(outcome, &rt);
                }
                if let Some(win) = weak_main.upgrade() {
                    push_hotkeys(&win);
                }
            }
        });
    }
    {
        let rt = Rc::clone(rt);
        let weak_main = window.as_weak();
        window.on_hotkey_reset_all(move || {
            if let Some((bindings, old_bindings)) = hotkey::reset_all_hotkeys() {
                rt.send(AppCommand::SaveAllHotkeys {
                    bindings,
                    old_bindings,
                });
            }
            if let Some(win) = weak_main.upgrade() {
                push_hotkeys(&win);
            }
        });
    }
    {
        let rt = Rc::clone(rt);
        let weak_main = window.as_weak();
        window.on_hotkey_swap(move |id| {
            if let Some(action) = action_from_id(id.as_str())
                && let Some(row) = hotkey::snapshot_rows()
                    .into_iter()
                    .find(|r| r.action == action)
                && let Some(other) = row.swap_target
            {
                if let Some(outcome) = hotkey::swap_bindings(action, other) {
                    handle_hotkey_outcome(outcome, &rt);
                }
                if let Some(win) = weak_main.upgrade() {
                    push_hotkeys(&win);
                }
            }
        });
    }
    {
        let rt = Rc::clone(rt);
        let weak_main = window.as_weak();
        window.on_hotkey_apply_suggestion(move |id, key_label| {
            if let Some(action) = action_from_id(id.as_str())
                && let Some(binding) = Binding::parse(key_label.as_str())
            {
                if let Some(outcome) = hotkey::apply_binding(action, Some(binding)) {
                    handle_hotkey_outcome(outcome, &rt);
                }
                if let Some(win) = weak_main.upgrade() {
                    push_hotkeys(&win);
                }
            }
        });
    }
}

fn action_from_id(id: &str) -> Option<HotkeyAction> {
    HotkeyAction::ALL.into_iter().find(|a| a.id() == id)
}

fn handle_hotkey_outcome(outcome: ApplyOutcome, rt: &BackgroundRuntime) {
    match outcome {
        ApplyOutcome::Applied { action, old, new } => {
            rt.send(AppCommand::SaveHotkey {
                action,
                binding: new,
                rollback: old,
            });
        }
        ApplyOutcome::Swapped {
            a,
            b,
            old_a,
            old_b,
            new_a,
            new_b,
        } => {
            rt.send(AppCommand::SaveHotkeySwap {
                a,
                b,
                new_a,
                new_b,
                old_a,
                old_b,
            });
        }
        ApplyOutcome::Invalid { .. }
        | ApplyOutcome::Duplicate { .. }
        | ApplyOutcome::InUse { .. } => {}
    }
}

fn push_hotkeys(win: &MainWindow) {
    let rows = hotkey::snapshot_rows();
    let recording = rows.iter().any(|r| r.is_recording);
    let items: Vec<HotkeyRowItem> = rows
        .into_iter()
        .map(|r| HotkeyRowItem {
            id: r.id.into(),
            name: r.name.into(),
            binding_label: r.binding_label.into(),
            status_label: r.status.label().into(),
            note: r.note.into(),
            is_amber: r.is_amber_note,
            is_error: r.is_error,
            is_recording: r.is_recording,
            swap_label: r.swap_label.into(),
            suggestion_1: r
                .suggestion_1
                .as_ref()
                .map(Binding::display_label)
                .unwrap_or_default()
                .into(),
            suggestion_2: r
                .suggestion_2
                .as_ref()
                .map(Binding::display_label)
                .unwrap_or_default()
                .into(),
        })
        .collect();
    win.set_hotkey_rows(ModelRc::new(VecModel::from(items)));
    win.set_recording_hotkey(recording);
    win.set_hotkey_label(hotkey::live_label(HotkeyAction::Popup).into());
    win.set_hotkey_engine_label(hotkey::live_label(HotkeyAction::Engine).into());
    win.set_hotkey_pause_label(hotkey::live_label(HotkeyAction::PauseApp).into());
    win.set_hotkey_pill_label(hotkey::live_label(HotkeyAction::Pill).into());
    win.set_hotkey_undo_label(hotkey::live_label(HotkeyAction::Undo).into());
}
