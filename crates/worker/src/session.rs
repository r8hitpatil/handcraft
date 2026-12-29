//! Worker command loop, model loading, prefix caching, and greedy generation.

use std::io::{BufRead, Write};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::thread;
use std::time::Instant;

use handcraft_core::inference::{SamplingConfig, TextSegment, WorkerCommand, WorkerEvent};
use llama_cpp_2::LlamaStateSeqFlags;
use llama_cpp_2::context::LlamaContext;
use llama_cpp_2::context::params::{KvCacheType, LlamaContextParams};
use llama_cpp_2::llama_backend::LlamaBackend;
use llama_cpp_2::llama_batch::LlamaBatch;
use llama_cpp_2::model::LlamaModel;
use llama_cpp_2::model::params::LlamaModelParams;
use llama_cpp_2::sampling::LlamaSampler;
use llama_cpp_2::token::LlamaToken;

use crate::prefix_file::{prefix_file_path, save_prefix_file, try_load_prefix_file};
use crate::sampling::build_sampler;
use crate::snapshot::{
    PrefixEntry, RequestState, SnapshotStore, capture_seq0, decode_last_token, restore_seq0,
};

const PREFILL_CHUNK: usize = 32;

/// Context tuning knobs read from environment variables at load time (step-4 perf
/// experiments; see HANDOVER.md). Defaults are the measured best configuration:
/// `n_batch` 2048 (4.9x long-prompt prefill on the Vulkan backend, neutral on CPU),
/// KV cache f16 (the llama.cpp default; quantization showed no benefit at 2B scale),
/// flash attention left on its default policy (it fixed long-prompt prefill too, but
/// cost +0.8 s load for no extra gain over `n_batch` 2048).
///
/// - `HC_N_BATCH`: prompt batch size (default 2048).
/// - `HC_KV_TYPE`: KV cache type — `f16` (default), `q8_0`, `q4_0`, or `q4_1`.
/// - `HC_FLASH_ATTN`: `1`/`on`/`true` force-enables flash attention.
struct PerfTuning {
    n_batch: u32,
    kv_type: KvCacheType,
    flash_attn: Option<llama_cpp_sys_2::llama_flash_attn_type>,
}

fn perf_tuning() -> PerfTuning {
    let n_batch = std::env::var("HC_N_BATCH")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|v| *v >= 1)
        .unwrap_or(2048);
    let kv_type = match std::env::var("HC_KV_TYPE").ok().as_deref() {
        Some("q8_0") => KvCacheType::Q8_0,
        Some("q4_0") => KvCacheType::Q4_0,
        Some("q4_1") => KvCacheType::Q4_1,
        _ => KvCacheType::F16,
    };
    let flash_attn = match std::env::var("HC_FLASH_ATTN").ok().as_deref() {
        Some("1") | Some("on") | Some("true") => {
            Some(llama_cpp_sys_2::LLAMA_FLASH_ATTN_TYPE_ENABLED)
        }
        _ => None,
    };
    PerfTuning {
        n_batch,
        kv_type,
        flash_attn,
    }
}

enum LoopControl {
    Reload(WorkerCommand),
    Shutdown,
}

enum DecodeOutcome {
    Completed,
    Cancelled,
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn spawn_stdin_reader<R: BufRead + Send + 'static>(
    mut stdin: R,
    cancel_flag: Arc<AtomicBool>,
    active_gen: Arc<Mutex<Option<u64>>>,
) -> mpsc::Receiver<Result<WorkerCommand, String>> {
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name("worker-stdin".to_string())
        .spawn(move || {
            loop {
                match read_command(&mut stdin) {
                    Ok(Some(WorkerCommand::Cancel { id })) => {
                        let matches_active = {
                            let guard = lock_unpoisoned(&active_gen);
                            *guard == Some(id)
                        };
                        if matches_active {
                            cancel_flag.store(true, Ordering::Release);
                        } else if tx.send(Ok(WorkerCommand::Cancel { id })).is_err() {
                            break;
                        }
                    }
                    Ok(Some(WorkerCommand::Shutdown)) => {
                        cancel_flag.store(true, Ordering::Release);
                        // Intentionally ignore: receiver may have already exited.
                        let _ = tx.send(Ok(WorkerCommand::Shutdown));
                        break;
                    }
                    Ok(Some(cmd)) => {
                        if tx.send(Ok(cmd)).is_err() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(err) => {
                        // Intentionally ignore: receiver may have already exited.
                        let _ = tx.send(Err(err));
                        break;
                    }
                }
            }
        })
        .ok();
    rx
}

fn recv_command(
    rx: &mpsc::Receiver<Result<WorkerCommand, String>>,
) -> Result<Option<WorkerCommand>, String> {
    match rx.recv() {
        Ok(Ok(cmd)) => Ok(Some(cmd)),
        Ok(Err(err)) => Err(err),
        Err(_) => Ok(None),
    }
}

/// Runs the worker stdin/stdout JSON-lines loop until `shutdown` or EOF.
pub fn run_session<R: BufRead + Send + 'static>(
    backend: &LlamaBackend,
    stdin: R,
    stdout: &mut impl Write,
) -> Result<(), String> {
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let active_gen = Arc::new(Mutex::new(None::<u64>));
    let cmd_rx = spawn_stdin_reader(stdin, Arc::clone(&cancel_flag), Arc::clone(&active_gen));
    let mut pending_cmd: Option<WorkerCommand> = None;

    loop {
        let cmd = match pending_cmd.take() {
            Some(c) => c,
            None => match recv_command(&cmd_rx)? {
                Some(c) => c,
                None => return Ok(()),
            },
        };

        match cmd {
            WorkerCommand::Shutdown => return Ok(()),
            WorkerCommand::Load {
                model_path,
                n_ctx,
                n_threads,
                n_threads_batch,
                use_mmap,
                prefix_dir,
            } => {
                let load_start = Instant::now();
                let model_params = LlamaModelParams::default()
                    .with_use_mmap(use_mmap)
                    .with_use_mlock(false);

                let model = match LlamaModel::load_from_file(
                    backend,
                    Path::new(&model_path),
                    &model_params,
                ) {
                    Ok(m) => m,
                    Err(err) => {
                        emit(
                            stdout,
                            &WorkerEvent::Error {
                                id: None,
                                code: "load_failed".to_string(),
                                message: err.to_string(),
                            },
                        )?;
                        continue;
                    }
                };

                let tuning = perf_tuning();
                let mut ctx_params = LlamaContextParams::default()
                    .with_n_ctx(NonZeroU32::new(n_ctx.max(128)))
                    .with_n_batch(tuning.n_batch)
                    .with_type_k(tuning.kv_type)
                    .with_type_v(tuning.kv_type)
                    .with_n_threads(n_threads)
                    .with_n_threads_batch(n_threads_batch);
                if let Some(policy) = tuning.flash_attn {
                    ctx_params = ctx_params.with_flash_attention_policy(policy);
                }

                let mut ctx = match model.new_context(backend, ctx_params) {
                    Ok(c) => c,
                    Err(err) => {
                        emit(
                            stdout,
                            &WorkerEvent::Error {
                                id: None,
                                code: "context_failed".to_string(),
                                message: err.to_string(),
                            },
                        )?;
                        continue;
                    }
                };

                let load_ms = load_start.elapsed().as_millis() as u64;
                let n_ctx_train = model.n_ctx_train();
                emit(
                    stdout,
                    &WorkerEvent::Loaded {
                        load_ms,
                        n_ctx_train,
                        peak_rss_bytes: peak_rss_bytes(),
                    },
                )?;

                let prefix_dir_path = if prefix_dir.is_empty() {
                    None
                } else {
                    Some(PathBuf::from(prefix_dir))
                };
                match run_loaded_loop(
                    &model,
                    &mut ctx,
                    prefix_dir_path.as_deref(),
                    &cmd_rx,
                    &cancel_flag,
                    &active_gen,
                    stdout,
                )? {
                    LoopControl::Reload(next_load) => {
                        pending_cmd = Some(next_load);
                    }
                    LoopControl::Shutdown => return Ok(()),
                }
            }
            other => {
                emit(
                    stdout,
                    &WorkerEvent::Error {
                        id: None,
                        code: "no_model".to_string(),
                        message: format!("model must be loaded before command: {other:?}"),
                    },
                )?;
            }
        }
    }
}

fn run_loaded_loop(
    model: &LlamaModel,
    ctx: &mut LlamaContext<'_>,
    prefix_dir: Option<&Path>,
    cmd_rx: &mpsc::Receiver<Result<WorkerCommand, String>>,
    cancel_flag: &AtomicBool,
    active_gen: &Mutex<Option<u64>>,
    stdout: &mut impl Write,
) -> Result<LoopControl, String> {
    let mut snapshots = SnapshotStore::default();

    while let Some(cmd) = recv_command(cmd_rx)? {
        match cmd {
            WorkerCommand::Shutdown => return Ok(LoopControl::Shutdown),
            load @ WorkerCommand::Load { .. } => return Ok(LoopControl::Reload(load)),
            WorkerCommand::Tokenize { segments } => {
                let tokens = tokenize_segments(model, &segments);
                let ids = tokens.into_iter().map(|t| t.0).collect();
                emit(stdout, &WorkerEvent::Tokens { ids })?;
            }
            WorkerCommand::Prefix {
                key,
                file_id,
                text_segments,
            } => {
                let start = Instant::now();
                let tokens = tokenize_segments(model, &text_segments);
                let file_path = prefix_dir.and_then(|dir| prefix_file_path(dir, &file_id));

                let mut from_file = false;
                if let Some(ref path) = file_path {
                    from_file = try_load_prefix_file(ctx, path, &tokens);
                }

                if !from_file {
                    ctx.clear_kv_cache();
                    if let Err(err) = decode_tokens(ctx, &tokens, 0, false, None) {
                        emit(
                            stdout,
                            &WorkerEvent::Error {
                                id: None,
                                code: "prefix_decode_failed".to_string(),
                                message: err,
                            },
                        )?;
                        continue;
                    }
                    if let Some(ref path) = file_path
                        && let Err(err) = save_prefix_file(ctx, path, &tokens)
                    {
                        eprintln!("prefix_file save failed: {err}");
                    }
                }

                let state = match capture_seq0(ctx) {
                    Ok(s) => s,
                    Err(err) => {
                        emit(
                            stdout,
                            &WorkerEvent::Error {
                                id: None,
                                code: "state_save_failed".to_string(),
                                message: err,
                            },
                        )?;
                        continue;
                    }
                };

                let state_bytes = ctx.state_seq_get_size_ext(0, LlamaStateSeqFlags::empty());
                let token_count = tokens.len();
                snapshots.insert_prefix(
                    key.clone(),
                    PrefixEntry {
                        state,
                        tokens: token_count,
                    },
                );

                emit(
                    stdout,
                    &WorkerEvent::PrefixReady {
                        key,
                        tokens: token_count,
                        ms: start.elapsed().as_millis() as u64,
                        state_bytes,
                        from_file,
                    },
                )?;
            }
            WorkerCommand::Generate {
                id,
                prefix_key,
                segments,
                start_index,
                count,
                max_tokens,
                stop,
                sampling,
            } => {
                if snapshots.get_request(id, &prefix_key).is_none()
                    && snapshots.get_prefix(&prefix_key).is_none()
                {
                    emit(
                        stdout,
                        &WorkerEvent::Error {
                            id: Some(id),
                            code: "missing_prefix".to_string(),
                            message: format!("prefix '{prefix_key}' has not been prepared"),
                        },
                    )?;
                    continue;
                }

                cancel_flag.store(false, Ordering::Release);
                *lock_unpoisoned(active_gen) = Some(id);
                let gen_res = handle_generate(
                    model,
                    ctx,
                    &mut snapshots,
                    &prefix_key,
                    id,
                    start_index,
                    count,
                    &segments,
                    max_tokens,
                    &stop,
                    &sampling,
                    cancel_flag,
                    stdout,
                );
                *lock_unpoisoned(active_gen) = None;

                match gen_res {
                    Ok(true) => {}
                    Ok(false) => {
                        emit(stdout, &WorkerEvent::Cancelled { id })?;
                    }
                    Err(err) => {
                        emit(
                            stdout,
                            &WorkerEvent::Error {
                                id: Some(id),
                                code: "generate_failed".to_string(),
                                message: err,
                            },
                        )?;
                    }
                }
            }
            WorkerCommand::Cancel { id } => {
                emit(stdout, &WorkerEvent::Cancelled { id })?;
            }
            WorkerCommand::Bench {
                prefix_key,
                segments,
                decode_tokens,
            } => {
                let Some(entry) = snapshots.get_prefix(&prefix_key) else {
                    emit(
                        stdout,
                        &WorkerEvent::Error {
                            id: None,
                            code: "missing_prefix".to_string(),
                            message: format!("prefix '{prefix_key}' has not been prepared"),
                        },
                    )?;
                    continue;
                };

                if let Err(err) = handle_bench(model, ctx, entry, &segments, decode_tokens, stdout)
                {
                    emit(
                        stdout,
                        &WorkerEvent::Error {
                            id: None,
                            code: "bench_failed".to_string(),
                            message: err,
                        },
                    )?;
                }
            }
        }
    }

    Ok(LoopControl::Shutdown)
}

#[allow(clippy::too_many_arguments)]
fn handle_generate(
    model: &LlamaModel,
    ctx: &mut LlamaContext<'_>,
    snapshots: &mut SnapshotStore,
    prefix_key: &str,
    id: u64,
    start_index: u8,
    count: u8,
    segments: &[TextSegment],
    max_tokens: u32,
    stop: &[String],
    sampling: &SamplingConfig,
    cancel: &AtomicBool,
    stdout: &mut impl Write,
) -> Result<bool, String> {
    if cancel.load(Ordering::Acquire) {
        return Ok(false);
    }

    let mut restored_from_cache = false;
    if snapshots.get_request(id, prefix_key).is_some() {
        restored_from_cache = true;
    } else {
        let prefix = snapshots
            .get_prefix(prefix_key)
            .ok_or_else(|| format!("missing prefix '{prefix_key}'"))?;
        restore_seq0(ctx, &prefix.state)?;

        let req_tokens = tokenize_segments(model, segments);
        let pos_base = i32::try_from(prefix.tokens).map_err(|_| "prefix too long".to_string())?;
        let (head_tokens, last_token) = req_tokens
            .split_last()
            .map(|(last, head)| (head, Some(*last)))
            .unwrap_or((&[], None));

        if matches!(
            decode_tokens(ctx, head_tokens, pos_base, false, Some(cancel))?,
            DecodeOutcome::Cancelled
        ) {
            return Ok(false);
        }
        let last_pos = pos_base + i32::try_from(head_tokens.len()).unwrap_or(0);
        let start_pos = pos_base + i32::try_from(req_tokens.len()).unwrap_or(0);
        let state = capture_seq0(ctx)?;
        snapshots.set_request(RequestState {
            id,
            prefix_key: prefix_key.to_string(),
            state,
            last_token,
            last_pos,
            start_pos,
            saved_at: Instant::now(),
        });
    }

    let req = snapshots
        .get_request(id, prefix_key)
        .ok_or_else(|| "request state disappeared".to_string())?;
    let last_token = req.last_token;
    let last_pos = req.last_pos;
    let start_pos = req.start_pos;
    let vocab = model.vocab();

    for offset in 0..count {
        if cancel.load(Ordering::Acquire) {
            return Ok(false);
        }

        let index = start_index.saturating_add(offset);
        if offset > 0 || restored_from_cache {
            let req = snapshots
                .get_request(id, prefix_key)
                .ok_or_else(|| "request state disappeared".to_string())?;
            restore_seq0(ctx, &req.state)?;
        }

        if cancel.load(Ordering::Acquire) {
            return Ok(false);
        }

        // Decode the final request token on every iteration so logits at `-1` are fresh
        // (`state_seq_set` restores KV/recurrent state, not the logits buffer).
        decode_last_token(ctx, last_token, last_pos)?;

        let gen_start = Instant::now();
        let mut sampler = build_sampler(index, sampling);
        let mut pos = start_pos;
        let mut text = String::new();
        let mut generated_tokens: u32 = 0;
        let mut truncated = false;
        let mut decoder_buf = Vec::with_capacity(32);

        while generated_tokens < max_tokens {
            if cancel.load(Ordering::Acquire) {
                return Ok(false);
            }

            let token = sampler.sample(ctx, -1);
            sampler.accept(token);

            if vocab.is_eog(token) {
                break;
            }

            decoder_buf.clear();
            vocab.token_to_piece_into(token, &mut decoder_buf, false, None);
            if !decoder_buf.is_empty() {
                let prev_len = text.len();
                let piece = String::from_utf8_lossy(&decoder_buf).into_owned();
                text.push_str(&piece);
                if let Some(stop_pos) = find_first_stop(&text, stop) {
                    if stop_pos > prev_len {
                        let partial = text[prev_len..stop_pos].to_string();
                        emit(
                            stdout,
                            &WorkerEvent::Token {
                                id,
                                index,
                                piece: partial,
                            },
                        )?;
                    }
                    text.truncate(stop_pos);
                    generated_tokens += 1;
                    break;
                }
                emit(stdout, &WorkerEvent::Token { id, index, piece })?;
            }

            generated_tokens += 1;
            if generated_tokens >= max_tokens {
                truncated = true;
                break;
            }

            if cancel.load(Ordering::Acquire) {
                return Ok(false);
            }

            let mut batch = LlamaBatch::new(1, 1);
            batch
                .add(token, pos, &[0], true)
                .map_err(|e| format!("batch add: {e}"))?;
            ctx.decode(&mut batch)
                .map_err(|e| format!("decode step: {e}"))?;
            pos += 1;
        }

        emit(
            stdout,
            &WorkerEvent::Done {
                id,
                index,
                text,
                tokens: generated_tokens,
                ms: gen_start.elapsed().as_millis() as u32,
                truncated,
            },
        )?;
    }

    Ok(true)
}

fn tokenize_segments(model: &LlamaModel, segments: &[TextSegment]) -> Vec<LlamaToken> {
    let vocab = model.vocab();
    let mut out = Vec::new();
    for seg in segments {
        let tokens = vocab.tokenize(seg.s.as_bytes(), false, seg.special);
        out.extend(tokens);
    }
    out
}

fn decode_tokens(
    ctx: &mut LlamaContext<'_>,
    tokens: &[LlamaToken],
    start_pos: i32,
    logits_last: bool,
    cancel: Option<&AtomicBool>,
) -> Result<DecodeOutcome, String> {
    if tokens.is_empty() {
        return Ok(DecodeOutcome::Completed);
    }

    let mut pos = start_pos;
    let total = tokens.len();
    let mut offset = 0;

    while offset < total {
        if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            return Ok(DecodeOutcome::Cancelled);
        }

        let end = (offset + PREFILL_CHUNK).min(total);
        let chunk = &tokens[offset..end];
        let mut batch = LlamaBatch::new(chunk.len(), 1);
        for (i, &tok) in chunk.iter().enumerate() {
            let is_very_last = logits_last && (offset + i + 1 == total);
            batch
                .add(tok, pos, &[0], is_very_last)
                .map_err(|e| format!("batch add: {e}"))?;
            pos += 1;
        }
        ctx.decode(&mut batch)
            .map_err(|e| format!("decode chunk: {e}"))?;
        offset = end;
    }

    Ok(DecodeOutcome::Completed)
}

fn handle_bench(
    model: &LlamaModel,
    ctx: &mut LlamaContext<'_>,
    prefix: &PrefixEntry,
    segments: &[TextSegment],
    decode_tokens_target: u32,
    stdout: &mut impl Write,
) -> Result<(), String> {
    ctx.clear_kv_cache();
    ctx.state_seq_set(&prefix.state, 0)
        .map_err(|e| format!("state_seq_set: {e}"))?;

    let req_tokens = tokenize_segments(model, segments);
    let pos_base = i32::try_from(prefix.tokens).map_err(|_| "prefix too long".to_string())?;

    let prefill_start = Instant::now();
    decode_tokens(ctx, &req_tokens, pos_base, true, None)?;
    let prefill_ms = prefill_start.elapsed().as_millis() as u64;

    let start_pos = pos_base + i32::try_from(req_tokens.len()).unwrap_or(0);
    let mut sampler = LlamaSampler::greedy();
    let decode_start = Instant::now();

    for pos in (start_pos..).take(decode_tokens_target as usize) {
        let token = sampler.sample(ctx, -1);
        sampler.accept(token);

        let mut batch = LlamaBatch::new(1, 1);
        batch
            .add(token, pos, &[0], true)
            .map_err(|e| format!("batch add: {e}"))?;
        ctx.decode(&mut batch)
            .map_err(|e| format!("decode step: {e}"))?;
    }

    let decode_ms = decode_start.elapsed().as_millis() as u64;
    emit(
        stdout,
        &WorkerEvent::BenchResult {
            prefill_tokens: req_tokens.len(),
            prefill_ms,
            decode_tokens: decode_tokens_target,
            decode_ms,
            peak_rss_bytes: peak_rss_bytes(),
        },
    )?;
    Ok(())
}

#[cfg(target_os = "windows")]
fn peak_rss_bytes() -> u64 {
    use std::mem::size_of;
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let mut pmc = PROCESS_MEMORY_COUNTERS_EX {
        cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        ..Default::default()
    };
    // SAFETY: `pmc.cb` is initialized to the struct size.
    let ok = unsafe {
        K32GetProcessMemoryInfo(
            GetCurrentProcess(),
            (&raw mut pmc).cast(),
            size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        )
    };
    if ok == 0 {
        0
    } else {
        pmc.PeakWorkingSetSize as u64
    }
}

#[cfg(not(target_os = "windows"))]
fn peak_rss_bytes() -> u64 {
    0
}

fn find_first_stop(text: &str, stops: &[String]) -> Option<usize> {
    stops.iter().filter_map(|s| text.find(s)).min()
}

fn read_command(stdin: &mut impl BufRead) -> Result<Option<WorkerCommand>, String> {
    let mut line = String::new();
    loop {
        line.clear();
        let n = stdin
            .read_line(&mut line)
            .map_err(|e| format!("stdin read: {e}"))?;
        if n == 0 {
            return Ok(None);
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cmd = serde_json::from_str::<WorkerCommand>(trimmed)
            .map_err(|e| format!("invalid command json: {e}"))?;
        return Ok(Some(cmd));
    }
}

fn emit(stdout: &mut impl Write, event: &WorkerEvent) -> Result<(), String> {
    let json = serde_json::to_string(event).map_err(|e| format!("serialize event: {e}"))?;
    writeln!(stdout, "{json}").map_err(|e| format!("stdout write: {e}"))?;
    stdout.flush().map_err(|e| format!("stdout flush: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn find_first_stop_picks_earliest_match() {
        let stops = vec!["<|im_end|>".to_string(), "<|endoftext|>".to_string()];
        assert_eq!(find_first_stop("hello world", &stops), None);
        assert_eq!(
            find_first_stop("hello<|endoftext|>more<|im_end|>", &stops),
            Some(5)
        );
        assert_eq!(find_first_stop("abc<|im_end|>", &stops), Some(3));
    }

    #[test]
    fn run_session_rejects_commands_before_load() {
        let mut backend = LlamaBackend::init().expect("backend init");
        backend.void_logs();
        let input = "{\"type\":\"cancel\",\"id\":7}\n{\"type\":\"shutdown\"}\n";
        let mut out = Vec::new();
        run_session(&backend, Cursor::new(input), &mut out).expect("run_session");

        let text = String::from_utf8(out).expect("utf8 output");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 1);
        let ev: WorkerEvent = serde_json::from_str(lines[0]).expect("parse event");
        assert!(matches!(ev, WorkerEvent::Error { ref code, .. } if code == "no_model"));
    }
}
