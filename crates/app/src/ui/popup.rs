use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use handcraft_core::action::{Action, ActionError, AssistRequest};
use handcraft_core::assist::{AssistEvent, AssistRequestId, AssistService};
use handcraft_core::bridge::{BridgeError, ReplaceOutcome};
use handcraft_core::cache::{CacheStore, SqliteCacheStore};
use handcraft_core::constant::{AUTO_FIX_ON_OPEN, LLM_MAX_INPUT_CHARS, MAX_SUGGESTIONS};
use handcraft_core::inference::RuntimeParams;
use handcraft_core::text::UserText;
use slint::{ComponentHandle, ModelRc, PhysicalPosition, SharedString, VecModel, Weak};
use tokio::sync::mpsc;

use crate::bootstrap::state::{ActivePopupSession, AppState};
use crate::ui::toast::{ToastKind, show_toast};
use crate::ui::{pill, underline};
use crate::{MainWindow, PopupSuggestion, PopupWindow};

/// Delay before warming the cache index on `--tray` startup.
const INDEX_WARM_DELAY: Duration = Duration::from_secs(15);

/// Gap in physical pixels between the text anchor and the popup window.
pub const POPUP_ANCHOR_GAP_PX: i32 = 8;

/// 2D point in physical screen pixels (may be negative on secondary monitors).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

/// 2D size in physical screen pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Size {
    pub width: i32,
    pub height: i32,
}

/// Monitor work area rectangle in physical screen pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// Computes the top-left position of the popup window in physical pixels.
///
/// Places the popup `POPUP_ANCHOR_GAP_PX` below `anchor`, flipping above `anchor`
/// when there is not enough room below, and clamps the result to `work_area`
/// (including negative coordinates on secondary monitors).
pub fn place_popup(anchor: Point, popup_size: Size, work_area: Rect) -> Point {
    let work_right = work_area.x.saturating_add(work_area.width);
    let work_bottom = work_area.y.saturating_add(work_area.height);

    let max_x = work_right.saturating_sub(popup_size.width).max(work_area.x);
    let max_y = work_bottom
        .saturating_sub(popup_size.height)
        .max(work_area.y);

    let below_y = anchor.y.saturating_add(POPUP_ANCHOR_GAP_PX);
    let fits_below = below_y.saturating_add(popup_size.height) <= work_bottom;

    let raw_y = if fits_below {
        below_y
    } else {
        anchor
            .y
            .saturating_sub(POPUP_ANCHOR_GAP_PX)
            .saturating_sub(popup_size.height)
    };

    Point {
        x: anchor.x.clamp(work_area.x, max_x),
        y: raw_y.clamp(work_area.y, max_y),
    }
}

/// High-level state of the popup window, matching `popup.slint`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PopupStatus {
    Working,
    LoadingModel,
    Done,
    NotEnglish,
    Error,
    NoModel,
}

impl PopupStatus {
    /// Returns the Slint string identifier for this popup state.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::LoadingModel => "loading-model",
            Self::Done => "done",
            Self::NotEnglish => "not-english",
            Self::Error => "error",
            Self::NoModel => "no-model",
        }
    }
}

/// Status of an individual suggestion card in the popup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CardStatus {
    Streaming,
    Ready,
    /// Reserved: the Slint card already renders this state, but no code path sets it yet.
    #[allow(dead_code)]
    Retrying,
    Truncated,
    Empty,
}

impl CardStatus {
    /// Returns the Slint string identifier for this card status.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Streaming => "streaming",
            Self::Ready => "ready",
            Self::Retrying => "retrying",
            Self::Truncated => "truncated",
            Self::Empty => "empty",
        }
    }
}

/// Data for a single suggestion card in the popup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PopupCard {
    pub text: String,
    pub status: CardStatus,
}

impl PopupCard {
    /// Converts this card into a Slint `PopupSuggestion` struct.
    pub fn to_slint(&self) -> PopupSuggestion {
        PopupSuggestion {
            text: SharedString::from(self.text.as_str()),
            status: SharedString::from(self.status.as_str()),
        }
    }
}

/// View model pushed to `PopupWindow` from the UI controller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PopupState {
    pub status: PopupStatus,
    pub input_preview: String,
    pub quick_fix: Option<String>,
    pub quick_fix_checked: bool,
    pub read_only_target: bool,
    pub cards: Vec<PopupCard>,
    pub model_name: String,
    pub status_text: String,
    pub error_message: String,
    pub instruction_enabled: bool,
    pub improve_prompt_enabled: bool,
    pub show_more_button: bool,
    pub more_enabled: bool,
}

impl Default for PopupState {
    fn default() -> Self {
        Self {
            status: PopupStatus::Working,
            input_preview: String::new(),
            quick_fix: None,
            quick_fix_checked: false,
            read_only_target: false,
            cards: Vec::new(),
            model_name: String::new(),
            status_text: String::new(),
            error_message: String::new(),
            instruction_enabled: true,
            improve_prompt_enabled: true,
            show_more_button: false,
            more_enabled: false,
        }
    }
}

impl PopupState {
    /// Updates `show_more_button` and `more_enabled` from the current status and card count.
    pub fn sync_more_button(&mut self, over_llm_limit: bool) {
        let count = self.cards.len();
        let can_show = !over_llm_limit
            && count < MAX_SUGGESTIONS
            && matches!(self.status, PopupStatus::Working | PopupStatus::Done);
        self.show_more_button = can_show;
        self.more_enabled = can_show && self.status == PopupStatus::Done;
    }
}

/// Formats selected text into a single-line preview capped at `max_chars`.
pub fn single_line_preview(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut prev_space = false;
    let mut count = 0;

    for ch in text.trim().chars() {
        let normalized = if ch.is_whitespace() { ' ' } else { ch };
        if normalized == ' ' && prev_space {
            continue;
        }
        if count >= max_chars {
            out.push('…');
            break;
        }
        out.push(normalized);
        prev_space = normalized == ' ';
        count += 1;
    }

    out
}

/// Pushes `state` onto a live `PopupWindow`.
pub fn apply_popup_state(window: &PopupWindow, state: &PopupState) {
    window.set_popup_state(SharedString::from(state.status.as_str()));
    window.set_input_preview(SharedString::from(state.input_preview.as_str()));

    match &state.quick_fix {
        Some(text) => {
            window.set_has_quick_fix(true);
            window.set_quick_fix_text(SharedString::from(text.as_str()));
        }
        None => {
            window.set_has_quick_fix(false);
            window.set_quick_fix_text(SharedString::default());
        }
    }
    window.set_quick_fix_checked(state.quick_fix_checked);

    window.set_read_only_target(state.read_only_target);
    let slint_cards: Vec<PopupSuggestion> = state.cards.iter().map(PopupCard::to_slint).collect();
    let count = i32::try_from(slint_cards.len()).unwrap_or(i32::MAX);
    let model: ModelRc<PopupSuggestion> = Rc::new(VecModel::from(slint_cards)).into();
    window.set_suggestions(model);
    window.set_suggestion_count(count);

    window.set_model_name(SharedString::from(state.model_name.as_str()));
    window.set_status_text(SharedString::from(state.status_text.as_str()));
    window.set_error_message(SharedString::from(state.error_message.as_str()));
    window.set_instruction_enabled(state.instruction_enabled);
    window.set_improve_prompt_enabled(state.improve_prompt_enabled);
    window.set_show_more_button(state.show_more_button);
    window.set_more_enabled(state.more_enabled);
    window.set_reduced_motion(handcraft_os::shell::prefers_reduced_motion());
}

/// Warms the SQLite cache index on startup (with a 15 s delay when `--tray` is used).
pub async fn handle_warm_startup(state: Arc<AppState>, start_in_tray: bool) {
    if start_in_tray {
        tokio::time::sleep(INDEX_WARM_DELAY).await;
    }

    let db = Arc::clone(&state.db);
    let _ = tokio::task::spawn_blocking(move || {
        #[cfg(windows)]
        let _guard = handcraft_os::windows::BackgroundPriorityGuard::enter();

        let store = SqliteCacheStore::new(db);
        match store.warm_index() {
            Ok(count) => tracing::info!(entries = count, "cache index warmed"),
            Err(err) => tracing::warn!(error = %err, "cache index warm-up failed"),
        }
    })
    .await;
}

/// Handles a global hotkey press: cancels active work, captures text + loads model in parallel,
/// opens the popup near the anchor, and starts auto-Fix.
pub async fn handle_hotkey_pressed(state: Arc<AppState>, popup_weak: Weak<PopupWindow>) {
    let trigger_start = Instant::now();

    // Cancel any previous assist request and hide the popup immediately.
    cancel_active_request(&state);
    hide_popup(&popup_weak);

    let bridge = Arc::clone(&state.bridge);
    let capture_task = tokio::task::spawn_blocking(move || bridge.capture());

    let model_cfg = state.active_model_config();
    let engine = Arc::clone(&state.engine);
    let prefix_dir = state.data_dir.join("prefixes");
    let load_task = tokio::spawn(async move {
        if let Some(cfg) = model_cfg {
            let params = RuntimeParams {
                prefix_dir,
                ..RuntimeParams::default()
            };
            Some(engine.ensure_loaded(&cfg, params).await)
        } else {
            None
        }
    });

    let capture_res = match capture_task.await {
        Ok(res) => res,
        Err(err) => {
            tracing::error!(error = %err, "capture task panicked");
            show_error_popup(&popup_weak, "Text capture failed unexpectedly.");
            return;
        }
    };

    let captured = match capture_res {
        Ok(captured) => captured,
        Err(err) => {
            if matches!(err, BridgeError::PasswordField) {
                tracing::info!(password_field = true, "refused password field capture");
            } else {
                tracing::info!(error = %err, "capture rejected");
            }
            let msg = bridge_error_message(&err);
            show_error_popup(&popup_weak, msg);
            return;
        }
    };

    let anchor = captured
        .anchor
        .map(|r| Point {
            x: r.x,
            y: r.y.saturating_add(r.height),
        })
        .unwrap_or(Point { x: 200, y: 200 });
    let work_area = work_area_for_point(anchor);
    let pos = place_popup(
        anchor,
        Size {
            width: 440,
            height: 340,
        },
        work_area,
    );

    let preview = single_line_preview(captured.text.expose(), 72);
    let read_only = captured.read_only;
    let model_name = state
        .active_model_config()
        .map(|c| c.id)
        .unwrap_or_default();

    let mut view = PopupState {
        status: if state.readiness().is_ready() {
            PopupStatus::Working
        } else {
            PopupStatus::NoModel
        },
        input_preview: preview,
        read_only_target: read_only,
        model_name,
        ..PopupState::default()
    };

    let over_llm_limit = captured.text.expose().chars().count() > LLM_MAX_INPUT_CHARS;
    if over_llm_limit {
        view.status = PopupStatus::Done;
        view.status_text =
            format!("Select up to {LLM_MAX_INPUT_CHARS} characters for AI suggestions");
    }
    view.sync_more_button(over_llm_limit);

    let prefs_popup = state.prefs_now();
    let loading_style = i32::from(prefs_popup.loading_style);
    let loading_opacity = f32::from(prefs_popup.loading_opacity) / 100.0;
    let weak_style = popup_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(win) = weak_style.upgrade() {
            win.set_loading_style(loading_style);
            win.set_loading_opacity(loading_opacity);
        }
    });

    let request = AssistRequest {
        action: Action::Fix,
        text: captured.text.clone(),
        instruction: None,
        primary_only: state.readiness().is_cloud(),
        skip_language_gate: state.readiness().is_cloud(),
    };

    {
        let mut guard = match state.popup_session.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        *guard = Some(ActivePopupSession {
            captured,
            quick_fix: None,
            quick_fix_checked: false,
            suggestions: Vec::new(),
            last_request: request.clone(),
            view: view.clone(),
            request_id: None,
        });
    }

    show_popup_at(&popup_weak, &view, pos, true);
    tracing::info!(
        trigger_to_popup_ms =
            u64::try_from(trigger_start.elapsed().as_millis()).unwrap_or(u64::MAX),
        "popup_shown"
    );

    if !AUTO_FIX_ON_OPEN || over_llm_limit {
        let _ = load_task.await;
        return;
    }

    if let Ok(Some(Err(err))) = load_task.await {
        tracing::warn!(error = %err, "model load failed during hotkey");
        view.status = PopupStatus::Error;
        view.error_message = err.to_string();
        view.sync_more_button(over_llm_limit);
        push_popup_state(&popup_weak, &view);
        return;
    }

    let (tx, rx) = mpsc::channel::<AssistEvent>(64);
    let req_id = state.assist.start(request, tx);
    {
        let mut guard = match state.popup_session.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if let Some(session) = guard.as_mut() {
            session.request_id = Some(req_id);
        }
    }

    stream_assist_events(
        state,
        popup_weak,
        req_id,
        rx,
        view,
        over_llm_limit,
        false,
        trigger_start,
    )
    .await;
}

/// Cancels any active assist request without hiding the popup (e.g. when typing an instruction).
pub async fn handle_cancel_assist(state: Arc<AppState>, popup_weak: Weak<PopupWindow>) {
    if !cancel_active_request(&state) {
        return;
    }

    let updated_view = {
        let mut guard = match state.popup_session.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if let Some(session) = guard.as_mut() {
            if matches!(
                session.view.status,
                PopupStatus::Working | PopupStatus::LoadingModel
            ) {
                session.view.status = PopupStatus::Done;
            }
            let over_llm_limit =
                session.captured.text.expose().chars().count() > LLM_MAX_INPUT_CHARS;
            session.view.sync_more_button(over_llm_limit);
            Some(session.view.clone())
        } else {
            None
        }
    };

    if let Some(view) = updated_view {
        push_popup_state(&popup_weak, &view);
    }
}

/// Runs `Action::Rewrite` using the user-supplied instruction on the captured popup text.
pub async fn handle_submit_instruction(
    state: Arc<AppState>,
    popup_weak: Weak<PopupWindow>,
    instruction: String,
) {
    start_followup_assist(state, popup_weak, Action::Rewrite, Some(instruction)).await;
}

/// Runs `Action::ImprovePrompt` on the captured popup text.
pub async fn handle_improve_prompt(state: Arc<AppState>, popup_weak: Weak<PopupWindow>) {
    start_followup_assist(state, popup_weak, Action::ImprovePrompt, None).await;
}

/// Generates additional suggestions (up to `MAX_SUGGESTIONS`) for the last popup request.
pub async fn handle_more_suggestions(state: Arc<AppState>, popup_weak: Weak<PopupWindow>) {
    let trigger_start = Instant::now();
    cancel_active_request(&state);

    let (request, current_count, view) = {
        let mut guard = match state.popup_session.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let Some(session) = guard.as_mut() else {
            return;
        };
        let over_llm_limit = session.captured.text.expose().chars().count() > LLM_MAX_INPUT_CHARS;
        let current_count = session.suggestions.len();
        if over_llm_limit || current_count >= MAX_SUGGESTIONS {
            return;
        }
        session.view.status = PopupStatus::Working;
        session.view.status_text.clear();
        session.view.sync_more_button(false);
        let mut req = session.last_request.clone();
        req.primary_only = false;
        (req, current_count, session.view.clone())
    };

    push_popup_state(&popup_weak, &view);

    let (tx, rx) = mpsc::channel::<AssistEvent>(64);
    let req_id = state.assist.more(request, current_count, tx);
    {
        let mut guard = match state.popup_session.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if let Some(session) = guard.as_mut() {
            session.request_id = Some(req_id);
        }
    }

    stream_assist_events(
        state,
        popup_weak,
        req_id,
        rx,
        view,
        false,
        true,
        trigger_start,
    )
    .await;
}

async fn start_followup_assist(
    state: Arc<AppState>,
    popup_weak: Weak<PopupWindow>,
    action: Action,
    instruction: Option<String>,
) {
    let trigger_start = Instant::now();
    cancel_active_request(&state);

    let (request, view) = {
        let mut guard = match state.popup_session.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let Some(session) = guard.as_mut() else {
            return;
        };

        let over_llm_limit = session.captured.text.expose().chars().count() > LLM_MAX_INPUT_CHARS;
        if over_llm_limit {
            session.view.status = PopupStatus::Done;
            session.view.status_text =
                format!("Select up to {LLM_MAX_INPUT_CHARS} characters for AI suggestions");
            session.view.sync_more_button(true);
            let view = session.view.clone();
            drop(guard);
            push_popup_state(&popup_weak, &view);
            return;
        }

        let request = match AssistRequest::new(
            action,
            session.captured.text.clone(),
            instruction.map(UserText::new),
        ) {
            Ok(req) => req,
            Err(ActionError::MissingInstruction) => return,
            Err(err) => {
                session.view.status_text = err.to_string();
                let view = session.view.clone();
                drop(guard);
                push_popup_state(&popup_weak, &view);
                return;
            }
        };

        session.last_request = request.clone();
        session.quick_fix = None;
        session.quick_fix_checked = false;
        session.suggestions.clear();

        session.view.status = if state.readiness().is_ready() {
            PopupStatus::Working
        } else {
            PopupStatus::NoModel
        };
        session.view.quick_fix = None;
        session.view.quick_fix_checked = false;
        session.view.cards.clear();
        session.view.status_text.clear();
        session.view.error_message.clear();
        session.view.instruction_enabled = true;
        session.view.improve_prompt_enabled = true;
        session.view.sync_more_button(false);

        (request, session.view.clone())
    };

    push_popup_state(&popup_weak, &view);

    let (tx, rx) = mpsc::channel::<AssistEvent>(64);
    let req_id = state.assist.start(request, tx);
    {
        let mut guard = match state.popup_session.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if let Some(session) = guard.as_mut() {
            session.request_id = Some(req_id);
        }
    }

    stream_assist_events(
        state,
        popup_weak,
        req_id,
        rx,
        view,
        false,
        false,
        trigger_start,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn stream_assist_events(
    state: Arc<AppState>,
    popup_weak: Weak<PopupWindow>,
    req_id: AssistRequestId,
    mut rx: mpsc::Receiver<AssistEvent>,
    initial_view: PopupState,
    over_llm_limit: bool,
    append_cache: bool,
    trigger_start: Instant,
) {
    let mut v = initial_view;
    let mut first_token_logged = false;

    if matches!(v.status, PopupStatus::Working) {
        let anchor = state
            .popup_session
            .lock()
            .ok()
            .and_then(|g| g.as_ref().and_then(|s| s.captured.anchor));
        underline::post_prefs(&state.prefs_now());
        underline::post_indicator(anchor, "loading", 1.0);
    }

    while let Some(event) = rx.recv().await {
        {
            let guard = match state.popup_session.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            if !guard.as_ref().is_some_and(|s| s.request_id == Some(req_id)) {
                break;
            }
        }

        match event {
            AssistEvent::Started => {}
            AssistEvent::QuickFix(qf) => {
                tracing::info!(
                    trigger_to_quickfix_ms =
                        u64::try_from(trigger_start.elapsed().as_millis()).unwrap_or(u64::MAX),
                    has_quick_fix = qf.is_some(),
                    "quick_fix_ready"
                );
                v.quick_fix = qf.clone();
                v.quick_fix_checked = true;
                if let Ok(mut s) = state.popup_session.lock()
                    && let Some(session) = s.as_mut()
                {
                    session.quick_fix = qf;
                    session.quick_fix_checked = true;
                }
            }
            AssistEvent::NotEnglish => {
                v.status = PopupStatus::NotEnglish;
                v.quick_fix = None;
                v.quick_fix_checked = false;
            }
            AssistEvent::FromCache(items) => {
                tracing::info!(
                    action_to_render_ms =
                        u64::try_from(trigger_start.elapsed().as_millis()).unwrap_or(u64::MAX),
                    cache_hit = true,
                    count = items.len(),
                    "cache_hit_rendered"
                );
                let cached_cards = items.iter().map(|text| PopupCard {
                    text: text.clone(),
                    status: CardStatus::Ready,
                });
                if append_cache {
                    v.cards.extend(cached_cards);
                } else {
                    v.cards = cached_cards.collect();
                }
                v.status_text = "From cache".to_string();
                v.status = PopupStatus::Done;
                if let Ok(mut s) = state.popup_session.lock()
                    && let Some(session) = s.as_mut()
                {
                    if append_cache {
                        session.suggestions.extend(items);
                    } else {
                        session.suggestions = items;
                    }
                }
            }
            AssistEvent::Token { index, text } => {
                if !first_token_logged {
                    first_token_logged = true;
                    tracing::info!(
                        trigger_to_first_token_ms =
                            u64::try_from(trigger_start.elapsed().as_millis()).unwrap_or(u64::MAX),
                        "first_token"
                    );
                }
                v.status = PopupStatus::Working;
                while v.cards.len() <= index {
                    v.cards.push(PopupCard {
                        text: String::new(),
                        status: CardStatus::Streaming,
                    });
                }
                v.cards[index].text.push_str(&text);
                v.cards[index].status = CardStatus::Streaming;
            }
            AssistEvent::SuggestionReady {
                index,
                text,
                truncated,
            } => {
                let elapsed =
                    u64::try_from(trigger_start.elapsed().as_millis()).unwrap_or(u64::MAX);
                if index == 0 {
                    tracing::info!(trigger_to_first_done_ms = elapsed, truncated, "first_done");
                } else {
                    tracing::info!(
                        index,
                        trigger_to_variant_done_ms = elapsed,
                        truncated,
                        "variant_done"
                    );
                }
                while v.cards.len() <= index {
                    v.cards.push(PopupCard {
                        text: String::new(),
                        status: CardStatus::Ready,
                    });
                }
                v.cards[index].text = text.clone();
                v.cards[index].status = if truncated {
                    CardStatus::Truncated
                } else {
                    CardStatus::Ready
                };
                if let Ok(mut s) = state.popup_session.lock()
                    && let Some(session) = s.as_mut()
                {
                    while session.suggestions.len() <= index {
                        session.suggestions.push(String::new());
                    }
                    session.suggestions[index] = text;
                }
            }
            AssistEvent::SuggestionRejected { index } => {
                if let Some(card) = v.cards.get_mut(index) {
                    card.text.clear();
                    card.status = CardStatus::Empty;
                }
            }
            AssistEvent::Finished => {
                if v.status == PopupStatus::Working || v.status == PopupStatus::LoadingModel {
                    v.status = PopupStatus::Done;
                }
                if let Ok(mut s) = state.popup_session.lock()
                    && let Some(session) = s.as_mut()
                    && session.request_id == Some(req_id)
                {
                    session.request_id = None;
                }
                underline::post_indicator(None, "none", 0.0);
            }
            AssistEvent::Error(msg) => {
                if !state.readiness().is_ready() {
                    v.status = PopupStatus::NoModel;
                } else {
                    v.status = PopupStatus::Error;
                    v.error_message = msg;
                }
            }
        }

        v.sync_more_button(over_llm_limit);
        if let Ok(mut s) = state.popup_session.lock()
            && let Some(session) = s.as_mut()
        {
            session.view = v.clone();
        }
        push_popup_state(&popup_weak, &v);
    }
}

/// Replaces the target text when the user clicks Use/Copy on a suggestion card.
pub async fn handle_use_suggestion(
    state: Arc<AppState>,
    main_weak: Weak<MainWindow>,
    popup_weak: Weak<PopupWindow>,
    use_quick_fix: bool,
    index: usize,
) {
    cancel_active_request(&state);
    hide_popup(&popup_weak);

    let (target, original, anchor, replacement) = {
        let guard = match state.popup_session.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let Some(session) = guard.as_ref() else {
            return;
        };
        let text = if use_quick_fix {
            session.quick_fix.clone()
        } else {
            session.suggestions.get(index).cloned()
        };
        let Some(text) = text else {
            return;
        };
        if text.is_empty() {
            return;
        }
        (
            session.captured.target.clone(),
            session.captured.text.expose().to_string(),
            session.captured.anchor,
            text,
        )
    };

    let words = handcraft_core::autofix::changed_words(&original, &replacement).max(1);
    let process_name = format!("pid:{}", target.process_id);
    let bridge = Arc::clone(&state.bridge);
    let replacement_for_bridge = replacement.clone();
    let res =
        tokio::task::spawn_blocking(move || bridge.replace(&target, &replacement_for_bridge)).await;
    match res {
        Ok(Ok(ReplaceOutcome::Replaced)) => {
            pill::post_status(handcraft_core::autofix::AutoStatus::Fixed { words }, anchor);
            let history = Arc::clone(&state.history);
            let st_clean = Arc::clone(&state);
            let model_id = state.current_model_id();
            let orig = original.clone();
            let fixed = replacement.clone();
            let count = u32::try_from(words).unwrap_or(u32::MAX);
            tokio::task::spawn_blocking(move || {
                if let Err(err) = history.add(
                    handcraft_core::history::HistorySource::Manual,
                    &process_name,
                    &model_id,
                    &orig,
                    &fixed,
                    count,
                ) {
                    tracing::warn!(error = %err, "failed to record manual fix history");
                }
                st_clean.record_storage_write_and_maybe_clean();
            });
        }
        Ok(Ok(ReplaceOutcome::CopiedToClipboard { .. })) => {
            show_toast(&main_weak, "Copied to clipboard", ToastKind::Info);
        }
        Ok(Err(err)) => {
            tracing::warn!(error = %err, "replace failed");
            show_toast(&main_weak, err.to_string(), ToastKind::Error);
        }
        Err(err) => {
            tracing::error!(error = %err, "replace task panicked");
        }
    }
}

/// Cancels any active assist request and hides the popup window.
pub async fn handle_close_popup(state: Arc<AppState>, popup_weak: Weak<PopupWindow>) {
    cancel_active_request(&state);
    hide_popup(&popup_weak);
}

fn cancel_active_request(state: &AppState) -> bool {
    let req_id = match state.popup_session.lock() {
        Ok(mut g) => g.as_mut().and_then(|s| s.request_id.take()),
        Err(p) => p.into_inner().as_mut().and_then(|s| s.request_id.take()),
    };
    if let Some(id) = req_id {
        state.assist.cancel(id);
        true
    } else {
        false
    }
}

fn hide_popup(popup_weak: &Weak<PopupWindow>) {
    let weak = popup_weak.clone();
    // Intentionally ignore: UI event loop may be shutting down.
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(win) = weak.upgrade() {
            // Intentionally ignore: hiding popup is best-effort.
            let _ = win.hide();
        }
    });
}

fn show_error_popup(popup_weak: &Weak<PopupWindow>, msg: &str) {
    let view = PopupState {
        status: PopupStatus::Error,
        error_message: msg.to_string(),
        ..PopupState::default()
    };
    let anchor = Point { x: 200, y: 200 };
    let pos = place_popup(
        anchor,
        Size {
            width: 440,
            height: 220,
        },
        work_area_for_point(anchor),
    );
    show_popup_at(popup_weak, &view, pos, false);
}

fn show_popup_at(
    popup_weak: &Weak<PopupWindow>,
    view: &PopupState,
    pos: Point,
    clear_instruction: bool,
) {
    let weak = popup_weak.clone();
    let view = view.clone();
    // Intentionally ignore: UI event loop may be shutting down.
    let _ = slint::invoke_from_event_loop(move || {
        let Some(win) = weak.upgrade() else {
            return;
        };
        if clear_instruction {
            win.set_instruction_text(SharedString::default());
        }
        apply_popup_state(&win, &view);
        win.window()
            .set_position(PhysicalPosition::new(pos.x, pos.y));
        // Intentionally ignore: showing popup is best-effort.
        let _ = win.show();
        win.set_acrylic(crate::ui::apply_window_glass(win.window()));
        crate::ui::remove_window_caption(win.window());
        win.set_window_active(true);
        win.global::<crate::SoundFx>().invoke_play("open".into());
    });
}

fn push_popup_state(popup_weak: &Weak<PopupWindow>, view: &PopupState) {
    let weak = popup_weak.clone();
    let view = view.clone();
    // Intentionally ignore: UI event loop may be shutting down.
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(win) = weak.upgrade() {
            apply_popup_state(&win, &view);
        }
    });
}

fn bridge_error_message(err: &BridgeError) -> &'static str {
    match err {
        BridgeError::PasswordField => "Handcraft never reads password fields.",
        BridgeError::ElevatedTarget => "Can't edit text in apps running as administrator.",
        BridgeError::UnsupportedTarget(_) => "Terminals aren't supported.",
        BridgeError::EmptyText => "Select some text first.",
        _ => "Could not read text from the active window.",
    }
}

fn work_area_for_point(anchor: Point) -> Rect {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::Foundation::POINT;
        use windows_sys::Win32::Graphics::Gdi::{
            GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
        };

        let pt = POINT {
            x: anchor.x,
            y: anchor.y,
        };
        let monitor = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        if !monitor.is_null() {
            let mut info: MONITORINFO = std::mem::zeroed();
            info.cbSize = u32::try_from(std::mem::size_of::<MONITORINFO>()).unwrap_or(0);
            if GetMonitorInfoW(monitor, &mut info) != 0 {
                let r = info.rcWork;
                return Rect {
                    x: r.left,
                    y: r.top,
                    width: r.right.saturating_sub(r.left),
                    height: r.bottom.saturating_sub(r.top),
                };
            }
        }
    }
    #[cfg(not(windows))]
    let _ = anchor;

    Rect {
        x: 0,
        y: 0,
        width: 1920,
        height: 1040,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn popup_places_below_anchor_when_room_available() {
        let work_area = Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1040,
        };
        let popup = Size {
            width: 440,
            height: 300,
        };
        let anchor = Point { x: 200, y: 150 };

        let pos = place_popup(anchor, popup, work_area);
        assert_eq!(pos, Point { x: 200, y: 158 });
    }

    #[test]
    fn popup_flips_above_when_no_room_below() {
        let work_area = Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1040,
        };
        let popup = Size {
            width: 440,
            height: 300,
        };
        let anchor = Point { x: 500, y: 900 };

        let pos = place_popup(anchor, popup, work_area);
        assert_eq!(
            pos,
            Point {
                x: 500,
                y: 900 - POPUP_ANCHOR_GAP_PX - 300
            }
        );
    }

    #[test]
    fn popup_clamped_to_work_area_right_edge() {
        let work_area = Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1040,
        };
        let popup = Size {
            width: 440,
            height: 300,
        };
        let anchor = Point { x: 1800, y: 200 };

        let pos = place_popup(anchor, popup, work_area);
        assert_eq!(
            pos,
            Point {
                x: 1920 - 440,
                y: 208
            }
        );
    }

    #[test]
    fn popup_on_second_monitor_with_negative_coords() {
        let work_area = Rect {
            x: -1920,
            y: 0,
            width: 1920,
            height: 1040,
        };
        let popup = Size {
            width: 440,
            height: 300,
        };

        // Anchor near the right edge of the left monitor (still negative X).
        let pos_right = place_popup(Point { x: -200, y: 200 }, popup, work_area);
        assert_eq!(pos_right, Point { x: -440, y: 208 });

        // Anchor beyond the left edge clamps to -1920.
        let pos_left = place_popup(Point { x: -2000, y: 200 }, popup, work_area);
        assert_eq!(pos_left, Point { x: -1920, y: 208 });

        // Anchor near the bottom flips above while preserving negative X.
        let pos_bottom = place_popup(Point { x: -1200, y: 900 }, popup, work_area);
        assert_eq!(pos_bottom, Point { x: -1200, y: 592 });
    }

    #[test]
    fn single_line_preview_collapses_whitespace_and_truncates() {
        assert_eq!(
            single_line_preview("  hello\n\tworld   test ", 80),
            "hello world test"
        );
        assert_eq!(single_line_preview("abcdef", 4), "abcd…");
    }
}
