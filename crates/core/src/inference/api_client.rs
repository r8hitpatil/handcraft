//! Third-party API inference connector and switchable local/API engine.
//!
//! When connected to an API provider, [`SwitchableEngine::connect_api`] unloads
//! the local `llama.cpp` worker so the ~700 MB GGUF model is freed from RAM.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::mpsc;
use zeroize::Zeroizing;

use crate::BoxFuture;
use crate::prompt::PromptAction;

use super::engine::{
    BenchRequest, BenchResult, EngineStatus, GenerateRequest, InferenceEngine, InferenceEvent,
    LoadInfo, ModelConfig, RuntimeParams,
};
use super::error::{ApiFailure, InferenceError};
use super::protocol::TextSegment;

/// Supported third-party LLM API providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiProvider {
    /// Google Gemini (`generativelanguage.googleapis.com`).
    Gemini,
    /// DeepSeek (`api.deepseek.com`).
    DeepSeek,
    /// OpenAI / OpenModel-compatible (`api.openai.com`).
    OpenAi,
    /// Anthropic Claude (`api.anthropic.com`).
    Claude,
    /// NVIDIA Nemotron (`integrate.api.nvidia.com`).
    Nemotron,
    /// xAI Grok (`api.x.ai`).
    Grok,
    /// Custom OpenAI-compatible endpoint (e.g. OpenRouter, freemodel.in).
    Custom,
}

impl ApiProvider {
    /// Every provider, in the order shown in the settings drop-down.
    pub const ALL: [ApiProvider; 7] = [
        Self::Gemini,
        Self::DeepSeek,
        Self::OpenAi,
        Self::Claude,
        Self::Nemotron,
        Self::Grok,
        Self::Custom,
    ];

    /// Stable identifier used in settings and the secret vault.
    pub fn id(self) -> &'static str {
        match self {
            Self::Gemini => "gemini",
            Self::DeepSeek => "deepseek",
            Self::OpenAi => "openai",
            Self::Claude => "claude",
            Self::Nemotron => "nemotron",
            Self::Grok => "grok",
            Self::Custom => "custom",
        }
    }

    /// Parses a stable identifier written by [`ApiProvider::id`].
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.id() == id)
    }

    /// Returns the provider at `index` of [`ApiProvider::ALL`] (settings drop-down order).
    pub fn from_index(index: i32) -> Self {
        usize::try_from(index)
            .ok()
            .and_then(|i| Self::ALL.get(i).copied())
            .unwrap_or(Self::Custom)
    }

    /// Legacy fallback model name for settings saved by older versions (empty stored model).
    ///
    /// Never offered to the user as a choice; new configurations must supply an explicit model.
    pub fn default_model(self) -> &'static str {
        match self {
            Self::Gemini => "gemini-2.5-flash",
            Self::DeepSeek => "deepseek-chat",
            Self::OpenAi => "gpt-4o-mini",
            Self::Claude => "claude-3-5-haiku-latest",
            Self::Nemotron => "nvidia/llama-3.1-nemotron-70b-instruct",
            Self::Grok => "grok-2-latest",
            Self::Custom => "gpt-4o-mini",
        }
    }

    /// Human-readable provider label.
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Gemini => "Gemini",
            Self::DeepSeek => "DeepSeek",
            Self::OpenAi => "OpenAI",
            Self::Claude => "Claude",
            Self::Nemotron => "Nemotron",
            Self::Grok => "Grok",
            Self::Custom => "Custom",
        }
    }
}

/// Hook that adjusts the `curl` child process (for example to hide its console window).
pub type CommandHook = Arc<dyn Fn(&mut Command) + Send + Sync>;

/// Configuration for [`ApiInferenceEngine`].
///
/// The API key is stored in [`Zeroizing`] and redacted in [`std::fmt::Debug`].
#[derive(Clone)]
pub struct ApiConfig {
    /// Target API provider.
    pub provider: ApiProvider,
    /// Secret API key (zeroized on drop, never logged).
    pub api_key: Zeroizing<String>,
    /// Model identifier for the chosen provider.
    pub model: String,
    /// Optional custom OpenAI-compatible base URL (for [`ApiProvider::Custom`]).
    pub base_url: Option<String>,
    /// Optional hook applied to the spawned `curl` process.
    pub command_hook: Option<CommandHook>,
}

impl std::fmt::Debug for ApiConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiConfig")
            .field("provider", &self.provider)
            .field("api_key", &"[REDACTED]")
            .field("model", &self.model)
            .finish()
    }
}

/// Maximum allowed length (in bytes) of a normalized model name.
const MAX_MODEL_NAME_LEN: usize = 128;

/// Cleans and validates a user-entered model name.
///
/// Strips invisible characters (zero-width characters, BOM, non-breaking spaces),
/// trims whitespace, unwraps one pair of surrounding quotes or backticks, and for
/// [`ApiProvider::Gemini`] strips a leading `models/` resource prefix. Preserves
/// original letter case and rejects whitespace, control characters, `..`,
/// over-length names, and any character outside `[A-Za-z0-9._-:/@+]`.
pub fn normalize_model_name(provider: ApiProvider, raw: &str) -> Result<String, &'static str> {
    let cleaned: String = raw
        .chars()
        .filter(|&c| {
            !matches!(
                c,
                '\u{200B}'
                    | '\u{200C}'
                    | '\u{200D}'
                    | '\u{2060}'
                    | '\u{FEFF}'
                    | '\u{00A0}'
                    | '\u{202F}'
                    | '\u{2007}'
            )
        })
        .collect();
    let mut s = cleaned.trim();

    if let Some(inner) = strip_surrounding_pair(s) {
        s = inner.trim();
    }

    if provider == ApiProvider::Gemini
        && let Some(rest) = s.strip_prefix("models/")
    {
        s = rest;
    }

    if s.is_empty() {
        return Err("Enter the model name.");
    }
    if s.len() > MAX_MODEL_NAME_LEN {
        return Err("Model name is too long (max 128 characters).");
    }
    if s.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("Model name cannot contain spaces or control characters.");
    }
    if s.contains("..") {
        return Err("Model name cannot contain '..'.");
    }
    if !s.bytes().all(|b| {
        b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':' | b'/' | b'@' | b'+')
    }) {
        return Err("Model name contains invalid characters.");
    }

    Ok(s.to_string())
}

fn strip_surrounding_pair(s: &str) -> Option<&str> {
    for quote in ['"', '\'', '`'] {
        if let Some(rest) = s.strip_prefix(quote).and_then(|r| r.strip_suffix(quote)) {
            return Some(rest);
        }
    }
    None
}

impl ApiConfig {
    /// Creates a new [`ApiConfig`], falling back to [`ApiProvider::default_model`]
    /// only when `model` is empty (for settings saved by older versions).
    pub fn new(
        provider: ApiProvider,
        api_key: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        let model = model.into();
        let model = if model.trim().is_empty() {
            provider.default_model().to_string()
        } else {
            model
        };
        Self {
            provider,
            api_key: Zeroizing::new(api_key.into()),
            model,
            base_url: None,
            command_hook: None,
        }
    }

    /// Applies `hook` to every spawned `curl` process.
    pub fn with_command_hook(mut self, hook: CommandHook) -> Self {
        self.command_hook = Some(hook);
        self
    }

    /// Sets a custom OpenAI-compatible base URL (e.g. `https://openrouter.ai/api/v1`).
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        let u = base_url.into();
        if !u.trim().is_empty() {
            self.base_url = Some(u.trim().trim_end_matches('/').to_string());
        }
        self
    }
}

/// Atomic counters for third-party API requests (counts and lengths only; never text or keys).
#[derive(Debug, Default)]
pub struct ApiUsage {
    requests_started: AtomicU64,
    requests_completed: AtomicU64,
    requests_cancelled: AtomicU64,
    chars_in: AtomicU64,
    chars_out: AtomicU64,
}

/// Point-in-time snapshot of [`ApiUsage`] counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ApiUsageSnapshot {
    /// Total requests sent to `curl`.
    pub requests_started: u64,
    /// Total requests that completed with a parsed response.
    pub requests_completed: u64,
    /// Total requests cancelled before completion.
    pub requests_cancelled: u64,
    /// Total characters sent to the provider (prompt + user text).
    pub chars_in: u64,
    /// Total characters received from the provider.
    pub chars_out: u64,
}

impl ApiUsage {
    /// Creates zeroed API usage counters.
    pub fn new() -> Self {
        Self::default()
    }

    /// Records the start of a request reaching `curl`.
    pub fn record_start(&self, chars_in: usize) {
        self.requests_started.fetch_add(1, Ordering::Relaxed);
        self.chars_in.fetch_add(
            u64::try_from(chars_in).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
    }

    /// Records a completed response.
    pub fn record_complete(&self, chars_out: usize) {
        self.requests_completed.fetch_add(1, Ordering::Relaxed);
        self.chars_out.fetch_add(
            u64::try_from(chars_out).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
    }

    /// Records a cancelled request.
    pub fn record_cancel(&self) {
        self.requests_cancelled.fetch_add(1, Ordering::Relaxed);
    }

    /// Returns a point-in-time snapshot of all counters.
    pub fn snapshot(&self) -> ApiUsageSnapshot {
        ApiUsageSnapshot {
            requests_started: self.requests_started.load(Ordering::Relaxed),
            requests_completed: self.requests_completed.load(Ordering::Relaxed),
            requests_cancelled: self.requests_cancelled.load(Ordering::Relaxed),
            chars_in: self.chars_in.load(Ordering::Relaxed),
            chars_out: self.chars_out.load(Ordering::Relaxed),
        }
    }
}

/// [`InferenceEngine`] backed by a third-party HTTPS API via `curl` subprocesses
/// (keeps zero HTTP crates in the dependency tree).
pub struct ApiInferenceEngine {
    config: ApiConfig,
    usage: Arc<ApiUsage>,
    cancels: Arc<Mutex<HashMap<u64, Arc<AtomicBool>>>>,
}

impl ApiInferenceEngine {
    /// Creates a new API engine.
    pub fn new(config: ApiConfig) -> Self {
        Self {
            config,
            usage: Arc::new(ApiUsage::new()),
            cancels: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Creates a new API engine sharing an existing [`ApiUsage`] counter set.
    pub fn with_usage(config: ApiConfig, usage: Arc<ApiUsage>) -> Self {
        Self {
            config,
            usage,
            cancels: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Returns a snapshot of API usage counters for this engine.
    pub fn usage(&self) -> ApiUsageSnapshot {
        self.usage.snapshot()
    }

    /// Sends a minimal test prompt to verify the API key and endpoint.
    pub async fn test_connection(&self) -> Result<String, InferenceError> {
        self.call_chat("Reply with OK.", "ping", 16).await
    }

    /// Asks the connected API model to recommend the best low-RAM local GGUF model
    /// from `catalog_summary` for the given `hardware_summary`.
    pub async fn recommend_local_model(
        &self,
        hardware_summary: &str,
        catalog_summary: &str,
    ) -> Result<String, InferenceError> {
        let system = "You are a hardware-aware local LLM advisor. Given PC specs and a model catalog, \
                      recommend the single best local GGUF model for low RAM usage and explain why in 2 short sentences.";
        let user =
            format!("PC Hardware:\n{hardware_summary}\n\nAvailable Catalog:\n{catalog_summary}");
        self.call_chat(system, &user, 256).await
    }

    async fn call_chat(
        &self,
        system: &str,
        user: &str,
        max_tokens: u32,
    ) -> Result<String, InferenceError> {
        self.call_chat_cancellable(system, user, max_tokens, None)
            .await
    }

    async fn call_chat_cancellable(
        &self,
        system: &str,
        user: &str,
        max_tokens: u32,
        cancel: Option<Arc<AtomicBool>>,
    ) -> Result<String, InferenceError> {
        let config = self.config.clone();
        let system = system.to_string();
        let user = user.to_string();
        let usage = Arc::clone(&self.usage);
        let chars_in = system.chars().count() + user.chars().count();
        let started = Instant::now();

        let res = tokio::task::spawn_blocking(move || {
            usage.record_start(chars_in);
            let out = send_provider_request(&config, &system, &user, max_tokens, cancel.as_deref());
            match &out {
                Ok(text) => usage.record_complete(text.chars().count()),
                Err(_) if cancel.as_deref().is_some_and(|c| c.load(Ordering::Acquire)) => {
                    usage.record_cancel();
                }
                Err(_) => {}
            }
            out
        })
        .await
        .map_err(|e| InferenceError::WorkerCrashed(format!("API task join error: {e}")))?;

        let network_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let chars_out = res.as_ref().map_or(0, |t| t.chars().count());
        tracing::info!(
            network_ms,
            chars_in,
            chars_out,
            ok = res.is_ok(),
            "api: request"
        );
        res
    }
}

struct CancelEntryGuard {
    cancels: Arc<Mutex<HashMap<u64, Arc<AtomicBool>>>>,
    request_id: u64,
}

impl Drop for CancelEntryGuard {
    fn drop(&mut self) {
        let mut guard = match self.cancels.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        guard.remove(&self.request_id);
    }
}

impl InferenceEngine for ApiInferenceEngine {
    fn ensure_loaded<'a>(
        &'a self,
        _model: &'a ModelConfig,
        _params: RuntimeParams,
    ) -> BoxFuture<'a, Result<LoadInfo, InferenceError>> {
        Box::pin(async {
            Ok(LoadInfo {
                load_ms: 0,
                n_ctx_train: 8192,
                peak_rss_bytes: 0,
                already_loaded: true,
            })
        })
    }

    fn generate<'a>(
        &'a self,
        req: GenerateRequest,
        events: mpsc::Sender<InferenceEvent>,
    ) -> BoxFuture<'a, Result<(), InferenceError>> {
        Box::pin(async move {
            let (system, user) = format_prompt(&req.action, &req.segments);
            let started = Instant::now();
            let cancel_flag = Arc::new(AtomicBool::new(false));
            {
                let mut guard = match self.cancels.lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                guard.insert(req.id, Arc::clone(&cancel_flag));
            }
            let _guard = CancelEntryGuard {
                cancels: Arc::clone(&self.cancels),
                request_id: req.id,
            };
            let res = self
                .call_chat_cancellable(
                    &system,
                    &user,
                    req.max_tokens,
                    Some(Arc::clone(&cancel_flag)),
                )
                .await;
            let text = match res {
                Ok(t) => t,
                Err(_) if cancel_flag.load(Ordering::Acquire) => {
                    let _ = events
                        .send(InferenceEvent::Cancelled { request_id: req.id })
                        .await;
                    return Ok(());
                }
                Err(e) => return Err(e),
            };
            let ms = u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX);
            let tokens = u32::try_from(text.split_whitespace().count()).unwrap_or(0);

            let _ = events
                .send(InferenceEvent::Done {
                    request_id: req.id,
                    index: req.start_index,
                    text,
                    tokens,
                    ms,
                    truncated: false,
                })
                .await;
            Ok(())
        })
    }

    fn cancel(&self, request_id: u64) {
        let guard = match self.cancels.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if let Some(flag) = guard.get(&request_id) {
            flag.store(true, Ordering::Release);
        }
    }

    fn unload(&self) -> BoxFuture<'_, Result<(), InferenceError>> {
        Box::pin(async { Ok(()) })
    }

    fn bench(&self, _req: BenchRequest) -> BoxFuture<'_, Result<BenchResult, InferenceError>> {
        Box::pin(async {
            Ok(BenchResult {
                prefill_tokens: 0,
                prefill_ms: 0,
                decode_tokens: 0,
                decode_ms: 0,
                peak_rss_bytes: 0,
            })
        })
    }

    fn status(&self) -> EngineStatus {
        EngineStatus::Ready {
            model_id: format!(
                "{}:{}",
                self.config.provider.display_name(),
                self.config.model
            ),
        }
    }
}

/// Wraps a local [`InferenceEngine`] and an optional [`ApiInferenceEngine`].
///
/// Connecting an API unloads the local worker so RAM drops from ~700 MB to a few MBs.
pub struct SwitchableEngine {
    local: Arc<dyn InferenceEngine>,
    api: RwLock<Option<Arc<ApiInferenceEngine>>>,
    usage: Arc<ApiUsage>,
}

impl SwitchableEngine {
    /// Creates a new [`SwitchableEngine`] starting in local mode.
    pub fn new(local: Arc<dyn InferenceEngine>) -> Self {
        Self {
            local,
            api: RwLock::new(None),
            usage: Arc::new(ApiUsage::new()),
        }
    }

    /// Connects a third-party API provider and unloads the local model to free RAM.
    pub async fn connect_api(&self, config: ApiConfig) -> Result<(), InferenceError> {
        let engine = Arc::new(ApiInferenceEngine::with_usage(
            config,
            Arc::clone(&self.usage),
        ));
        if let Ok(mut guard) = self.api.write() {
            *guard = Some(engine);
        }
        self.local.unload().await
    }

    /// Returns a snapshot of session-wide API usage counters.
    pub fn api_usage(&self) -> ApiUsageSnapshot {
        self.usage.snapshot()
    }

    /// Disconnects the API provider and returns to local-model mode.
    pub fn disconnect_api(&self) {
        if let Ok(mut guard) = self.api.write() {
            *guard = None;
        }
    }

    /// Returns the active API engine if connected.
    pub fn active_api(&self) -> Option<Arc<ApiInferenceEngine>> {
        self.api.read().ok().and_then(|g| g.clone())
    }

    fn active(&self) -> Arc<dyn InferenceEngine> {
        if let Some(api) = self.active_api() {
            api
        } else {
            Arc::clone(&self.local)
        }
    }
}

impl InferenceEngine for SwitchableEngine {
    fn ensure_loaded<'a>(
        &'a self,
        model: &'a ModelConfig,
        params: RuntimeParams,
    ) -> BoxFuture<'a, Result<LoadInfo, InferenceError>> {
        let engine = self.active();
        Box::pin(async move { engine.ensure_loaded(model, params).await })
    }

    fn generate<'a>(
        &'a self,
        req: GenerateRequest,
        events: mpsc::Sender<InferenceEvent>,
    ) -> BoxFuture<'a, Result<(), InferenceError>> {
        let engine = self.active();
        Box::pin(async move { engine.generate(req, events).await })
    }

    fn cancel(&self, request_id: u64) {
        self.active().cancel(request_id);
    }

    fn unload(&self) -> BoxFuture<'_, Result<(), InferenceError>> {
        let engine = self.active();
        Box::pin(async move { engine.unload().await })
    }

    fn unload_if_idle(&self) -> BoxFuture<'_, bool> {
        let engine = self.active();
        Box::pin(async move { engine.unload_if_idle().await })
    }

    fn bench(&self, req: BenchRequest) -> BoxFuture<'_, Result<BenchResult, InferenceError>> {
        let engine = self.active();
        Box::pin(async move { engine.bench(req).await })
    }

    fn status(&self) -> EngineStatus {
        self.active().status()
    }
}

fn format_prompt(action: &PromptAction, segments: &[TextSegment]) -> (String, String) {
    let text: String = segments
        .iter()
        .filter(|s| !s.special)
        .map(|s| s.s.as_str())
        .collect::<Vec<_>>()
        .join(" ");

    let system = match action {
        PromptAction::Fix => {
            "You are a spelling and grammar corrector.\n\
             Correct typos, spelling, grammar, capitalization and punctuation in the user's text.\n\
             Rules:\n\
             - Keep the author's words, meaning, tone and language. Do NOT rephrase, shorten, expand, or reorder.\n\
             - Keep all line breaks, list markers, emojis, URLs, emails, @mentions, #tags, code and numbers exactly as written.\n\
             - If the text is already correct, return it unchanged.\n\
             - Output ONLY the corrected text. No quotes, no explanations, no preface."
        }
        PromptAction::Rewrite => {
            "Rewrite the user's text according to the instruction provided. \
             Return only the rewritten text."
        }
        PromptAction::ImprovePrompt => {
            "Improve this prompt to be clearer, more specific, and more effective for an LLM. \
             Return only the improved prompt."
        }
    };
    (system.to_string(), text)
}

fn supports_temperature(model: &str) -> bool {
    let m = model.trim().to_ascii_lowercase();
    !m.starts_with("o1") && !m.starts_with("o3") && !m.starts_with("o4") && !m.starts_with("gpt-5")
}

fn send_provider_request(
    config: &ApiConfig,
    system: &str,
    user: &str,
    max_tokens: u32,
    cancel: Option<&AtomicBool>,
) -> Result<String, InferenceError> {
    let key = config.api_key.as_str();
    let (url, headers, body) = match config.provider {
        ApiProvider::Gemini => {
            let url = format!(
                "https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent",
                config.model
            );
            let body = json!({
                "systemInstruction": { "parts": [{ "text": system }] },
                "contents": [{ "parts": [{ "text": user }] }],
                "generationConfig": gemini_generation_config(&config.model, max_tokens)
            });
            (url, vec![("x-goog-api-key", key.to_string())], body)
        }
        ApiProvider::Claude => {
            let body = json!({
                "model": config.model,
                "max_tokens": max_tokens,
                "temperature": 0,
                "system": system,
                "messages": [{ "role": "user", "content": user }]
            });
            (
                "https://api.anthropic.com/v1/messages".to_string(),
                vec![
                    ("x-api-key", key.to_string()),
                    ("anthropic-version", "2023-06-01".to_string()),
                ],
                body,
            )
        }
        ApiProvider::DeepSeek
        | ApiProvider::OpenAi
        | ApiProvider::Nemotron
        | ApiProvider::Grok
        | ApiProvider::Custom => {
            let url = match config.provider {
                ApiProvider::DeepSeek => "https://api.deepseek.com/chat/completions".to_string(),
                ApiProvider::OpenAi => "https://api.openai.com/v1/chat/completions".to_string(),
                ApiProvider::Nemotron => {
                    "https://integrate.api.nvidia.com/v1/chat/completions".to_string()
                }
                ApiProvider::Grok => "https://api.x.ai/v1/chat/completions".to_string(),
                ApiProvider::Custom => {
                    let base = config.base_url.as_deref().unwrap_or("");
                    if base.ends_with("/chat/completions") {
                        base.to_string()
                    } else {
                        format!("{}/chat/completions", base.trim_end_matches('/'))
                    }
                }
                _ => unreachable!(),
            };
            let mut body = json!({
                "model": config.model,
                "max_tokens": max_tokens,
                "stream": false,
                "messages": [
                    { "role": "system", "content": system },
                    { "role": "user", "content": user }
                ]
            });
            if supports_temperature(&config.model)
                && let Some(obj) = body.as_object_mut()
            {
                obj.insert("temperature".to_string(), json!(0));
            }
            (url, vec![("Authorization", format!("Bearer {key}"))], body)
        }
    };

    let resp_json = post_json_curl(config.command_hook.as_ref(), &url, &headers, &body, cancel)?;
    extract_text(config.provider, &resp_json)
}

/// A fully prepared `curl` invocation. Everything sensitive travels on stdin so that
/// neither the API key nor the user's text ever appears in the process command line.
struct CurlInvocation {
    args: Vec<String>,
    stdin: Zeroizing<Vec<u8>>,
}

/// Escapes a value for use inside a double-quoted curl config string.
fn curl_config_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out
}

/// Accepts `https://` endpoints, and plain `http://` only for this PC (for local servers).
fn validate_endpoint(url: &str) -> Result<(), InferenceError> {
    let lower = url.trim().to_ascii_lowercase();
    if lower.starts_with("https://") {
        return Ok(());
    }
    if let Some(rest) = lower.strip_prefix("http://") {
        let host = rest.split(['/', '?', '#']).next().unwrap_or("");
        let host = host.rsplit('@').next().unwrap_or(host);
        let host_only = if let Some(v6) = host.strip_prefix('[') {
            v6.split(']').next().unwrap_or("")
        } else {
            host.split(':').next().unwrap_or("")
        };
        if matches!(host_only, "localhost" | "127.0.0.1" | "::1") {
            return Ok(());
        }
    }
    Err(InferenceError::Api(ApiFailure::InsecureUrl))
}

/// Builds the curl command line and the stdin config for one request.
fn build_curl_invocation(
    url: &str,
    headers: &[(&str, String)],
    body: &Value,
) -> Result<CurlInvocation, InferenceError> {
    validate_endpoint(url)?;
    let payload = serde_json::to_string(body)
        .map_err(|e| InferenceError::Protocol(format!("JSON encode error: {e}")))?;

    let mut cfg = String::new();
    cfg.push_str("silent\nshow-error\n");
    // Only options every curl build understands: the Windows system curl has no HTTP/2.
    cfg.push_str("connect-timeout = 8\nmax-time = 60\n");
    if url.trim().to_ascii_lowercase().starts_with("https://") {
        cfg.push_str("proto = \"=https\"\nproto-redir = \"=https\"\n");
    }
    cfg.push_str(&format!("url = \"{}\"\n", curl_config_escape(url.trim())));
    cfg.push_str("request = \"POST\"\n");
    cfg.push_str("header = \"Content-Type: application/json\"\n");
    for (name, value) in headers {
        cfg.push_str(&format!(
            "header = \"{}\"\n",
            curl_config_escape(&format!("{name}: {value}"))
        ));
    }
    cfg.push_str(&format!(
        "data-binary = \"{}\"\n",
        curl_config_escape(&payload)
    ));
    cfg.push_str("write-out = \"\\n%{http_code}\"\n");

    Ok(CurlInvocation {
        args: vec!["--config".to_string(), "-".to_string()],
        stdin: Zeroizing::new(cfg.into_bytes()),
    })
}

/// Runs a spawned process with piped stdin/stdout/stderr, polling `cancel` every ~25 ms
/// and killing the child if cancelled.
pub fn run_command_with_cancel(
    mut cmd: Command,
    stdin_bytes: &[u8],
    cancel: Option<&AtomicBool>,
) -> Result<(std::process::ExitStatus, Vec<u8>, Vec<u8>), InferenceError> {
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(stdin_bytes)?;
    }

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let out_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut out) = stdout_pipe {
            let _ = out.read_to_end(&mut buf);
        }
        buf
    });
    let err_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut err) = stderr_pipe {
            let _ = err.read_to_end(&mut buf);
        }
        buf
    });

    let status = loop {
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = out_handle.join();
            let _ = err_handle.join();
            return Err(InferenceError::Api(ApiFailure::Other));
        }
        match child.try_wait()? {
            Some(status) => break status,
            None => std::thread::sleep(Duration::from_millis(25)),
        }
    };

    let stdout = out_handle.join().unwrap_or_default();
    let stderr = err_handle.join().unwrap_or_default();
    Ok((status, stdout, stderr))
}

fn post_json_curl(
    hook: Option<&CommandHook>,
    url: &str,
    headers: &[(&str, String)],
    body: &Value,
    cancel: Option<&AtomicBool>,
) -> Result<Value, InferenceError> {
    let invocation = build_curl_invocation(url, headers, body)?;

    let mut cmd = Command::new("curl");
    cmd.args(&invocation.args);
    if let Some(hook) = hook {
        hook(&mut cmd);
    }

    let started = std::time::Instant::now();
    let (status_code, stdout_bytes, _stderr_bytes) =
        run_command_with_cancel(cmd, &invocation.stdin, cancel)?;
    tracing::debug!(ms = started.elapsed().as_millis() as u64, "api: curl");
    if !status_code.success() {
        let failure = match status_code.code() {
            Some(6 | 7) => ApiFailure::Offline,
            Some(28) => ApiFailure::Timeout,
            _ => ApiFailure::Other,
        };
        return Err(InferenceError::Api(failure));
    }

    let stdout = String::from_utf8_lossy(&stdout_bytes);
    let (body_text, status_text) = stdout.rsplit_once('\n').unwrap_or((&stdout, "0"));
    let status: u16 = status_text.trim().parse().unwrap_or(0);
    if !(200..300).contains(&status) {
        return Err(InferenceError::Api(classify_api_error(status, body_text)));
    }

    serde_json::from_str::<Value>(body_text)
        .map_err(|e| InferenceError::Protocol(format!("Invalid API JSON: {e}")))
}

/// Maps a non-2xx HTTP response to an [`ApiFailure`] without exposing the body.
fn classify_api_error(status: u16, body_text: &str) -> ApiFailure {
    let kind = ApiFailure::from_status(status);
    if status == 400 && kind == ApiFailure::Other {
        let lower = body_text.to_ascii_lowercase();
        if lower.contains("model_not_found")
            || lower.contains("model not exist")
            || lower.contains("model does not exist")
            || lower.contains("model not found")
            || lower.contains("no such model")
            || lower.contains("unknown model")
            || (lower.contains("model") && lower.contains("not found"))
        {
            return ApiFailure::ModelNotFound;
        }
    }
    kind
}

/// Gemini 2.5 Flash "thinks" before answering (seconds of delay); a spell fixer needs none.
fn gemini_generation_config(model: &str, max_tokens: u32) -> Value {
    if model.contains("2.5-flash") {
        json!({ "maxOutputTokens": max_tokens, "temperature": 0, "thinkingConfig": { "thinkingBudget": 0 } })
    } else {
        json!({ "maxOutputTokens": max_tokens, "temperature": 0 })
    }
}

fn extract_text(provider: ApiProvider, v: &Value) -> Result<String, InferenceError> {
    let text = match provider {
        ApiProvider::Gemini => v["candidates"][0]["content"]["parts"][0]["text"].as_str(),
        ApiProvider::Claude => v["content"][0]["text"].as_str(),
        ApiProvider::DeepSeek
        | ApiProvider::OpenAi
        | ApiProvider::Nemotron
        | ApiProvider::Grok
        | ApiProvider::Custom => v["choices"][0]["message"]["content"].as_str(),
    };
    text.map(|s| s.trim().to_string())
        .ok_or_else(|| InferenceError::Protocol("API response missing generated text".to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "sk-test-SECRET-1234567890";

    #[test]
    fn curl_command_line_never_contains_the_key_or_the_text() {
        let body = json!({ "messages": [{ "role": "user", "content": "private sentence here" }] });
        let headers = [("Authorization", format!("Bearer {SECRET}"))];
        let inv = build_curl_invocation("https://api.example.com/v1/chat", &headers, &body)
            .expect("build");
        let argv = inv.args.join(" ");
        assert!(!argv.contains(SECRET));
        assert!(!argv.contains("private sentence"));
        assert_eq!(inv.args, ["--config", "-"]);

        let stdin = String::from_utf8(inv.stdin.to_vec()).expect("utf8");
        assert!(stdin.contains(&format!("Bearer {SECRET}")));
        assert!(stdin.contains("private sentence here"));
    }

    #[test]
    fn config_escape_blocks_header_and_option_injection() {
        let evil = "x\"\nurl = \"https://evil.example\"\n";
        let escaped = curl_config_escape(evil);
        assert!(!escaped.contains('\n'));
        assert!(!escaped.contains("\"\n"));
        assert_eq!(curl_config_escape("a\\b"), "a\\\\b");
    }

    #[test]
    fn endpoints_must_be_https_or_loopback() {
        assert!(validate_endpoint("https://api.openai.com/v1").is_ok());
        assert!(validate_endpoint("http://localhost:11434/v1").is_ok());
        assert!(validate_endpoint("http://127.0.0.1:8080/v1").is_ok());
        assert!(validate_endpoint("http://api.example.com/v1").is_err());
        assert!(validate_endpoint("http://localhost.evil.com/v1").is_err());
        assert!(validate_endpoint("ftp://x").is_err());
    }

    #[test]
    fn debug_output_redacts_the_key() {
        let cfg = ApiConfig::new(ApiProvider::OpenAi, SECRET, "");
        assert!(!format!("{cfg:?}").contains(SECRET));
    }

    #[test]
    fn gemini_flash_models_skip_thinking() {
        let v = gemini_generation_config("gemini-2.5-flash", 64);
        assert_eq!(v["thinkingConfig"]["thinkingBudget"], 0);
        assert!(gemini_generation_config("gemini-2.5-pro", 64)["thinkingConfig"].is_null());
    }

    #[test]
    fn http_statuses_map_to_failures() {
        assert_eq!(ApiFailure::from_status(401), ApiFailure::KeyRejected);
        assert_eq!(ApiFailure::from_status(404), ApiFailure::ModelNotFound);
        assert_eq!(ApiFailure::from_status(429), ApiFailure::RateLimited);
        assert_eq!(ApiFailure::from_status(503), ApiFailure::Server);
    }

    #[test]
    fn classify_api_error_maps_400_model_not_found_conservatively() {
        assert_eq!(
            classify_api_error(400, r#"{"error":{"message":"Model Not Exist"}}"#),
            ApiFailure::ModelNotFound
        );
        assert_eq!(
            classify_api_error(400, r#"{"error":{"code":"model_not_found"}}"#),
            ApiFailure::ModelNotFound
        );
        assert_eq!(
            classify_api_error(400, r#"{"error":{"message":"Invalid JSON payload"}}"#),
            ApiFailure::Other
        );
    }

    #[test]
    fn normalize_model_name_accepts_real_models_and_strips_junk() {
        assert_eq!(
            normalize_model_name(ApiProvider::OpenAi, "gpt-4o-mini"),
            Ok("gpt-4o-mini".to_string())
        );
        assert_eq!(
            normalize_model_name(ApiProvider::Claude, "claude-sonnet-4-20250514"),
            Ok("claude-sonnet-4-20250514".to_string())
        );
        assert_eq!(
            normalize_model_name(
                ApiProvider::Nemotron,
                "nvidia/llama-3.1-nemotron-70b-instruct"
            ),
            Ok("nvidia/llama-3.1-nemotron-70b-instruct".to_string())
        );
        assert_eq!(
            normalize_model_name(ApiProvider::Custom, "openai/gpt-4o-mini:free"),
            Ok("openai/gpt-4o-mini:free".to_string())
        );
        assert_eq!(
            normalize_model_name(
                ApiProvider::Custom,
                " \u{FEFF}\u{200B}\"gpt-4o-mini\"\u{00A0} "
            ),
            Ok("gpt-4o-mini".to_string())
        );
        assert_eq!(
            normalize_model_name(
                ApiProvider::Custom,
                "`meta-llama/Llama-3.3-70B-Instruct+v1@2`"
            ),
            Ok("meta-llama/Llama-3.3-70B-Instruct+v1@2".to_string())
        );
        // Preserves original case.
        assert_eq!(
            normalize_model_name(ApiProvider::Custom, "Meta-Llama/Llama-3"),
            Ok("Meta-Llama/Llama-3".to_string())
        );
        // Gemini strips leading models/.
        assert_eq!(
            normalize_model_name(ApiProvider::Gemini, "models/gemini-2.5-flash"),
            Ok("gemini-2.5-flash".to_string())
        );
        // Non-Gemini keeps models/ if present.
        assert_eq!(
            normalize_model_name(ApiProvider::Custom, "models/gemini-2.5-flash"),
            Ok("models/gemini-2.5-flash".to_string())
        );
    }

    #[test]
    fn normalize_model_name_rejects_invalid_and_unsafe_inputs() {
        assert!(normalize_model_name(ApiProvider::OpenAi, "").is_err());
        assert!(normalize_model_name(ApiProvider::OpenAi, "   \"\"  ").is_err());
        assert!(normalize_model_name(ApiProvider::Gemini, "models/").is_err());
        assert!(normalize_model_name(ApiProvider::OpenAi, "gpt 4o").is_err());
        assert!(normalize_model_name(ApiProvider::OpenAi, "gpt-4o\nmini").is_err());
        assert!(normalize_model_name(ApiProvider::OpenAi, "gpt-4o\x07").is_err());
        assert!(normalize_model_name(ApiProvider::Gemini, "gemini-2.5-flash?key=1").is_err());
        assert!(normalize_model_name(ApiProvider::Gemini, "gemini-2.5-flash#frag").is_err());
        assert!(normalize_model_name(ApiProvider::Gemini, "a/../b").is_err());
        let too_long = "a".repeat(129);
        assert!(normalize_model_name(ApiProvider::OpenAi, &too_long).is_err());
    }
}
