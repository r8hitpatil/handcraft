//! Auto mode: after a typing pause, fix the current sentence on the active engine.
//!
//! The controller never sees keystrokes. It is told when input is happening
//! ([`AutoFixController::on_activity`]) and when it stopped ([`AutoFixController::on_pause`]).
//! Newer typing always wins: results that arrive after more typing are discarded.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, watch};

use crate::action::{Action, AssistRequest};
use crate::assist::{AssistEvent, AssistRequestId, AssistService};
use crate::bridge::{
    BridgeError, FieldSnapshot, ReplaceOutcome, ScreenRect, SnapshotScope, TextBridge,
};
use crate::engine_config::Readiness;
use crate::history::{HistoryService, HistorySource};
use crate::inference::ApiFailure;
use crate::prefs::Prefs;
use crate::text::UserText;

use super::budget::ApiBudget;
use super::field_view::FieldView;
use super::gate::{self, GateOutcome};
use super::ledger::{VerifiedLedger, hash_unit, select_dirty_span};
use super::limiter::{Backoff, RateLimiter};
use super::rules::{AutoStatus, Refusal};
use super::sentence::{SentenceSpan, diff_middle, slice_utf16, split_units};
use super::trigger::{self, Trigger, TriggerInput};
use super::trust::{AutoDecision, changed_word_ranges, changed_words, decide};

/// Longest time one auto request may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(40);

/// Receives status changes (and where they happened on screen).
pub type StatusSink = Arc<dyn Fn(AutoStatus, Option<ScreenRect>) + Send + Sync>;

/// Visual feedback cue emitted during step 5 (preview) and step 6 (green flash).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VisualCue {
    /// Preview changed words before applying (`bool` = true for spelling, false for grammar).
    Preview {
        /// Focused control rectangle.
        anchor: ScreenRect,
        /// `(word_rect, is_spelling)` pairs.
        rects: Vec<(ScreenRect, bool)>,
    },
    /// Flash newly fixed words green after replacement.
    FlashGreen {
        /// Focused control rectangle.
        anchor: ScreenRect,
        /// Word rectangles in the updated text.
        rects: Vec<ScreenRect>,
    },
}

/// Everything the controller needs from the rest of the app.
#[derive(Clone)]
pub struct AutoDeps {
    /// Reads and edits the focused text field.
    pub bridge: Arc<dyn TextBridge>,
    /// Runs Fix on the active engine.
    pub assist: Arc<dyn AssistService>,
    /// Whether an engine is usable right now.
    pub readiness: Arc<dyn Fn() -> Readiness + Send + Sync>,
    /// Current preferences.
    pub prefs: Arc<dyn Fn() -> Prefs + Send + Sync>,
    /// Whether the local model is already in memory.
    pub engine_loaded: Arc<dyn Fn() -> bool + Send + Sync>,
    /// Starts loading the local model in the background.
    pub warm: Arc<dyn Fn() + Send + Sync>,
    /// Where status changes go.
    pub status: StatusSink,
    /// Optional visual cue sink for preview underlines and green flash.
    pub visual: Option<Arc<dyn Fn(VisualCue) + Send + Sync>>,
    /// Optional encrypted fix history service.
    pub history: Option<Arc<dyn HistoryService>>,
    /// Optional active model ID provider for history entries.
    pub model_id: Option<Arc<dyn Fn() -> String + Send + Sync>>,
}

#[derive(Clone)]
struct LastEdit {
    start_utf16: usize,
    fixed_text: String,
    original_text: String,
    history_id: Option<i64>,
}

struct Pending {
    snapshot: FieldSnapshot,
    span: SentenceSpan,
    replacement: String,
}

#[derive(Clone)]
struct PreparedOutcome {
    not_english: bool,
    failure: Option<String>,
    fixed: Option<String>,
}

struct Prepared {
    generation: u64,
    text_hash: u64,
    rx: watch::Receiver<Option<PreparedOutcome>>,
}

#[derive(Default)]
struct Inner {
    limiter: RateLimiter,
    budget: ApiBudget,
    backoff: Backoff,
    ledger: VerifiedLedger,
    field_view: FieldView,
    active_request: Option<AssistRequestId>,
    pending: Option<Pending>,
    prepared: Option<Prepared>,
    last_edit: Option<LastEdit>,
    nudged_setup: bool,
    /// Generation whose pause check is running, so the settle and the long pause of one
    /// burst never send the same text twice.
    checking_generation: Option<u64>,
}

/// Clears [`Inner::checking_generation`] when a pause check ends, however it ends.
struct CheckClaim<'a> {
    controller: &'a AutoFixController,
    generation: u64,
}

impl Drop for CheckClaim<'_> {
    fn drop(&mut self) {
        let mut inner = self.controller.lock();
        if inner.checking_generation == Some(self.generation) {
            inner.checking_generation = None;
        }
    }
}

/// Whether the text just before the caret ends a sentence (the person just finished one).
fn caret_ends_sentence(snapshot: &FieldSnapshot) -> bool {
    slice_utf16(snapshot.paragraph.expose(), 0, snapshot.caret_utf16)
        .is_some_and(|before| trigger::ends_with_sentence_boundary(&before))
}

/// Runs auto mode.
pub struct AutoFixController {
    deps: AutoDeps,
    generation: AtomicU64,
    inner: Mutex<Inner>,
}

/// Maps an assist error message to an API failure kind, if it is one.
fn bridge_error_kind(err: &BridgeError) -> &'static str {
    match err {
        BridgeError::NoFocusedText => "NoFocusedText",
        BridgeError::PasswordField => "PasswordField",
        BridgeError::ElevatedTarget => "ElevatedTarget",
        BridgeError::UnsupportedTarget(_) => "UnsupportedTarget",
        BridgeError::EmptyText => "EmptyText",
        BridgeError::TooLong { .. } => "TooLong",
        BridgeError::Timeout(_) => "Timeout",
        BridgeError::Stale => "Stale",
        BridgeError::Clipboard(_) => "Clipboard",
        BridgeError::Os(_) => "Os",
    }
}

fn api_failure_from_message(msg: &str) -> Option<ApiFailure> {
    [
        ApiFailure::Offline,
        ApiFailure::Timeout,
        ApiFailure::RateLimited,
        ApiFailure::KeyRejected,
        ApiFailure::ModelNotFound,
        ApiFailure::Server,
        ApiFailure::InsecureUrl,
        ApiFailure::Other,
    ]
    .into_iter()
    .find(|f| f.to_string() == msg)
}

impl AutoFixController {
    /// Creates a controller.
    pub fn new(deps: AutoDeps) -> Arc<Self> {
        Arc::new(Self {
            deps,
            generation: AtomicU64::new(0),
            inner: Mutex::new(Inner::default()),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        match self.inner.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        }
    }

    fn emit(&self, status: AutoStatus, anchor: Option<ScreenRect>) {
        (self.deps.status)(status, anchor);
    }

    fn remember(&self, text: &str) {
        let mut inner = self.lock();
        inner.ledger.insert(text);
        for unit in split_units(text) {
            inner.ledger.insert(&unit.text);
        }
    }

    fn remember_units(&self, units: &[String]) {
        let mut inner = self.lock();
        for unit in units {
            inner.ledger.insert(unit);
        }
    }

    /// Forget API failures after the connection settings change.
    pub fn reset_backoff(&self) {
        self.lock().backoff.reset();
        self.lock().nudged_setup = false;
    }

    /// Returns how many automatic cloud checks were started in the current rolling hour.
    pub fn api_checks_this_hour(&self) -> usize {
        self.lock().budget.used_in_last_hour(Instant::now())
    }

    /// Called whenever the person is typing. Cancels work in flight (latest wins).
    pub fn on_activity(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        let active = {
            let mut inner = self.lock();
            inner.backoff.on_user_activity();
            inner.field_view.invalidate();
            inner.pending = None;
            inner.prepared = None;
            inner.active_request.take()
        };
        if let Some(id) = active {
            self.deps.assist.cancel(id);
        }
    }

    /// Marks a pause check as running for `generation`, unless one already is.
    fn claim_check(&self, generation: u64) -> Option<CheckClaim<'_>> {
        let mut inner = self.lock();
        if inner.checking_generation == Some(generation) {
            return None;
        }
        inner.checking_generation = Some(generation);
        Some(CheckClaim {
            controller: self,
            generation,
        })
    }

    fn superseded(&self, generation: u64) -> bool {
        self.generation.load(Ordering::Acquire) != generation
    }

    /// Whether a suggestion is waiting to be accepted.
    pub fn has_pending_suggestion(&self) -> bool {
        self.lock().pending.is_some()
    }

    fn skip(&self, reason: &'static str) {
        tracing::debug!(skipped_reason = reason, "auto: skipped");
    }

    /// Reads the focused field, retrying briefly: browsers and Electron apps build their
    /// accessibility tree on the first request, so the first read often fails.
    async fn snapshot_with_retry(&self) -> Result<FieldSnapshot, BridgeError> {
        let skip_retries = self.lock().field_view.should_skip_retries(Instant::now());
        let max_attempts = if skip_retries { 1 } else { 3 };
        let mut last = BridgeError::NoFocusedText;
        for attempt in 0..max_attempts {
            let bridge = Arc::clone(&self.deps.bridge);
            match tokio::task::spawn_blocking(move || bridge.snapshot_field()).await {
                Ok(Ok(s)) => {
                    self.lock().field_view.clear_unsupported();
                    return Ok(s);
                }
                Ok(Err(e @ (BridgeError::ElevatedTarget | BridgeError::PasswordField))) => {
                    return Err(e);
                }
                Ok(Err(e)) => {
                    if matches!(
                        e,
                        BridgeError::NoFocusedText | BridgeError::UnsupportedTarget(_)
                    ) {
                        self.lock().field_view.record_unsupported(Instant::now());
                    }
                    last = e;
                }
                Err(_) => last = BridgeError::Os("snapshot task failed".to_string()),
            }
            if attempt + 1 < max_attempts {
                tokio::time::sleep(Duration::from_millis(220)).await;
            }
        }
        Err(last)
    }

    async fn snapshot_for_generation(&self, generation: u64) -> Result<FieldSnapshot, BridgeError> {
        if let Some(cached) = self.lock().field_view.get(generation) {
            return Ok(cached);
        }
        let snap = self.snapshot_with_retry().await?;
        if !self.superseded(generation) {
            self.lock().field_view.set(generation, snap.clone());
        }
        Ok(snap)
    }

    /// Reads (or reuses) a snapshot for local spelling underlines at the current generation.
    pub async fn snapshot_for_underlines(&self) -> Result<FieldSnapshot, BridgeError> {
        let generation = self.generation.load(Ordering::Acquire);
        self.snapshot_for_generation(generation).await
    }

    /// Starts an auto-fix request quietly in the background before the long pause finishes.
    pub async fn prepare(self: &Arc<Self>) {
        let generation = self.generation.load(Ordering::Acquire);
        let prefs = (self.deps.prefs)();
        if !prefs.auto_enabled {
            return;
        }
        let readiness = (self.deps.readiness)();
        let cloud = readiness.is_cloud();
        if cloud {
            self.skip("cloud_no_prepare");
            return;
        }
        let Ok(snapshot) = self.snapshot_for_generation(generation).await else {
            return;
        };
        if snapshot.read_only || self.superseded(generation) {
            return;
        }
        if prefs.rules.check(&snapshot.process_name, cloud).is_err() {
            return;
        }
        if cloud && !prefs.api_auto_opt_in {
            return;
        }
        let span = {
            let inner = self.lock();
            let Ok((span, _)) =
                select_dirty_span(snapshot.paragraph.expose(), &inner.ledger, true, cloud)
            else {
                return;
            };
            span
        };
        if !readiness.is_ready() {
            return;
        }
        if !self.lock().backoff.allows(Instant::now()) {
            return;
        }
        loop {
            let wait = self.lock().limiter.try_acquire(Instant::now());
            match wait {
                Ok(()) => break,
                Err(wait) => {
                    tokio::time::sleep(wait).await;
                    if self.superseded(generation) {
                        return;
                    }
                }
            }
        }
        let Ok(request) = AssistRequest::new(Action::Fix, UserText::new(span.text.clone()), None)
        else {
            return;
        };
        let (tx, rx) = watch::channel(None);
        {
            let mut inner = self.lock();
            if self.superseded(generation) {
                return;
            }
            inner.prepared = Some(Prepared {
                generation,
                text_hash: hash_unit(&span.text),
                rx,
            });
        }
        let request = if cloud {
            request.primary_only().trust_language()
        } else {
            request.primary_only()
        };
        let (ev_tx, mut ev_rx) = mpsc::channel::<AssistEvent>(16);
        let id = self.deps.assist.start(request, ev_tx);
        self.lock().active_request = Some(id);

        let mut result: Option<String> = None;
        let mut quick: Option<String> = None;
        let mut not_english = false;
        let mut failure: Option<String> = None;
        let collect = async {
            while let Some(ev) = ev_rx.recv().await {
                match ev {
                    AssistEvent::NotEnglish => not_english = true,
                    AssistEvent::QuickFix(Some(t)) => quick = Some(t),
                    AssistEvent::SuggestionReady { index: 0, text, .. } => result = Some(text),
                    AssistEvent::FromCache(v) => {
                        if let Some(first) = v.into_iter().next() {
                            result = Some(first);
                        }
                    }
                    AssistEvent::Error(msg) => failure = Some(msg),
                    AssistEvent::Finished => break,
                    _ => {}
                }
            }
        };
        if tokio::time::timeout(REQUEST_TIMEOUT, collect)
            .await
            .is_err()
        {
            self.deps.assist.cancel(id);
            failure = Some(ApiFailure::Timeout.to_string());
        }
        {
            let mut inner = self.lock();
            if inner.active_request == Some(id) {
                inner.active_request = None;
            }
        }
        let _ = tx.send(Some(PreparedOutcome {
            not_english,
            failure,
            fixed: result.or(quick),
        }));
    }

    /// Checks the current sentence once the person has paused.
    pub async fn on_pause(self: &Arc<Self>) {
        let user_pause = Duration::from_millis(u64::from((self.deps.prefs)().auto_pause_ms));
        self.on_pause_at(user_pause).await;
    }

    /// Called at the settle pause. Only a cloud engine acts on it, and only when the person
    /// just finished a sentence; local mode waits for `prepare` and the long pause.
    pub async fn on_settle_at(self: &Arc<Self>, idle: Duration) {
        if !(self.deps.readiness)().is_cloud() {
            self.skip("settle_local");
            return;
        }
        self.on_pause_at(idle).await;
    }

    /// Checks dirty units using the observed `idle` duration.
    pub async fn on_pause_at(self: &Arc<Self>, idle: Duration) {
        let started = Instant::now();
        let generation = self.generation.load(Ordering::Acquire);
        let prefs = (self.deps.prefs)();
        if !prefs.auto_enabled {
            self.skip("disabled");
            return;
        }
        let Some(_claim) = self.claim_check(generation) else {
            self.skip("check_in_flight");
            return;
        };

        // 1. Read the field silently (reusing FieldView if generation is unchanged).
        let snap_started = Instant::now();
        let snapshot = match self.snapshot_for_generation(generation).await {
            Ok(s) => s,
            Err(BridgeError::ElevatedTarget) => {
                self.skip("snapshot_failed:ElevatedTarget");
                self.emit(AutoStatus::CantEdit("admin app"), None);
                return;
            }
            Err(err) => {
                // Info level: this is the usual reason "nothing happened" in some apps.
                tracing::info!(
                    skipped_reason = %format!("snapshot_failed:{}", bridge_error_kind(&err)),
                    snapshot_ms = u64::try_from(snap_started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    "auto: skipped"
                );
                return;
            }
        };
        let snapshot_ms = u64::try_from(snap_started.elapsed().as_millis()).unwrap_or(u64::MAX);
        if snapshot.read_only {
            self.skip("read_only");
            return;
        }
        if self.superseded(generation) {
            self.skip("superseded_before_request");
            return;
        }

        // 2. Per-app rules and the API opt-in.
        let readiness = (self.deps.readiness)();
        let cloud = readiness.is_cloud();
        match prefs.rules.check(&snapshot.process_name, cloud) {
            Ok(()) => {}
            Err(Refusal::Unsupported) => {
                self.skip("rule_unsupported");
                return;
            }
            Err(Refusal::Paused) => {
                self.skip("rule_paused");
                return;
            }
            Err(Refusal::ApiNotAllowed) => {
                self.skip("rule_api_not_allowed");
                return;
            }
        }
        if cloud && !prefs.api_auto_opt_in {
            self.skip("api_opt_in_off");
            return;
        }

        // 3. Pick only new/changed units (coalesced up to MAX_AUTO_SENTENCE_CHARS).
        let user_pause = Duration::from_millis(u64::from(prefs.auto_pause_ms));
        let include_trailing = !cloud || idle >= user_pause;
        let (span, unit_texts) = {
            let inner = self.lock();
            match select_dirty_span(
                snapshot.paragraph.expose(),
                &inner.ledger,
                include_trailing,
                cloud,
            ) {
                Ok(pair) => pair,
                Err(reason) => {
                    self.skip(reason);
                    return;
                }
            }
        };
        if trigger::decide(TriggerInput {
            cloud,
            is_prepare: false,
            idle,
            user_pause,
            ended_sentence: caret_ends_sentence(&snapshot),
            has_dirty_complete_unit: true,
            unit_words: span.text.split_whitespace().count(),
            unit_chars: span.text.chars().count(),
        }) == Trigger::Wait
        {
            self.skip("trigger_wait");
            return;
        }
        let anchor = snapshot.anchor;

        // 4. Honest first run: no engine means no checking and no "looks good".
        if !readiness.is_ready() {
            self.skip("engine_not_ready");
            let first = {
                let mut inner = self.lock();
                !std::mem::replace(&mut inner.nudged_setup, true)
            };
            if first {
                self.emit(AutoStatus::NeedsSetup, anchor);
            }
            return;
        }

        let text_hash = hash_unit(&span.text);
        let prepared_rx = {
            let mut inner = self.lock();
            inner
                .prepared
                .take()
                .filter(|p| p.generation == generation && p.text_hash == text_hash)
                .map(|p| p.rx)
        };

        let network_started = Instant::now();
        let (not_english, failure, fixed_opt) = if let Some(mut rx) = prepared_rx {
            while rx.borrow().is_none() {
                if rx.changed().await.is_err() {
                    break;
                }
            }
            if let Some(outcome) = rx.borrow().clone() {
                (outcome.not_english, outcome.failure, outcome.fixed)
            } else {
                (false, Some("Cancelled".to_string()), None)
            }
        } else {
            // 4b. Tier-0 local gate for cloud engines (Smart vs Economy).
            if cloud && let Some(words) = self.deps.assist.word_lookup() {
                match gate::evaluate(&span.text, prefs.api_mode, words.as_ref()) {
                    GateOutcome::Skip(reason) => {
                        self.skip(reason);
                        self.remember_units(&unit_texts);
                        self.remember(&span.text);
                        if reason == "not_english" {
                            self.emit(AutoStatus::SkippedNotEnglish, anchor);
                        }
                        return;
                    }
                    GateOutcome::ApplyLocally(qf) => {
                        self.remember_units(&unit_texts);
                        self.remember(&span.text);
                        let changed = changed_words(&span.text, &qf).max(1);
                        self.apply(snapshot, span, qf, changed, generation).await;
                        return;
                    }
                    GateOutcome::CallEngine => {}
                }
            }

            // 5. Back-off, hourly cloud budget, and rate limits.
            if !self.lock().backoff.allows(Instant::now()) {
                self.skip("backoff");
                return;
            }
            if cloud
                && self
                    .lock()
                    .budget
                    .try_acquire(Instant::now(), prefs.api_checks_per_hour)
                    .is_err()
            {
                self.skip("api_budget");
                self.emit(AutoStatus::ApiBudget, anchor);
                return;
            }
            loop {
                let wait = self.lock().limiter.try_acquire(Instant::now());
                match wait {
                    Ok(()) => break,
                    Err(wait) => {
                        tokio::time::sleep(wait).await;
                        if self.superseded(generation) {
                            self.skip("superseded_before_request");
                            return;
                        }
                    }
                }
            }

            // 6. Warm the local model and show that we are working.
            let local = !cloud;
            let loaded = (self.deps.engine_loaded)();
            if local && !loaded {
                (self.deps.warm)();
                self.emit(AutoStatus::WakingUp, anchor);
            } else {
                self.emit(AutoStatus::Checking, anchor);
            }

            // 7. Ask the engine for the single primary fix.
            let Ok(request) =
                AssistRequest::new(Action::Fix, UserText::new(span.text.clone()), None)
            else {
                self.skip("sentence_empty");
                self.emit(AutoStatus::Idle, anchor);
                return;
            };
            let request = if cloud {
                request.primary_only().trust_language()
            } else {
                request.primary_only()
            };
            let (tx, mut rx) = mpsc::channel::<AssistEvent>(16);
            let id = self.deps.assist.start(request, tx);
            self.lock().active_request = Some(id);

            let mut result: Option<String> = None;
            let mut quick: Option<String> = None;
            let mut not_english = false;
            let mut failure: Option<String> = None;
            let collect = async {
                while let Some(ev) = rx.recv().await {
                    match ev {
                        AssistEvent::NotEnglish => not_english = true,
                        AssistEvent::QuickFix(Some(t)) => quick = Some(t),
                        AssistEvent::SuggestionReady { index: 0, text, .. } => result = Some(text),
                        AssistEvent::FromCache(v) => {
                            if let Some(first) = v.into_iter().next() {
                                result = Some(first);
                            }
                        }
                        AssistEvent::Error(msg) => failure = Some(msg),
                        AssistEvent::Finished => break,
                        _ => {}
                    }
                }
            };
            if tokio::time::timeout(REQUEST_TIMEOUT, collect)
                .await
                .is_err()
            {
                self.deps.assist.cancel(id);
                failure = Some(ApiFailure::Timeout.to_string());
            }
            {
                let mut inner = self.lock();
                if inner.active_request == Some(id) {
                    inner.active_request = None;
                }
            }
            (not_english, failure, result.or(quick))
        };
        let network_ms = u64::try_from(network_started.elapsed().as_millis()).unwrap_or(u64::MAX);

        // 8. Latest wins: more typing means this result is stale.
        if self.superseded(generation) {
            self.skip("superseded_after_request");
            self.emit(AutoStatus::Idle, anchor);
            return;
        }

        if not_english {
            self.skip("not_english");
            self.remember_units(&unit_texts);
            self.remember(&span.text);
            self.emit(AutoStatus::SkippedNotEnglish, anchor);
            return;
        }
        if let Some(msg) = failure {
            self.skip("request_failed");
            let kind = api_failure_from_message(&msg);
            if let Some(kind) = kind {
                self.lock().backoff.on_failure(Instant::now(), kind);
                let status = match &readiness {
                    Readiness::Api { provider } => AutoStatus::ApiProblem { provider, kind },
                    _ => AutoStatus::from(kind),
                };
                self.emit(status, anchor);
            } else {
                // A local problem (for example low memory). Say so, but quietly.
                self.emit(AutoStatus::EngineProblem("Couldn't check"), anchor);
            }
            return;
        }
        self.lock().backoff.on_success();

        let Some(fixed) = fixed_opt else {
            // The engine's answer failed validation. Say nothing rather than claim a result.
            self.skip("no_result");
            self.remember_units(&unit_texts);
            self.remember(&span.text);
            self.emit(AutoStatus::Idle, anchor);
            return;
        };
        self.remember_units(&unit_texts);
        self.remember(&span.text);

        let decision = decide(&span.text, &fixed);
        let decision_kind = match &decision {
            AutoDecision::LooksGood => "LooksGood",
            AutoDecision::Apply { .. } => "Apply",
            AutoDecision::Suggest { .. } => "Suggest",
        };
        let chars_in = span.text.chars().count();
        let chars_out = fixed.trim().chars().count();
        tracing::info!(
            ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            snapshot_ms,
            network_ms,
            chars_in,
            chars_out,
            engine = if cloud { "api" } else { "local" },
            decision = ?decision_kind,
            "auto: done"
        );

        match decision {
            AutoDecision::LooksGood => self.emit(AutoStatus::LooksGood, anchor),
            AutoDecision::Apply { changed_words } => {
                self.apply(
                    snapshot,
                    span,
                    fixed.trim().to_string(),
                    changed_words,
                    generation,
                )
                .await;
            }
            AutoDecision::Suggest { changed_words } => {
                self.lock().pending = Some(Pending {
                    snapshot,
                    span,
                    replacement: fixed.trim().to_string(),
                });
                self.emit(
                    AutoStatus::Suggestion {
                        words: changed_words,
                    },
                    anchor,
                );
            }
        }
    }

    async fn apply(
        self: &Arc<Self>,
        snapshot: FieldSnapshot,
        span: SentenceSpan,
        replacement: String,
        words: usize,
        generation: u64,
    ) {
        let apply_started = Instant::now();
        let anchor = snapshot.anchor;
        // Confirm the field still holds what we captured before touching it.
        let bridge = Arc::clone(&self.deps.bridge);
        let fresh = tokio::task::spawn_blocking(move || bridge.snapshot_field()).await;
        let still_same = matches!(&fresh, Ok(Ok(f)) if f.paragraph == snapshot.paragraph);
        if !still_same || self.superseded(generation) {
            self.skip("field_changed_before_apply");
            self.emit(AutoStatus::Idle, anchor);
            return;
        }

        if !snapshot.can_replace_range {
            self.skip("cant_replace_range");
            self.lock().pending = Some(Pending {
                snapshot,
                span,
                replacement,
            });
            self.emit(AutoStatus::Suggestion { words }, anchor);
            return;
        }

        let (orig_ranges, fixed_ranges) = changed_word_ranges(&span.text, &replacement);
        let prefs = (self.deps.prefs)();
        if prefs.preview_changes
            && prefs.preview_ms > 0
            && let Some(a) = anchor
            && let Some(visual) = &self.deps.visual
            && !orig_ranges.is_empty()
        {
            let abs_orig: Vec<(usize, usize)> = orig_ranges
                .iter()
                .map(|&(s, e)| (span.start_utf16 + s, span.start_utf16 + e))
                .collect();
            let b = Arc::clone(&self.deps.bridge);
            if let Ok(Ok(rects)) =
                tokio::task::spawn_blocking(move || b.word_rects(&abs_orig)).await
                && !rects.is_empty()
            {
                let lookup = self.deps.assist.word_lookup();
                let typed: Vec<(ScreenRect, bool)> = rects
                    .into_iter()
                    .zip(orig_ranges.iter())
                    .map(|(r, &(s, e))| {
                        let is_spell = slice_utf16(&span.text, s, e)
                            .and_then(|w| {
                                lookup
                                    .as_ref()
                                    .map(|l| !l.is_known(&w.to_ascii_lowercase()))
                            })
                            .unwrap_or(false);
                        (r, is_spell)
                    })
                    .collect();
                visual(VisualCue::Preview {
                    anchor: a,
                    rects: typed,
                });
                tokio::time::sleep(Duration::from_millis(u64::from(
                    prefs.preview_ms.min(1_500),
                )))
                .await;
                if self.superseded(generation) {
                    self.skip("field_changed_before_apply");
                    self.emit(AutoStatus::Idle, anchor);
                    return;
                }
            }
        }

        self.remember(&replacement);
        match self.replace(&snapshot, &span, &replacement).await {
            Ok(ReplaceOutcome::Replaced) => {
                let history_id = if let Some(history) = self.deps.history.clone() {
                    let process_name = snapshot.process_name.clone();
                    let model_id = self
                        .deps
                        .model_id
                        .as_ref()
                        .map(|f| f())
                        .unwrap_or_else(|| "auto".to_string());
                    let orig = span.text.clone();
                    let fixed = replacement.clone();
                    let count = u32::try_from(words).unwrap_or(u32::MAX);
                    tokio::task::spawn_blocking(move || {
                        history
                            .add(
                                HistorySource::Auto,
                                &process_name,
                                &model_id,
                                &orig,
                                &fixed,
                                count,
                            )
                            .ok()
                    })
                    .await
                    .ok()
                    .flatten()
                } else {
                    None
                };
                self.lock().last_edit = Some(LastEdit {
                    start_utf16: span.start_utf16,
                    fixed_text: replacement.clone(),
                    original_text: span.text.clone(),
                    history_id,
                });
                if let Some(a) = anchor
                    && let Some(visual) = &self.deps.visual
                    && !fixed_ranges.is_empty()
                {
                    let abs_fixed: Vec<(usize, usize)> = fixed_ranges
                        .iter()
                        .map(|&(s, e)| (span.start_utf16 + s, span.start_utf16 + e))
                        .collect();
                    let b = Arc::clone(&self.deps.bridge);
                    if let Ok(Ok(rects)) =
                        tokio::task::spawn_blocking(move || b.word_rects(&abs_fixed)).await
                        && !rects.is_empty()
                    {
                        visual(VisualCue::FlashGreen { anchor: a, rects });
                    }
                }
                tracing::debug!(
                    apply_ms =
                        u64::try_from(apply_started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    words,
                    "auto: applied"
                );
                self.emit(AutoStatus::Fixed { words }, anchor);
            }
            Ok(ReplaceOutcome::CopiedToClipboard { .. })
            | Err(BridgeError::UnsupportedTarget(_)) => {
                self.lock().pending = Some(Pending {
                    snapshot,
                    span,
                    replacement,
                });
                self.emit(AutoStatus::Suggestion { words }, anchor);
            }
            Err(BridgeError::Stale) => self.emit(AutoStatus::Idle, anchor),
            Err(_) => self.emit(AutoStatus::CantEdit("this app"), anchor),
        }
    }

    async fn replace(
        &self,
        snapshot: &FieldSnapshot,
        span: &SentenceSpan,
        replacement: &str,
    ) -> Result<ReplaceOutcome, BridgeError> {
        // A caret inside the sentence would jump to its end after a paste in paragraph scope.
        if snapshot.scope == SnapshotScope::Paragraph && snapshot.caret_utf16 < span.end_utf16 {
            return Err(BridgeError::UnsupportedTarget(
                "caret inside sentence".to_string(),
            ));
        }
        // Take the whitespace between the sentence and the caret along for paragraph scope.
        let tail = if snapshot.scope == SnapshotScope::Paragraph
            && snapshot.caret_utf16 > span.end_utf16
        {
            slice_utf16(
                snapshot.paragraph.expose(),
                span.end_utf16,
                snapshot.caret_utf16,
            )
            .filter(|t| t.chars().all(char::is_whitespace))
            .unwrap_or_default()
        } else {
            String::new()
        };
        let (prefix_utf16, orig_mid, fixed_mid) = diff_middle(&span.text, replacement);
        if orig_mid.is_empty() && fixed_mid.is_empty() && tail.is_empty() {
            return Ok(ReplaceOutcome::Replaced);
        }
        let bridge = Arc::clone(&self.deps.bridge);
        let snapshot = snapshot.clone();
        let start = span.start_utf16 + prefix_utf16;
        let end = start + orig_mid.encode_utf16().count() + tail.encode_utf16().count();
        let expected = format!("{orig_mid}{tail}");
        let replacement = format!("{fixed_mid}{tail}");
        self.lock().field_view.invalidate();
        tokio::task::spawn_blocking(move || {
            bridge.replace_range(&snapshot, start, end, &expected, &replacement)
        })
        .await
        .unwrap_or_else(|_| Err(BridgeError::Os("replace task failed".to_string())))
    }

    /// Applies the waiting suggestion (the person pressed Tab or clicked it).
    pub async fn accept_suggestion(self: &Arc<Self>) -> bool {
        let Some(p) = self.lock().pending.take() else {
            return false;
        };
        let anchor = p.snapshot.anchor;
        let bridge = Arc::clone(&self.deps.bridge);
        let fresh = tokio::task::spawn_blocking(move || bridge.snapshot_field()).await;
        let same = matches!(&fresh, Ok(Ok(f)) if f.paragraph == p.snapshot.paragraph);
        if !same {
            self.emit(AutoStatus::Idle, anchor);
            return false;
        }
        self.remember(&p.replacement);
        let words = super::trust::changed_words(&p.span.text, &p.replacement).max(1);
        match self.replace(&p.snapshot, &p.span, &p.replacement).await {
            Ok(ReplaceOutcome::Replaced) => {
                self.emit(AutoStatus::Fixed { words }, anchor);
                true
            }
            _ => {
                self.emit(AutoStatus::CantEdit("this app"), anchor);
                false
            }
        }
    }

    /// Drops a waiting suggestion.
    pub fn dismiss_suggestion(&self) {
        let had = self.lock().pending.take().is_some();
        if had {
            self.emit(AutoStatus::Idle, None);
        }
    }

    /// Undoes the last edit with the app's own undo (Ctrl+Z).
    pub async fn undo_last(self: &Arc<Self>) -> bool {
        self.lock().field_view.invalidate();
        let bridge = Arc::clone(&self.deps.bridge);
        let res = tokio::task::spawn_blocking(move || bridge.undo_last_edit()).await;
        let ok = matches!(res, Ok(Ok(())));
        if ok && let Some(edit) = self.lock().last_edit.clone() {
            self.remember(&edit.original_text);
            self.remember(&edit.fixed_text);
        }
        self.emit(AutoStatus::Idle, None);
        ok
    }

    /// Verifies the field still holds the last fix and swaps back to the original text,
    /// or copies the original text to the clipboard if the field changed since.
    pub async fn restore_original(self: &Arc<Self>) -> bool {
        let Some(edit) = self.lock().last_edit.clone() else {
            return false;
        };
        let bridge = Arc::clone(&self.deps.bridge);
        let fixed_len = edit.fixed_text.encode_utf16().count();
        let start = edit.start_utf16;
        let end = start + fixed_len;
        let expected_fixed = edit.fixed_text.clone();
        let original = edit.original_text.clone();

        let snap_res = tokio::task::spawn_blocking(move || bridge.snapshot_field()).await;
        if let Ok(Ok(fresh)) = snap_res
            && slice_utf16(fresh.paragraph.expose(), start, end).as_deref()
                == Some(expected_fixed.as_str())
        {
            let b = Arc::clone(&self.deps.bridge);
            let anchor = fresh.anchor;
            let rep_res = tokio::task::spawn_blocking(move || {
                b.replace_range(&fresh, start, end, &expected_fixed, &original)
            })
            .await;
            if matches!(rep_res, Ok(Ok(ReplaceOutcome::Replaced))) {
                self.remember(&edit.original_text);
                self.remember(&edit.fixed_text);
                if let (Some(id), Some(history)) = (edit.history_id, self.deps.history.clone()) {
                    let _ =
                        tokio::task::spawn_blocking(move || history.set_reverted(id, true)).await;
                }
                self.emit(AutoStatus::OriginalRestored, anchor);
                return true;
            }
        }

        let b = Arc::clone(&self.deps.bridge);
        let orig_clip = edit.original_text.clone();
        let _ = tokio::task::spawn_blocking(move || b.copy_to_clipboard(&orig_clip)).await;
        self.emit(AutoStatus::OriginalCopied, None);
        false
    }

    /// Re-applies the last fix after [`Self::restore_original`].
    pub async fn reapply_last(self: &Arc<Self>) -> bool {
        let Some(edit) = self.lock().last_edit.clone() else {
            return false;
        };
        let bridge = Arc::clone(&self.deps.bridge);
        let orig_len = edit.original_text.encode_utf16().count();
        let start = edit.start_utf16;
        let end = start + orig_len;
        let expected_orig = edit.original_text.clone();
        let fixed = edit.fixed_text.clone();

        let snap_res = tokio::task::spawn_blocking(move || bridge.snapshot_field()).await;
        if let Ok(Ok(fresh)) = snap_res
            && slice_utf16(fresh.paragraph.expose(), start, end).as_deref()
                == Some(expected_orig.as_str())
        {
            let b = Arc::clone(&self.deps.bridge);
            let anchor = fresh.anchor;
            let rep_res = tokio::task::spawn_blocking(move || {
                b.replace_range(&fresh, start, end, &expected_orig, &fixed)
            })
            .await;
            if matches!(rep_res, Ok(Ok(ReplaceOutcome::Replaced))) {
                self.remember(&edit.original_text);
                self.remember(&edit.fixed_text);
                if let (Some(id), Some(history)) = (edit.history_id, self.deps.history.clone()) {
                    let _ =
                        tokio::task::spawn_blocking(move || history.set_reverted(id, false)).await;
                }
                let words = changed_words(&edit.original_text, &edit.fixed_text).max(1);
                self.emit(AutoStatus::Fixed { words }, anchor);
                return true;
            }
        }

        self.emit(AutoStatus::Idle, None);
        false
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;
    use crate::autofix::rules::AppRules;
    use crate::bridge::CaptureTarget;

    struct StubBridge {
        paragraph: Mutex<String>,
        process: String,
        error: Option<BridgeError>,
        replaced: Mutex<Vec<(String, String)>>,
        snapshots: AtomicUsize,
        change_after_first: bool,
    }

    impl StubBridge {
        fn new(paragraph: &str) -> Arc<Self> {
            Arc::new(Self {
                paragraph: Mutex::new(paragraph.to_string()),
                process: "notepad.exe".to_string(),
                error: None,
                replaced: Mutex::new(Vec::new()),
                snapshots: AtomicUsize::new(0),
                change_after_first: false,
            })
        }
    }

    impl TextBridge for StubBridge {
        fn capture(&self) -> Result<crate::bridge::CapturedText, BridgeError> {
            Err(BridgeError::NoFocusedText)
        }
        fn replace(
            &self,
            _t: &crate::bridge::CaptureTarget,
            _r: &str,
        ) -> Result<ReplaceOutcome, BridgeError> {
            Ok(ReplaceOutcome::Replaced)
        }
        fn copy_to_clipboard(&self, _t: &str) -> Result<(), BridgeError> {
            Ok(())
        }
        fn snapshot_field(&self) -> Result<FieldSnapshot, BridgeError> {
            let n = self.snapshots.fetch_add(1, Ordering::SeqCst);
            if let Some(e) = &self.error {
                return Err(e.clone());
            }
            let mut text = self.paragraph.lock().expect("lock").clone();
            if self.change_after_first && n >= 1 {
                text.push_str("more");
            }
            let caret = text.encode_utf16().count();
            Ok(FieldSnapshot {
                target: CaptureTarget {
                    window_id: 1,
                    process_id: 1,
                    element_runtime_id: None,
                    selected_all: false,
                },
                process_name: self.process.clone(),
                scope: SnapshotScope::Document,
                paragraph: UserText::new(text),
                caret_utf16: caret,
                anchor: None,
                read_only: false,
                can_replace_range: true,
            })
        }
        fn replace_range(
            &self,
            _s: &FieldSnapshot,
            _a: usize,
            _b: usize,
            expected: &str,
            replacement: &str,
        ) -> Result<ReplaceOutcome, BridgeError> {
            self.replaced
                .lock()
                .expect("lock")
                .push((expected.to_string(), replacement.to_string()));
            Ok(ReplaceOutcome::Replaced)
        }
    }

    enum Script {
        Ready(&'static str),
        QuickFixOnly(&'static str),
        NotEnglish,
        Fail(ApiFailure),
    }

    struct StubAssist {
        script: Script,
        calls: AtomicUsize,
        primary_only_seen: Mutex<Vec<bool>>,
        requests_seen: Mutex<Vec<String>>,
        delay: Duration,
        words: Option<Arc<dyn crate::fastpath::WordLookup>>,
    }

    impl StubAssist {
        fn new(script: Script) -> Arc<Self> {
            Arc::new(Self {
                script,
                calls: AtomicUsize::new(0),
                primary_only_seen: Mutex::new(Vec::new()),
                requests_seen: Mutex::new(Vec::new()),
                delay: Duration::ZERO,
                words: None,
            })
        }

        fn with_words(script: Script, words: Arc<dyn crate::fastpath::WordLookup>) -> Arc<Self> {
            Arc::new(Self {
                script,
                calls: AtomicUsize::new(0),
                primary_only_seen: Mutex::new(Vec::new()),
                requests_seen: Mutex::new(Vec::new()),
                delay: Duration::ZERO,
                words: Some(words),
            })
        }
    }

    impl AssistService for StubAssist {
        fn start(
            &self,
            request: AssistRequest,
            events: mpsc::Sender<AssistEvent>,
        ) -> AssistRequestId {
            let n = self.calls.fetch_add(1, Ordering::SeqCst) as u64;
            self.primary_only_seen
                .lock()
                .expect("lock")
                .push(request.primary_only);
            self.requests_seen
                .lock()
                .expect("lock")
                .push(request.text.expose().to_string());
            let evs: Vec<AssistEvent> = match &self.script {
                Script::Ready(t) => vec![AssistEvent::SuggestionReady {
                    index: 0,
                    text: (*t).to_string(),
                    truncated: false,
                }],
                Script::QuickFixOnly(t) => vec![AssistEvent::QuickFix(Some((*t).to_string()))],
                Script::NotEnglish => vec![AssistEvent::NotEnglish],
                Script::Fail(f) => vec![AssistEvent::Error(f.to_string())],
            };
            let delay = self.delay;
            tokio::spawn(async move {
                tokio::time::sleep(delay).await;
                for e in evs {
                    let _ = events.send(e).await;
                }
                let _ = events.send(AssistEvent::Finished).await;
            });
            AssistRequestId::new(n)
        }
        fn more(
            &self,
            _r: AssistRequest,
            _c: usize,
            _e: mpsc::Sender<AssistEvent>,
        ) -> AssistRequestId {
            AssistRequestId::new(0)
        }
        fn cancel(&self, _id: AssistRequestId) {}
        fn word_lookup(&self) -> Option<Arc<dyn crate::fastpath::WordLookup>> {
            self.words.clone()
        }
    }

    struct Rig {
        controller: Arc<AutoFixController>,
        statuses: Arc<Mutex<Vec<AutoStatus>>>,
        bridge: Arc<StubBridge>,
        assist: Arc<StubAssist>,
    }

    fn rig(
        bridge: Arc<StubBridge>,
        assist: Arc<StubAssist>,
        readiness: Readiness,
        prefs: Prefs,
    ) -> Rig {
        let statuses = Arc::new(Mutex::new(Vec::new()));
        let sink_statuses = Arc::clone(&statuses);
        let deps = AutoDeps {
            bridge: bridge.clone(),
            assist: assist.clone(),
            readiness: Arc::new(move || readiness.clone()),
            prefs: Arc::new(move || prefs.clone()),
            engine_loaded: Arc::new(|| true),
            warm: Arc::new(|| {}),
            status: Arc::new(move |s, _| sink_statuses.lock().expect("lock").push(s)),
            visual: None,
            history: None,
            model_id: None,
        };
        Rig {
            controller: AutoFixController::new(deps),
            statuses,
            bridge,
            assist,
        }
    }

    fn local() -> Readiness {
        Readiness::Local {
            model_id: "m".into(),
        }
    }

    const TYPO: &str = "i recieved your mesage yesterday. ";

    #[tokio::test]
    async fn fixes_a_sentence_in_place_with_a_single_primary_request() {
        let r = rig(
            StubBridge::new(TYPO),
            StubAssist::new(Script::Ready("I received your message yesterday.")),
            local(),
            Prefs::default(),
        );
        r.controller.on_pause().await;
        assert_eq!(
            r.bridge.replaced.lock().expect("l").as_slice(),
            [(
                "i recieved your mesage".to_string(),
                "I received your message".to_string()
            )]
        );
        assert_eq!(
            r.statuses.lock().expect("l").last(),
            Some(&AutoStatus::Fixed { words: 3 })
        );
        assert_eq!(
            r.assist.primary_only_seen.lock().expect("l").as_slice(),
            [true]
        );
    }

    #[tokio::test]
    async fn without_an_engine_it_asks_for_setup_and_never_checks() {
        let r = rig(
            StubBridge::new(TYPO),
            StubAssist::new(Script::Ready("x")),
            Readiness::NeedsSetup,
            Prefs::default(),
        );
        r.controller.on_pause().await;
        assert_eq!(r.assist.calls.load(Ordering::SeqCst), 0);
        let s = r.statuses.lock().expect("l").clone();
        assert_eq!(s, [AutoStatus::NeedsSetup]);
        assert!(!s.contains(&AutoStatus::LooksGood));
        // A second pause does not nag again.
        r.controller.on_pause().await;
        assert_eq!(r.statuses.lock().expect("l").len(), 1);
    }

    #[tokio::test]
    async fn non_english_text_is_left_alone() {
        let r = rig(
            StubBridge::new("mujhe yeh kaam kal tak karna hai. "),
            StubAssist::new(Script::NotEnglish),
            local(),
            Prefs::default(),
        );
        r.controller.on_pause().await;
        assert!(r.bridge.replaced.lock().expect("l").is_empty());
        assert_eq!(
            r.statuses.lock().expect("l").last(),
            Some(&AutoStatus::SkippedNotEnglish)
        );
    }

    #[tokio::test]
    async fn api_engine_needs_the_opt_in_and_an_allowed_app() {
        let api = Readiness::Api { provider: "OpenAI" };
        let r = rig(
            StubBridge::new(TYPO),
            StubAssist::new(Script::Ready("I received your message yesterday.")),
            api.clone(),
            Prefs::default(),
        );
        r.controller.on_pause().await;
        assert_eq!(
            r.assist.calls.load(Ordering::SeqCst),
            0,
            "no opt-in, no request"
        );

        let mut prefs = Prefs {
            api_auto_opt_in: true,
            ..Prefs::default()
        };
        let r = rig(
            StubBridge::new(TYPO),
            StubAssist::new(Script::Ready("I received your message yesterday.")),
            api.clone(),
            prefs.clone(),
        );
        r.controller.on_pause().await;
        assert_eq!(r.assist.calls.load(Ordering::SeqCst), 0, "app not allowed");

        prefs.rules = AppRules {
            api_allowed: vec!["notepad.exe".into()],
            ..AppRules::default()
        };
        let r = rig(
            StubBridge::new(TYPO),
            StubAssist::new(Script::Ready("I received your message yesterday.")),
            api,
            prefs,
        );
        r.controller.on_pause().await;
        assert_eq!(r.assist.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn typing_during_the_request_discards_the_result() {
        let assist = Arc::new(StubAssist {
            script: Script::Ready("I received your message yesterday."),
            calls: AtomicUsize::new(0),
            primary_only_seen: Mutex::new(Vec::new()),
            requests_seen: Mutex::new(Vec::new()),
            delay: Duration::from_millis(150),
            words: None,
        });
        let r = rig(StubBridge::new(TYPO), assist, local(), Prefs::default());
        let c = Arc::clone(&r.controller);
        let task = tokio::spawn(async move { c.on_pause().await });
        tokio::time::sleep(Duration::from_millis(40)).await;
        r.controller.on_activity();
        task.await.expect("join");
        assert!(r.bridge.replaced.lock().expect("l").is_empty());
        assert_eq!(
            r.statuses.lock().expect("l").last(),
            Some(&AutoStatus::Idle)
        );
    }

    #[tokio::test]
    async fn field_changed_before_applying_means_no_edit() {
        let mut b = StubBridge::new(TYPO);
        Arc::get_mut(&mut b).expect("unique").change_after_first = true;
        let r = rig(
            b,
            StubAssist::new(Script::Ready("I received your message yesterday.")),
            local(),
            Prefs::default(),
        );
        r.controller.on_pause().await;
        assert!(r.bridge.replaced.lock().expect("l").is_empty());
    }

    #[tokio::test]
    async fn big_rewrites_become_suggestions_not_edits() {
        let r = rig(
            StubBridge::new("write email to manager asking for 2 days leave next week. "),
            StubAssist::new(Script::Ready(
                "Dear Manager, I would like to request two days of leave starting next week. Thank you.",
            )),
            local(),
            Prefs::default(),
        );
        r.controller.on_pause().await;
        assert!(r.bridge.replaced.lock().expect("l").is_empty());
        assert!(matches!(
            r.statuses.lock().expect("l").last(),
            Some(AutoStatus::Suggestion { .. })
        ));
        assert!(r.controller.has_pending_suggestion());
        assert!(r.controller.accept_suggestion().await);
        assert_eq!(r.bridge.replaced.lock().expect("l").len(), 1);
    }

    #[tokio::test]
    async fn api_failures_show_a_clear_state_and_back_off() {
        let mut prefs = Prefs {
            api_auto_opt_in: true,
            ..Prefs::default()
        };
        prefs.rules.api_all_apps = true;
        let r = rig(
            StubBridge::new(TYPO),
            StubAssist::new(Script::Fail(ApiFailure::RateLimited)),
            Readiness::Api { provider: "OpenAI" },
            prefs,
        );
        r.controller.on_pause().await;
        assert_eq!(
            r.statuses.lock().expect("l").last(),
            Some(&AutoStatus::ApiProblem {
                provider: "OpenAI",
                kind: ApiFailure::RateLimited,
            })
        );
        assert_eq!(
            r.statuses.lock().expect("l").last().expect("s").label(),
            "Rate limited · retrying soon"
        );
        // Immediately retrying is blocked by the back-off: no second request.
        let bridge2 = &r.bridge;
        *bridge2.paragraph.lock().expect("l") = "another sentense here. ".to_string();
        r.controller.on_pause().await;
        assert_eq!(r.assist.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn password_fields_and_terminals_stay_silent() {
        let mut b = StubBridge::new(TYPO);
        Arc::get_mut(&mut b).expect("unique").error = Some(BridgeError::PasswordField);
        let r = rig(
            b,
            StubAssist::new(Script::Ready("x")),
            local(),
            Prefs::default(),
        );
        r.controller.on_pause().await;
        assert_eq!(r.assist.calls.load(Ordering::SeqCst), 0);
        assert!(r.statuses.lock().expect("l").is_empty());

        let mut b = StubBridge::new(TYPO);
        Arc::get_mut(&mut b).expect("unique").process = "WindowsTerminal.exe".to_string();
        let r = rig(
            b,
            StubAssist::new(Script::Ready("x")),
            local(),
            Prefs::default(),
        );
        r.controller.on_pause().await;
        assert_eq!(r.assist.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn the_same_sentence_is_not_processed_twice() {
        let r = rig(
            StubBridge::new(TYPO),
            StubAssist::new(Script::Ready("I received your message yesterday.")),
            local(),
            Prefs::default(),
        );
        r.controller.on_pause().await;
        r.controller.on_pause().await;
        assert_eq!(r.assist.calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn api_failure_messages_map_back_to_kinds() {
        for f in [
            ApiFailure::Offline,
            ApiFailure::Timeout,
            ApiFailure::RateLimited,
            ApiFailure::KeyRejected,
            ApiFailure::ModelNotFound,
            ApiFailure::Server,
        ] {
            assert_eq!(api_failure_from_message(&f.to_string()), Some(f));
        }
        assert_eq!(
            api_failure_from_message("No model is selected or loaded."),
            None
        );
    }

    #[tokio::test]
    async fn quick_fix_fallback_replaces_text() {
        let r = rig(
            StubBridge::new(TYPO),
            StubAssist::new(Script::QuickFixOnly("I received your message yesterday.")),
            local(),
            Prefs::default(),
        );
        r.controller.on_pause().await;
        assert_eq!(
            r.bridge.replaced.lock().expect("l").as_slice(),
            [(
                "i recieved your mesage".to_string(),
                "I received your message".to_string()
            )]
        );
        assert_eq!(
            r.statuses.lock().expect("l").last(),
            Some(&AutoStatus::Fixed { words: 3 })
        );
    }

    #[tokio::test]
    async fn prepare_reuses_result_without_second_assist_call() {
        let mut assist = StubAssist::new(Script::Ready("I received your message yesterday."));
        Arc::get_mut(&mut assist).expect("unique").delay = Duration::from_millis(300);
        let r = rig(StubBridge::new(TYPO), assist, local(), Prefs::default());

        let c = Arc::clone(&r.controller);
        tokio::spawn(async move { c.prepare().await });
        tokio::time::sleep(Duration::from_millis(400)).await;
        r.controller.on_pause().await;

        assert_eq!(r.assist.calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            r.bridge.replaced.lock().expect("l").as_slice(),
            [(
                "i recieved your mesage".to_string(),
                "I received your message".to_string()
            )]
        );
    }

    #[tokio::test]
    async fn cloud_prepare_does_not_start_request() {
        let mut prefs = Prefs {
            api_auto_opt_in: true,
            ..Prefs::default()
        };
        prefs.rules.api_all_apps = true;
        let cloud = Readiness::Api { provider: "Gemini" };
        let r = rig(
            StubBridge::new(TYPO),
            StubAssist::new(Script::Ready("I received your message yesterday.")),
            cloud,
            prefs,
        );
        r.controller.prepare().await;
        assert_eq!(r.assist.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn phase3_a_five_sentences_typed_with_hesitations_sends_one_per_sentence() {
        let mut prefs = Prefs {
            api_auto_opt_in: true,
            ..Prefs::default()
        };
        prefs.rules.api_all_apps = true;
        let cloud = Readiness::Api { provider: "Gemini" };
        let bridge = StubBridge::new("First word");
        let assist = StubAssist::new(Script::Ready("unused"));
        let r = rig(bridge.clone(), assist.clone(), cloud, prefs);

        // Hesitation mid-sentence (2 s < 5 s user pause): 0 requests.
        r.controller.on_pause_at(Duration::from_secs(2)).await;
        assert_eq!(assist.calls.load(Ordering::SeqCst), 0);

        // Complete sentences typed one by one, each settling for 1.5 s.
        let sentences = [
            "Sentence one is complete.",
            "Sentence two is complete.",
            "Sentence three is complete.",
            "Sentence four is complete.",
            "Sentence five is complete.",
        ];
        let mut text = String::new();
        for (idx, s) in sentences.iter().enumerate() {
            if idx > 0 {
                text.push(' ');
            }
            text.push_str(s);
            *bridge.paragraph.lock().expect("lock") = text.clone();
            r.controller.on_activity();
            r.controller.on_pause_at(Duration::from_millis(1_500)).await;
        }
        assert_eq!(assist.calls.load(Ordering::SeqCst), 5);
    }

    #[tokio::test]
    async fn phase3_b_edit_one_word_in_sentence_two_sends_only_sentence_two() {
        let five = "One is fine. Two has a tyop here. Three is fine. Four is fine. Five is fine.";
        let edited = "One is fine. Two has a typo here. Three is fine. Four is fine. Five is fine.";
        let bridge = StubBridge::new(five);
        let assist = StubAssist::new(Script::Ready(five));
        let r = rig(bridge.clone(), assist.clone(), local(), Prefs::default());

        r.controller.on_pause().await;
        *bridge.paragraph.lock().expect("lock") = edited.to_string();
        r.controller.on_activity();
        r.controller.on_pause().await;

        let seen = assist.requests_seen.lock().expect("lock");
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0], five);
        assert_eq!(seen[1], "Two has a typo here.");
    }

    #[tokio::test]
    async fn phase3_c_repause_unchanged_sends_zero_requests() {
        let bridge = StubBridge::new("One is fine. Two is fine.");
        let assist = StubAssist::new(Script::Ready("One is fine. Two is fine."));
        let r = rig(bridge, assist.clone(), local(), Prefs::default());
        r.controller.on_pause().await;
        r.controller.on_pause().await;
        assert_eq!(assist.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn phase3_d_moving_checked_sentence_elsewhere_sends_zero_requests() {
        let bridge = StubBridge::new("Alpha sentence is clean. Beta sentence is clean.");
        let assist = StubAssist::new(Script::Ready(
            "Alpha sentence is clean. Beta sentence is clean.",
        ));
        let r = rig(bridge.clone(), assist.clone(), local(), Prefs::default());
        r.controller.on_pause().await;
        assert_eq!(assist.calls.load(Ordering::SeqCst), 1);

        // Cut and paste sentences in reversed order.
        *bridge.paragraph.lock().expect("lock") =
            "Beta sentence is clean. Alpha sentence is clean.".to_string();
        r.controller.on_pause().await;
        assert_eq!(assist.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn phase3_e_2000_char_field_of_short_sentences_batches_under_400_chars() {
        let long = (0..80)
            .map(|i| format!("Sentence {i:02} is quite fine."))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(long.chars().count() >= 2_000);

        let bridge = StubBridge::new(&long);
        let assist = StubAssist::new(Script::Ready("unused"));
        let r = rig(bridge, assist.clone(), local(), Prefs::default());

        // Drain all batches.
        for _ in 0..10 {
            r.controller.on_pause().await;
        }
        let seen = assist.requests_seen.lock().expect("lock");
        assert!(seen.len() >= 5);
        for req in seen.iter() {
            assert!(
                req.chars().count() <= 400,
                "batch exceeded 400 chars: {}",
                req.chars().count()
            );
        }
    }

    #[tokio::test]
    async fn phase3_f_undo_then_pause_sends_zero_requests() {
        let bridge = StubBridge::new(TYPO);
        let assist = StubAssist::new(Script::Ready("I received your message yesterday."));
        let r = rig(bridge.clone(), assist.clone(), local(), Prefs::default());

        r.controller.on_pause().await;
        assert_eq!(assist.calls.load(Ordering::SeqCst), 1);

        // Simulate target app holding the fixed text, then restore original.
        *bridge.paragraph.lock().expect("lock") = "I received your message yesterday. ".to_string();
        assert!(r.controller.restore_original().await);
        *bridge.paragraph.lock().expect("lock") = TYPO.to_string();
        r.controller.on_pause().await;
        assert_eq!(assist.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn phase3_g_offline_failure_keeps_unit_dirty_and_does_not_insert_ledger() {
        let mut prefs = Prefs {
            api_auto_opt_in: true,
            ..Prefs::default()
        };
        prefs.rules.api_all_apps = true;
        let cloud = Readiness::Api { provider: "Gemini" };
        let r = rig(
            StubBridge::new(TYPO),
            StubAssist::new(Script::Fail(ApiFailure::Offline)),
            cloud,
            prefs,
        );
        r.controller.on_pause().await;
        assert_eq!(r.assist.calls.load(Ordering::SeqCst), 1);
        assert!(
            !r.controller
                .lock()
                .ledger
                .contains("i recieved your mesage yesterday.")
        );
    }

    #[tokio::test]
    async fn cancelled_cloud_request_does_not_trigger_backoff() {
        let mut prefs = Prefs {
            api_auto_opt_in: true,
            ..Prefs::default()
        };
        prefs.rules.api_all_apps = true;
        let cloud = Readiness::Api { provider: "Gemini" };
        let mut assist = StubAssist::new(Script::Ready("I received your message yesterday."));
        Arc::get_mut(&mut assist).expect("unique").delay = Duration::from_millis(200);
        let r = rig(StubBridge::new(TYPO), assist.clone(), cloud, prefs);

        let c = Arc::clone(&r.controller);
        let task = tokio::spawn(async move { c.on_pause().await });
        tokio::time::sleep(Duration::from_millis(40)).await;
        r.controller.on_activity();
        task.await.expect("join");

        // No backoff: a subsequent pause immediately sends a new request.
        r.controller.on_pause().await;
        assert_eq!(assist.calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn phase4_economy_skips_clean_units_with_zero_requests() {
        struct CleanWords;
        impl crate::fastpath::WordLookup for CleanWords {
            fn is_known(&self, w: &str) -> bool {
                matches!(w, "this" | "sentence" | "is" | "clean" | "and" | "fine")
            }
        }
        let mut prefs = Prefs {
            api_auto_opt_in: true,
            api_mode: crate::prefs::ApiMode::Economy,
            ..Prefs::default()
        };
        prefs.rules.api_all_apps = true;
        let cloud = Readiness::Api { provider: "Gemini" };
        let assist = StubAssist::with_words(Script::Ready("unused"), Arc::new(CleanWords));
        let r = rig(
            StubBridge::new("This sentence is clean and fine."),
            assist.clone(),
            cloud,
            prefs,
        );
        r.controller.on_pause().await;
        assert_eq!(assist.calls.load(Ordering::SeqCst), 0);
        assert!(
            r.controller
                .lock()
                .ledger
                .contains("This sentence is clean and fine.")
        );
    }

    #[tokio::test]
    async fn phase4_budget_blocks_auto_when_exhausted() {
        let mut prefs = Prefs {
            api_auto_opt_in: true,
            api_checks_per_hour: 20,
            ..Prefs::default()
        };
        prefs.rules.api_all_apps = true;
        let cloud = Readiness::Api { provider: "Gemini" };
        let bridge = StubBridge::new("First sentence is wrong.");
        let assist = StubAssist::new(Script::Ready("First sentence is right."));
        let r = rig(bridge.clone(), assist.clone(), cloud, prefs);

        let now = Instant::now();
        {
            let mut inner = r.controller.lock();
            for i in 0..20 {
                inner
                    .budget
                    .try_acquire(now - Duration::from_secs(100 - i), 20)
                    .expect("slot");
            }
        }

        r.controller.on_pause().await;
        assert_eq!(assist.calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            r.statuses.lock().expect("lock").last(),
            Some(&AutoStatus::ApiBudget)
        );
    }

    #[tokio::test]
    async fn phase5_field_view_reuses_snapshot_across_underlines_prepare_and_pause() {
        let bridge = StubBridge::new(TYPO);
        let assist = StubAssist::new(Script::Ready("I received your message yesterday."));
        let r = rig(bridge.clone(), assist, local(), Prefs::default());

        assert!(r.controller.snapshot_for_underlines().await.is_ok());
        r.controller.prepare().await;
        r.controller.on_pause().await;
        // 1 shared read (underlines + prepare + on_pause) + 1 apply safety re-read = 2 total.
        assert_eq!(bridge.snapshots.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn phase5_field_view_invalidated_on_activity_and_paste() {
        let bridge = StubBridge::new(TYPO);
        let assist = StubAssist::new(Script::Ready("I received your message yesterday."));
        let r = rig(bridge.clone(), assist, local(), Prefs::default());

        assert!(r.controller.snapshot_for_underlines().await.is_ok());
        assert_eq!(bridge.snapshots.load(Ordering::SeqCst), 1);

        // Activity invalidates FieldView.
        r.controller.on_activity();
        assert!(r.controller.snapshot_for_underlines().await.is_ok());
        assert_eq!(bridge.snapshots.load(Ordering::SeqCst), 2);

        // Apply (paste) invalidates FieldView.
        r.controller.on_pause().await;
        assert!(r.controller.snapshot_for_underlines().await.is_ok());
        // +1 for apply safety re-read, +1 for fresh snapshot after paste = 4.
        assert_eq!(bridge.snapshots.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn phase5_negative_memory_skips_retries_after_no_focused_text() {
        let mut bridge_mut = StubBridge::new(TYPO);
        Arc::get_mut(&mut bridge_mut).expect("unique").error = Some(BridgeError::NoFocusedText);
        let assist = StubAssist::new(Script::Ready("unused"));
        let r = rig(bridge_mut.clone(), assist, local(), Prefs::default());

        // First call tries 3 attempts (0..3).
        r.controller.on_pause().await;
        assert_eq!(bridge_mut.snapshots.load(Ordering::SeqCst), 3);

        // Second call within 30 s skips retries (only 1 attempt).
        r.controller.on_pause().await;
        assert_eq!(bridge_mut.snapshots.load(Ordering::SeqCst), 4);
    }
}
