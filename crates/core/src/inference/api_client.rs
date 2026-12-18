//! Third-party API inference connector and switchable local/API engine.
//!
//! When connected to an API provider, [`SwitchableEngine::connect_api`] unloads
//! the local `llama.cpp` worker so the ~700 MB GGUF model is freed from RAM.

use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::{Arc, RwLock};
use std::time::Instant;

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

    /// Default lightweight/fast model name for this provider.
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

impl ApiConfig {
    /// Creates a new [`ApiConfig`] using the provider's default model if `model` is empty.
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

/// [`InferenceEngine`] backed by a third-party HTTPS API via `curl` subprocesses
/// (keeps zero HTTP crates in the dependency tree).
pub struct ApiInferenceEngine {
    config: ApiConfig,
}

impl ApiInferenceEngine {
    /// Creates a new API engine.
    pub fn new(config: ApiConfig) -> Self {
        Self { config }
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
        let config = self.config.clone();
        let system = system.to_string();
        let user = user.to_string();

        tokio::task::spawn_blocking(move || {
            send_provider_request(&config, &system, &user, max_tokens)
        })
        .await
        .map_err(|e| InferenceError::WorkerCrashed(format!("API task join error: {e}")))?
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
            let text = self.call_chat(&system, &user, req.max_tokens).await?;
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

    fn cancel(&self, _request_id: u64) {}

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
}

impl SwitchableEngine {
    /// Creates a new [`SwitchableEngine`] starting in local mode.
    pub fn new(local: Arc<dyn InferenceEngine>) -> Self {
        Self {
            local,
            api: RwLock::new(None),
        }
    }

    /// Connects a third-party API provider and unloads the local model to free RAM.
    pub async fn connect_api(&self, config: ApiConfig) -> Result<(), InferenceError> {
        let engine = Arc::new(ApiInferenceEngine::new(config));
        if let Ok(mut guard) = self.api.write() {
            *guard = Some(engine);
        }
        self.local.unload().await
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

    let resp_json = post_json_curl(config.command_hook.as_ref(), &url, &headers, &body)?;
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

fn post_json_curl(
    hook: Option<&CommandHook>,
    url: &str,
    headers: &[(&str, String)],
    body: &Value,
) -> Result<Value, InferenceError> {
    let invocation = build_curl_invocation(url, headers, body)?;

    let mut cmd = Command::new("curl");
    cmd.args(&invocation.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(hook) = hook {
        hook(&mut cmd);
    }

    let mut child = cmd.spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(&invocation.stdin)?;
    }

    let started = std::time::Instant::now();
    let output = child.wait_with_output()?;
    tracing::debug!(ms = started.elapsed().as_millis() as u64, "api: curl");
    if !output.status.success() {
        let failure = match output.status.code() {
            Some(6 | 7) => ApiFailure::Offline,
            Some(28) => ApiFailure::Timeout,
            _ => ApiFailure::Other,
        };
        return Err(InferenceError::Api(failure));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let (body_text, status_text) = stdout.rsplit_once('\n').unwrap_or((&stdout, "0"));
    let status: u16 = status_text.trim().parse().unwrap_or(0);
    if !(200..300).contains(&status) {
        return Err(InferenceError::Api(ApiFailure::from_status(status)));
    }

    serde_json::from_str::<Value>(body_text)
        .map_err(|e| InferenceError::Protocol(format!("Invalid API JSON: {e}")))
}

/// Gemini 2.5 Flash "thinks" before answering (seconds of delay); a spell fixer needs none.
fn gemini_generation_config(model: &str, max_tokens: u32) -> Value {
    if model.contains("2.5-flash") {
        json!({ "maxOutputTokens": max_tokens, "temperature": 0, "thinkingConfig": { "thinkingBudget": 0 } })
    } else {
        json!({ "maxOutputTokens": max_tokens, "temperature": 0 })
    }
}

/// Lists the models this key can use, fastest non-reasoning models first.
///
/// Calls the provider's own model-list endpoint, so new models show up without an app update.
pub async fn list_models(config: ApiConfig) -> Result<Vec<String>, InferenceError> {
    tokio::task::spawn_blocking(move || list_models_blocking(&config))
        .await
        .map_err(|e| InferenceError::WorkerCrashed(format!("model list join error: {e}")))?
}

fn list_models_blocking(config: &ApiConfig) -> Result<Vec<String>, InferenceError> {
    let key = config.api_key.as_str();
    let bearer = vec![("Authorization", format!("Bearer {key}"))];
    let (url, headers): (String, Vec<(&str, String)>) = match config.provider {
        ApiProvider::Gemini => (
            "https://generativelanguage.googleapis.com/v1beta/models?pageSize=200".to_string(),
            vec![("x-goog-api-key", key.to_string())],
        ),
        ApiProvider::Claude => (
            "https://api.anthropic.com/v1/models?limit=100".to_string(),
            vec![
                ("x-api-key", key.to_string()),
                ("anthropic-version", "2023-06-01".to_string()),
            ],
        ),
        ApiProvider::DeepSeek => ("https://api.deepseek.com/models".to_string(), bearer),
        ApiProvider::OpenAi => ("https://api.openai.com/v1/models".to_string(), bearer),
        ApiProvider::Nemotron => (
            "https://integrate.api.nvidia.com/v1/models".to_string(),
            bearer,
        ),
        ApiProvider::Grok => ("https://api.x.ai/v1/models".to_string(), bearer),
        ApiProvider::Custom => {
            let base = config.base_url.as_deref().unwrap_or("");
            let base = base
                .trim_end_matches("/chat/completions")
                .trim_end_matches('/');
            (format!("{base}/models"), bearer)
        }
    };
    let json = get_json_curl(config.command_hook.as_ref(), &url, &headers)?;
    let ids = extract_model_ids(config.provider, &json);
    let ranked = rank_models(ids);
    if ranked.is_empty() {
        return Err(InferenceError::Protocol(
            "The provider returned no usable models".to_string(),
        ));
    }
    Ok(ranked)
}

fn extract_model_ids(provider: ApiProvider, v: &Value) -> Vec<String> {
    match provider {
        ApiProvider::Gemini => v["models"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|m| {
                m["supportedGenerationMethods"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|x| x.as_str() == Some("generateContent")))
            })
            .filter_map(|m| m["name"].as_str())
            .map(|n| n.trim_start_matches("models/").to_string())
            .collect(),
        _ => v["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| m["id"].as_str())
            .map(str::to_string)
            .collect(),
    }
}

/// Lower is better: quick chat models first, "thinking" and heavyweight models last.
fn model_score(id: &str) -> i32 {
    let m = id.to_ascii_lowercase();
    let mut score = 10;
    if m.contains("flash-lite") || m.contains("haiku") || m.contains("nano") {
        score = 0;
    } else if m.contains("flash") || m.ends_with("-chat") {
        score = 1;
    } else if m.contains("mini")
        || m.contains("instant")
        || m.contains("fast")
        || m.contains("small")
    {
        score = 2;
    }
    const SLOW: [&str; 8] = [
        "reasoner",
        "thinking",
        "-r1",
        "deep-research",
        "reasoning",
        "think",
        "-o1",
        "-o3",
    ];
    let o_series = m.starts_with("o1") || m.starts_with("o3") || m.starts_with("o4");
    if o_series || SLOW.iter().any(|t| m.contains(t)) {
        score += 30;
    }
    if m.contains("-pro") || m.contains("opus") || m.contains("sonnet") || m.contains("ultra") {
        score += 8;
    }
    if m.contains("preview") || m.contains("-exp") || m.contains("-vision") || m.contains("0314") {
        score += 2;
    }
    score
}

fn is_text_chat_model(id: &str) -> bool {
    let m = id.to_ascii_lowercase();
    const NOT_CHAT: [&str; 17] = [
        "embed",
        "whisper",
        "tts",
        "dall",
        "image",
        "imagen",
        "audio",
        "realtime",
        "transcribe",
        "moderation",
        "veo",
        "aqa",
        "rerank",
        "guard",
        "safety",
        "-search",
        "computer-use",
    ];
    !NOT_CHAT.iter().any(|t| m.contains(t))
}

/// Keeps text chat models and sorts them so the fastest sensible choice comes first.
pub fn rank_models(ids: Vec<String>) -> Vec<String> {
    let mut ids: Vec<String> = ids.into_iter().filter(|i| is_text_chat_model(i)).collect();
    ids.sort();
    ids.dedup();
    // Newer-looking names first inside the same score, then a stable sort by score.
    ids.reverse();
    ids.sort_by_key(|i| model_score(i));
    ids
}

fn get_json_curl(
    hook: Option<&CommandHook>,
    url: &str,
    headers: &[(&str, String)],
) -> Result<Value, InferenceError> {
    validate_endpoint(url)?;
    let mut cfg = String::new();
    cfg.push_str("silent\nshow-error\nconnect-timeout = 8\nmax-time = 20\n");
    if url.trim().to_ascii_lowercase().starts_with("https://") {
        cfg.push_str("proto = \"=https\"\nproto-redir = \"=https\"\n");
    }
    cfg.push_str(&format!("url = \"{}\"\n", curl_config_escape(url.trim())));
    for (name, value) in headers {
        cfg.push_str(&format!(
            "header = \"{}\"\n",
            curl_config_escape(&format!("{name}: {value}"))
        ));
    }
    cfg.push_str("write-out = \"\\n%{http_code}\"\n");
    let stdin = Zeroizing::new(cfg.into_bytes());

    let mut cmd = Command::new("curl");
    cmd.args(["--config", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(hook) = hook {
        hook(&mut cmd);
    }
    let mut child = cmd.spawn()?;
    if let Some(mut input) = child.stdin.take() {
        input.write_all(&stdin)?;
    }
    let output = child.wait_with_output()?;
    if !output.status.success() {
        let failure = match output.status.code() {
            Some(6 | 7) => ApiFailure::Offline,
            Some(28) => ApiFailure::Timeout,
            _ => ApiFailure::Other,
        };
        return Err(InferenceError::Api(failure));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let (body_text, status_text) = stdout.rsplit_once('\n').unwrap_or((&stdout, "0"));
    let status: u16 = status_text.trim().parse().unwrap_or(0);
    if !(200..300).contains(&status) {
        return Err(InferenceError::Api(ApiFailure::from_status(status)));
    }
    serde_json::from_str::<Value>(body_text)
        .map_err(|e| InferenceError::Protocol(format!("Invalid model list JSON: {e}")))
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
    fn fast_models_rank_above_thinking_ones() {
        let ids = ["deepseek-reasoner", "deepseek-chat"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(rank_models(ids)[0], "deepseek-chat");
        let g = [
            "gemini-2.5-pro",
            "gemini-2.5-flash",
            "gemini-2.5-flash-lite",
            "text-embedding-004",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let r = rank_models(g);
        assert_eq!(r[0], "gemini-2.5-flash-lite");
        assert!(!r.iter().any(|m| m.contains("embedding")));
        assert_eq!(r.last().map(String::as_str), Some("gemini-2.5-pro"));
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
        assert_eq!(ApiFailure::from_status(429), ApiFailure::RateLimited);
        assert_eq!(ApiFailure::from_status(503), ApiFailure::Server);
    }
}
