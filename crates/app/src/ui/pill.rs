//! The floating pill, the in-field stitch and the setup card.
//!
//! Everything here runs on the UI thread. Other threads talk to it through the `post_*`
//! functions, which hop onto the event loop. Windows are styled by `handcraft-os` so they
//! never take focus and stay out of fullscreen video and games.

use std::cell::RefCell;
use std::sync::Arc;
use std::time::{Duration, Instant};

use handcraft_core::autofix::AutoStatus;
use handcraft_core::bridge::ScreenRect;
use handcraft_core::prefs::{Accent, Prefs};
use handcraft_core::sound::{Cue, SoundGate, render};
use handcraft_os::shell::{self, OverlayKind};
use slint::winit_030::WinitWindowAccessor;
use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::{ComponentHandle, LogicalSize, PhysicalPosition, Timer, TimerMode};

use crate::bootstrap::runtime::{AppCommand, BackgroundRuntime};
use crate::bootstrap::state::AppState;
use crate::{Accent as AccentGlobal, PillWindow, SetupWindow, StitchWindow};

/// How long a window shrink waits so the morph can finish before the window follows.
const SHRINK_DELAY: Duration = Duration::from_millis(300);
/// Gap kept between the pill and the screen edge.
const EDGE_MARGIN: i32 = 12;
/// Pill snaps to an edge when dropped within this many pixels of it.
const SNAP_DISTANCE: i32 = 28;
/// How often the pill checks for a fullscreen app.
const FULLSCREEN_POLL: Duration = Duration::from_secs(2);
/// A working state that never resolves returns to rest after this long.
const WORKING_LIMIT: Duration = Duration::from_secs(45);

/// What the pill should show for a status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PillView {
    /// Slint mode: `idle`, `working`, `done`, `suggest`, `setup`, `info` or `error`.
    pub mode: &'static str,
    /// Main text.
    pub label: String,
    /// Small action chip text (empty = none).
    pub action: &'static str,
    /// Optional second action chip text (e.g. `Original` next to `Undo`).
    pub secondary_action: &'static str,
    /// How long it stays before returning to rest (`None` = until replaced).
    pub dwell: Option<Duration>,
}

impl PillView {
    fn idle() -> Self {
        Self {
            mode: "idle",
            label: String::new(),
            action: "",
            secondary_action: "",
            dwell: None,
        }
    }
}

/// Maps an auto-mode status to what the pill shows.
pub fn view_for(status: &AutoStatus) -> PillView {
    let label = status.label();
    let ms = Duration::from_millis;
    match status {
        AutoStatus::Idle => PillView::idle(),
        AutoStatus::Checking | AutoStatus::WakingUp => PillView {
            mode: "working",
            label,
            action: "",
            secondary_action: "",
            dwell: Some(WORKING_LIMIT),
        },
        AutoStatus::Fixed { .. } => PillView {
            mode: "done",
            label,
            action: "Undo",
            secondary_action: "Original",
            dwell: Some(ms(3000)),
        },
        AutoStatus::OriginalRestored => PillView {
            mode: "info",
            label,
            action: "Re-apply",
            secondary_action: "",
            dwell: Some(ms(6000)),
        },
        AutoStatus::OriginalCopied => PillView {
            mode: "info",
            label,
            action: "",
            secondary_action: "",
            dwell: Some(ms(4000)),
        },
        AutoStatus::LooksGood => PillView {
            mode: "done",
            label,
            action: "",
            secondary_action: "",
            dwell: Some(ms(1400)),
        },
        AutoStatus::Suggestion { words } => PillView {
            mode: "suggest",
            label: match words {
                1 => "1 fix ready · Tab to apply".to_string(),
                n => format!("{n} fixes ready · Tab to apply"),
            },
            action: "Apply",
            secondary_action: "",
            dwell: Some(ms(12_000)),
        },
        AutoStatus::SkippedNotEnglish => PillView {
            mode: "info",
            label,
            action: "",
            secondary_action: "",
            dwell: Some(ms(2200)),
        },
        AutoStatus::NeedsSetup => PillView {
            mode: "setup",
            label,
            action: "Set up",
            secondary_action: "",
            dwell: Some(ms(9000)),
        },
        AutoStatus::CantEdit(_) | AutoStatus::ApiBudget => PillView {
            mode: "info",
            label,
            action: "",
            secondary_action: "",
            dwell: Some(ms(3000)),
        },
        AutoStatus::EngineProblem(_) | AutoStatus::ApiProblem { .. } => PillView {
            mode: "error",
            label,
            action: "",
            secondary_action: "",
            dwell: Some(ms(4000)),
        },
    }
}

/// Logical size `(width, height)` of the pill for a view (or the hover state of rest).
pub fn size_for(mode: &str, label: &str, action: &str, hover: bool, cloud: bool) -> (f32, f32) {
    const CHAR: f32 = 7.1;
    if mode == "idle" {
        return if hover {
            (
                12.0 + label.chars().count() as f32 * CHAR + 20.0 + if cloud { 14.0 } else { 0.0 },
                28.0,
            )
        } else {
            (36.0, 10.0)
        };
    }
    if mode == "typing" {
        return (36.0, 10.0);
    }
    if mode == "countdown" {
        return (22.0, 22.0);
    }
    if mode == "autooff" {
        return (52.0, 18.0);
    }
    if mode == "paused" {
        return (80.0, 20.0);
    }
    if mode == "working" {
        return if hover {
            (12.0 + 9.0 * CHAR + 22.0 + 16.0, 28.0)
        } else {
            (22.0, 22.0)
        };
    }
    let is_notice = mode == "on" || mode == "off";
    let mut w = 12.0 + label.chars().count() as f32 * CHAR + 8.0;
    if mode == "done" {
        w += 22.0;
    }
    if is_notice {
        // Icon + extra horizontal padding so ON/OFF notices stand out above "info".
        w += 24.0;
    }
    if cloud {
        w += 14.0;
    }
    if !action.is_empty() {
        w += action.chars().count() as f32 * 7.4 + 14.0 + 8.0;
    }
    if mode == "done" {
        // Room for the "Original" chip next to "Undo".
        w += 8.0 * 7.4 + 14.0 + 6.0;
    }
    let h = if is_notice { 34.0 } else { 28.0 };
    (w.clamp(64.0, if is_notice { 420.0 } else { 360.0 }), h)
}

/// Rest-state hover text.
fn rest_label(prefs: &Prefs, cloud: bool, needs_setup: bool, provider_name: &str) -> String {
    if needs_setup {
        "Set up".to_string()
    } else if !prefs.auto_enabled {
        "Auto off".to_string()
    } else if cloud {
        let name = if provider_name.is_empty() {
            "API"
        } else {
            provider_name
        };
        format!("Auto on · {name}")
    } else {
        "Auto on · Local".to_string()
    }
}

/// Picks where the pill goes when dropped: snaps to a nearby edge and returns the fractions.
pub fn snap(
    pos: (i32, i32),
    size: (i32, i32),
    work: (i32, i32, i32, i32),
) -> ((i32, i32), (f32, f32)) {
    let (wx, wy, ww, wh) = work;
    let mut x = pos.0.clamp(wx, (wx + ww - size.0).max(wx));
    let mut y = pos.1.clamp(wy, (wy + wh - size.1).max(wy));
    if x - wx < SNAP_DISTANCE {
        x = wx + EDGE_MARGIN;
    } else if wx + ww - (x + size.0) < SNAP_DISTANCE {
        x = wx + ww - size.0 - EDGE_MARGIN;
    }
    if y - wy < SNAP_DISTANCE {
        y = wy + EDGE_MARGIN;
    } else if wy + wh - (y + size.1) < SNAP_DISTANCE {
        y = wy + wh - size.1 - EDGE_MARGIN;
    }
    let span_x = (ww - size.0).max(1) as f32;
    let span_y = (wh - size.1).max(1) as f32;
    (
        (x, y),
        (
            ((x - wx) as f32 / span_x).clamp(0.0, 1.0),
            ((y - wy) as f32 / span_y).clamp(0.0, 1.0),
        ),
    )
}

fn monitor_key(work: (i32, i32, i32, i32)) -> String {
    format!("{}x{}@{},{}", work.2, work.3, work.0, work.1)
}

fn hwnd_of(window: &slint::Window) -> Option<isize> {
    window
        .with_winit_window(|w| match w.window_handle().ok()?.as_raw() {
            RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
            _ => None,
        })
        .flatten()
}

/// The pill and its helper windows.
pub struct PillUi {
    state: Arc<AppState>,
    rt: Arc<RuntimeSender>,
    pill: PillWindow,
    stitch: StitchWindow,
    setup: SetupWindow,
    prefs: Prefs,
    cloud: bool,
    provider_name: String,
    needs_setup: bool,
    view: PillView,
    hover: bool,
    window_size: (f32, f32),
    home: (i32, i32),
    gate: SoundGate,
    reduced_motion: bool,
    fullscreen: bool,
    shown_pill: bool,
    last_countdown: f32,
    working_since: Option<Instant>,
    notice_until: Option<Instant>,
    revert: Timer,
    shrink: Timer,
    stitch_hide: Timer,
    fullscreen_poll: Timer,
    pending_sound: Timer,
}

/// Thin sender so the pill can ask the background runtime to do work.
pub struct RuntimeSender {
    tx: tokio::sync::mpsc::UnboundedSender<AppCommand>,
}

impl RuntimeSender {
    /// Wraps the runtime's command channel.
    pub fn new(rt: &BackgroundRuntime) -> Self {
        Self { tx: rt.sender() }
    }

    fn send(&self, cmd: AppCommand) {
        // Intentionally ignore: channel only closes during shutdown.
        let _ = self.tx.send(cmd);
    }
}

thread_local! {
    static PILL: RefCell<Option<PillUi>> = const { RefCell::new(None) };
}

fn with_pill<R>(f: impl FnOnce(&mut PillUi) -> R) -> Option<R> {
    PILL.with(|cell| {
        cell.try_borrow_mut()
            .ok()
            .and_then(|mut g| g.as_mut().map(f))
    })
}

fn on_ui<F: FnOnce(&mut PillUi) + Send + 'static>(f: F) {
    // Intentionally ignore: the event loop may already be shutting down.
    let _ = slint::invoke_from_event_loop(move || {
        with_pill(f);
    });
}

/// Reports an auto-mode status from any thread.
pub fn post_status(status: AutoStatus, anchor: Option<ScreenRect>) {
    on_ui(move |p| p.apply_status(&status, anchor));
}

/// Reports a one-off message (for example "Paused in Word") from any thread.
pub fn post_info(text: String) {
    on_ui(move |p| {
        p.show_view(
            PillView {
                mode: "info",
                label: text,
                action: "",
                secondary_action: "",
                dwell: Some(Duration::from_millis(2600)),
            },
            None,
        )
    });
}

/// Tells the pill whether the person is typing (it fades while they do).
pub fn post_typing(typing: bool) {
    on_ui(move |p| p.set_typing(typing));
}

/// Updates the countdown ring progress (0.0..=1.0).
pub fn post_countdown(progress: f32) {
    on_ui(move |p| p.set_countdown(progress));
}

/// Sends fresh preferences (and the engine kind) to the pill.
pub fn post_prefs(prefs: Prefs, cloud: bool, needs_setup: bool, provider_name: String) {
    on_ui(move |p| p.set_prefs(prefs, cloud, needs_setup, provider_name));
}

/// Reports an auto mode ON or OFF notice (replaces any previous notice, 3 s).
pub fn post_auto_mode(enabled: bool, text: String) {
    on_ui(move |p| {
        p.show_view(
            PillView {
                mode: if enabled { "on" } else { "off" },
                label: text,
                action: "",
                secondary_action: "",
                dwell: Some(Duration::from_secs(3)),
            },
            None,
        );
        p.notice_until = Some(Instant::now() + Duration::from_secs(3));
    });
}

/// Shows the "Paused here" chip for 4 seconds when typing in a paused app.
pub fn post_paused_here() {
    on_ui(move |p| {
        if p.view.mode == "idle" {
            p.show_view(
                PillView {
                    mode: "paused",
                    label: "Paused here".to_string(),
                    action: "",
                    secondary_action: "",
                    dwell: Some(Duration::from_secs(4)),
                },
                None,
            );
        }
    });
}

/// Shows the "Auto ○" chip for 4 seconds when auto mode is off and the user types.
pub fn post_auto_off() {
    on_ui(move |p| {
        if p.view.mode == "idle" {
            p.show_view(
                PillView {
                    mode: "autooff",
                    label: "Auto off".to_string(),
                    action: "",
                    secondary_action: "",
                    dwell: Some(Duration::from_secs(4)),
                },
                None,
            );
        }
    });
}

/// Plays a sound cue (respecting the sound setting and rate limit).
pub fn post_cue(cue: Cue, automatic: bool) {
    on_ui(move |p| p.play(cue, automatic));
}

/// Shows or hides the pill (hotkey and tray).
pub fn post_visibility(hidden: bool) {
    on_ui(move |p| {
        p.prefs.pill_hidden = hidden;
        p.refresh_visibility();
    });
}

/// Tells the setup card a download is running or finished.
pub fn post_setup_busy(busy: bool, label: String) {
    on_ui(move |p| {
        p.setup.set_busy(busy);
        p.setup.set_progress_text(label.into());
        if !busy {
            // Intentionally ignore: hiding is best-effort.
            let _ = p.setup.hide();
        }
    });
}

/// Builds the pill windows and registers them for the `post_*` functions.
pub fn install(
    state: Arc<AppState>,
    rt: &BackgroundRuntime,
    pill: PillWindow,
    stitch: StitchWindow,
    setup: SetupWindow,
    open_main: impl Fn() + 'static,
    open_api_settings: impl Fn() + 'static,
) {
    let prefs = state.prefs_now();
    let ui = PillUi {
        rt: Arc::new(RuntimeSender::new(rt)),
        state,
        pill,
        stitch,
        setup,
        prefs,
        cloud: false,
        provider_name: String::new(),
        needs_setup: false,
        view: PillView::idle(),
        hover: false,
        window_size: (36.0, 10.0),
        home: (0, 0),
        gate: SoundGate::default(),
        reduced_motion: shell::prefers_reduced_motion(),
        fullscreen: false,
        shown_pill: false,
        last_countdown: -1.0,
        working_since: None,
        notice_until: None,
        revert: Timer::default(),
        shrink: Timer::default(),
        stitch_hide: Timer::default(),
        fullscreen_poll: Timer::default(),
        pending_sound: Timer::default(),
    };
    wire(&ui, open_main, open_api_settings);
    PILL.with(|cell| *cell.borrow_mut() = Some(ui));
    with_pill(|p| {
        p.pill.set_reduced_motion(p.reduced_motion);
        p.stitch.set_reduced_motion(p.reduced_motion);
        p.apply_accent();
        p.show_rest();
        p.start_fullscreen_poll();
    });
}

fn wire(ui: &PillUi, open_main: impl Fn() + 'static, open_api_settings: impl Fn() + 'static) {
    ui.pill.on_hover_changed(|hover| {
        with_pill(|p| {
            p.hover = hover;
            p.show_rest_if_idle();
        });
    });
    ui.pill.on_drag_moved(|dx, dy| {
        with_pill(|p| p.drag_by(dx, dy));
    });
    ui.pill.on_drag_ended(|| {
        with_pill(|p| p.drop_here());
    });
    ui.pill.on_action_clicked(|| {
        with_pill(|p| p.action_clicked());
    });
    ui.pill.on_secondary_action_clicked(|| {
        with_pill(|p| p.secondary_action_clicked());
    });
    ui.pill.on_body_clicked(move || {
        let setup = with_pill(|p| p.body_clicked()).unwrap_or(false);
        if !setup {
            open_main();
        }
    });
    let rt = Arc::clone(&ui.rt);
    ui.setup.on_download(move || {
        rt.send(AppCommand::DownloadRecommended);
    });
    ui.setup.on_connect_api(move || {
        with_pill(|p| {
            // Intentionally ignore: hiding is best-effort.
            let _ = p.setup.hide();
        });
        open_api_settings();
    });
    ui.setup.on_dismiss(|| {
        with_pill(|p| {
            // Intentionally ignore: hiding is best-effort.
            let _ = p.setup.hide();
        });
    });
}

impl PillUi {
    fn scale(&self) -> f32 {
        self.pill.window().scale_factor()
    }

    fn set_prefs(&mut self, prefs: Prefs, cloud: bool, needs_setup: bool, provider_name: String) {
        let accent_changed = prefs.accent != self.prefs.accent;
        self.prefs = prefs;
        self.cloud = cloud;
        self.provider_name = provider_name;
        self.needs_setup = needs_setup;
        if accent_changed {
            self.apply_accent();
        }
        self.pill.set_cloud(cloud);
        self.pill.set_needs_setup(needs_setup);
        self.refresh_visibility();
        self.show_rest_if_idle();
    }

    fn apply_accent(&self) {
        let (a, b) = self.prefs.accent.stops();
        let color =
            |rgb: u32| slint::Color::from_rgb_u8((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8);
        let g = self.pill.global::<AccentGlobal>();
        g.set_a(color(a));
        g.set_b(color(b));
        let g = self.stitch.global::<AccentGlobal>();
        g.set_a(color(a));
        g.set_b(color(b));
        let g = self.setup.global::<AccentGlobal>();
        g.set_a(color(a));
        g.set_b(color(b));
    }

    fn set_typing(&mut self, typing: bool) {
        if typing {
            if self.view.mode == "suggest" {
                self.rt.send(AppCommand::SuggestionVisible(false));
            }
            if matches!(self.view.mode, "idle" | "countdown" | "suggest") {
                self.last_countdown = -1.0;
                self.revert.stop();
                self.view = PillView {
                    mode: "typing",
                    label: String::new(),
                    action: "",
                    secondary_action: "",
                    dwell: None,
                };
                self.pill.set_mode("typing".into());
                self.pill.set_label("".into());
                self.pill.set_action_label("".into());
                self.pill.set_dimmed(false);
                self.refresh_visibility();
                let size = size_for("typing", "", "", false, self.cloud);
                self.resize_to(size, false);
            }
        } else if self.view.mode == "typing" {
            self.show_rest();
        }
    }

    fn set_countdown(&mut self, progress: f32) {
        if !matches!(self.view.mode, "idle" | "typing" | "countdown") {
            return;
        }
        let progress = progress.clamp(0.0, 1.0);
        if self.view.mode == "countdown" && (progress - self.last_countdown).abs() < 0.04 {
            return;
        }
        self.last_countdown = progress;
        self.pill.set_progress(progress);
        if self.view.mode != "countdown" {
            self.revert.stop();
            self.view = PillView {
                mode: "countdown",
                label: String::new(),
                action: "",
                secondary_action: "",
                dwell: None,
            };
            self.pill.set_mode("countdown".into());
            self.pill.set_label("".into());
            self.pill.set_action_label("".into());
            self.pill.set_dimmed(false);
            self.refresh_visibility();
            let size = size_for("countdown", "", "", false, self.cloud);
            self.resize_to(size, false);
        }
    }

    fn visible_allowed(&self) -> bool {
        pill_allowed(self.prefs.pill_hidden, self.fullscreen, self.view.mode)
    }

    fn refresh_visibility(&mut self) {
        let want = self.visible_allowed();
        if want && !self.shown_pill {
            self.show_pill_window();
        } else if !want && self.shown_pill {
            if let Some(h) = hwnd_of(self.pill.window()) {
                shell::show_no_activate(h, false);
            }
            self.shown_pill = false;
        }
    }

    fn show_pill_window(&mut self) {
        // Intentionally ignore: showing is best-effort; the pill is optional chrome.
        let _ = self.pill.show();
        if let Some(h) = hwnd_of(self.pill.window()) {
            shell::configure_overlay(h, OverlayKind::Pill);
            // Slint skips show() after our native hide, so show the window natively too.
            shell::show_no_activate(h, true);
        }
        self.shown_pill = true;
        self.place_home();
        self.resize_to(self.window_size, true);
    }

    fn start_fullscreen_poll(&mut self) {
        self.fullscreen_poll
            .start(TimerMode::Repeated, FULLSCREEN_POLL, || {
                with_pill(|p| {
                    let full = shell::fullscreen_app_active();
                    if full != p.fullscreen {
                        p.fullscreen = full;
                        p.refresh_visibility();
                    }
                    // A stuck "working" state returns to rest.
                    if let Some(t) = p.working_since
                        && t.elapsed() > WORKING_LIMIT
                    {
                        p.show_rest();
                    }
                });
            });
    }

    // ---- placement ----------------------------------------------------------------------

    fn current_work_area(&self) -> (i32, i32, i32, i32) {
        shell::work_area_at(self.home.0, self.home.1).unwrap_or((0, 0, 1920, 1040))
    }

    fn place_home(&mut self) {
        let work = shell::work_area_at(0, 0).unwrap_or((0, 0, 1920, 1040));
        let key = monitor_key(work);
        let (fx, fy) = self
            .state
            .prefs
            .pill_position(&key)
            .ok()
            .flatten()
            .unwrap_or((0.5, 1.0));
        let size = self.physical_size(self.window_size);
        let x = work.0 + ((work.2 - size.0).max(0) as f32 * fx) as i32;
        let y = work.1 + ((work.3 - size.1).max(0) as f32 * fy) as i32
            - if fy >= 0.99 { EDGE_MARGIN } else { 0 };
        self.home = (x, y);
        self.apply_position(size);
    }

    /// Puts the window at its home spot, pulled inside the work area for a window of `size`.
    /// Home is never overwritten by the pull, so the pill returns when it shrinks again.
    fn apply_position(&self, size: (i32, i32)) {
        let work = self.current_work_area();
        let x = self
            .home
            .0
            .clamp(work.0, (work.0 + work.2 - size.0).max(work.0));
        let y = self
            .home
            .1
            .clamp(work.1, (work.1 + work.3 - size.1).max(work.1));
        self.pill.window().set_position(PhysicalPosition::new(x, y));
    }

    fn physical_size(&self, logical: (f32, f32)) -> (i32, i32) {
        let s = self.scale();
        ((logical.0 * s).ceil() as i32, (logical.1 * s).ceil() as i32)
    }

    fn drag_by(&mut self, dx: f32, dy: f32) {
        let win = self.pill.window();
        let s = win.scale_factor();
        let pos = win.position();
        win.set_position(PhysicalPosition::new(
            pos.x + (dx * s).round() as i32,
            pos.y + (dy * s).round() as i32,
        ));
    }

    fn drop_here(&mut self) {
        let pos = self.pill.window().position();
        self.home = (pos.x, pos.y);
        let work = self.current_work_area();
        let size = self.physical_size(self.window_size);
        let ((x, y), (fx, fy)) = snap((pos.x, pos.y), size, work);
        self.home = (x, y);
        self.apply_position(size);
        if let Err(err) = self
            .state
            .prefs
            .set_pill_position(&monitor_key(work), fx, fy)
        {
            tracing::warn!(error = %err, "failed to remember the pill position");
        }
    }

    fn resize_to(&mut self, logical: (f32, f32), immediate: bool) {
        let (cur_w, cur_h) = self.window_size;
        let grow = logical.0 > cur_w || logical.1 > cur_h;
        self.window_size = logical;
        self.pill.set_pill_w(logical.0);
        self.pill.set_pill_h(logical.1);
        let apply = move || {
            with_pill(|p| {
                p.pill
                    .window()
                    .set_size(LogicalSize::new(p.window_size.0, p.window_size.1));
                p.apply_position(p.physical_size(p.window_size));
            });
        };
        if grow || immediate || self.reduced_motion {
            self.shrink.stop();
            // Grow the window first so the morph has room.
            let big = (logical.0.max(cur_w), logical.1.max(cur_h));
            self.pill.window().set_size(LogicalSize::new(big.0, big.1));
            self.apply_position(self.physical_size(big));
            if !grow || immediate || self.reduced_motion {
                apply();
            }
        } else {
            self.shrink
                .start(TimerMode::SingleShot, SHRINK_DELAY, apply);
        }
    }

    // ---- states -------------------------------------------------------------------------

    fn show_rest_if_idle(&mut self) {
        if self.view.mode == "idle" {
            self.show_rest();
        }
    }

    fn show_rest(&mut self) {
        if self.view.mode == "suggest" {
            self.rt.send(AppCommand::SuggestionVisible(false));
        }
        self.revert.stop();
        self.working_since = None;
        self.view = PillView::idle();
        self.refresh_visibility();
        let label = rest_label(
            &self.prefs,
            self.cloud,
            self.needs_setup,
            &self.provider_name,
        );
        self.pill.set_mode("idle".into());
        self.pill.set_label("".into());
        self.pill.set_action_label("".into());
        self.pill.set_secondary_action_label("".into());
        self.pill.set_hover_label(label.clone().into());
        let size = size_for("idle", &label, "", self.hover, self.cloud);
        self.resize_to(size, false);
    }

    fn show_view(&mut self, view: PillView, anchor: Option<ScreenRect>) {
        if view.mode == "idle" {
            self.show_rest();
            return;
        }
        if !pill_allowed(self.prefs.pill_hidden, self.fullscreen, view.mode) {
            self.show_rest();
            return;
        }
        self.view = view.clone();
        self.refresh_visibility();
        self.revert.stop();
        self.working_since = (view.mode == "working").then(Instant::now);
        self.pill.set_mode(view.mode.into());
        self.pill.set_label(view.label.clone().into());
        self.pill.set_action_label(view.action.into());
        self.pill
            .set_secondary_action_label(view.secondary_action.into());
        self.pill.set_dimmed(false);
        let size = size_for(view.mode, &view.label, view.action, false, self.cloud);
        self.step_away_from(anchor, size);
        self.resize_to(size, false);
        if let Some(dwell) = view.dwell {
            self.revert.start(TimerMode::SingleShot, dwell, || {
                with_pill(|p| p.show_rest());
            });
        }
    }

    /// Moves the pill out of the way when the text caret is under it.
    fn step_away_from(&mut self, anchor: Option<ScreenRect>, size: (f32, f32)) {
        let Some(a) = anchor else {
            return;
        };
        let pos = self.pill.window().position();
        let (w, h) = self.physical_size(size);
        let pad = 24;
        let overlaps = pos.x < a.x + a.width + pad
            && pos.x + w > a.x - pad
            && pos.y < a.y + a.height + pad
            && pos.y + h > a.y - pad;
        if overlaps {
            let above = a.y - h - pad;
            let y = if above > 0 {
                above
            } else {
                a.y + a.height + pad
            };
            self.pill
                .window()
                .set_position(PhysicalPosition::new(pos.x, y));
        }
    }

    fn apply_status(&mut self, status: &AutoStatus, anchor: Option<ScreenRect>) {
        // The pill remembers that setup is needed so rest state invites setup.
        match status {
            AutoStatus::NeedsSetup => self.needs_setup = true,
            AutoStatus::Fixed { .. }
            | AutoStatus::LooksGood
            | AutoStatus::Checking
            | AutoStatus::Suggestion { .. } => self.needs_setup = false,
            _ => {}
        }
        self.pill.set_needs_setup(self.needs_setup);
        let notice_active = self.notice_until.is_some_and(|t| Instant::now() < t);
        if !notice_active || may_replace_notice(status) {
            let view = view_for(status);
            self.show_view(view, anchor);
        }
        match status {
            AutoStatus::Fixed { words } => {
                self.play_stitch(anchor);
                self.play_fix(*words);
            }
            AutoStatus::Suggestion { .. } => {
                self.rt.send(AppCommand::SuggestionVisible(true));
            }
            AutoStatus::EngineProblem(_) | AutoStatus::ApiProblem { .. } => {
                self.play(Cue::Error, true);
            }
            AutoStatus::Idle
            | AutoStatus::LooksGood
            | AutoStatus::OriginalRestored
            | AutoStatus::OriginalCopied
            | AutoStatus::SkippedNotEnglish
            | AutoStatus::Checking
            | AutoStatus::WakingUp
            | AutoStatus::NeedsSetup
            | AutoStatus::CantEdit(_)
            | AutoStatus::ApiBudget => {}
        }
        if !matches!(status, AutoStatus::Suggestion { .. }) {
            self.rt.send(AppCommand::SuggestionVisible(false));
        }
    }

    fn action_clicked(&mut self) {
        match self.view.action {
            "Undo" => self.rt.send(AppCommand::UndoAuto),
            "Re-apply" => self.rt.send(AppCommand::ReapplyLast),
            "Accept" | "Apply" => self.rt.send(AppCommand::AcceptSuggestion),
            "Set up" => {
                self.open_setup();
            }
            _ => {}
        }
    }

    fn secondary_action_clicked(&mut self) {
        if self.view.secondary_action == "Original" {
            self.rt.send(AppCommand::RestoreOriginal);
        }
    }

    /// Returns `true` when the click was handled by opening the setup card.
    fn body_clicked(&mut self) -> bool {
        if self.view.mode == "autooff" {
            self.rt.send(AppCommand::EnableAutoMode);
            return true;
        }
        if self.view.mode == "paused" {
            self.rt.send(AppCommand::PauseCurrentApp);
            return true;
        }
        if self.needs_setup || self.view.mode == "setup" {
            self.open_setup();
            return true;
        }
        false
    }

    fn open_setup(&mut self) {
        self.rt.send(AppCommand::OpenMainSetup);
    }

    /// Fills in the recommendation text on the setup card.
    pub fn set_recommendation(&self, label: String) {
        self.setup.set_recommended_label(label.into());
    }

    // ---- stitch and sound ---------------------------------------------------------------

    fn play_stitch(&mut self, anchor: Option<ScreenRect>) {
        // Only a real caret rectangle gives a trustworthy place; a whole-field rectangle
        // would draw the thread in the wrong spot, so the pill alone carries the feedback.
        let Some(a) = anchor.filter(|a| a.height > 0 && a.height < 48) else {
            return;
        };
        if !self.visible_allowed() {
            return;
        }
        let scale = self.stitch.window().scale_factor();
        let width = (160.0 * scale) as i32;
        let height = (8.0 * scale).ceil() as i32;
        let x = (a.x - width + (a.width.max(1))).max(0);
        let y = a.y + a.height + 1;
        self.stitch.set_run(false);
        self.stitch.window().set_size(LogicalSize::new(160.0, 8.0));
        self.stitch
            .window()
            .set_position(PhysicalPosition::new(x, y));
        // Intentionally ignore: showing is best-effort.
        let _ = self.stitch.show();
        if let Some(h) = hwnd_of(self.stitch.window()) {
            shell::configure_overlay(h, OverlayKind::Stitch);
            shell::place_no_activate(h, x, y, width, height);
        }
        self.stitch.set_run(true);
        self.stitch_hide
            .start(TimerMode::SingleShot, Duration::from_millis(760), || {
                with_pill(|p| {
                    p.stitch.set_run(false);
                    // Intentionally ignore: hiding is best-effort.
                    let _ = p.stitch.hide();
                });
            });
    }

    fn play_fix(&mut self, words: usize) {
        if !self.prefs.sound_enabled || !self.gate.allow(Instant::now(), true) {
            return;
        }
        let volume = self.prefs.sound_volume;
        shell::play_wav(Arc::new(render(Cue::Tick, volume)));
        // The two notes land as the thread is pulled through.
        self.pending_sound.start(
            TimerMode::SingleShot,
            Duration::from_millis(360),
            move || {
                shell::play_wav(Arc::new(render(Cue::Fix { fixes: words }, volume)));
            },
        );
    }

    fn play(&mut self, cue: Cue, automatic: bool) {
        if !self.prefs.sound_enabled || !self.gate.allow(Instant::now(), automatic) {
            return;
        }
        shell::play_wav(Arc::new(render(cue, self.prefs.sound_volume)));
    }
}

fn pill_allowed(hidden: bool, fullscreen: bool, mode: &str) -> bool {
    if matches!(mode, "on" | "off") {
        return true;
    }
    if fullscreen {
        return false;
    }
    !hidden || mode != "idle"
}

fn may_replace_notice(status: &AutoStatus) -> bool {
    !matches!(
        status,
        AutoStatus::Idle
            | AutoStatus::Checking
            | AutoStatus::WakingUp
            | AutoStatus::LooksGood
            | AutoStatus::SkippedNotEnglish
            | AutoStatus::CantEdit(_)
    )
}

/// Shows the setup card's recommendation (called from the UI thread via `on_ui`-style posts).
pub fn post_recommendation(label: String) {
    on_ui(move |p| p.set_recommendation(label));
}

/// Accent label used in the settings drop-down order.
pub fn accent_from_index(index: i32) -> Accent {
    match index {
        0 => Accent::Cyber,
        1 => Accent::Synthwave,
        2 => Accent::Matrix,
        3 => Accent::Solar,
        4 => Accent::LavenderMint,
        5 => Accent::Dusk,
        6 => Accent::Sage,
        _ => Accent::Cyber,
    }
}

/// Settings drop-down index of an accent.
pub fn index_of_accent(accent: Accent) -> i32 {
    match accent {
        Accent::Cyber => 0,
        Accent::Synthwave => 1,
        Accent::Matrix => 2,
        Accent::Solar => 3,
        Accent::LavenderMint => 4,
        Accent::Dusk => 5,
        Accent::Sage => 6,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_shows_undo_for_three_seconds() {
        let v = view_for(&AutoStatus::Fixed { words: 3 });
        assert_eq!(v.mode, "done");
        assert_eq!(v.label, "Fixed 3 words");
        assert_eq!(v.action, "Undo");
        assert_eq!(v.dwell, Some(Duration::from_millis(3000)));
    }

    #[test]
    fn needs_setup_never_says_looks_good() {
        let v = view_for(&AutoStatus::NeedsSetup);
        assert_eq!(v.mode, "setup");
        assert!(v.label.contains("Pick a model or connect an API"));
        assert!(!v.label.to_lowercase().contains("looks good"));
        assert_eq!(v.action, "Set up");
    }

    #[test]
    fn rest_is_a_thin_thread_and_expands_on_hover() {
        assert_eq!(size_for("idle", "Local", "", false, false), (36.0, 10.0));
        let (w, h) = size_for("idle", "Local", "", true, false);
        assert!(w > 60.0 && w < 140.0);
        assert_eq!(h, 28.0);
    }

    #[test]
    fn card_width_stays_within_the_limit() {
        let long = "x".repeat(200);
        let (w, _) = size_for("info", &long, "", false, true);
        assert!(w <= 360.0);
    }

    #[test]
    fn dropping_near_an_edge_snaps_to_it() {
        let work = (0, 0, 1920, 1040);
        let ((x, y), (fx, fy)) = snap((10, 500), (100, 28), work);
        assert_eq!(x, EDGE_MARGIN);
        assert_eq!(y, 500);
        assert!(fx.abs() < 0.01);
        assert!(fy > 0.0 && fy < 1.0);
        let ((x2, _), _) = snap((1800, 500), (100, 28), work);
        assert_eq!(x2, 1920 - 100 - EDGE_MARGIN);
    }

    #[test]
    fn dropping_far_offscreen_is_pulled_back() {
        let work = (0, 0, 1920, 1040);
        let ((x, y), _) = snap((5000, -300), (100, 28), work);
        assert!(x <= 1920 - 100);
        assert!(y >= 0);
    }

    #[test]
    fn accent_index_round_trips() {
        for i in 0..7 {
            assert_eq!(index_of_accent(accent_from_index(i)), i);
        }
    }

    #[test]
    fn on_off_notices_are_larger_than_info() {
        let on_text = "Auto mode ON · fixes when you pause typing";
        let off_text = "Auto mode OFF · nothing will be auto-fixed";
        let (info_w, info_h) = size_for("info", on_text, "", false, false);
        let (on_w, on_h) = size_for("on", on_text, "", false, false);
        let (off_w, off_h) = size_for("off", off_text, "", false, false);
        assert!(on_w > info_w && on_h > info_h);
        assert!(off_w > info_w && off_h > info_h);
        assert_eq!(
            size_for("paused", "Paused here", "", false, false),
            (80.0, 20.0)
        );
    }

    #[test]
    fn pill_allowed_always_shows_on_off_notices() {
        for hidden in [false, true] {
            for fullscreen in [false, true] {
                assert!(pill_allowed(hidden, fullscreen, "on"));
                assert!(pill_allowed(hidden, fullscreen, "off"));
            }
        }
        assert!(!pill_allowed(true, false, "idle"));
        assert!(pill_allowed(true, false, "info"));
        assert!(!pill_allowed(false, true, "info"));
    }

    #[test]
    fn may_replace_notice_keeps_quiet_statuses_out() {
        assert!(!may_replace_notice(&AutoStatus::Idle));
        assert!(!may_replace_notice(&AutoStatus::Checking));
        assert!(may_replace_notice(&AutoStatus::Fixed { words: 1 }));
        assert!(may_replace_notice(&AutoStatus::Suggestion { words: 2 }));
    }
}
