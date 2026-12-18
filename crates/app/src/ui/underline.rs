//! Borderless, click-through, no-activate overlay window for underlines and under-box indicator.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use handcraft_core::bridge::ScreenRect;
use handcraft_core::prefs::Prefs;
use handcraft_os::shell::{self, OverlayKind};
use slint::winit_030::WinitWindowAccessor;
use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::{ComponentHandle, PhysicalPosition, PhysicalSize, Timer, TimerMode, VecModel, Window};

use crate::{UnderlineItem, UnderlineWindow};

const INDICATOR_STRIP_PX: i32 = 28;

thread_local! {
    static UNDERLINE: RefCell<Option<UnderlineUi>> = const { RefCell::new(None) };
}

struct UnderlineUi {
    win: UnderlineWindow,
    configured: bool,
    shown: bool,
    has_underlines: bool,
    indicator_mode: String,
    anchor: Option<ScreenRect>,
    green_fade: Timer,
}

fn hwnd_of(window: &Window) -> Option<isize> {
    window
        .with_winit_window(|w| match w.window_handle().ok()?.as_raw() {
            RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
            _ => None,
        })
        .flatten()
}

fn with_underline(f: impl FnOnce(&mut UnderlineUi)) {
    UNDERLINE.with(|cell| {
        if let Ok(mut guard) = cell.try_borrow_mut()
            && let Some(ui) = guard.as_mut()
        {
            f(ui);
        }
    });
}

fn on_ui(f: impl FnOnce(&mut UnderlineUi) + Send + 'static) {
    // Intentionally ignore: the event loop may already be shutting down.
    let _ = slint::invoke_from_event_loop(move || with_underline(f));
}

/// Registers the underline overlay window on the UI thread.
pub fn install(win: UnderlineWindow) {
    win.set_reduced_motion(shell::prefers_reduced_motion());
    UNDERLINE.with(|cell| {
        *cell.borrow_mut() = Some(UnderlineUi {
            win,
            configured: false,
            shown: false,
            has_underlines: false,
            indicator_mode: "none".to_string(),
            anchor: None,
            green_fade: Timer::default(),
        });
    });
}

/// Pushes animation style & opacity preferences to the overlay.
pub fn post_prefs(prefs: &Prefs) {
    let typing_style = i32::from(prefs.typing_style);
    let loading_style = i32::from(prefs.loading_style);
    let typing_opacity = f32::from(prefs.typing_opacity) / 100.0;
    let loading_opacity = f32::from(prefs.loading_opacity) / 100.0;
    on_ui(move |ui| {
        ui.win.set_typing_style(typing_style);
        ui.win.set_loading_style(loading_style);
        ui.win.set_typing_opacity(typing_opacity);
        ui.win.set_loading_opacity(loading_opacity);
    });
}

/// Shows red spelling underlines at `rects` inside the focused control `anchor`.
pub fn post_underlines(anchor: ScreenRect, rects: Vec<ScreenRect>) {
    let typed: Vec<(ScreenRect, &'static str)> = rects.into_iter().map(|r| (r, "spell")).collect();
    post_typed_underlines(anchor, typed);
}

/// Shows typed underlines (`"spell"` | `"grammar"` | `"green"`) inside `anchor`.
pub fn post_typed_underlines(anchor: ScreenRect, rects: Vec<(ScreenRect, &'static str)>) {
    on_ui(move |ui| {
        ui.green_fade.stop();
        ui.anchor = Some(anchor);
        ui.set_typed_items(anchor, rects);
        ui.sync_window();
    });
}

/// Shows a 1-second fading green highlight flash on the replaced words, then clears it.
pub fn post_green_flash(anchor: ScreenRect, rects: Vec<ScreenRect>) {
    on_ui(move |ui| {
        ui.green_fade.stop();
        if rects.is_empty() {
            return;
        }
        ui.anchor = Some(anchor);
        let typed: Vec<(ScreenRect, &'static str)> =
            rects.into_iter().map(|r| (r, "green")).collect();
        ui.set_typed_items(anchor, typed);
        ui.win.set_green_opacity(1.0);
        ui.sync_window();
        ui.green_fade
            .start(TimerMode::SingleShot, Duration::from_millis(650), || {
                with_underline(|u| u.win.set_green_opacity(0.4));
            });
    });
}

/// Updates the under-box indicator (`"none"` | `"typing"` | `"loading"`) and optional progress.
pub fn post_indicator(anchor: Option<ScreenRect>, mode: &'static str, progress: f32) {
    on_ui(move |ui| {
        if let Some(a) = anchor {
            ui.anchor = Some(a);
        }
        ui.indicator_mode = mode.to_string();
        ui.win.set_indicator_mode(mode.into());
        ui.win.set_progress(progress.clamp(0.0, 1.0));
        ui.sync_window();
    });
}

/// Hides underlines (leaving any active indicator if needed, or hiding the window if none).
pub fn post_hide() {
    on_ui(|ui| {
        ui.green_fade.stop();
        ui.has_underlines = false;
        ui.win
            .set_items(Rc::new(VecModel::<UnderlineItem>::default()).into());
        ui.sync_window();
    });
}

impl UnderlineUi {
    fn set_typed_items(&mut self, anchor: ScreenRect, rects: Vec<(ScreenRect, &'static str)>) {
        if rects.is_empty() {
            self.has_underlines = false;
            self.win
                .set_items(Rc::new(VecModel::<UnderlineItem>::default()).into());
            return;
        }
        let scale = self.win.window().scale_factor().max(1.0);
        let items: Vec<UnderlineItem> = rects
            .into_iter()
            .map(|(r, kind)| UnderlineItem {
                x: (r.x - anchor.x) as f32 / scale,
                y: ((r.y + r.height - anchor.y - 2).max(0)) as f32 / scale,
                width: (r.width.max(4)) as f32 / scale,
                kind: kind.into(),
            })
            .collect();
        self.has_underlines = true;
        self.win.set_items(Rc::new(VecModel::from(items)).into());
        self.win.set_green_opacity(1.0);
    }

    fn sync_window(&mut self) {
        let want = (self.has_underlines || self.indicator_mode != "none") && self.anchor.is_some();
        if !want {
            self.hide();
            return;
        }
        let Some(anchor) = self.anchor else {
            return;
        };
        let scale = self.win.window().scale_factor().max(1.0);
        self.win.set_anchor_w(anchor.width.max(1) as f32 / scale);
        self.win.set_anchor_h(anchor.height.max(1) as f32 / scale);
        let extra = (INDICATOR_STRIP_PX as f32 * scale).round() as i32;
        self.win
            .window()
            .set_position(PhysicalPosition::new(anchor.x, anchor.y));
        self.win.window().set_size(PhysicalSize::new(
            u32::try_from(anchor.width.max(1)).unwrap_or(1),
            u32::try_from(anchor.height.max(1) + extra).unwrap_or(1),
        ));
        if !self.configured {
            let _ = self.win.show();
            if let Some(h) = hwnd_of(self.win.window()) {
                shell::configure_overlay(h, OverlayKind::Stitch);
                ui_mark_configured(&mut self.configured);
            }
        }
        if let Some(h) = hwnd_of(self.win.window()) {
            shell::show_no_activate(h, true);
            self.shown = true;
        }
    }

    fn hide(&mut self) {
        if self.shown {
            if let Some(h) = hwnd_of(self.win.window()) {
                shell::show_no_activate(h, false);
            }
            self.shown = false;
        }
    }
}

fn ui_mark_configured(configured: &mut bool) {
    *configured = true;
}
