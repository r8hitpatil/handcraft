//! End-to-end writing assist orchestration.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use tokio::sync::mpsc;

use crate::CancelFlag;
use crate::action::{Action, AssistRequest};
use crate::cache::CacheService;
use crate::constant::{BATCH_SIZE, DEFAULT_SEED_BASE, LLM_MAX_INPUT_CHARS, MAX_SUGGESTIONS};
use crate::fastpath::{SpellbookWordLookup, TextLanguage, WordLookup, language_gate};
use crate::hardware::HardwareProbe;
use crate::inference::{
    EngineStatus, GenerateRequest, InferenceEngine, InferenceEvent, ModelConfig, RuntimeParams,
    SamplingConfig, TextSegment,
};
use crate::prompt::{
    FIX_VARIANT_INSTRUCTION, PostprocessOutcome, PromptAction, assemble_fix_variant_request,
    assemble_request, is_duplicate_suggestion, max_tokens, postprocess_output,
};

/// Maximum number of retry seeds for a rejected or duplicate suggestion.
const MAX_RETRY_SEEDS: u32 = 2;

/// Optional rule-based quick-fix hook.
pub trait QuickFixer: Send + Sync {
    /// Attempts a fast, offline spelling/punctuation fix without invoking the LLM.
    fn fix(&self, text: &str) -> Option<String>;
}

struct WordLookupQuickFixer(Arc<dyn WordLookup>);

impl QuickFixer for WordLookupQuickFixer {
    fn fix(&self, text: &str) -> Option<String> {
        crate::fastpath::gate::quick_fix_text(text, self.0.as_ref())
    }
}

/// Opaque identifier for an active or completed assist request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AssistRequestId(u64);

impl AssistRequestId {
    /// Creates an [`AssistRequestId`] from a raw `u64`.
    pub const fn new(id: u64) -> Self {
        Self(id)
    }

    /// Returns the underlying numeric identifier.
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Events streamed from [`AssistService::start`] to the UI or caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssistEvent {
    /// Assist processing has started.
    Started,
    /// Optional rule-based quick-fix result (emitted before any model work).
    QuickFix(Option<String>),
    /// Input was classified as non-English for `Action::Fix`; leave text untouched.
    NotEnglish,
    /// Cached suggestions were found and returned immediately.
    FromCache(Vec<String>),
    /// One decoded UTF-8 piece streamed for suggestion `index`.
    Token {
        /// Zero-based suggestion slot index.
        index: usize,
        /// Decoded text piece.
        text: String,
    },
    /// Suggestion `index` finished post-processing and passed all checks.
    SuggestionReady {
        /// Zero-based suggestion slot index.
        index: usize,
        /// Cleaned suggestion text.
        text: String,
        /// `true` if generation hit `max_tokens` before a stop condition.
        truncated: bool,
    },
    /// Suggestion `index` failed post-processing/deduping even after retries.
    SuggestionRejected {
        /// Zero-based suggestion slot index.
        index: usize,
    },
    /// Assist processing finished (normally or after cancellation).
    Finished,
    /// Assist processing failed with a user-facing error message.
    Error(String),
}

/// Asynchronous writing assist service interface.
pub trait AssistService: Send + Sync {
    /// Starts a new assist request, cancelling any previously active request ("latest wins").
    fn start(&self, request: AssistRequest, events: mpsc::Sender<AssistEvent>) -> AssistRequestId;

    /// Generates the next batch of suggestions starting at `current_count`, capped at `MAX_SUGGESTIONS`.
    fn more(
        &self,
        request: AssistRequest,
        current_count: usize,
        events: mpsc::Sender<AssistEvent>,
    ) -> AssistRequestId;

    /// Cancels the request identified by `id` if it is currently active.
    fn cancel(&self, id: AssistRequestId);

    /// Returns the loaded dictionary lookup, if available.
    fn word_lookup(&self) -> Option<Arc<dyn WordLookup>> {
        None
    }
}

struct ActiveRequest {
    assist_id: AssistRequestId,
    cancel_flag: CancelFlag,
    active_engine_id: Arc<AtomicU64>,
}

struct EmptyWordLookup;

impl WordLookup for EmptyWordLookup {
    fn is_known(&self, _lowercase_word: &str) -> bool {
        false
    }
}

/// Default [`AssistService`] orchestrating language gate, quick fix, cache, and inference engine.
pub struct DefaultAssistService {
    engine: Arc<dyn InferenceEngine>,
    cache: Arc<dyn CacheService>,
    words: Arc<dyn WordLookup>,
    quick_fixer: Option<Arc<dyn QuickFixer>>,
    hardware_probe: Option<Arc<dyn HardwareProbe>>,
    data_dir: PathBuf,
    active_model: RwLock<Option<ModelConfig>>,
    runtime_params: RwLock<RuntimeParams>,
    next_assist_id: AtomicU64,
    next_engine_id: Arc<AtomicU64>,
    active: Arc<Mutex<Option<ActiveRequest>>>,
}

impl DefaultAssistService {
    /// Creates a new [`DefaultAssistService`] with the embedded English dictionary.
    pub fn new(engine: Arc<dyn InferenceEngine>, cache: Arc<dyn CacheService>) -> Self {
        let words: Arc<dyn WordLookup> = match SpellbookWordLookup::load() {
            Ok(dict) => Arc::new(dict),
            Err(err) => {
                tracing::warn!(error = %err, "failed to load embedded dictionary; using empty fallback");
                Arc::new(EmptyWordLookup)
            }
        };

        let quick_fixer: Arc<dyn QuickFixer> = Arc::new(WordLookupQuickFixer(Arc::clone(&words)));

        Self {
            engine,
            cache,
            words,
            quick_fixer: Some(quick_fixer),
            hardware_probe: None,
            data_dir: PathBuf::new(),
            active_model: RwLock::new(None),
            runtime_params: RwLock::new(RuntimeParams::default()),
            next_assist_id: AtomicU64::new(1),
            next_engine_id: Arc::new(AtomicU64::new(1)),
            active: Arc::new(Mutex::new(None)),
        }
    }

    /// Sets the initial active model configuration.
    pub fn with_model(self, model: ModelConfig) -> Self {
        self.set_model(Some(model));
        self
    }

    /// Updates the active model configuration at runtime.
    pub fn set_model(&self, model: Option<ModelConfig>) {
        let mut guard = match self.active_model.write() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        *guard = model;
    }

    /// Attaches an optional [`QuickFixer`] (used in tests).
    pub fn with_quick_fixer(mut self, quick_fixer: Arc<dyn QuickFixer>) -> Self {
        self.quick_fixer = Some(quick_fixer);
        self
    }

    /// Overrides the [`RuntimeParams`] passed to [`InferenceEngine::ensure_loaded`].
    pub fn with_runtime_params(self, params: RuntimeParams) -> Self {
        {
            let mut guard = match self.runtime_params.write() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            *guard = params;
        }
        self
    }

    /// Overrides the [`WordLookup`] dictionary used by the language gate.
    pub fn with_word_lookup(mut self, words: Arc<dyn WordLookup>) -> Self {
        self.words = words;
        self
    }

    /// Attaches an optional [`HardwareProbe`] to enforce RAM pre-checks before loading a model.
    pub fn with_hardware_probe(mut self, probe: Arc<dyn HardwareProbe>, data_dir: PathBuf) -> Self {
        self.hardware_probe = Some(probe);
        self.data_dir = data_dir;
        self
    }

    fn current_model(&self) -> Option<ModelConfig> {
        let guard = match self.active_model.read() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.clone()
    }

    fn current_runtime_params(&self) -> RuntimeParams {
        let guard = match self.runtime_params.read() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.clone()
    }

    fn spawn_assist(
        &self,
        mode: AssistMode,
        request: AssistRequest,
        events: mpsc::Sender<AssistEvent>,
    ) -> AssistRequestId {
        let assist_id = AssistRequestId::new(self.next_assist_id.fetch_add(1, Ordering::Relaxed));
        let cancel_flag = CancelFlag::new();
        let active_engine_id = Arc::new(AtomicU64::new(0));

        {
            let mut guard = match self.active.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            if let Some(prev) = guard.take() {
                prev.cancel_flag.cancel();
                let eid = prev.active_engine_id.load(Ordering::Acquire);
                if eid != 0 {
                    self.engine.cancel(eid);
                }
            }
            *guard = Some(ActiveRequest {
                assist_id,
                cancel_flag: cancel_flag.clone(),
                active_engine_id: Arc::clone(&active_engine_id),
            });
        }

        let engine = Arc::clone(&self.engine);
        let cache = Arc::clone(&self.cache);
        let words = Arc::clone(&self.words);
        let quick_fixer = self.quick_fixer.clone();
        let hardware_probe = self.hardware_probe.clone();
        let data_dir = self.data_dir.clone();
        let model = self.current_model();
        let runtime_params = self.current_runtime_params();
        let next_engine_id = Arc::clone(&self.next_engine_id);
        let active_slot = Arc::clone(&self.active);

        tokio::spawn(async move {
            run_assist(RunParams {
                assist_id,
                mode,
                request,
                events,
                engine,
                cache,
                words,
                quick_fixer,
                hardware_probe,
                data_dir,
                model,
                runtime_params,
                cancel_flag,
                active_engine_id,
                next_engine_id,
            })
            .await;

            let mut guard = match active_slot.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            if guard.as_ref().is_some_and(|a| a.assist_id == assist_id) {
                *guard = None;
            }
        });

        assist_id
    }
}

impl AssistService for DefaultAssistService {
    fn start(&self, request: AssistRequest, events: mpsc::Sender<AssistEvent>) -> AssistRequestId {
        self.spawn_assist(AssistMode::Initial, request, events)
    }

    fn more(
        &self,
        request: AssistRequest,
        current_count: usize,
        events: mpsc::Sender<AssistEvent>,
    ) -> AssistRequestId {
        self.spawn_assist(AssistMode::More { current_count }, request, events)
    }

    fn cancel(&self, id: AssistRequestId) {
        let guard = match self.active.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(active) = guard.as_ref()
            && active.assist_id == id
        {
            active.cancel_flag.cancel();
            let eid = active.active_engine_id.load(Ordering::Acquire);
            if eid != 0 {
                self.engine.cancel(eid);
            }
        }
    }

    fn word_lookup(&self) -> Option<Arc<dyn WordLookup>> {
        Some(Arc::clone(&self.words))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AssistMode {
    Initial,
    More { current_count: usize },
}

struct RunParams {
    assist_id: AssistRequestId,
    mode: AssistMode,
    request: AssistRequest,
    events: mpsc::Sender<AssistEvent>,
    engine: Arc<dyn InferenceEngine>,
    cache: Arc<dyn CacheService>,
    words: Arc<dyn WordLookup>,
    quick_fixer: Option<Arc<dyn QuickFixer>>,
    hardware_probe: Option<Arc<dyn HardwareProbe>>,
    data_dir: PathBuf,
    model: Option<ModelConfig>,
    runtime_params: RuntimeParams,
    cancel_flag: CancelFlag,
    active_engine_id: Arc<AtomicU64>,
    next_engine_id: Arc<AtomicU64>,
}

struct RunContext<'a> {
    request: &'a AssistRequest,
    model: &'a ModelConfig,
    engine: &'a dyn InferenceEngine,
    cache: &'a Arc<dyn CacheService>,
    cancel_flag: &'a CancelFlag,
    active_engine_id: &'a AtomicU64,
    next_engine_id: &'a AtomicU64,
    events: &'a mpsc::Sender<AssistEvent>,
    quick_fix_text: Option<&'a str>,
    accepted: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BatchOutcome {
    Completed,
    Cancelled,
}

async fn send_event(events: &mpsc::Sender<AssistEvent>, event: AssistEvent) {
    // Intentionally ignore: receiver may have been dropped by caller.
    let _ = events.send(event).await;
}

async fn run_assist(params: RunParams) {
    let RunParams {
        assist_id,
        mode,
        request,
        events,
        engine,
        cache,
        words,
        quick_fixer,
        hardware_probe,
        data_dir,
        model,
        runtime_params,
        cancel_flag,
        active_engine_id,
        next_engine_id,
    } = params;

    let current_count = match mode {
        AssistMode::Initial => 0,
        AssistMode::More { current_count } => current_count,
    };

    let total_started = std::time::Instant::now();
    tracing::debug!(
        assist_id = assist_id.get(),
        action = request.action.as_str(),
        input_chars = request.text.char_len(),
        current_count,
        "starting assist request"
    );

    send_event(&events, AssistEvent::Started).await;
    if cancel_flag.is_cancelled() || current_count >= MAX_SUGGESTIONS {
        send_event(&events, AssistEvent::Finished).await;
        return;
    }

    // 1. Language gate & optional QuickFixer run only on the initial request.
    let gate_started = std::time::Instant::now();
    let quick_fix_text = if mode == AssistMode::Initial {
        if request.action == Action::Fix
            && !request.skip_language_gate
            && language_gate(&request.text, words.as_ref()) == TextLanguage::NotEnglish
        {
            send_event(&events, AssistEvent::NotEnglish).await;
            send_event(&events, AssistEvent::Finished).await;
            return;
        }

        let qf_text = if request.action == Action::Fix
            && let Some(qf) = quick_fixer
        {
            let input = request.text.expose().to_owned();
            tokio::task::spawn_blocking(move || qf.fix(&input))
                .await
                .unwrap_or(None)
        } else {
            None
        };

        if cancel_flag.is_cancelled() {
            send_event(&events, AssistEvent::Finished).await;
            return;
        }
        send_event(&events, AssistEvent::QuickFix(qf_text.clone())).await;
        qf_text
    } else {
        None
    };

    let gate_ms = u64::try_from(gate_started.elapsed().as_millis()).unwrap_or(u64::MAX);

    // 3. Validate LLM_MAX_INPUT_CHARS before touching engine/cache.
    let char_len = request.text.char_len();
    if char_len > LLM_MAX_INPUT_CHARS {
        send_event(
            &events,
            AssistEvent::Error(format!(
                "Input is too long for AI suggestions ({char_len} characters; maximum is {LLM_MAX_INPUT_CHARS})."
            )),
        )
        .await;
        send_event(&events, AssistEvent::Finished).await;
        return;
    }

    // 4. Require an active model configuration.
    let Some(model) = model else {
        send_event(
            &events,
            AssistEvent::Error("No model is selected or loaded.".to_string()),
        )
        .await;
        send_event(&events, AssistEvent::Finished).await;
        return;
    };

    let batch = if request.primary_only { 1 } else { BATCH_SIZE };
    let target_total = current_count.saturating_add(batch).min(MAX_SUGGESTIONS);

    // 5. Cache lookup and auto-continue if fewer than target_total.
    let cache_started = std::time::Instant::now();
    let mut accepted = Vec::new();
    let mut start_index = current_count;
    let cache_lookup = {
        let cache = Arc::clone(&cache);
        let req = request.clone();
        let model_id = model.id.clone();
        tokio::task::spawn_blocking(move || cache.lookup(&req, &model_id)).await
    };

    match cache_lookup {
        Ok(Ok(Some(cached))) if !cached.is_empty() => {
            if cached.len() > current_count {
                let emit_end = cached.len().min(target_total);
                let additional = cached[current_count..emit_end].to_vec();
                if !additional.is_empty() {
                    send_event(&events, AssistEvent::FromCache(additional)).await;
                }
                if emit_end >= target_total {
                    tracing::info!(
                        assist_id = assist_id.get(),
                        action = request.action.as_str(),
                        gate_ms,
                        cache_ms =
                            u64::try_from(cache_started.elapsed().as_millis()).unwrap_or(u64::MAX),
                        cache_hit = true,
                        chars_in = char_len,
                        "assist: finished"
                    );
                    send_event(&events, AssistEvent::Finished).await;
                    return;
                }
                start_index = emit_end;
            }
            accepted = cached;
        }
        Ok(Ok(_)) => {}
        Ok(Err(err)) => {
            tracing::warn!(assist_id = assist_id.get(), error = %err, "cache lookup failed");
        }
        Err(err) => {
            tracing::warn!(assist_id = assist_id.get(), error = %err, "cache lookup task failed");
        }
    }

    let cache_ms = u64::try_from(cache_started.elapsed().as_millis()).unwrap_or(u64::MAX);

    if cancel_flag.is_cancelled() {
        send_event(&events, AssistEvent::Finished).await;
        return;
    }

    // 6. Optional RAM pre-check before loading a new model.
    if model.ram_required_mb > 0
        && !matches!(engine.status(), EngineStatus::Ready { model_id } if model_id == model.id)
        && let Some(probe) = hardware_probe
        && let Err(msg) = check_available_ram(probe, data_dir, &model).await
    {
        send_event(&events, AssistEvent::Error(msg)).await;
        send_event(&events, AssistEvent::Finished).await;
        return;
    }

    // 7. Ensure model is loaded.
    if let Err(err) = engine.ensure_loaded(&model, runtime_params).await {
        send_event(&events, AssistEvent::Error(err.to_string())).await;
        send_event(&events, AssistEvent::Finished).await;
        return;
    }

    if cancel_flag.is_cancelled() {
        send_event(&events, AssistEvent::Finished).await;
        return;
    }

    let mut ctx = RunContext {
        request: &request,
        model: &model,
        engine: engine.as_ref(),
        cache: &cache,
        cancel_flag: &cancel_flag,
        active_engine_id: &active_engine_id,
        next_engine_id: &next_engine_id,
        events: &events,
        quick_fix_text: quick_fix_text.as_deref(),
        accepted,
    };

    let engine_started = std::time::Instant::now();
    let result = match request.action {
        Action::Fix => run_fix_batches(&mut ctx, start_index, target_total).await,
        Action::Rewrite | Action::ImprovePrompt => {
            run_single_action_batch(&mut ctx, start_index, target_total).await
        }
    };
    let network_ms = u64::try_from(engine_started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let chars_out: usize = ctx.accepted.iter().map(|s| s.chars().count()).sum();
    let total_ms = u64::try_from(total_started.elapsed().as_millis()).unwrap_or(u64::MAX);
    tracing::info!(
        assist_id = assist_id.get(),
        action = request.action.as_str(),
        gate_ms,
        cache_ms,
        network_ms,
        total_ms,
        chars_in = char_len,
        chars_out,
        suggestions = ctx.accepted.len(),
        "assist: finished"
    );

    if let Err(err_msg) = result {
        send_event(&events, AssistEvent::Error(err_msg)).await;
    }
    send_event(&events, AssistEvent::Finished).await;
}

async fn check_available_ram(
    probe: Arc<dyn HardwareProbe>,
    data_dir: PathBuf,
    model: &ModelConfig,
) -> Result<(), String> {
    let model_id = model.id.clone();
    let required_mb = model.ram_required_mb;
    let result = tokio::task::spawn_blocking(move || probe.probe(&data_dir)).await;
    match result {
        Ok(Ok(info)) if info.avail_ram_mb < required_mb => Err(format!(
            "Not enough available RAM to load '{model_id}' ({} MB available, {required_mb} MB required). Close other apps or choose a smaller model.",
            info.avail_ram_mb
        )),
        Ok(Ok(_)) => Ok(()),
        Ok(Err(err)) => {
            tracing::warn!(error = %err, "hardware probe failed before model load; skipping RAM check");
            Ok(())
        }
        Err(err) => {
            tracing::warn!(error = %err, "hardware probe task failed; skipping RAM check");
            Ok(())
        }
    }
}

async fn run_fix_batches(
    ctx: &mut RunContext<'_>,
    start_index: usize,
    target_total: usize,
) -> Result<BatchOutcome, String> {
    // Request A: index 0 (greedy Fix).
    if start_index == 0 && target_total > 0 {
        let segments = assemble_request(
            &ctx.model.prompt_format,
            PromptAction::Fix,
            ctx.request.text.expose(),
            None,
        );
        let outcome = run_batch_with_retries(
            ctx,
            PromptAction::Fix,
            false,
            segments,
            0,
            1,
            true,
            DEFAULT_SEED_BASE,
        )
        .await?;
        if outcome == BatchOutcome::Cancelled {
            return Ok(BatchOutcome::Cancelled);
        }
    }

    // Request B: indices 1..target_total (or start_index..target_total) using rewrite prefix + FIX_VARIANT_INSTRUCTION.
    let variant_start = start_index.max(1);
    if variant_start < target_total {
        let count = (target_total - variant_start) as u8;
        let segments =
            assemble_fix_variant_request(&ctx.model.prompt_format, ctx.request.text.expose());
        let outcome = run_batch_with_retries(
            ctx,
            PromptAction::Rewrite,
            true,
            segments,
            variant_start as u8,
            count,
            false,
            DEFAULT_SEED_BASE,
        )
        .await?;
        if outcome == BatchOutcome::Cancelled {
            return Ok(BatchOutcome::Cancelled);
        }
    }

    Ok(BatchOutcome::Completed)
}

async fn run_single_action_batch(
    ctx: &mut RunContext<'_>,
    start_index: usize,
    target_total: usize,
) -> Result<BatchOutcome, String> {
    if start_index >= target_total {
        return Ok(BatchOutcome::Completed);
    }
    let count = (target_total - start_index) as u8;
    let prompt_action = ctx.request.action.to_prompt_action();
    let segments = assemble_request(
        &ctx.model.prompt_format,
        prompt_action,
        ctx.request.text.expose(),
        ctx.request.instruction.as_ref().map(|t| t.expose()),
    );
    run_batch_with_retries(
        ctx,
        prompt_action,
        false,
        segments,
        start_index as u8,
        count,
        start_index == 0,
        DEFAULT_SEED_BASE,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_batch_with_retries(
    ctx: &mut RunContext<'_>,
    prompt_action: PromptAction,
    is_fix_variant: bool,
    segments: Vec<TextSegment>,
    start_index: u8,
    count: u8,
    greedy_first: bool,
    seed_base: u32,
) -> Result<BatchOutcome, String> {
    let (outcome, rejected) = execute_generate(
        ctx,
        prompt_action,
        is_fix_variant,
        &segments,
        start_index,
        count,
        greedy_first,
        seed_base,
    )
    .await?;

    if outcome == BatchOutcome::Cancelled {
        return Ok(BatchOutcome::Cancelled);
    }

    for idx in rejected {
        let mut resolved = false;
        for attempt in 1..=MAX_RETRY_SEEDS {
            if ctx.cancel_flag.is_cancelled() {
                return Ok(BatchOutcome::Cancelled);
            }
            let retry_seed = seed_base.wrapping_add(attempt.saturating_mul(100));
            let (retry_outcome, retry_rejected) = execute_generate(
                ctx,
                prompt_action,
                is_fix_variant,
                &segments,
                idx,
                1,
                false,
                retry_seed,
            )
            .await?;
            if retry_outcome == BatchOutcome::Cancelled {
                return Ok(BatchOutcome::Cancelled);
            }
            if retry_rejected.is_empty() {
                resolved = true;
                break;
            }
        }
        if !resolved && !ctx.cancel_flag.is_cancelled() {
            send_event(
                ctx.events,
                AssistEvent::SuggestionRejected {
                    index: usize::from(idx),
                },
            )
            .await;
        }
    }

    Ok(BatchOutcome::Completed)
}

#[allow(clippy::too_many_arguments)]
async fn execute_generate(
    ctx: &mut RunContext<'_>,
    prompt_action: PromptAction,
    is_fix_variant: bool,
    segments: &[TextSegment],
    start_index: u8,
    count: u8,
    greedy_first: bool,
    seed_base: u32,
) -> Result<(BatchOutcome, Vec<u8>), String> {
    if ctx.cancel_flag.is_cancelled() {
        return Ok((BatchOutcome::Cancelled, Vec::new()));
    }

    let req_id = ctx.next_engine_id.fetch_add(1, Ordering::Relaxed);
    let gen_req = GenerateRequest {
        id: req_id,
        action: prompt_action,
        segments: segments.to_vec(),
        start_index,
        count,
        max_tokens: max_tokens(prompt_action, ctx.request.text.char_len()),
        stop: ctx.model.prompt_format.stop.clone(),
        sampling: SamplingConfig {
            greedy_first,
            seed_base,
            ..SamplingConfig::default()
        },
    };

    ctx.active_engine_id.store(req_id, Ordering::Release);
    if ctx.cancel_flag.is_cancelled() {
        ctx.engine.cancel(req_id);
        ctx.active_engine_id.store(0, Ordering::Release);
        return Ok((BatchOutcome::Cancelled, Vec::new()));
    }

    let (tx, mut rx) = mpsc::channel::<InferenceEvent>(64);
    let (gen_res, (saw_cancelled, done_items)) = tokio::join!(
        ctx.engine.generate(gen_req, tx),
        drain_inference_events(&mut rx, ctx.cancel_flag, ctx.events)
    );
    ctx.active_engine_id.store(0, Ordering::Release);

    gen_res.map_err(|err| err.to_string())?;

    if saw_cancelled || ctx.cancel_flag.is_cancelled() {
        return Ok((BatchOutcome::Cancelled, Vec::new()));
    }

    let instruction = if is_fix_variant {
        Some(FIX_VARIANT_INSTRUCTION)
    } else {
        ctx.request.instruction.as_ref().map(|t| t.expose())
    };

    let mut rejected = Vec::new();
    for (index, raw_text, truncated) in done_items {
        if ctx.cancel_flag.is_cancelled() {
            return Ok((BatchOutcome::Cancelled, Vec::new()));
        }
        match postprocess_output(
            prompt_action,
            is_fix_variant,
            ctx.request.text.expose(),
            instruction,
            &raw_text,
            &ctx.model.prompt_format.stop,
        ) {
            PostprocessOutcome::Accepted(cleaned)
                if !is_duplicate_suggestion(&cleaned, ctx.quick_fix_text, &ctx.accepted) =>
            {
                ctx.accepted.push(cleaned.clone());
                if !truncated {
                    let cache = Arc::clone(ctx.cache);
                    let req = ctx.request.clone();
                    let model_id = ctx.model.id.clone();
                    let sug = cleaned.clone();
                    if let Ok(Err(err)) = tokio::task::spawn_blocking(move || {
                        cache.add_suggestion(&req, &model_id, &sug)
                    })
                    .await
                    {
                        tracing::warn!(error = %err, "failed to cache suggestion");
                    }
                }
                send_event(
                    ctx.events,
                    AssistEvent::SuggestionReady {
                        index: usize::from(index),
                        text: cleaned,
                        truncated,
                    },
                )
                .await;
            }
            PostprocessOutcome::Accepted(_) | PostprocessOutcome::Rejected(_) => {
                rejected.push(index);
            }
        }
    }

    Ok((BatchOutcome::Completed, rejected))
}

async fn drain_inference_events(
    rx: &mut mpsc::Receiver<InferenceEvent>,
    cancel_flag: &CancelFlag,
    events: &mpsc::Sender<AssistEvent>,
) -> (bool, Vec<(u8, String, bool)>) {
    let mut saw_cancelled = false;
    let mut done_items = Vec::new();

    while let Some(ev) = rx.recv().await {
        if cancel_flag.is_cancelled() {
            saw_cancelled = true;
            continue;
        }
        match ev {
            InferenceEvent::Token { index, piece, .. } => {
                send_event(
                    events,
                    AssistEvent::Token {
                        index: usize::from(index),
                        text: piece,
                    },
                )
                .await;
            }
            InferenceEvent::Done {
                index,
                text,
                truncated,
                ..
            } => {
                done_items.push((index, text, truncated));
            }
            InferenceEvent::Cancelled { .. } => {
                saw_cancelled = true;
            }
        }
    }

    (saw_cancelled, done_items)
}
