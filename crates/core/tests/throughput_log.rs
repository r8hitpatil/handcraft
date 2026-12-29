//! Integration test asserting per-request throughput logging in `WorkerEngine::generate`.
//!
//! This lives in its own test binary on purpose: tracing caches per-callsite interest,
//! and the `info!` callsite inside `generate` is shared by every test that generates.
//! When another test thread touches that callsite first without a subscriber attached,
//! the cached interest can drop events for a later thread-local subscriber. Keeping
//! this test alone in its process makes the first touch deterministic.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use handcraft_core::catalog::PromptFormat;
use handcraft_core::inference::{
    GenerateRequest, InferenceEngine, ModelConfig, RuntimeParams, SamplingConfig, TextSegment,
    WorkerEngine, WorkerEvent,
};
use handcraft_core::prompt::PromptAction;
use serde_json::json;
use tokio::sync::mpsc;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "handcraft-throughput-log-test-{label}-{nanos}-{seq}"
    ));
    std::fs::create_dir_all(&dir).expect("create test temp dir");
    dir
}

fn test_prompt_format() -> PromptFormat {
    PromptFormat {
        bos: String::new(),
        system: ["<|im_start|>system\n".into(), "<|im_end|>\n".into()],
        user: ["<|im_start|>user\n".into(), "<|im_end|>\n".into()],
        assistant_history: ["<|im_start|>assistant\n".into(), "<|im_end|>\n".into()],
        generation_prefix: "<|im_start|>assistant\n".into(),
        stop: vec!["<|im_end|>".into()],
    }
}

fn test_model(id: &str) -> ModelConfig {
    ModelConfig {
        id: id.to_string(),
        path: PathBuf::from("fake-model.gguf"),
        sha256: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_string(),
        prompt_format: test_prompt_format(),
        ram_required_mb: 0,
    }
}

/// In-memory log sink shared between a tracing writer and test assertions.
#[derive(Default)]
struct SharedLogBuffer(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for SharedLogBuffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("log buffer").extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn generate_logs_tokens_per_second() {
    let dir = temp_dir("throughput");
    let script = json!([
        {
            "op": "emit",
            "event": WorkerEvent::Hello {
                version: "0.1.0".into(),
                system_info: "AVX2 = 1".into(),
            }
        },
        { "op": "expect", "cmd": "load" },
        {
            "op": "emit",
            "event": WorkerEvent::Loaded {
                load_ms: 42,
                n_ctx_train: 32768,
                peak_rss_bytes: 100_000_000,
            }
        },
        { "op": "expect", "cmd": "prefix" },
        {
            "op": "emit",
            "event": WorkerEvent::PrefixReady {
                key: "fix".into(),
                tokens: 40,
                ms: 10,
                state_bytes: 1024,
                from_file: false,
            }
        },
        { "op": "expect", "cmd": "generate" },
        {
            "op": "emit",
            "event": WorkerEvent::Done {
                id: 1,
                index: 0,
                text: "She fixed it.".into(),
                tokens: 3,
                ms: 25,
                truncated: false,
            }
        },
    ]);
    let script_str = script.to_string();
    let exe = PathBuf::from(env!("CARGO_BIN_EXE_hc-fake-worker"));
    let engine = WorkerEngine::new(exe).with_command_hook(Arc::new(move |cmd| {
        cmd.env("HC_FAKE_WORKER_SCRIPT", &script_str);
    }));

    let model = test_model("test-model");
    let params = RuntimeParams {
        prefix_dir: dir.clone(),
        ..RuntimeParams::default()
    };

    let buffer = Arc::new(Mutex::new(Vec::new()));
    let buffer_for_writer = Arc::clone(&buffer);
    let subscriber = tracing_subscriber::fmt()
        // The assertions below match plain substrings, so keep ANSI colorization off
        // regardless of the environment (CI runners have no NO_COLOR, and colored field
        // names would break the substring checks).
        .with_ansi(false)
        .with_writer(move || SharedLogBuffer(Arc::clone(&buffer_for_writer)))
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build test runtime");
        runtime.block_on(async {
            engine
                .ensure_loaded(&model, params)
                .await
                .expect("ensure_loaded");
            let (tx, _rx) = mpsc::channel(16);
            let req = GenerateRequest {
                id: 1,
                action: PromptAction::Fix,
                segments: vec![TextSegment {
                    special: false,
                    s: "she fix it".into(),
                }],
                start_index: 0,
                count: 1,
                max_tokens: 32,
                stop: vec!["<|im_end|>".into()],
                sampling: SamplingConfig::default(),
            };
            engine.generate(req, tx).await.expect("generate");
            engine.unload().await.expect("unload");
        });
    });

    let logged =
        String::from_utf8(buffer.lock().expect("log buffer").clone()).expect("log output is utf-8");
    assert!(
        logged.contains("local inference throughput"),
        "missing throughput log: {logged}"
    );
    // 3 tokens in 25 ms = 120.0 tok/s.
    assert!(
        logged.contains("120.0"),
        "missing tokens-per-second value: {logged}"
    );
    assert!(logged.contains("gpu=false"), "missing gpu flag: {logged}");

    let _ = std::fs::remove_dir_all(&dir);
}
