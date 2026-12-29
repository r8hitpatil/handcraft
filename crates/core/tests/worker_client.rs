//! Integration tests for `WorkerEngine` using `hc-fake-worker`.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use handcraft_core::catalog::PromptFormat;
use handcraft_core::inference::{
    EngineStatus, GenerateRequest, InferenceEngine, InferenceError, InferenceEvent, ModelConfig,
    RuntimeParams, SamplingConfig, TextSegment, WorkerEngine, WorkerEvent,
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
    let dir = std::env::temp_dir().join(format!("handcraft-worker-test-{label}-{nanos}-{seq}"));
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

fn fake_worker_engine(script: serde_json::Value, record_path: Option<PathBuf>) -> WorkerEngine {
    let exe = PathBuf::from(env!("CARGO_BIN_EXE_hc-fake-worker"));
    let script_str = script.to_string();
    WorkerEngine::new(exe).with_command_hook(Arc::new(move |cmd| {
        cmd.env("HC_FAKE_WORKER_SCRIPT", &script_str);
        if let Some(path) = &record_path {
            cmd.env("HC_FAKE_WORKER_RECORD", path);
        }
    }))
}

fn hello_step() -> serde_json::Value {
    json!({
        "op": "emit",
        "event": WorkerEvent::Hello {
            version: "0.1.0".into(),
            system_info: "AVX2 = 1".into(),
        }
    })
}

fn loaded_step() -> serde_json::Value {
    json!({
        "op": "emit",
        "event": WorkerEvent::Loaded {
            load_ms: 42,
            n_ctx_train: 32768,
            peak_rss_bytes: 100_000_000,
        }
    })
}

fn prefix_ready_step(key: &str) -> serde_json::Value {
    json!({
        "op": "emit",
        "event": WorkerEvent::PrefixReady {
            key: key.into(),
            tokens: 40,
            ms: 10,
            state_bytes: 1024,
            from_file: false,
        }
    })
}

#[tokio::test]
async fn streams_tokens_then_done() {
    let dir = temp_dir("stream");
    let script = json!([
        hello_step(),
        { "op": "expect", "cmd": "load" },
        loaded_step(),
        { "op": "expect", "cmd": "prefix" },
        prefix_ready_step("fix"),
        { "op": "expect", "cmd": "generate" },
        { "op": "emit", "event": WorkerEvent::Token { id: 1, index: 0, piece: "She".into() } },
        { "op": "emit", "event": WorkerEvent::Token { id: 1, index: 0, piece: " fixed it.".into() } },
        { "op": "emit", "event": WorkerEvent::Done {
            id: 1,
            index: 0,
            text: "She fixed it.".into(),
            tokens: 3,
            ms: 25,
            truncated: false,
        }},
    ]);

    let engine = fake_worker_engine(script, None);
    let model = test_model("test-model");
    let params = RuntimeParams {
        prefix_dir: dir.clone(),
        ..RuntimeParams::default()
    };

    let info = engine
        .ensure_loaded(&model, params)
        .await
        .expect("ensure_loaded");
    assert!(!info.already_loaded);
    assert_eq!(info.n_ctx_train, 32768);
    assert_eq!(
        engine.status(),
        EngineStatus::Ready {
            model_id: "test-model".into()
        }
    );

    let (tx, mut rx) = mpsc::channel(16);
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

    let mut received = Vec::new();
    while let Some(ev) = rx.recv().await {
        received.push(ev);
    }

    assert_eq!(
        received,
        vec![
            InferenceEvent::Token {
                request_id: 1,
                index: 0,
                piece: "She".into()
            },
            InferenceEvent::Token {
                request_id: 1,
                index: 0,
                piece: " fixed it.".into()
            },
            InferenceEvent::Done {
                request_id: 1,
                index: 0,
                text: "She fixed it.".into(),
                tokens: 3,
                ms: 25,
                truncated: false,
            },
        ]
    );

    engine.unload().await.expect("unload");
    assert_eq!(engine.status(), EngineStatus::Unloaded);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn cancel_sends_cancel_and_receives_cancelled() {
    let dir = temp_dir("cancel");
    let record_path = dir.join("commands.jsonl");
    let script = json!([
        hello_step(),
        { "op": "expect", "cmd": "load" },
        loaded_step(),
        { "op": "expect", "cmd": "prefix" },
        prefix_ready_step("fix"),
        { "op": "expect", "cmd": "generate" },
        { "op": "emit", "event": WorkerEvent::Token { id: 7, index: 0, piece: "Part".into() } },
        { "op": "wait_cancel_then_emit_cancelled" },
    ]);

    let engine = Arc::new(fake_worker_engine(script, Some(record_path.clone())));
    let model = test_model("test-model");
    let params = RuntimeParams {
        prefix_dir: dir.clone(),
        ..RuntimeParams::default()
    };
    engine
        .ensure_loaded(&model, params)
        .await
        .expect("ensure_loaded");

    let (tx, mut rx) = mpsc::channel(16);
    let req = GenerateRequest {
        id: 7,
        action: PromptAction::Fix,
        segments: vec![TextSegment {
            special: false,
            s: "part".into(),
        }],
        start_index: 0,
        count: 1,
        max_tokens: 32,
        stop: vec!["<|im_end|>".into()],
        sampling: SamplingConfig::default(),
    };

    let engine_for_cancel = Arc::clone(&engine);
    let gen_handle = tokio::spawn(async move { engine.generate(req, tx).await });

    let first = rx.recv().await.expect("first token event");
    assert_eq!(
        first,
        InferenceEvent::Token {
            request_id: 7,
            index: 0,
            piece: "Part".into()
        }
    );

    engine_for_cancel.cancel(7);

    let second = rx.recv().await.expect("cancelled event");
    assert_eq!(second, InferenceEvent::Cancelled { request_id: 7 });

    gen_handle
        .await
        .expect("join generate")
        .expect("generate ok");

    let recorded = std::fs::read_to_string(&record_path).expect("read recorded commands");
    assert!(recorded.contains(r#""type":"cancel","id":7"#));

    engine_for_cancel.unload().await.expect("unload");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn worker_crash_reports_error() {
    let dir = temp_dir("crash");
    let script = json!([
        hello_step(),
        { "op": "expect", "cmd": "load" },
        loaded_step(),
        { "op": "expect", "cmd": "prefix" },
        prefix_ready_step("fix"),
        { "op": "expect", "cmd": "generate" },
        { "op": "emit", "event": WorkerEvent::Token { id: 9, index: 0, piece: "Hi".into() } },
        { "op": "crash", "code": 1 },
    ]);

    let engine = fake_worker_engine(script, None);
    let model = test_model("test-model");
    let params = RuntimeParams {
        prefix_dir: dir.clone(),
        ..RuntimeParams::default()
    };
    engine
        .ensure_loaded(&model, params)
        .await
        .expect("ensure_loaded");

    let (tx, _rx) = mpsc::channel(16);
    let req = GenerateRequest {
        id: 9,
        action: PromptAction::Fix,
        segments: vec![TextSegment {
            special: false,
            s: "hi".into(),
        }],
        start_index: 0,
        count: 1,
        max_tokens: 32,
        stop: vec!["<|im_end|>".into()],
        sampling: SamplingConfig::default(),
    };

    let err = engine.generate(req, tx).await.expect_err("expected crash");
    assert!(matches!(err, InferenceError::WorkerExited));
    assert!(matches!(engine.status(), EngineStatus::Failed(_)));

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn second_load_same_model_is_noop() {
    let dir = temp_dir("noop");
    let record_path = dir.join("commands.jsonl");
    let script = json!([
        hello_step(),
        { "op": "expect", "cmd": "load" },
        loaded_step(),
    ]);

    let engine = fake_worker_engine(script, Some(record_path.clone()));
    let model = test_model("same-model");
    let params = RuntimeParams {
        prefix_dir: dir.clone(),
        ..RuntimeParams::default()
    };

    let first = engine
        .ensure_loaded(&model, params.clone())
        .await
        .expect("first load");
    assert!(!first.already_loaded);

    let second = engine
        .ensure_loaded(&model, params)
        .await
        .expect("second load");
    assert!(second.already_loaded);
    assert_eq!(second.load_ms, 0);

    let recorded = std::fs::read_to_string(&record_path).expect("read recorded commands");
    let load_count = recorded
        .lines()
        .filter(|l| l.contains(r#""type":"load""#))
        .count();
    assert_eq!(load_count, 1);

    engine.unload().await.expect("unload");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn two_load_crashes_mark_model_failed_until_restart() {
    let dir = temp_dir("load-crash-limit");
    let record_path = dir.join("commands.jsonl");
    let script = json!([
        hello_step(),
        { "op": "expect", "cmd": "load" },
        { "op": "crash", "code": 1 },
    ]);

    let engine = fake_worker_engine(script, Some(record_path.clone()));
    let model = test_model("crashing-model");
    let params = RuntimeParams {
        prefix_dir: dir.clone(),
        ..RuntimeParams::default()
    };

    let first = engine
        .ensure_loaded(&model, params.clone())
        .await
        .expect_err("first load should crash");
    assert!(matches!(first, InferenceError::WorkerExited));

    let second = engine
        .ensure_loaded(&model, params.clone())
        .await
        .expect_err("second load should crash");
    assert!(matches!(second, InferenceError::WorkerExited));

    let third = engine
        .ensure_loaded(&model, params)
        .await
        .expect_err("third load should be refused without spawning");
    match third {
        InferenceError::LoadFailed(msg) => {
            assert!(
                msg.contains("disabled until restart"),
                "unexpected message: {msg}"
            );
        }
        other => panic!("expected LoadFailed, got {other:?}"),
    }

    let recorded = std::fs::read_to_string(&record_path).expect("read recorded commands");
    let load_count = recorded
        .lines()
        .filter(|l| l.contains(r#""type":"load""#))
        .count();
    assert_eq!(load_count, 2);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn repeated_cuda_worker_failures_fall_back_to_cpu_worker() {
    let dir = temp_dir("cuda-fallback");
    // Stand-in for a CUDA build that cannot start (e.g. missing CUDA runtime DLLs):
    // an existing file that is not a valid executable.
    let cuda_stub = dir.join(format!(
        "handcraft-worker-cuda{}",
        std::env::consts::EXE_SUFFIX
    ));
    std::fs::write(&cuda_stub, b"not a real executable").expect("write cuda stub");

    let script = json!([
        hello_step(),
        { "op": "expect", "cmd": "load" },
        loaded_step(),
    ]);
    let script_str = script.to_string();
    let fake_exe = PathBuf::from(env!("CARGO_BIN_EXE_hc-fake-worker"));
    let engine = WorkerEngine::new(cuda_stub.clone())
        .with_fallback_exe(Some(fake_exe.clone()))
        .with_command_hook(Arc::new(move |cmd| {
            cmd.env("HC_FAKE_WORKER_SCRIPT", &script_str);
        }));

    let model = test_model("test-model");
    let params = RuntimeParams {
        prefix_dir: dir.clone(),
        ..RuntimeParams::default()
    };

    // First failure: recorded, but the engine keeps the CUDA worker.
    let first = engine
        .ensure_loaded(&model, params.clone())
        .await
        .expect_err("cuda stub cannot spawn");
    assert!(matches!(first, InferenceError::Io(_)));
    assert_eq!(engine.worker_exe(), cuda_stub);
    assert!(engine.is_gpu_worker());

    // Second failure: repeated CUDA crashes demote to the CPU fallback, which loads the
    // model successfully on the retry within the same call.
    let info = engine
        .ensure_loaded(&model, params)
        .await
        .expect("fallback worker should load the model");
    assert!(!info.already_loaded);
    assert_eq!(engine.worker_exe(), fake_exe);
    assert!(!engine.is_gpu_worker());
    assert_eq!(
        engine.status(),
        EngineStatus::Ready {
            model_id: "test-model".into()
        }
    );

    engine.unload().await.expect("unload");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn reselect_worker_switches_builds_and_unloads() {
    let dir = temp_dir("reselect");
    let suffix = std::env::consts::EXE_SUFFIX;
    let fake = PathBuf::from(env!("CARGO_BIN_EXE_hc-fake-worker"));
    let cuda = dir.join(format!("handcraft-worker-cuda{suffix}"));
    let plain = dir.join(format!("handcraft-worker{suffix}"));
    std::fs::copy(&fake, &cuda).expect("copy fake worker as cuda build");
    std::fs::copy(&fake, &plain).expect("copy fake worker as plain build");

    let script = json!([
        hello_step(),
        { "op": "expect", "cmd": "load" },
        loaded_step(),
    ]);
    let script_str = script.to_string();
    let engine = WorkerEngine::new(cuda.clone()).with_command_hook(Arc::new(move |cmd| {
        cmd.env("HC_FAKE_WORKER_SCRIPT", &script_str);
    }));

    let model = test_model("test-model");
    let params = RuntimeParams {
        prefix_dir: dir.join("prefix"),
        ..RuntimeParams::default()
    };

    // Load through the "CUDA" build.
    engine
        .ensure_loaded(&model, params.clone())
        .await
        .expect("load");
    assert!(engine.is_gpu_worker());

    // Reselecting the same build keeps the loaded worker running.
    engine
        .reselect_worker(&dir, false, true)
        .await
        .expect("reselect same");
    assert!(engine.is_gpu_worker());
    assert!(matches!(engine.status(), EngineStatus::Ready { .. }));

    // Switching to the CPU build shuts the loaded worker down.
    engine
        .reselect_worker(&dir, false, false)
        .await
        .expect("reselect cpu");
    assert!(!engine.is_gpu_worker());
    assert_eq!(engine.worker_exe(), plain);
    assert!(matches!(engine.status(), EngineStatus::Unloaded));

    // The next load spawns the CPU build.
    engine
        .ensure_loaded(&model, params)
        .await
        .expect("reload on cpu");
    assert_eq!(engine.worker_exe(), plain);
    assert!(matches!(engine.status(), EngineStatus::Ready { .. }));

    engine.unload().await.expect("unload");
    let _ = std::fs::remove_dir_all(&dir);
}
