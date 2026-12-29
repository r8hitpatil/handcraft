//! Integration tests for [`AssistService`].

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use handcraft_core::BoxFuture;
use handcraft_core::action::{Action, AssistRequest};
use handcraft_core::assist::{AssistEvent, AssistService, DefaultAssistService, QuickFixer};
use handcraft_core::cache::{CacheService, CacheStore, DefaultCacheService, SqliteCacheStore};
use handcraft_core::catalog::PromptFormat;
use handcraft_core::constant::LLM_MAX_INPUT_CHARS;
use handcraft_core::db::Db;
use handcraft_core::hardware::{HardwareError, HardwareInfo, HardwareProbe};
use handcraft_core::inference::{
    BenchRequest, BenchResult, EngineStatus, GenerateRequest, InferenceEngine, InferenceError,
    InferenceEvent, LoadInfo, ModelConfig, RuntimeParams,
};
use handcraft_core::prompt::{FIX_VARIANT_INSTRUCTION, PromptAction};
use handcraft_core::secret_vault::{SecretVault, VaultError};
use handcraft_core::text::UserText;
use serde::Deserialize;
use tokio::sync::{Notify, mpsc};
use zeroize::Zeroizing;

#[derive(Default)]
struct MemoryVault {
    entries: Mutex<HashMap<String, Vec<u8>>>,
}

impl SecretVault for MemoryVault {
    fn get(&self, name: &str) -> Result<Option<Zeroizing<Vec<u8>>>, VaultError> {
        let guard = self.entries.lock().expect("lock memory vault");
        Ok(guard.get(name).cloned().map(Zeroizing::new))
    }

    fn set(&self, name: &str, secret: &[u8]) -> Result<(), VaultError> {
        let mut guard = self.entries.lock().expect("lock memory vault");
        guard.insert(name.to_owned(), secret.to_vec());
        Ok(())
    }

    fn delete(&self, name: &str) -> Result<(), VaultError> {
        let mut guard = self.entries.lock().expect("lock memory vault");
        guard.remove(name);
        Ok(())
    }
}

#[derive(Clone)]
struct StubResponse {
    text: String,
    truncated: bool,
}

impl StubResponse {
    fn ok(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            truncated: false,
        }
    }

    fn truncated(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            truncated: true,
        }
    }
}

struct StubEngine {
    ensure_loaded_calls: AtomicUsize,
    generate_calls: Mutex<Vec<GenerateRequest>>,
    cancelled_ids: Mutex<Vec<u64>>,
    responses: Mutex<VecDeque<StubResponse>>,
    pause_first_request: AtomicBool,
    first_started: Notify,
    cancel_notify: Notify,
}

impl StubEngine {
    fn new(responses: Vec<StubResponse>) -> Arc<Self> {
        Arc::new(Self {
            ensure_loaded_calls: AtomicUsize::new(0),
            generate_calls: Mutex::new(Vec::new()),
            cancelled_ids: Mutex::new(Vec::new()),
            responses: Mutex::new(responses.into()),
            pause_first_request: AtomicBool::new(false),
            first_started: Notify::new(),
            cancel_notify: Notify::new(),
        })
    }

    fn with_paused_first(responses: Vec<StubResponse>) -> Arc<Self> {
        let engine = Self::new(responses);
        engine.pause_first_request.store(true, Ordering::Release);
        engine
    }

    fn recorded_calls(&self) -> Vec<GenerateRequest> {
        self.generate_calls.lock().expect("lock calls").clone()
    }

    fn cancelled_ids(&self) -> Vec<u64> {
        self.cancelled_ids.lock().expect("lock cancelled").clone()
    }

    fn ensure_loaded_count(&self) -> usize {
        self.ensure_loaded_calls.load(Ordering::Acquire)
    }
}

impl InferenceEngine for StubEngine {
    fn ensure_loaded<'a>(
        &'a self,
        _model: &'a ModelConfig,
        _params: RuntimeParams,
    ) -> BoxFuture<'a, Result<LoadInfo, InferenceError>> {
        self.ensure_loaded_calls.fetch_add(1, Ordering::AcqRel);
        Box::pin(async {
            Ok(LoadInfo {
                load_ms: 1,
                n_ctx_train: 4096,
                peak_rss_bytes: 1024,
                already_loaded: false,
            })
        })
    }

    fn generate<'a>(
        &'a self,
        req: GenerateRequest,
        events: mpsc::Sender<InferenceEvent>,
    ) -> BoxFuture<'a, Result<(), InferenceError>> {
        self.generate_calls
            .lock()
            .expect("lock calls")
            .push(req.clone());
        let should_pause = self.pause_first_request.swap(false, Ordering::AcqRel);

        Box::pin(async move {
            if should_pause {
                self.first_started.notify_one();
                loop {
                    if self.cancelled_ids.lock().expect("lock").contains(&req.id) {
                        let _ = events
                            .send(InferenceEvent::Cancelled { request_id: req.id })
                            .await;
                        return Ok(());
                    }
                    self.cancel_notify.notified().await;
                }
            }

            for offset in 0..req.count {
                let idx = req.start_index + offset;
                let resp = self
                    .responses
                    .lock()
                    .expect("lock responses")
                    .pop_front()
                    .unwrap_or_else(|| StubResponse::ok("Default suggestion."));

                let _ = events
                    .send(InferenceEvent::Token {
                        request_id: req.id,
                        index: idx,
                        piece: resp.text.clone(),
                    })
                    .await;

                let _ = events
                    .send(InferenceEvent::Done {
                        request_id: req.id,
                        index: idx,
                        text: resp.text,
                        tokens: 5,
                        ms: 10,
                        truncated: resp.truncated,
                    })
                    .await;
            }
            Ok(())
        })
    }

    fn cancel(&self, request_id: u64) {
        self.cancelled_ids
            .lock()
            .expect("lock cancelled")
            .push(request_id);
        self.cancel_notify.notify_waiters();
    }

    fn unload(&self) -> BoxFuture<'_, Result<(), InferenceError>> {
        Box::pin(async { Ok(()) })
    }

    fn bench(&self, _req: BenchRequest) -> BoxFuture<'_, Result<BenchResult, InferenceError>> {
        Box::pin(async {
            Ok(BenchResult {
                prefill_tokens: 1,
                prefill_ms: 1,
                decode_tokens: 1,
                decode_ms: 1,
                peak_rss_bytes: 1,
            })
        })
    }

    fn status(&self) -> EngineStatus {
        EngineStatus::Ready {
            model_id: "stub-model".to_string(),
        }
    }
}

struct StubQuickFixer(Option<String>);

impl QuickFixer for StubQuickFixer {
    fn fix(&self, _text: &str) -> Option<String> {
        self.0.clone()
    }
}

struct StubHardwareProbe(u64);

impl HardwareProbe for StubHardwareProbe {
    fn probe(&self, _data_dir: &Path) -> Result<HardwareInfo, HardwareError> {
        Ok(HardwareInfo {
            total_ram_mb: 4096,
            avail_ram_mb: self.0,
            physical_cores: 2,
            logical_cores: 4,
            cpu_brand: "Stub CPU".to_string(),
            has_avx2: true,
            has_fma: true,
            has_f16c: true,
            gpu_names: Vec::new(),
            free_disk_bytes: 10_000_000_000,
        })
    }
}

fn test_model() -> ModelConfig {
    ModelConfig {
        id: "qwen3.5-0.8b-q4km".to_string(),
        path: PathBuf::from("stub.gguf"),
        sha256: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_string(),
        prompt_format: PromptFormat {
            bos: String::new(),
            system: ["<|im_start|>system\n".into(), "<|im_end|>\n".into()],
            user: ["<|im_start|>user\n".into(), "<|im_end|>\n".into()],
            assistant_history: ["<|im_start|>assistant\n".into(), "<|im_end|>\n".into()],
            generation_prefix: "<|im_start|>assistant\n".into(),
            stop: vec!["<|im_end|>".into()],
        },
        ram_required_mb: 0,
    }
}

fn make_cache() -> Arc<DefaultCacheService> {
    let db = Arc::new(Db::open_in_memory().expect("open in-memory db"));
    let store = Arc::new(SqliteCacheStore::new(db));
    let vault = Arc::new(MemoryVault::default());
    Arc::new(DefaultCacheService::new(
        Arc::clone(&store) as Arc<dyn CacheStore>,
        Arc::clone(&vault) as Arc<dyn SecretVault>,
    ))
}

async fn collect_events(mut rx: mpsc::Receiver<AssistEvent>) -> Vec<AssistEvent> {
    let mut out = Vec::new();
    while let Some(ev) = rx.recv().await {
        let done = matches!(ev, AssistEvent::Finished);
        out.push(ev);
        if done {
            break;
        }
    }
    out
}

#[tokio::test]
async fn miss_then_hit_never_calls_engine_twice() {
    let engine = StubEngine::new(vec![
        StubResponse::ok("I received your message yesterday."),
        StubResponse::ok("Yesterday, I got your message."),
        StubResponse::ok("Your message reached me yesterday."),
    ]);
    let cache = make_cache();
    let service = DefaultAssistService::new(
        Arc::clone(&engine) as Arc<dyn InferenceEngine>,
        Arc::clone(&cache) as Arc<dyn CacheService>,
    )
    .with_model(test_model());

    let req = AssistRequest::new(
        Action::Fix,
        UserText::new("i recieved your message yesterday"),
        None,
    )
    .expect("valid request");

    let (tx1, rx1) = mpsc::channel(32);
    service.start(req.clone(), tx1);
    let events1 = collect_events(rx1).await;
    assert!(events1.iter().any(|e| matches!(
        e,
        AssistEvent::SuggestionReady { index: 0, text, .. } if text == "I received your message yesterday."
    )));
    assert_eq!(engine.ensure_loaded_count(), 1);
    assert_eq!(engine.recorded_calls().len(), 2);

    // Second identical request must hit cache and never call engine.
    let (tx2, rx2) = mpsc::channel(32);
    service.start(req, tx2);
    let events2 = collect_events(rx2).await;
    assert!(events2.iter().any(|e| matches!(
        e,
        AssistEvent::FromCache(items) if items.len() == 3
    )));
    assert_eq!(engine.ensure_loaded_count(), 1);
    assert_eq!(engine.recorded_calls().len(), 2);
}

#[tokio::test]
async fn new_request_cancels_old() {
    let engine = StubEngine::with_paused_first(vec![
        StubResponse::ok("Second request result 1."),
        StubResponse::ok("Second request result 2."),
        StubResponse::ok("Second request result 3."),
    ]);
    let cache = make_cache();
    let service = DefaultAssistService::new(
        Arc::clone(&engine) as Arc<dyn InferenceEngine>,
        Arc::clone(&cache) as Arc<dyn CacheService>,
    )
    .with_model(test_model());

    let req1 = AssistRequest::new(
        Action::ImprovePrompt,
        UserText::new("write email to boss"),
        None,
    )
    .expect("valid req1");
    let req2 = AssistRequest::new(
        Action::ImprovePrompt,
        UserText::new("explain rust ownership"),
        None,
    )
    .expect("valid req2");

    let (tx1, rx1) = mpsc::channel(32);
    service.start(req1, tx1);
    engine.first_started.notified().await;

    let (tx2, rx2) = mpsc::channel(32);
    service.start(req2, tx2);

    let (events1, events2) = tokio::join!(collect_events(rx1), collect_events(rx2));
    assert!(!engine.cancelled_ids().is_empty());
    assert!(
        !events1
            .iter()
            .any(|e| matches!(e, AssistEvent::SuggestionReady { .. }))
    );
    assert!(
        events2
            .iter()
            .any(|e| matches!(e, AssistEvent::SuggestionReady { index: 0, .. }))
    );
}

#[tokio::test]
async fn hit_with_two_cached_generates_only_one_more() {
    let model = test_model();
    let cache = make_cache();
    let req = AssistRequest::new(
        Action::Fix,
        UserText::new("the meeting is definately at noon"),
        None,
    )
    .expect("valid request");

    cache
        .add_suggestion(&req, &model.id, "The meeting is definitely at noon.")
        .expect("seed 1");
    cache
        .add_suggestion(&req, &model.id, "Our meeting is definitely at noon.")
        .expect("seed 2");

    let engine = StubEngine::new(vec![StubResponse::ok(
        "The meeting will definitely take place at noon.",
    )]);
    let service = DefaultAssistService::new(
        Arc::clone(&engine) as Arc<dyn InferenceEngine>,
        Arc::clone(&cache) as Arc<dyn CacheService>,
    )
    .with_model(model.clone());

    let (tx, rx) = mpsc::channel(32);
    service.start(req.clone(), tx);
    let events = collect_events(rx).await;

    assert!(events.iter().any(|e| matches!(
        e,
        AssistEvent::FromCache(items) if items.len() == 2
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        AssistEvent::SuggestionReady { index: 2, text, .. } if text == "The meeting will definitely take place at noon."
    )));

    let calls = engine.recorded_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].start_index, 2);
    assert_eq!(calls[0].count, 1);

    let all_cached = cache
        .lookup(&req, &model.id)
        .expect("lookup")
        .expect("cached");
    assert_eq!(all_cached.len(), 3);
}

#[tokio::test]
async fn rejected_suggestion_is_retried_then_dropped() {
    // Request A (index 0) returns empty -> retried twice -> still empty -> SuggestionRejected(0).
    // Request B (indices 1, 2) succeeds normally.
    let engine = StubEngine::new(vec![
        StubResponse::ok(""),
        StubResponse::ok(""),
        StubResponse::ok(""),
        StubResponse::ok("I received your message yesterday."),
        StubResponse::ok("Yesterday, your message arrived."),
    ]);
    let cache = make_cache();
    let service = DefaultAssistService::new(
        Arc::clone(&engine) as Arc<dyn InferenceEngine>,
        Arc::clone(&cache) as Arc<dyn CacheService>,
    )
    .with_model(test_model());

    let req = AssistRequest::new(
        Action::Fix,
        UserText::new("i recieved your message yesterday"),
        None,
    )
    .expect("valid request");

    let (tx, rx) = mpsc::channel(32);
    service.start(req, tx);
    let events = collect_events(rx).await;

    assert!(
        events
            .iter()
            .any(|e| matches!(e, AssistEvent::SuggestionRejected { index: 0 }))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AssistEvent::SuggestionReady { index: 1, .. }))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AssistEvent::SuggestionReady { index: 2, .. }))
    );

    // 1 initial + 2 retries for index 0, plus 1 batch call for Request B = 4 calls.
    assert_eq!(engine.recorded_calls().len(), 4);
}

#[tokio::test]
async fn truncated_is_not_cached() {
    let model = test_model();
    let engine = StubEngine::new(vec![
        StubResponse::truncated("I received your message yesterday."),
        StubResponse::ok("Yesterday, I got your message."),
        StubResponse::ok("Your message arrived yesterday."),
    ]);
    let cache = make_cache();
    let service = DefaultAssistService::new(
        Arc::clone(&engine) as Arc<dyn InferenceEngine>,
        Arc::clone(&cache) as Arc<dyn CacheService>,
    )
    .with_model(model.clone());

    let req = AssistRequest::new(
        Action::Fix,
        UserText::new("i recieved your message yesterday"),
        None,
    )
    .expect("valid request");

    let (tx, rx) = mpsc::channel(32);
    service.start(req.clone(), tx);
    let events = collect_events(rx).await;

    assert!(events.iter().any(|e| matches!(
        e,
        AssistEvent::SuggestionReady {
            index: 0,
            truncated: true,
            ..
        }
    )));

    let cached = cache
        .lookup(&req, &model.id)
        .expect("lookup")
        .expect("non-truncated variants cached");
    assert_eq!(cached.len(), 2);
    assert!(!cached.contains(&"I received your message yesterday.".to_string()));
}

#[derive(Deserialize)]
struct EvalFixtures {
    cases: Vec<EvalCase>,
}

#[derive(Deserialize)]
struct EvalCase {
    id: String,
    group: String,
    input: String,
}

#[tokio::test]
async fn fix_on_non_english_never_calls_engine() {
    let fixtures: EvalFixtures =
        serde_json::from_str(include_str!("../../../fixtures/eval_cases.json"))
            .expect("parse eval_cases.json");
    let n_cases: Vec<EvalCase> = fixtures
        .cases
        .into_iter()
        .filter(|c| c.group == "N")
        .collect();
    assert!(
        !n_cases.is_empty(),
        "expected group N cases in eval_cases.json"
    );

    let engine = StubEngine::new(Vec::new());
    let cache = make_cache();
    let service = DefaultAssistService::new(
        Arc::clone(&engine) as Arc<dyn InferenceEngine>,
        Arc::clone(&cache) as Arc<dyn CacheService>,
    )
    .with_model(test_model())
    .with_quick_fixer(Arc::new(StubQuickFixer(Some("should not run".into()))));

    for case in n_cases {
        let req = AssistRequest::new(Action::Fix, UserText::new(case.input), None)
            .expect("valid request");
        let (tx, rx) = mpsc::channel(16);
        service.start(req, tx);
        let events = collect_events(rx).await;
        assert!(
            events.contains(&AssistEvent::NotEnglish),
            "expected NotEnglish for case {}",
            case.id
        );
        assert!(
            !events.iter().any(|e| matches!(e, AssistEvent::QuickFix(_))),
            "QuickFix must not run for NotEnglish case {}",
            case.id
        );
    }

    assert_eq!(engine.ensure_loaded_count(), 0);
    assert!(engine.recorded_calls().is_empty());
}

#[tokio::test]
async fn quick_fix_is_emitted_before_engine_work() {
    let engine = StubEngine::new(vec![
        StubResponse::ok("I received your message yesterday."),
        StubResponse::ok("Yesterday, I got your message."),
        StubResponse::ok("Your message reached me yesterday."),
    ]);
    let cache = make_cache();
    let service = DefaultAssistService::new(
        Arc::clone(&engine) as Arc<dyn InferenceEngine>,
        Arc::clone(&cache) as Arc<dyn CacheService>,
    )
    .with_model(test_model())
    .with_quick_fixer(Arc::new(StubQuickFixer(Some(
        "I received your message yesterday".to_string(),
    ))));

    let req = AssistRequest::new(
        Action::Fix,
        UserText::new("i recieved your message yesterday"),
        None,
    )
    .expect("valid request");

    let (tx, rx) = mpsc::channel(32);
    service.start(req, tx);
    let events = collect_events(rx).await;

    let qf_pos = events
        .iter()
        .position(|e| matches!(e, AssistEvent::QuickFix(Some(_))))
        .expect("QuickFix event");
    let first_engine_pos = events
        .iter()
        .position(|e| {
            matches!(
                e,
                AssistEvent::Token { .. } | AssistEvent::SuggestionReady { .. }
            )
        })
        .expect("engine event");
    assert!(qf_pos < first_engine_pos);
}

#[tokio::test]
async fn quick_fix_works_without_model() {
    let engine = StubEngine::new(Vec::new());
    let cache = make_cache();
    let service = DefaultAssistService::new(
        Arc::clone(&engine) as Arc<dyn InferenceEngine>,
        Arc::clone(&cache) as Arc<dyn CacheService>,
    )
    .with_quick_fixer(Arc::new(StubQuickFixer(Some(
        "The meeting is definitely at noon".to_string(),
    ))));

    let req = AssistRequest::new(
        Action::Fix,
        UserText::new("the meeting is definately at noon"),
        None,
    )
    .expect("valid request");

    let (tx, rx) = mpsc::channel(16);
    service.start(req, tx);
    let events = collect_events(rx).await;

    assert!(events.contains(&AssistEvent::QuickFix(Some(
        "The meeting is definitely at noon".to_string()
    ))));
    assert!(events.iter().any(|e| matches!(e, AssistEvent::Error(_))));
    assert_eq!(engine.ensure_loaded_count(), 0);
}

#[tokio::test]
async fn fix_variants_use_rewrite_prefix_with_variant_instruction() {
    let engine = StubEngine::new(vec![
        StubResponse::ok("I received your message yesterday."),
        StubResponse::ok("Yesterday, I got your message."),
        StubResponse::ok("Your message reached me yesterday."),
    ]);
    let cache = make_cache();
    let service = DefaultAssistService::new(
        Arc::clone(&engine) as Arc<dyn InferenceEngine>,
        Arc::clone(&cache) as Arc<dyn CacheService>,
    )
    .with_model(test_model());

    let req = AssistRequest::new(
        Action::Fix,
        UserText::new("i recieved your message yesterday"),
        None,
    )
    .expect("valid request");

    let (tx, rx) = mpsc::channel(32);
    service.start(req, tx);
    let _events = collect_events(rx).await;

    let calls = engine.recorded_calls();
    assert_eq!(calls.len(), 2);

    assert_eq!(calls[0].action, PromptAction::Fix);
    assert_eq!(calls[0].start_index, 0);
    assert_eq!(calls[0].count, 1);
    assert!(calls[0].sampling.greedy_first);

    assert_eq!(calls[1].action, PromptAction::Rewrite);
    assert_eq!(calls[1].start_index, 1);
    assert_eq!(calls[1].count, 2);
    assert!(!calls[1].sampling.greedy_first);
    assert!(calls[1].segments.iter().any(|seg| {
        !seg.special
            && seg
                .s
                .contains(&format!("Instruction: {FIX_VARIANT_INSTRUCTION}"))
    }));
}

#[tokio::test]
async fn instruction_cancels_running_fix() {
    let engine = StubEngine::with_paused_first(vec![
        StubResponse::ok("Hello, could you share the report?"),
        StubResponse::ok("Could you please send the report?"),
        StubResponse::ok("Please share the report when convenient."),
    ]);
    let cache = make_cache();
    let service = DefaultAssistService::new(
        Arc::clone(&engine) as Arc<dyn InferenceEngine>,
        Arc::clone(&cache) as Arc<dyn CacheService>,
    )
    .with_model(test_model());

    let fix_req = AssistRequest::new(
        Action::Fix,
        UserText::new("hey can u send me the report"),
        None,
    )
    .expect("valid fix");
    let rewrite_req = AssistRequest::new(
        Action::Rewrite,
        UserText::new("hey can u send me the report"),
        Some(UserText::new("make it formal")),
    )
    .expect("valid rewrite");

    let (tx_fix, rx_fix) = mpsc::channel(32);
    service.start(fix_req, tx_fix);
    engine.first_started.notified().await;

    let (tx_rw, rx_rw) = mpsc::channel(32);
    service.start(rewrite_req, tx_rw);

    let (fix_events, rw_events) = tokio::join!(collect_events(rx_fix), collect_events(rx_rw));
    assert!(!engine.cancelled_ids().is_empty());
    assert!(
        !fix_events
            .iter()
            .any(|e| matches!(e, AssistEvent::SuggestionReady { .. }))
    );
    assert!(
        rw_events
            .iter()
            .any(|e| matches!(e, AssistEvent::SuggestionReady { index: 0, .. }))
    );
}

#[tokio::test]
async fn input_over_llm_limit_gets_quick_fix_only() {
    let engine = StubEngine::new(Vec::new());
    let cache = make_cache();
    let service = DefaultAssistService::new(
        Arc::clone(&engine) as Arc<dyn InferenceEngine>,
        Arc::clone(&cache) as Arc<dyn CacheService>,
    )
    .with_model(test_model())
    .with_quick_fixer(Arc::new(StubQuickFixer(Some(
        "Quick fixed long text".to_string(),
    ))));

    // Build an English input longer than LLM_MAX_INPUT_CHARS (1500) but <= MAX_INPUT_CHARS (2000).
    let mut long_text = String::new();
    while long_text.chars().count() <= LLM_MAX_INPUT_CHARS {
        long_text.push_str("the meeting is at noon ");
    }
    let long_text: String = long_text.chars().take(LLM_MAX_INPUT_CHARS + 10).collect();

    let req = AssistRequest::new(Action::Fix, UserText::new(long_text), None)
        .expect("valid within MAX_INPUT_CHARS");

    let (tx, rx) = mpsc::channel(16);
    service.start(req, tx);
    let events = collect_events(rx).await;

    assert!(events.contains(&AssistEvent::QuickFix(Some(
        "Quick fixed long text".to_string()
    ))));
    assert!(events.iter().any(|e| matches!(e, AssistEvent::Error(_))));
    assert_eq!(engine.ensure_loaded_count(), 0);
    assert!(engine.recorded_calls().is_empty());
}

#[tokio::test]
async fn more_continues_from_cached_count_and_caps_at_10() {
    let model = test_model();
    let cache = make_cache();
    let req = AssistRequest::new(
        Action::Fix,
        UserText::new("i recieved your message yesterday"),
        None,
    )
    .expect("valid request");

    // Seed 4 cached suggestions (indices 0..4).
    for text in [
        "I received your message yesterday.",
        "Yesterday, I got your message.",
        "Your message reached me yesterday.",
        "I got your message yesterday.",
    ] {
        cache
            .add_suggestion(&req, &model.id, text)
            .expect("seed cache");
    }

    let engine = StubEngine::new(vec![
        // Remaining 2 for more(current_count = 3) -> indices 4, 5.
        StubResponse::ok("Your note arrived yesterday."),
        StubResponse::ok("I received your note yesterday."),
        // Next 3 for more(current_count = 6) -> indices 6, 7, 8.
        StubResponse::ok("Yesterday I received your note."),
        StubResponse::ok("Your message came in yesterday."),
        StubResponse::ok("I got your note yesterday."),
        // Final 1 for more(current_count = 9) -> index 9 (capped at 10).
        StubResponse::ok("Yesterday your message arrived."),
    ]);

    let service = DefaultAssistService::new(
        Arc::clone(&engine) as Arc<dyn InferenceEngine>,
        Arc::clone(&cache) as Arc<dyn CacheService>,
    )
    .with_model(model.clone());

    // 1. current_count = 3 with 4 cached -> emits 1 cached (index 3), generates 2 (indices 4, 5).
    let (tx1, rx1) = mpsc::channel(32);
    service.more(req.clone(), 3, tx1);
    let events1 = collect_events(rx1).await;
    assert!(events1.iter().any(|e| matches!(
        e,
        AssistEvent::FromCache(items) if items == &vec!["I got your message yesterday.".to_string()]
    )));
    assert!(
        events1
            .iter()
            .any(|e| matches!(e, AssistEvent::SuggestionReady { index: 4, .. }))
    );
    assert!(
        events1
            .iter()
            .any(|e| matches!(e, AssistEvent::SuggestionReady { index: 5, .. }))
    );

    let calls1 = engine.recorded_calls();
    assert_eq!(calls1.len(), 1);
    assert_eq!(calls1[0].action, PromptAction::Rewrite);
    assert_eq!(calls1[0].start_index, 4);
    assert_eq!(calls1[0].count, 2);
    assert!(!calls1[0].sampling.greedy_first);
    assert!(calls1[0].segments.iter().any(|seg| {
        !seg.special
            && seg
                .s
                .contains(&format!("Instruction: {FIX_VARIANT_INSTRUCTION}"))
    }));

    // 2. current_count = 6 -> generates 3 (indices 6, 7, 8).
    let (tx2, rx2) = mpsc::channel(32);
    service.more(req.clone(), 6, tx2);
    let events2 = collect_events(rx2).await;
    assert!(
        !events2
            .iter()
            .any(|e| matches!(e, AssistEvent::FromCache(_)))
    );
    for idx in 6..=8 {
        assert!(
            events2
                .iter()
                .any(|e| matches!(e, AssistEvent::SuggestionReady { index, .. } if *index == idx))
        );
    }

    let calls2 = engine.recorded_calls();
    assert_eq!(calls2.len(), 2);
    assert_eq!(calls2[1].action, PromptAction::Rewrite);
    assert_eq!(calls2[1].start_index, 6);
    assert_eq!(calls2[1].count, 3);

    // 3. current_count = 9 -> capped at MAX_SUGGESTIONS (10), generates only 1 (index 9).
    let (tx3, rx3) = mpsc::channel(32);
    service.more(req.clone(), 9, tx3);
    let events3 = collect_events(rx3).await;
    assert!(
        events3
            .iter()
            .any(|e| matches!(e, AssistEvent::SuggestionReady { index: 9, .. }))
    );
    assert!(
        !events3
            .iter()
            .any(|e| matches!(e, AssistEvent::SuggestionReady { index: 10, .. }))
    );

    let calls3 = engine.recorded_calls();
    assert_eq!(calls3.len(), 3);
    assert_eq!(calls3[2].action, PromptAction::Rewrite);
    assert_eq!(calls3[2].start_index, 9);
    assert_eq!(calls3[2].count, 1);

    // 4. current_count = 10 -> emits Finished immediately without touching engine.
    let (tx4, rx4) = mpsc::channel(16);
    service.more(req.clone(), 10, tx4);
    let events4 = collect_events(rx4).await;
    assert!(events4.contains(&AssistEvent::Finished));
    assert!(!events4.iter().any(|e| matches!(
        e,
        AssistEvent::SuggestionReady { .. } | AssistEvent::Token { .. }
    )));
    assert_eq!(engine.ensure_loaded_count(), 3);
    assert_eq!(engine.recorded_calls().len(), 3);

    let all_cached = cache
        .lookup(&req, &model.id)
        .expect("lookup")
        .expect("all 10 cached");
    assert_eq!(all_cached.len(), 10);
}

#[tokio::test]
async fn low_ram_refuses_load_with_message() {
    let engine = StubEngine::new(vec![StubResponse::ok("unused")]);
    let cache = make_cache();
    let mut model = test_model();
    model.ram_required_mb = 1200;

    let service = DefaultAssistService::new(
        Arc::clone(&engine) as Arc<dyn InferenceEngine>,
        Arc::clone(&cache) as Arc<dyn CacheService>,
    )
    .with_model(model)
    .with_hardware_probe(Arc::new(StubHardwareProbe(512)), PathBuf::new());

    let (tx, rx) = mpsc::channel(16);
    let req =
        AssistRequest::new(Action::Fix, UserText::new("She fix it."), None).expect("valid request");
    service.start(req, tx);

    let events = collect_events(rx).await;
    assert_eq!(engine.ensure_loaded_count(), 0);
    assert!(events.contains(&AssistEvent::Finished));

    let err_msg = events
        .iter()
        .find_map(|e| match e {
            AssistEvent::Error(msg) => Some(msg.as_str()),
            _ => None,
        })
        .expect("expected low-RAM error event");
    assert!(err_msg.contains("RAM"), "unexpected error: {err_msg}");
    assert!(
        err_msg.contains("512 MB available") && err_msg.contains("1200 MB required"),
        "unexpected error: {err_msg}"
    );
}

// characterization: changes in Phase 3
#[tokio::test]
async fn characterization_d4_700_char_field_fails_in_assist() {
    let engine = StubEngine::new(vec![StubResponse::ok("unused")]);
    let cache = make_cache();
    let service = DefaultAssistService::new(
        Arc::clone(&engine) as Arc<dyn InferenceEngine>,
        Arc::clone(&cache) as Arc<dyn CacheService>,
    )
    .with_model(test_model());

    // 700 chars is within MAX_AUTO_TEXT_CHARS (4,000) but exceeds LLM_MAX_INPUT_CHARS (600).
    let long_text = "This is a short sentence. ".repeat(28);
    assert!(long_text.chars().count() > LLM_MAX_INPUT_CHARS);

    let (tx, rx) = mpsc::channel(16);
    let req = AssistRequest::new(Action::Fix, UserText::new(long_text), None)
        .expect("within MAX_INPUT_CHARS");
    service.start(req, tx);

    let events = collect_events(rx).await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AssistEvent::Error(m) if m.contains("too long"))),
        "expected LLM_MAX_INPUT_CHARS error, got {events:?}"
    );
}

#[test]
fn cancel_kills_slow_child_process_promptly() {
    use handcraft_core::inference::api_client::run_command_with_cancel;
    use std::process::Command;
    use std::time::{Duration, Instant};

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_hc-fake-worker"));
    cmd.env("HC_FAKE_WORKER_SCRIPT", r#"[{"op":"sleep","ms":10000}]"#);

    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_thread = Arc::clone(&cancel);
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(80));
        cancel_thread.store(true, Ordering::Release);
    });

    let started = Instant::now();
    let res = run_command_with_cancel(cmd, b"", Some(&cancel));
    assert!(res.is_err());
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "child was not killed promptly: {:?}",
        started.elapsed()
    );
}
