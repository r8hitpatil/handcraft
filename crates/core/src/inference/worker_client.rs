//! Worker process client (`WorkerEngine` implementing `InferenceEngine`) and legacy `WorkerClient`
//! used by the developer tools.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader as AsyncBufReader};
use tokio::process::{
    Child as AsyncChild, ChildStdout as AsyncChildStdout, Command as AsyncCommand,
};
use tokio::sync::{Mutex as AsyncMutex, mpsc, watch};
use tracing::{debug, info, warn};

use crate::BoxFuture;
use crate::constant::{TEMPLATE_VERSION, WORKER_IDLE_TIMEOUT};
use crate::models::download::CommandConfigureHook;
use crate::prompt::{PromptAction, assemble_prefix};

use super::engine::{
    BenchRequest, BenchResult, EngineStatus, GenerateRequest, InferenceEngine, InferenceEvent,
    LoadInfo, ModelConfig, RuntimeParams,
};
use super::error::InferenceError;
use super::protocol::{SamplingConfig, TextSegment, WorkerCommand, WorkerEvent};

const WORKER_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_CONSECUTIVE_LOAD_CRASHES: u32 = 2;
const IDLE_CHECK_INTERVAL: Duration = Duration::from_secs(30);

/// Resolves the best CPU worker executable in `exe_dir`.
///
/// Prefers `handcraft-worker-avx2` when `prefer_avx2` is `true`, otherwise
/// `handcraft-worker-compat`, falling back to `handcraft-worker` in the same directory.
/// Returns `None` when none of them exist.
fn resolve_cpu_worker_exe(exe_dir: &Path, prefer_avx2: bool) -> Option<PathBuf> {
    let suffix = std::env::consts::EXE_SUFFIX;
    let preferred_name = if prefer_avx2 {
        "handcraft-worker-avx2"
    } else {
        "handcraft-worker-compat"
    };
    let preferred = exe_dir.join(format!("{preferred_name}{suffix}"));
    if preferred.is_file() {
        return Some(preferred);
    }

    let fallback = exe_dir.join(format!("handcraft-worker{suffix}"));
    if fallback.is_file() {
        return Some(fallback);
    }

    None
}

/// GPU worker builds in resolution order: the universal Vulkan build first, then the CUDA
/// build (an optional NVIDIA add-on for now).
const GPU_WORKER_BASES: [&str; 2] = ["handcraft-worker-vulkan", "handcraft-worker-cuda"];

/// Resolves the best GPU worker executable in `exe_dir`, or `None` when no GPU build exists.
fn resolve_gpu_worker_exe(exe_dir: &Path) -> Option<PathBuf> {
    let suffix = std::env::consts::EXE_SUFFIX;
    GPU_WORKER_BASES
        .iter()
        .map(|base| exe_dir.join(format!("{base}{suffix}")))
        .find(|path| path.is_file())
}

/// Resolves the worker executable in `exe_dir`.
///
/// Prefers a GPU worker build (Vulkan first, then CUDA) when `prefer_gpu` is `true`, otherwise
/// the best CPU worker (`handcraft-worker-avx2` or `handcraft-worker-compat` per `prefer_avx2`),
/// falling back to `handcraft-worker`. Returns [`InferenceError::WorkerMissing`] only when none
/// of these exist.
pub fn resolve_worker_exe(
    exe_dir: &Path,
    prefer_avx2: bool,
    prefer_gpu: bool,
) -> Result<PathBuf, InferenceError> {
    if prefer_gpu && let Some(gpu) = resolve_gpu_worker_exe(exe_dir) {
        return Ok(gpu);
    }

    resolve_cpu_worker_exe(exe_dir, prefer_avx2).ok_or(InferenceError::WorkerMissing)
}

/// `true` when `exe` is a GPU worker build (`handcraft-worker-vulkan` or `handcraft-worker-cuda`).
fn is_gpu_worker_exe(exe: &Path) -> bool {
    exe.file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| stem.ends_with("-cuda") || stem.ends_with("-vulkan"))
}

/// Computes the 8-character hex prefix of a model SHA-256 string.
pub fn prefix_sha8(sha256: &str) -> &str {
    let end = sha256.len().min(8);
    &sha256[..end]
}

/// Builds the prefix-state `file_id` (`"<sha8>-t<TEMPLATE_VERSION>-<key>"`).
pub fn prefix_file_id(sha256: &str, action: PromptAction) -> String {
    format!(
        "{}-t{TEMPLATE_VERSION}-{}",
        prefix_sha8(sha256),
        action.as_str()
    )
}

/// Deletes stale prefix-state `.bin` (and leftover `.tmp`) files from `prefix_dir`.
///
/// When `active_sha8` is `Some(sha8)`, any `.bin` file whose stem does not begin with
/// `"{sha8}-t{template_version}-"` is removed. When `active_sha8` is `None`, any `.bin` file
/// whose `-t<ver>-` segment does not match `template_version` is removed.
pub fn prune_stale_prefix_files(
    prefix_dir: &Path,
    active_sha8: Option<&str>,
    template_version: u32,
) -> std::io::Result<usize> {
    if !prefix_dir.exists() {
        return Ok(0);
    }

    let version_marker = format!("-t{template_version}-");
    let mut removed = 0usize;

    for entry in std::fs::read_dir(prefix_dir)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            continue;
        };

        if ext == "tmp" {
            if std::fs::remove_file(&path).is_ok() {
                removed += 1;
            }
            continue;
        }

        if ext != "bin" {
            continue;
        }

        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        let keep = match active_sha8 {
            Some(sha8) => stem.starts_with(&format!("{sha8}{version_marker}")),
            None => stem.contains(&version_marker),
        };

        if !keep && std::fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }

    Ok(removed)
}

struct SharedState {
    status: EngineStatus,
    cmd_tx: Option<mpsc::UnboundedSender<WorkerCommand>>,
    load_crashes: HashMap<String, u32>,
    last_activity: Option<tokio::time::Instant>,
    /// Worker executable currently launched.
    worker_exe: PathBuf,
    /// CPU worker to switch to when the CUDA worker keeps failing to load.
    fallback_exe: Option<PathBuf>,
    /// Consecutive load failures observed on the CUDA worker.
    cuda_failures: u32,
}

struct WorkerProcess {
    child: AsyncChild,
    stdout: AsyncBufReader<AsyncChildStdout>,
    cmd_tx: mpsc::UnboundedSender<WorkerCommand>,
    model: ModelConfig,
    n_ctx_train: u32,
    peak_rss_bytes: u64,
    registered_prefixes: HashSet<PromptAction>,
}

/// Async [`InferenceEngine`] backed by a `handcraft-worker` child process.
pub struct WorkerEngine {
    configure_cmd: Option<CommandConfigureHook>,
    state: Mutex<SharedState>,
    op_lock: AsyncMutex<Option<WorkerProcess>>,
}

impl WorkerEngine {
    /// Creates a [`WorkerEngine`] targeting `worker_exe`.
    pub fn new(worker_exe: PathBuf) -> Self {
        Self {
            configure_cmd: None,
            state: Mutex::new(SharedState {
                status: EngineStatus::Unloaded,
                cmd_tx: None,
                load_crashes: HashMap::new(),
                last_activity: None,
                worker_exe,
                fallback_exe: None,
                cuda_failures: 0,
            }),
            op_lock: AsyncMutex::new(None),
        }
    }

    /// Creates a [`WorkerEngine`] by resolving the worker binary next to the current executable.
    ///
    /// When `prefer_gpu` is set and a GPU worker build exists next to the executable (Vulkan
    /// first, then CUDA), that build is chosen and the best CPU worker is kept as a fallback for
    /// repeated GPU load failures.
    pub fn from_current_exe(prefer_avx2: bool, prefer_gpu: bool) -> Result<Self, InferenceError> {
        let exe = std::env::current_exe()?;
        let dir = exe.parent().ok_or(InferenceError::WorkerMissing)?;
        let worker_exe = resolve_worker_exe(dir, prefer_avx2, prefer_gpu)?;
        let fallback_exe = if is_gpu_worker_exe(&worker_exe) {
            resolve_cpu_worker_exe(dir, prefer_avx2)
        } else {
            None
        };
        Ok(Self::new(worker_exe).with_fallback_exe(fallback_exe))
    }

    /// Creates a [`WorkerEngine`] for the host CPU's AVX2 capability (`handcraft-worker-compat` when `!has_avx2`).
    pub fn from_hardware(has_avx2: bool) -> Result<Self, InferenceError> {
        Self::from_current_exe(has_avx2, false)
    }

    /// Sets the CPU worker executable used when the primary worker (e.g. the CUDA build)
    /// repeatedly fails to load.
    pub fn with_fallback_exe(self, fallback_exe: Option<PathBuf>) -> Self {
        self.lock_state().fallback_exe = fallback_exe;
        self
    }

    /// Returns the worker executable the engine currently launches.
    pub fn worker_exe(&self) -> PathBuf {
        self.lock_state().worker_exe.clone()
    }

    /// `true` when the engine currently points at a GPU worker build (Vulkan or CUDA).
    pub fn is_gpu_worker(&self) -> bool {
        is_gpu_worker_exe(&self.lock_state().worker_exe)
    }

    /// The backend of the currently selected GPU worker build: `"vulkan"`, `"cuda"`, or `None`
    /// for CPU workers.
    pub fn gpu_backend(&self) -> Option<&'static str> {
        let exe = self.lock_state().worker_exe.clone();
        let stem = exe.file_stem().and_then(|s| s.to_str())?;
        if stem.ends_with("-vulkan") {
            Some("vulkan")
        } else if stem.ends_with("-cuda") {
            Some("cuda")
        } else {
            None
        }
    }

    /// Re-resolves the worker build (GPU vs CPU) next to `exe_dir` and unloads any loaded model.
    ///
    /// When the resolution picks the build that is already active, this is a cheap no-op and a
    /// loaded worker is left running. Otherwise the loaded worker is shut down, per-model crash
    /// counts are cleared, and the next [`InferenceEngine::ensure_loaded`] spawns the new build.
    pub async fn reselect_worker(
        &self,
        exe_dir: &Path,
        prefer_avx2: bool,
        prefer_gpu: bool,
    ) -> Result<(), InferenceError> {
        let worker_exe = resolve_worker_exe(exe_dir, prefer_avx2, prefer_gpu)?;
        let fallback_exe = if is_gpu_worker_exe(&worker_exe) {
            resolve_cpu_worker_exe(exe_dir, prefer_avx2)
        } else {
            None
        };

        {
            let state = self.lock_state();
            if state.worker_exe == worker_exe {
                // Already on this build; keep any loaded worker running.
                return Ok(());
            }
        }

        let mut guard = self.op_lock.lock().await;
        self.set_cmd_tx(None);
        self.clear_activity();
        if let Some(old_proc) = guard.take() {
            shutdown_process(old_proc).await;
        }

        debug!(worker_exe = %worker_exe.display(), "switched the local worker build");
        {
            let mut state = self.lock_state();
            state.worker_exe = worker_exe;
            state.fallback_exe = fallback_exe;
            state.cuda_failures = 0;
            state.load_crashes.clear();
        }
        self.set_status(EngineStatus::Unloaded);
        Ok(())
    }

    /// Attaches an OS command-configuration hook (e.g. `CREATE_NO_WINDOW`).
    pub fn with_command_hook(mut self, hook: CommandConfigureHook) -> Self {
        self.configure_cmd = Some(hook);
        self
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, SharedState> {
        match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn set_status(&self, status: EngineStatus) {
        self.lock_state().status = status;
    }

    fn set_cmd_tx(&self, cmd_tx: Option<mpsc::UnboundedSender<WorkerCommand>>) {
        self.lock_state().cmd_tx = cmd_tx;
    }

    fn touch_activity(&self) {
        self.lock_state().last_activity = Some(tokio::time::Instant::now());
    }

    fn clear_activity(&self) {
        self.lock_state().last_activity = None;
    }

    /// Returns the timestamp of the most recent `ensure_loaded`, `generate`, or `bench` activity.
    pub fn last_activity(&self) -> Option<tokio::time::Instant> {
        self.lock_state().last_activity
    }

    /// Unloads the worker if it has been idle for at least `timeout` as of `now`.
    ///
    /// Returns `true` if a loaded model was unloaded.
    pub fn unload_if_idle_at(
        &self,
        now: tokio::time::Instant,
        timeout: Duration,
    ) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            {
                let guard = self.lock_state();
                let is_ready = matches!(guard.status, EngineStatus::Ready { .. });
                let expired = guard
                    .last_activity
                    .is_some_and(|ts| now.saturating_duration_since(ts) >= timeout);
                if !is_ready || !expired {
                    return false;
                }
            }

            let Ok(mut op_guard) = self.op_lock.try_lock() else {
                return false;
            };

            {
                let mut state = self.lock_state();
                let is_ready = matches!(state.status, EngineStatus::Ready { .. });
                let expired = state
                    .last_activity
                    .is_some_and(|ts| now.saturating_duration_since(ts) >= timeout);
                if !is_ready || !expired {
                    return false;
                }
                state.cmd_tx = None;
                state.status = EngineStatus::Unloaded;
                state.last_activity = None;
            }

            if let Some(proc) = op_guard.take() {
                shutdown_process(proc).await;
            }
            debug!("worker unloaded after idle timeout");
            true
        })
    }

    /// Spawns a background task that periodically unloads the worker after [`WORKER_IDLE_TIMEOUT`].
    pub fn spawn_idle_watcher(
        engine: Arc<Self>,
        mut shutdown: watch::Receiver<bool>,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(IDLE_CHECK_INTERVAL);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = ticker.tick() => {
                        engine.unload_if_idle().await;
                    }
                    changed = shutdown.changed() => {
                        if changed.is_err() || *shutdown.borrow() {
                            break;
                        }
                    }
                }
            }
        })
    }

    #[cfg(test)]
    fn mark_ready_for_test(&self, model_id: &str) {
        let mut guard = self.lock_state();
        guard.status = EngineStatus::Ready {
            model_id: model_id.to_string(),
        };
        guard.last_activity = Some(tokio::time::Instant::now());
    }

    fn is_model_disabled(&self, model_id: &str) -> bool {
        self.lock_state()
            .load_crashes
            .get(model_id)
            .copied()
            .unwrap_or(0)
            >= MAX_CONSECUTIVE_LOAD_CRASHES
    }

    fn clear_load_crashes(&self, model_id: &str) {
        self.lock_state().load_crashes.remove(model_id);
    }

    fn record_load_crash(&self, model_id: &str) -> u32 {
        let mut guard = self.lock_state();
        let count = guard.load_crashes.entry(model_id.to_owned()).or_insert(0);
        *count = count.saturating_add(1);
        *count
    }

    /// Records a successful load: clears per-model crash and CUDA failure counts, wires up
    /// the command channel, and marks the engine ready.
    fn record_load_success(&self, model: &ModelConfig, proc: &WorkerProcess) {
        self.clear_load_crashes(&model.id);
        self.lock_state().cuda_failures = 0;
        self.set_cmd_tx(Some(proc.cmd_tx.clone()));
        self.set_status(EngineStatus::Ready {
            model_id: model.id.clone(),
        });
        self.touch_activity();
    }

    /// Records a failed load: drops the command channel, clears activity, counts load crashes
    /// per model, and marks the engine failed.
    fn record_load_failure(&self, model: &ModelConfig, err: &InferenceError) {
        self.set_cmd_tx(None);
        self.clear_activity();
        if is_load_crash(err) {
            let crashes = self.record_load_crash(&model.id);
            if crashes >= MAX_CONSECUTIVE_LOAD_CRASHES {
                warn!(
                    model_id = %model.id,
                    crashes,
                    "model crashed repeatedly while loading; disabling until restart"
                );
            }
        }
        self.set_status(EngineStatus::Failed(err.to_string()));
    }

    /// If the active worker is a CUDA build and load failures have reached
    /// [`MAX_CONSECUTIVE_LOAD_CRASHES`], switches the engine to the CPU fallback worker.
    ///
    /// Returns `true` when the engine switched and the caller should retry the load once on
    /// the fallback worker. Model-specific errors (e.g. a corrupt model file) never trigger
    /// the demotion.
    fn demote_to_fallback_on_failure(&self, err: &InferenceError) -> bool {
        if !is_worker_load_failure(err) {
            return false;
        }
        let mut guard = self.lock_state();
        let Some(fallback) = guard.fallback_exe.clone() else {
            return false;
        };
        if guard.worker_exe == fallback {
            // Already demoted; further failures are CPU-worker failures.
            return false;
        }
        guard.cuda_failures = guard.cuda_failures.saturating_add(1);
        if guard.cuda_failures < MAX_CONSECUTIVE_LOAD_CRASHES {
            return false;
        }
        warn!(
            worker_exe = %guard.worker_exe.display(),
            fallback = %fallback.display(),
            "CUDA worker failed to load repeatedly; falling back to the CPU worker"
        );
        guard.worker_exe = fallback;
        guard.cuda_failures = 0;
        true
    }

    async fn spawn_and_load(
        &self,
        model: &ModelConfig,
        params: &RuntimeParams,
    ) -> Result<WorkerProcess, InferenceError> {
        let worker_exe = self.lock_state().worker_exe.clone();
        if !worker_exe.is_file() {
            return Err(InferenceError::WorkerMissing);
        }

        if !params.prefix_dir.as_os_str().is_empty() {
            if let Err(err) = std::fs::create_dir_all(&params.prefix_dir) {
                warn!(error = %err, "failed to create prefix_dir");
            }
            if let Err(err) = prune_stale_prefix_files(
                &params.prefix_dir,
                Some(prefix_sha8(&model.sha256)),
                TEMPLATE_VERSION,
            ) {
                warn!(error = %err, "failed to prune stale prefix files");
            }
        }

        let mut cmd = AsyncCommand::new(&worker_exe);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        if let Some(hook) = &self.configure_cmd {
            hook(&mut cmd);
        }

        let mut child = cmd.spawn()?;
        let stdin = child.stdin.take().ok_or(InferenceError::WorkerExited)?;
        let stdout_raw = child.stdout.take().ok_or(InferenceError::WorkerExited)?;
        if let Some(stderr_raw) = child.stderr.take() {
            tokio::spawn(async move {
                let mut reader = AsyncBufReader::new(stderr_raw).lines();
                while let Ok(Some(line)) = reader.next_line().await {
                    debug!(target: "handcraft_worker", "{line}");
                }
            });
        }

        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<WorkerCommand>();
        tokio::spawn(async move {
            let mut stdin = stdin;
            while let Some(command) = cmd_rx.recv().await {
                let Ok(json) = serde_json::to_string(&command) else {
                    continue;
                };
                if stdin.write_all(json.as_bytes()).await.is_err() {
                    break;
                }
                if stdin.write_all(b"\n").await.is_err() {
                    break;
                }
                if stdin.flush().await.is_err() {
                    break;
                }
            }
        });

        let mut stdout = AsyncBufReader::new(stdout_raw);
        match read_event_async(&mut stdout).await? {
            WorkerEvent::Hello { .. } => {}
            WorkerEvent::Error { code, message, .. } => {
                return Err(InferenceError::WorkerError { code, message });
            }
            other => {
                return Err(InferenceError::Protocol(format!(
                    "expected hello event, got {other:?}"
                )));
            }
        }

        send_cmd(
            &cmd_tx,
            WorkerCommand::Load {
                model_path: model.path.to_string_lossy().into_owned(),
                n_ctx: params.n_ctx,
                n_threads: params.n_threads,
                n_threads_batch: params.n_threads_batch,
                use_mmap: params.use_mmap,
                prefix_dir: params.prefix_dir.to_string_lossy().into_owned(),
            },
        )?;

        let (n_ctx_train, peak_rss_bytes, load_ms) = match read_event_async(&mut stdout).await? {
            WorkerEvent::Loaded {
                load_ms,
                n_ctx_train,
                peak_rss_bytes,
            } => (n_ctx_train, peak_rss_bytes, load_ms),
            WorkerEvent::Error { code, message, .. } => {
                return Err(InferenceError::WorkerError { code, message });
            }
            other => {
                return Err(InferenceError::Protocol(format!(
                    "expected loaded event, got {other:?}"
                )));
            }
        };

        debug!(model_id = %model.id, load_ms, n_ctx_train, "worker model loaded");

        Ok(WorkerProcess {
            child,
            stdout,
            cmd_tx,
            model: model.clone(),
            n_ctx_train,
            peak_rss_bytes,
            registered_prefixes: HashSet::new(),
        })
    }
}

impl InferenceEngine for WorkerEngine {
    fn ensure_loaded<'a>(
        &'a self,
        model: &'a ModelConfig,
        params: RuntimeParams,
    ) -> BoxFuture<'a, Result<LoadInfo, InferenceError>> {
        Box::pin(async move {
            let mut guard = self.op_lock.lock().await;

            if let Some(proc) = guard.as_mut() {
                let alive = matches!(proc.child.try_wait(), Ok(None));
                if alive && proc.model.id == model.id {
                    self.touch_activity();
                    return Ok(LoadInfo {
                        load_ms: 0,
                        n_ctx_train: proc.n_ctx_train,
                        peak_rss_bytes: proc.peak_rss_bytes,
                        already_loaded: true,
                    });
                }
            }

            if self.is_model_disabled(&model.id) {
                let msg = format!(
                    "model '{}' crashed {MAX_CONSECUTIVE_LOAD_CRASHES} times while loading and is disabled until restart",
                    model.id
                );
                self.set_status(EngineStatus::Failed(msg.clone()));
                return Err(InferenceError::LoadFailed(msg));
            }

            if let Some(old_proc) = guard.take() {
                self.set_cmd_tx(None);
                shutdown_process(old_proc).await;
            }

            self.set_status(EngineStatus::Loading);
            let proc = match self.spawn_and_load(model, &params).await {
                Ok(proc) => {
                    self.record_load_success(model, &proc);
                    proc
                }
                Err(err) => {
                    // Repeated CUDA load crashes demote the engine to the CPU worker;
                    // retry the load once there before giving up.
                    if self.demote_to_fallback_on_failure(&err) {
                        match self.spawn_and_load(model, &params).await {
                            Ok(proc) => {
                                self.record_load_success(model, &proc);
                                proc
                            }
                            Err(err) => {
                                self.record_load_failure(model, &err);
                                return Err(err);
                            }
                        }
                    } else {
                        self.record_load_failure(model, &err);
                        return Err(err);
                    }
                }
            };
            let info = LoadInfo {
                load_ms: 0,
                n_ctx_train: proc.n_ctx_train,
                peak_rss_bytes: proc.peak_rss_bytes,
                already_loaded: false,
            };
            *guard = Some(proc);
            Ok(info)
        })
    }

    fn generate<'a>(
        &'a self,
        req: GenerateRequest,
        events: mpsc::Sender<InferenceEvent>,
    ) -> BoxFuture<'a, Result<(), InferenceError>> {
        Box::pin(async move {
            let mut guard = self.op_lock.lock().await;
            let Some(proc) = guard.as_mut() else {
                return Err(InferenceError::LoadFailed("no model loaded".to_string()));
            };

            let model_id = proc.model.id.clone();
            let request_id = req.id;
            let action = req.action.as_str();
            let gpu_worker = self.is_gpu_worker();
            self.set_status(EngineStatus::Busy);
            self.touch_activity();

            if let Err(err) = ensure_prefix_registered(proc, req.action).await {
                if matches!(err, InferenceError::WorkerExited) {
                    *guard = None;
                    self.set_cmd_tx(None);
                    self.clear_activity();
                    self.set_status(EngineStatus::Failed(err.to_string()));
                } else {
                    self.touch_activity();
                    self.set_status(EngineStatus::Ready { model_id });
                }
                return Err(err);
            }

            let count = req.count;
            if let Err(err) = send_cmd(
                &proc.cmd_tx,
                WorkerCommand::Generate {
                    id: req.id,
                    prefix_key: req.action.as_str().to_string(),
                    segments: req.segments,
                    start_index: req.start_index,
                    count: req.count,
                    max_tokens: req.max_tokens,
                    stop: req.stop,
                    sampling: req.sampling,
                },
            ) {
                *guard = None;
                self.set_cmd_tx(None);
                self.clear_activity();
                self.set_status(EngineStatus::Failed(err.to_string()));
                return Err(err);
            }

            let mut done_count = 0usize;
            let mut total_tokens = 0u64;
            let mut total_ms = 0u64;
            while done_count < usize::from(count) {
                match read_event_async(&mut proc.stdout).await {
                    Ok(WorkerEvent::Token { id, index, piece }) => {
                        // Intentionally ignore: caller may have dropped the receiver on cancel.
                        let _ = events
                            .send(InferenceEvent::Token {
                                request_id: id,
                                index,
                                piece,
                            })
                            .await;
                    }
                    Ok(WorkerEvent::Done {
                        id,
                        index,
                        text,
                        tokens,
                        ms,
                        truncated,
                    }) => {
                        done_count += 1;
                        total_tokens += u64::from(tokens);
                        total_ms += u64::from(ms);
                        // Intentionally ignore: caller may have dropped the receiver.
                        let _ = events
                            .send(InferenceEvent::Done {
                                request_id: id,
                                index,
                                text,
                                tokens,
                                ms,
                                truncated,
                            })
                            .await;
                    }
                    Ok(WorkerEvent::Cancelled { id }) => {
                        // Intentionally ignore: caller may have dropped the receiver.
                        let _ = events
                            .send(InferenceEvent::Cancelled { request_id: id })
                            .await;
                        break;
                    }
                    Ok(WorkerEvent::Error { code, message, .. }) => {
                        self.touch_activity();
                        self.set_status(EngineStatus::Ready { model_id });
                        return Err(InferenceError::WorkerError { code, message });
                    }
                    Ok(other) => {
                        self.touch_activity();
                        self.set_status(EngineStatus::Ready { model_id });
                        return Err(InferenceError::Protocol(format!(
                            "unexpected event during generate: {other:?}"
                        )));
                    }
                    Err(err) => {
                        if matches!(err, InferenceError::WorkerExited) {
                            *guard = None;
                            self.set_cmd_tx(None);
                            self.clear_activity();
                            self.set_status(EngineStatus::Failed(err.to_string()));
                        } else {
                            self.touch_activity();
                            self.set_status(EngineStatus::Ready { model_id });
                        }
                        return Err(err);
                    }
                }
            }

            if total_ms > 0 {
                let tok_s = total_tokens as f64 * 1000.0 / total_ms as f64;
                info!(
                    model_id = %model_id,
                    request_id,
                    action,
                    suggestions = done_count,
                    tokens = total_tokens,
                    ms = total_ms,
                    tok_s = format!("{tok_s:.1}"),
                    gpu = gpu_worker,
                    "local inference throughput"
                );
            }

            self.touch_activity();
            self.set_status(EngineStatus::Ready { model_id });
            Ok(())
        })
    }

    fn cancel(&self, request_id: u64) {
        let guard = self.lock_state();
        if let Some(tx) = &guard.cmd_tx {
            // Intentionally ignore: worker may have already exited.
            let _ = tx.send(WorkerCommand::Cancel { id: request_id });
        }
    }

    fn unload(&self) -> BoxFuture<'_, Result<(), InferenceError>> {
        Box::pin(async move {
            let mut guard = self.op_lock.lock().await;
            self.set_cmd_tx(None);
            self.clear_activity();
            self.set_status(EngineStatus::Unloaded);
            if let Some(proc) = guard.take() {
                shutdown_process(proc).await;
            }
            Ok(())
        })
    }

    fn unload_if_idle(&self) -> BoxFuture<'_, bool> {
        self.unload_if_idle_at(tokio::time::Instant::now(), WORKER_IDLE_TIMEOUT)
    }

    fn bench(&self, req: BenchRequest) -> BoxFuture<'_, Result<BenchResult, InferenceError>> {
        Box::pin(async move {
            let mut guard = self.op_lock.lock().await;
            let Some(proc) = guard.as_mut() else {
                return Err(InferenceError::LoadFailed("no model loaded".to_string()));
            };

            let model_id = proc.model.id.clone();
            self.set_status(EngineStatus::Busy);
            self.touch_activity();

            if let Err(err) = ensure_prefix_registered(proc, req.action).await {
                if matches!(err, InferenceError::WorkerExited) {
                    *guard = None;
                    self.set_cmd_tx(None);
                    self.clear_activity();
                    self.set_status(EngineStatus::Failed(err.to_string()));
                } else {
                    self.touch_activity();
                    self.set_status(EngineStatus::Ready { model_id });
                }
                return Err(err);
            }

            if let Err(err) = send_cmd(
                &proc.cmd_tx,
                WorkerCommand::Bench {
                    prefix_key: req.action.as_str().to_string(),
                    segments: req.segments,
                    decode_tokens: req.decode_tokens,
                },
            ) {
                *guard = None;
                self.set_cmd_tx(None);
                self.clear_activity();
                self.set_status(EngineStatus::Failed(err.to_string()));
                return Err(err);
            }

            let result = match read_event_async(&mut proc.stdout).await {
                Ok(WorkerEvent::BenchResult {
                    prefill_tokens,
                    prefill_ms,
                    decode_tokens,
                    decode_ms,
                    peak_rss_bytes,
                }) => Ok(BenchResult {
                    prefill_tokens,
                    prefill_ms,
                    decode_tokens,
                    decode_ms,
                    peak_rss_bytes,
                }),
                Ok(WorkerEvent::Error { code, message, .. }) => {
                    Err(InferenceError::WorkerError { code, message })
                }
                Ok(other) => Err(InferenceError::Protocol(format!(
                    "expected bench_result event, got {other:?}"
                ))),
                Err(err) => {
                    if matches!(err, InferenceError::WorkerExited) {
                        *guard = None;
                        self.set_cmd_tx(None);
                        self.clear_activity();
                        self.set_status(EngineStatus::Failed(err.to_string()));
                        return Err(err);
                    }
                    Err(err)
                }
            };

            self.touch_activity();
            self.set_status(EngineStatus::Ready { model_id });
            result
        })
    }

    fn status(&self) -> EngineStatus {
        self.lock_state().status.clone()
    }
}

async fn ensure_prefix_registered(
    proc: &mut WorkerProcess,
    action: PromptAction,
) -> Result<(), InferenceError> {
    if proc.registered_prefixes.contains(&action) {
        return Ok(());
    }

    let file_id = prefix_file_id(&proc.model.sha256, action);
    let text_segments = assemble_prefix(&proc.model.prompt_format, action);
    send_cmd(
        &proc.cmd_tx,
        WorkerCommand::Prefix {
            key: action.as_str().to_string(),
            file_id,
            text_segments,
        },
    )?;

    match read_event_async(&mut proc.stdout).await? {
        WorkerEvent::PrefixReady { .. } => {
            proc.registered_prefixes.insert(action);
            Ok(())
        }
        WorkerEvent::Error { code, message, .. } => {
            Err(InferenceError::WorkerError { code, message })
        }
        other => Err(InferenceError::Protocol(format!(
            "expected prefix_ready event, got {other:?}"
        ))),
    }
}

fn is_load_crash(err: &InferenceError) -> bool {
    matches!(
        err,
        InferenceError::WorkerExited | InferenceError::WorkerCrashed(_) | InferenceError::Io(_)
    )
}

/// `true` when `err` indicates the worker binary itself failed during load (spawn failure,
/// process crash, or a GPU-related worker error), as opposed to a model-specific
/// protocol error such as a corrupt model file.
fn is_worker_load_failure(err: &InferenceError) -> bool {
    if is_load_crash(err) {
        return true;
    }
    match err {
        InferenceError::WorkerError { code, message } => {
            let text = format!("{code} {message}").to_ascii_lowercase();
            text.contains("cuda")
                || text.contains("vulkan")
                || text.contains("gpu")
                || text.contains("vram")
        }
        _ => false,
    }
}

fn send_cmd(
    tx: &mpsc::UnboundedSender<WorkerCommand>,
    cmd: WorkerCommand,
) -> Result<(), InferenceError> {
    tx.send(cmd).map_err(|_| InferenceError::WorkerExited)
}

async fn read_event_async(
    reader: &mut AsyncBufReader<AsyncChildStdout>,
) -> Result<WorkerEvent, InferenceError> {
    let mut line = String::new();
    let n = reader.read_line(&mut line).await?;
    if n == 0 {
        return Err(InferenceError::WorkerExited);
    }
    serde_json::from_str::<WorkerEvent>(line.trim())
        .map_err(|e| InferenceError::Protocol(format!("{e}: {}", line.trim())))
}

async fn shutdown_process(mut proc: WorkerProcess) {
    // Intentionally ignore: worker may exit immediately.
    let _ = proc.cmd_tx.send(WorkerCommand::Shutdown);
    if tokio::time::timeout(WORKER_SHUTDOWN_TIMEOUT, proc.child.wait())
        .await
        .is_err()
    {
        // Intentionally ignore: best-effort kill on shutdown timeout.
        let _ = proc.child.kill().await;
        // Intentionally ignore: reap child handle.
        let _ = proc.child.wait().await;
    }
}

// ---------------------------------------------------------------------------
// Legacy synchronous WorkerClient for the developer tools
// ---------------------------------------------------------------------------

/// Minimal client driving a single `handcraft-worker` child process over stdin/stdout.
pub struct WorkerClient {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    hello_system_info: String,
}

impl WorkerClient {
    /// Spawns `worker_exe` and waits for its initial `hello` event.
    pub fn spawn(worker_exe: &Path) -> Result<Self, InferenceError> {
        if !worker_exe.exists() {
            return Err(InferenceError::WorkerMissing);
        }

        let mut child = Command::new(worker_exe)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| InferenceError::WorkerCrashed("missing stdin pipe".to_string()))?;
        let stdout_raw = child
            .stdout
            .take()
            .ok_or_else(|| InferenceError::WorkerCrashed("missing stdout pipe".to_string()))?;
        let mut stdout = BufReader::new(stdout_raw);

        let hello_system_info = match read_event(&mut stdout)? {
            WorkerEvent::Hello { system_info, .. } => system_info,
            other => {
                return Err(InferenceError::Protocol(format!(
                    "expected hello event, got {other:?}"
                )));
            }
        };

        Ok(Self {
            child,
            stdin,
            stdout,
            hello_system_info,
        })
    }

    /// Returns the `system_info` string reported in the worker's `hello` handshake.
    pub fn system_info(&self) -> &str {
        &self.hello_system_info
    }

    /// Returns the OS process ID of the running worker child.
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Sends `bench` and waits for `bench_result`.
    pub fn bench(
        &mut self,
        prefix_key: &str,
        segments: Vec<TextSegment>,
        decode_tokens: u32,
    ) -> Result<(usize, u64, u32, u64, u64), InferenceError> {
        self.send(&WorkerCommand::Bench {
            prefix_key: prefix_key.to_string(),
            segments,
            decode_tokens,
        })?;

        match read_event(&mut self.stdout)? {
            WorkerEvent::BenchResult {
                prefill_tokens,
                prefill_ms,
                decode_tokens,
                decode_ms,
                peak_rss_bytes,
            } => Ok((
                prefill_tokens,
                prefill_ms,
                decode_tokens,
                decode_ms,
                peak_rss_bytes,
            )),
            WorkerEvent::Error { code, message, .. } => {
                Err(InferenceError::WorkerError { code, message })
            }
            other => Err(InferenceError::Protocol(format!(
                "expected bench_result event, got {other:?}"
            ))),
        }
    }

    /// Sends `load` and waits for `loaded` (returns `(load_ms, n_ctx_train, peak_rss_bytes)`).
    pub fn load(
        &mut self,
        model_path: &Path,
        n_ctx: u32,
        n_threads: i32,
        n_threads_batch: i32,
        use_mmap: bool,
        prefix_dir: &Path,
    ) -> Result<(u64, u32, u64), InferenceError> {
        self.send(&WorkerCommand::Load {
            model_path: model_path.to_string_lossy().into_owned(),
            n_ctx,
            n_threads,
            n_threads_batch,
            use_mmap,
            prefix_dir: prefix_dir.to_string_lossy().into_owned(),
        })?;

        match read_event(&mut self.stdout)? {
            WorkerEvent::Loaded {
                load_ms,
                n_ctx_train,
                peak_rss_bytes,
            } => Ok((load_ms, n_ctx_train, peak_rss_bytes)),
            WorkerEvent::Error { code, message, .. } => {
                Err(InferenceError::WorkerError { code, message })
            }
            other => Err(InferenceError::Protocol(format!(
                "expected loaded event, got {other:?}"
            ))),
        }
    }

    /// Sends `prefix` and waits for `prefix_ready` (returns `(tokens, ms, state_bytes, from_file)`).
    pub fn prefix(
        &mut self,
        key: &str,
        file_id: &str,
        text_segments: Vec<TextSegment>,
    ) -> Result<(usize, u64, usize, bool), InferenceError> {
        self.send(&WorkerCommand::Prefix {
            key: key.to_string(),
            file_id: file_id.to_string(),
            text_segments,
        })?;

        match read_event(&mut self.stdout)? {
            WorkerEvent::PrefixReady {
                tokens,
                ms,
                state_bytes,
                from_file,
                ..
            } => Ok((tokens, ms, state_bytes, from_file)),
            WorkerEvent::Error { code, message, .. } => {
                Err(InferenceError::WorkerError { code, message })
            }
            other => Err(InferenceError::Protocol(format!(
                "expected prefix_ready event, got {other:?}"
            ))),
        }
    }

    /// Tokenizes `segments` using the loaded model's vocabulary.
    pub fn tokenize(&mut self, segments: Vec<TextSegment>) -> Result<Vec<i32>, InferenceError> {
        self.send(&WorkerCommand::Tokenize { segments })?;
        match read_event(&mut self.stdout)? {
            WorkerEvent::Tokens { ids } => Ok(ids),
            WorkerEvent::Error { code, message, .. } => {
                Err(InferenceError::WorkerError { code, message })
            }
            other => Err(InferenceError::Protocol(format!(
                "expected tokens event, got {other:?}"
            ))),
        }
    }

    /// Sends `generate` and collects all `Done` events until `count` completions arrive.
    #[allow(clippy::too_many_arguments)]
    pub fn generate(
        &mut self,
        id: u64,
        prefix_key: &str,
        segments: Vec<TextSegment>,
        start_index: u8,
        count: u8,
        max_tokens: u32,
        stop: Vec<String>,
        sampling: SamplingConfig,
    ) -> Result<Vec<WorkerEvent>, InferenceError> {
        self.send(&WorkerCommand::Generate {
            id,
            prefix_key: prefix_key.to_string(),
            segments,
            start_index,
            count,
            max_tokens,
            stop,
            sampling,
        })?;

        let mut done_events = Vec::with_capacity(usize::from(count));
        while done_events.len() < usize::from(count) {
            match read_event(&mut self.stdout)? {
                ev @ WorkerEvent::Done { .. } => done_events.push(ev),
                WorkerEvent::Token { .. } => {}
                WorkerEvent::Cancelled { .. } => break,
                WorkerEvent::Error { code, message, .. } => {
                    return Err(InferenceError::WorkerError { code, message });
                }
                other => {
                    return Err(InferenceError::Protocol(format!(
                        "unexpected event during generate: {other:?}"
                    )));
                }
            }
        }
        Ok(done_events)
    }

    /// Sends `shutdown` and waits for the worker process to exit.
    pub fn shutdown(mut self) -> Result<(), InferenceError> {
        // Intentionally ignore: worker may exit immediately after closing stdout.
        let _ = self.send(&WorkerCommand::Shutdown);
        // Intentionally ignore: best-effort wait on shutdown.
        let _ = self.child.wait();
        Ok(())
    }

    fn send(&mut self, cmd: &WorkerCommand) -> Result<(), InferenceError> {
        let json =
            serde_json::to_string(cmd).map_err(|e| InferenceError::Protocol(e.to_string()))?;
        writeln!(self.stdin, "{json}")?;
        self.stdin.flush()?;
        Ok(())
    }
}

impl Drop for WorkerClient {
    fn drop(&mut self) {
        // Intentionally ignore: ensure child does not outlive client.
        let _ = self.child.kill();
        // Intentionally ignore: reap child handle.
        let _ = self.child.wait();
    }
}

fn read_event(reader: &mut BufReader<ChildStdout>) -> Result<WorkerEvent, InferenceError> {
    let mut line = String::new();
    let n = reader.read_line(&mut line)?;
    if n == 0 {
        return Err(InferenceError::WorkerCrashed(
            "worker closed stdout".to_string(),
        ));
    }
    serde_json::from_str::<WorkerEvent>(line.trim())
        .map_err(|e| InferenceError::Protocol(format!("{e}: {}", line.trim())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::temp_dir;

    #[test]
    fn resolve_worker_exe_prefers_avx2_and_falls_back_to_default() {
        let dir = temp_dir("worker-lookup");
        let suffix = std::env::consts::EXE_SUFFIX;
        let fallback = dir.join(format!("handcraft-worker{suffix}"));
        std::fs::write(&fallback, b"").expect("write fallback");

        let resolved = resolve_worker_exe(&dir, true, false).expect("fallback should resolve");
        assert_eq!(resolved, fallback);

        let avx2 = dir.join(format!("handcraft-worker-avx2{suffix}"));
        std::fs::write(&avx2, b"").expect("write avx2");
        let resolved_avx2 = resolve_worker_exe(&dir, true, false).expect("avx2 should resolve");
        assert_eq!(resolved_avx2, avx2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_worker_exe_prefers_gpu_builds_and_falls_back_to_cpu_chain() {
        let dir = temp_dir("worker-gpu");
        let suffix = std::env::consts::EXE_SUFFIX;
        let vulkan = dir.join(format!("handcraft-worker-vulkan{suffix}"));
        let cuda = dir.join(format!("handcraft-worker-cuda{suffix}"));
        let avx2 = dir.join(format!("handcraft-worker-avx2{suffix}"));
        let plain = dir.join(format!("handcraft-worker{suffix}"));

        // Without any GPU build, the CPU chain still resolves.
        std::fs::write(&plain, b"").expect("write plain");
        assert_eq!(resolve_worker_exe(&dir, true, true).expect("plain"), plain);

        // The CUDA build is chosen when it is the only GPU build present.
        std::fs::write(&cuda, b"").expect("write cuda");
        assert_eq!(resolve_worker_exe(&dir, true, true).expect("cuda"), cuda);

        // The Vulkan build wins over CUDA when both exist.
        std::fs::write(&vulkan, b"").expect("write vulkan");
        assert_eq!(
            resolve_worker_exe(&dir, true, true).expect("vulkan"),
            vulkan
        );

        // Without the preference, the CPU chain wins even when GPU builds exist.
        std::fs::write(&avx2, b"").expect("write avx2");
        assert_eq!(resolve_worker_exe(&dir, true, false).expect("avx2"), avx2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_cpu_worker_exe_skips_gpu_builds() {
        let dir = temp_dir("worker-cpu-resolve");
        let suffix = std::env::consts::EXE_SUFFIX;
        let vulkan = dir.join(format!("handcraft-worker-vulkan{suffix}"));
        let cuda = dir.join(format!("handcraft-worker-cuda{suffix}"));
        let compat = dir.join(format!("handcraft-worker-compat{suffix}"));
        let plain = dir.join(format!("handcraft-worker{suffix}"));

        std::fs::write(&vulkan, b"").expect("write vulkan");
        std::fs::write(&cuda, b"").expect("write cuda");
        assert_eq!(resolve_cpu_worker_exe(&dir, false), None);

        std::fs::write(&plain, b"").expect("write plain");
        // AVX2 requested but missing: fall back to the plain worker.
        assert_eq!(resolve_cpu_worker_exe(&dir, true), Some(plain.clone()));

        std::fs::write(&compat, b"").expect("write compat");
        assert_eq!(resolve_cpu_worker_exe(&dir, false), Some(compat));
        assert_eq!(resolve_cpu_worker_exe(&dir, true), Some(plain));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compat_worker_chosen_without_avx2() {
        let dir = temp_dir("worker-compat");
        let suffix = std::env::consts::EXE_SUFFIX;
        let avx2 = dir.join(format!("handcraft-worker-avx2{suffix}"));
        let compat = dir.join(format!("handcraft-worker-compat{suffix}"));
        let fallback = dir.join(format!("handcraft-worker{suffix}"));

        for p in [&avx2, &compat, &fallback] {
            std::fs::write(p, b"").expect("write worker binary");
        }

        let resolved = resolve_worker_exe(&dir, false, false).expect("compat should resolve");
        assert_eq!(resolved, compat);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn repeated_cuda_failures_demote_to_fallback_worker() {
        let dir = temp_dir("worker-cuda-demote");
        let suffix = std::env::consts::EXE_SUFFIX;
        // Existing files that cannot actually be spawned: stand-ins for a CUDA build
        // whose runtime DLLs are missing on this machine.
        let cuda = dir.join(format!("handcraft-worker-cuda{suffix}"));
        let cpu = dir.join(format!("handcraft-worker{suffix}"));
        std::fs::write(&cuda, b"not an executable").expect("write cuda stub");
        std::fs::write(&cpu, b"not an executable").expect("write cpu stub");

        let engine = WorkerEngine::new(cuda.clone()).with_fallback_exe(Some(cpu.clone()));
        let model = ModelConfig {
            id: "test-model".to_string(),
            path: PathBuf::from("model.gguf"),
            sha256: "0123456789abcdef".to_string(),
            prompt_format: crate::catalog::PromptFormat {
                bos: String::new(),
                system: [String::new(), String::new()],
                user: [String::new(), String::new()],
                assistant_history: [String::new(), String::new()],
                generation_prefix: String::new(),
                stop: Vec::new(),
            },
            ram_required_mb: 0,
        };

        // First failure: recorded, but the engine keeps the CUDA worker.
        let err = engine
            .ensure_loaded(&model, RuntimeParams::default())
            .await
            .expect_err("cuda stub cannot spawn");
        assert!(matches!(err, InferenceError::Io(_)));
        assert_eq!(engine.worker_exe(), cuda);
        assert!(engine.is_gpu_worker());

        // Second failure: repeated CUDA crashes demote to the CPU worker and retry there.
        let err = engine
            .ensure_loaded(&model, RuntimeParams::default())
            .await
            .expect_err("cpu stub cannot spawn either");
        assert!(matches!(err, InferenceError::Io(_)));
        assert_eq!(engine.worker_exe(), cpu);
        assert!(!engine.is_gpu_worker());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn reselect_worker_switches_between_builds() {
        let dir = temp_dir("worker-reselect");
        let suffix = std::env::consts::EXE_SUFFIX;
        let cuda = dir.join(format!("handcraft-worker-cuda{suffix}"));
        let plain = dir.join(format!("handcraft-worker{suffix}"));
        std::fs::write(&cuda, b"stub").expect("write cuda stub");
        std::fs::write(&plain, b"stub").expect("write plain stub");

        let engine = WorkerEngine::new(cuda.clone());

        // Switch to the CPU build.
        engine
            .reselect_worker(&dir, false, false)
            .await
            .expect("reselect cpu");
        assert_eq!(engine.worker_exe(), plain);
        assert!(!engine.is_gpu_worker());

        // Switch back to the CUDA build.
        engine
            .reselect_worker(&dir, false, true)
            .await
            .expect("reselect cuda");
        assert_eq!(engine.worker_exe(), cuda);
        assert!(engine.is_gpu_worker());

        // Reselecting the active build is a no-op.
        engine
            .reselect_worker(&dir, false, true)
            .await
            .expect("reselect same");
        assert_eq!(engine.worker_exe(), cuda);

        // A directory without any worker build fails.
        let empty = temp_dir("worker-reselect-empty");
        let err = engine
            .reselect_worker(&empty, false, true)
            .await
            .expect_err("no worker builds present");
        assert!(matches!(err, InferenceError::WorkerMissing));

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&empty);
    }

    #[test]
    fn prune_stale_prefix_files_removes_mismatched_and_tmp() {
        let dir = temp_dir("prefix-prune");
        let keep = dir.join(format!("abcd1234-t{TEMPLATE_VERSION}-fix.bin"));
        let old_ver = dir.join("abcd1234-t1-fix.bin");
        let old_sha = dir.join(format!("deadbeef-t{TEMPLATE_VERSION}-fix.bin"));
        let tmp = dir.join("abcd1234-t3-fix.tmp");

        for p in [&keep, &old_ver, &old_sha, &tmp] {
            std::fs::write(p, b"x").expect("write prefix file");
        }

        let removed =
            prune_stale_prefix_files(&dir, Some("abcd1234"), TEMPLATE_VERSION).expect("prune");
        assert_eq!(removed, 3);
        assert!(keep.exists());
        assert!(!old_ver.exists());
        assert!(!old_sha.exists());
        assert!(!tmp.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(start_paused = true)]
    async fn unloads_after_idle_timeout() {
        let engine = Arc::new(WorkerEngine::new(PathBuf::from("nonexistent-worker")));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let watcher = WorkerEngine::spawn_idle_watcher(Arc::clone(&engine), shutdown_rx);

        engine.mark_ready_for_test("qwen3.5-0.8b-q4km");
        tokio::task::yield_now().await;
        assert_eq!(
            engine.status(),
            EngineStatus::Ready {
                model_id: "qwen3.5-0.8b-q4km".to_string(),
            }
        );

        tokio::time::advance(WORKER_IDLE_TIMEOUT - Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert!(matches!(engine.status(), EngineStatus::Ready { .. }));

        tokio::time::advance(IDLE_CHECK_INTERVAL + Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert_eq!(engine.status(), EngineStatus::Unloaded);
        assert!(engine.last_activity().is_none());

        let _ = shutdown_tx.send(true);
        watcher.await.expect("watcher task should exit cleanly");
    }
}
