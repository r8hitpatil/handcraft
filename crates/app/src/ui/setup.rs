//! Full-window setup wizard handlers (hardware recommendation, live Try-it fix, finish).

use std::sync::Arc;

use handcraft_core::action::{Action, AssistRequest};
use handcraft_core::assist::{AssistEvent, AssistService};
use handcraft_core::prefs::Prefs;
use handcraft_core::text::UserText;
use slint::Weak;

use crate::MainWindow;
use crate::bootstrap::state::AppState;
use crate::ui::toast::{ToastKind, show_toast};

/// Extracts the top version section from `CHANGELOG.md` for the "What's new" step.
pub fn top_changelog_section() -> String {
    let raw = include_str!("../../../../CHANGELOG.md");
    let mut lines = raw.lines().peekable();
    let mut out = Vec::new();
    let mut in_top = false;
    for line in &mut lines {
        if line.starts_with("## ") {
            if in_top {
                break;
            }
            in_top = true;
        }
        if in_top {
            out.push(line);
        }
    }
    if out.is_empty() {
        "Welcome to the latest version of Handcraft.".to_string()
    } else {
        out.join("\n").trim().to_string()
    }
}

/// Populates the setup wizard state (recommended local model, readiness, changelog).
pub async fn handle_load_setup_page(state: Arc<AppState>, main_weak: Weak<MainWindow>) {
    let rec = crate::ui::models::recommended_model(&state).await;
    let ready = state.readiness().is_ready();
    let whats_new = top_changelog_section();
    let autostart = state.autostart.is_enabled().unwrap_or(true);
    let prefs = state.prefs_now();
    crate::ui::auto::push_prefs(&main_weak, &prefs);

    let (rec_id, rec_label) = rec.unwrap_or_else(|| {
        (
            String::new(),
            "Local model (check Models tab for options)".to_string(),
        )
    });

    let _ = slint::invoke_from_event_loop(move || {
        let Some(win) = main_weak.upgrade() else {
            return;
        };
        win.set_setup_recommended_id(rec_id.into());
        win.set_setup_recommended_label(rec_label.into());
        win.set_setup_engine_ready(ready);
        win.set_setup_whats_new_text(whats_new.into());
        win.set_run_on_startup(autostart);
    });
}

/// Runs a live `Action::Fix` inside the setup wizard's "Try it" step without UIA.
pub async fn handle_try_setup_fix(state: Arc<AppState>, main_weak: Weak<MainWindow>, text: String) {
    if text.trim().is_empty() {
        return;
    }
    if !state.readiness().is_ready() {
        show_toast(
            &main_weak,
            "Choose a local model or connect an API first.",
            ToastKind::Info,
        );
        return;
    }

    let weak_start = main_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(win) = weak_start.upgrade() {
            win.set_setup_try_busy(true);
            win.set_setup_try_fixed("".into());
        }
    });

    let (tx, mut rx) = tokio::sync::mpsc::channel(32);
    let _req_id = state.assist.start(
        AssistRequest {
            action: Action::Fix,
            text: UserText::new(text.clone()),
            instruction: None,
            primary_only: true,
            skip_language_gate: true,
        },
        tx,
    );

    let mut fixed = String::new();
    while let Some(ev) = rx.recv().await {
        match ev {
            AssistEvent::QuickFix(Some(s)) if fixed.is_empty() => {
                fixed = s;
            }
            AssistEvent::FromCache(items) => {
                if let Some(first) = items.into_iter().next() {
                    fixed = first;
                    break;
                }
            }
            AssistEvent::SuggestionReady {
                index: 0, text: s, ..
            } => {
                fixed = s;
                break;
            }
            AssistEvent::Error(message) => {
                show_toast(&main_weak, message, ToastKind::Error);
                break;
            }
            AssistEvent::Finished | AssistEvent::NotEnglish => break,
            _ => {}
        }
    }

    let _ = slint::invoke_from_event_loop(move || {
        if let Some(win) = main_weak.upgrade() {
            win.set_setup_try_busy(false);
            if !fixed.is_empty() {
                win.set_setup_try_fixed(fixed.into());
            }
        }
    });
}

/// Persists wizard preferences, autostart, and `setup.done_version`, then navigates to Models.
pub async fn handle_finish_setup(
    state: Arc<AppState>,
    main_weak: Weak<MainWindow>,
    autostart: bool,
    prefs: Prefs,
) {
    state.set_prefs(prefs);
    crate::ui::auto::publish_prefs(&state);
    if let Err(err) = state.autostart.set_enabled(autostart) {
        tracing::warn!(error = %err, "failed to update autostart from setup wizard");
    }
    if let Err(err) = state
        .prefs
        .set_setup_done_version(env!("CARGO_PKG_VERSION"))
    {
        tracing::warn!(error = %err, "failed to save setup.done_version");
    }

    let weak_done = main_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(win) = weak_done.upgrade() {
            win.set_active_tab("models".into());
            win.set_run_on_startup(autostart);
        }
    });
    crate::ui::models::handle_load_models_page(state, main_weak.clone()).await;
    show_toast(&main_weak, "You're all set", ToastKind::Success);
}
