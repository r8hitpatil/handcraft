//! Application composition root wiring core services and OS adapters.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use handcraft_core::action::AssistRequest;
use handcraft_core::assist::{AssistRequestId, DefaultAssistService};
use handcraft_core::autostart::Autostart;
use handcraft_core::bridge::{CapturedText, TextBridge};
use handcraft_core::cache::{CacheService, DefaultCacheService, SqliteCacheStore};
use handcraft_core::catalog::{Catalog, PromptFormat};
use handcraft_core::db::Db;
use handcraft_core::engine_config::{EngineChoice, EngineConfigStore, Readiness};
use handcraft_core::error::CoreError;
use handcraft_core::hardware::HardwareProbe;
use handcraft_core::history::{DefaultHistoryService, HistoryService, SqliteHistoryStore};
use handcraft_core::inference::{
    ApiConfig, CommandHook, InferenceEngine, ModelConfig, SwitchableEngine, WorkerEngine,
};
use handcraft_core::models::{DefaultModelManager, InstalledModel, ModelManager};
use handcraft_core::prefs::{Prefs, PrefsStore};
use handcraft_core::settings::{SettingsStore, SqliteSettingsStore};
use handcraft_os::Adapters;
use thiserror::Error;

use crate::ui::popup::PopupState;

/// Errors raised while constructing [`AppState`].
#[derive(Debug, Error)]
pub enum BootstrapError {
    /// Core domain or database initialization failed.
    #[error(transparent)]
    Core(#[from] CoreError),
}

/// Ephemeral state for the currently open popup session.
pub struct ActivePopupSession {
    /// Captured text and target metadata.
    pub captured: CapturedText,
    /// Optional quick-fix suggestion.
    pub quick_fix: Option<String>,
    /// Whether the quick-fix check has completed for the current Fix run.
    pub quick_fix_checked: bool,
    /// AI suggestion texts indexed by card slot.
    pub suggestions: Vec<String>,
    /// Most recent assist request (used by `More` to continue generating).
    pub last_request: AssistRequest,
    /// Most recent popup view model.
    pub view: PopupState,
    /// Active assist request identifier, if any.
    pub request_id: Option<AssistRequestId>,
}

/// Shared application state and wired service graph.
// Some fields are wired here for upcoming UI pages (popup, cache, models).
#[allow(dead_code)]
pub struct AppState {
    /// Resolved application data directory.
    pub data_dir: PathBuf,
    /// Shared SQLite database handle.
    pub db: Arc<Db>,
    /// Key-value settings store.
    pub settings: Arc<dyn SettingsStore>,
    /// Encrypted suggestion cache service.
    pub cache: Arc<dyn CacheService>,
    /// Encrypted fix history service.
    pub history: Arc<dyn HistoryService>,
    /// Active inference engine (local worker or connected API).
    pub engine: Arc<dyn InferenceEngine>,
    /// The switchable engine behind [`Self::engine`].
    pub switch: Arc<SwitchableEngine>,
    /// Concrete local worker engine (the UI queries its acceleration state).
    pub worker: Arc<WorkerEngine>,
    /// Engine choice, API settings and the vault-held API key.
    pub engine_cfg: Arc<EngineConfigStore>,
    /// Small user preferences (auto mode, sound, accent, pill position).
    pub prefs: Arc<PrefsStore>,
    /// Hides the console window of spawned `curl` processes.
    pub api_command_hook: CommandHook,
    /// Cached preferences (the settings database is read once, then kept here).
    pub prefs_cache: RwLock<Prefs>,
    /// Input seen before this moment is our own (a paste, an undo) and is not typing.
    pub quiet_until: Mutex<std::time::Instant>,
    /// Auto mode controller, set once the UI exists.
    pub auto: std::sync::OnceLock<Arc<handcraft_core::autofix::AutoFixController>>,
    /// Counts cache/history writes to trigger periodic storage cleanup every 20 writes.
    pub storage_writes: std::sync::atomic::AtomicU64,
    /// Installed model manager.
    pub models: Arc<dyn ModelManager>,
    /// Writing assist orchestrator.
    pub assist: Arc<DefaultAssistService>,
    /// OS login autostart adapter.
    pub autostart: Arc<dyn Autostart>,
    /// OS text capture and replacement bridge.
    pub bridge: Arc<dyn TextBridge>,
    /// Loaded model catalog.
    pub catalog: Arc<Catalog>,
    /// Optional OS hardware probe.
    pub probe: Option<Arc<dyn HardwareProbe>>,
    /// Whether the startup probe reported a discrete-style GPU (any non-Intel adapter).
    pub has_discrete_gpu: bool,
    /// Active model configuration, if any.
    pub active_model: RwLock<Option<ModelConfig>>,
    /// Active popup session state.
    pub popup_session: Mutex<Option<ActivePopupSession>>,
}

impl AppState {
    /// Builds [`AppState`] from `data_dir` and OS `adapters`.
    pub fn build(data_dir: PathBuf, adapters: Adapters) -> Result<Arc<Self>, BootstrapError> {
        let db = Arc::new(Db::open(data_dir.join("handcraft.db")).map_err(CoreError::from)?);
        let settings: Arc<dyn SettingsStore> = Arc::new(SqliteSettingsStore::new(Arc::clone(&db)));
        let cache_store = Arc::new(SqliteCacheStore::new(Arc::clone(&db)));
        let vault = adapters.vault;
        let cache: Arc<dyn CacheService> =
            Arc::new(DefaultCacheService::new(cache_store, Arc::clone(&vault)));
        let history_store = Arc::new(SqliteHistoryStore::new(Arc::clone(&db)));
        let history: Arc<dyn HistoryService> = Arc::new(DefaultHistoryService::new(
            history_store,
            Arc::clone(&vault),
        ));
        let engine_cfg = Arc::new(EngineConfigStore::new(
            Arc::clone(&settings),
            Arc::clone(&vault),
        ));
        let prefs = Arc::new(PrefsStore::new(Arc::clone(&settings)));
        let configure_command = adapters.configure_command;
        let api_command_hook: CommandHook = Arc::new(move |cmd| configure_command(cmd, true));

        let prefer_avx2 = cpu_has_avx2();
        let initial_prefs = prefs.load().unwrap_or_default();
        let has_discrete_gpu = probe_has_discrete_gpu(adapters.probe.as_ref(), &data_dir);
        let prefer_gpu = has_discrete_gpu && initial_prefs.use_gpu;
        let configure_tokio = adapters.configure_tokio_command;
        let worker_engine = Arc::new(
            match WorkerEngine::from_current_exe(prefer_avx2, prefer_gpu) {
                Ok(engine) => engine,
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "worker binary not found next to executable; deferring failure until inference"
                    );
                    WorkerEngine::new(PathBuf::from("handcraft-worker"))
                }
            }
            .with_command_hook(Arc::new(move |cmd| configure_tokio(cmd, true))),
        );
        if let Some(backend) = worker_engine.gpu_backend() {
            tracing::info!(backend, "using the GPU worker build for local inference");
        } else if has_discrete_gpu && !initial_prefs.use_gpu {
            tracing::info!("GPU acceleration is off in settings; using the CPU worker");
        } else if has_discrete_gpu {
            tracing::info!("GPU detected but no GPU worker build found; using the CPU worker");
        }

        let local_engine: Arc<dyn InferenceEngine> = worker_engine.clone();
        let switch = Arc::new(SwitchableEngine::new(local_engine));
        let engine: Arc<dyn InferenceEngine> = switch.clone();
        let models: Arc<dyn ModelManager> = Arc::new(
            DefaultModelManager::new(Arc::clone(&db)).with_models_dir(data_dir.join("models")),
        );
        let catalog = Arc::new(Catalog::load().map_err(CoreError::from)?);

        let assist = Arc::new(DefaultAssistService::new(
            Arc::clone(&engine),
            Arc::clone(&cache),
        ));

        let mut initial_model = None;
        match models.active() {
            Ok(Some(installed)) => {
                if let Some(config) = model_config_from_catalog(&catalog, &installed) {
                    assist.set_model(Some(config.clone()));
                    initial_model = Some(config);
                }
            }
            Ok(None) => {}
            Err(err) => {
                tracing::warn!(error = %err, "failed to read active model at startup");
            }
        }

        Ok(Arc::new(Self {
            data_dir,
            db,
            settings,
            cache,
            history,
            engine,
            switch,
            worker: worker_engine,
            engine_cfg,
            prefs,
            api_command_hook,
            prefs_cache: RwLock::new(initial_prefs),
            quiet_until: Mutex::new(std::time::Instant::now()),
            auto: std::sync::OnceLock::new(),
            storage_writes: std::sync::atomic::AtomicU64::new(0),
            models,
            assist,
            autostart: adapters.autostart,
            bridge: adapters.bridge,
            catalog,
            probe: adapters.probe,
            has_discrete_gpu,
            active_model: RwLock::new(initial_model),
            popup_session: Mutex::new(None),
        }))
    }

    /// Returns the currently active [`ModelConfig`], if any.
    pub fn active_model_config(&self) -> Option<ModelConfig> {
        match self.active_model.read() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    /// Records the active local [`ModelConfig`] and points the assist service at the right engine.
    pub fn set_active_model_config(&self, config: Option<ModelConfig>) {
        match self.active_model.write() {
            Ok(mut guard) => *guard = config,
            Err(poisoned) => *poisoned.into_inner() = config,
        }
        self.sync_assist_model();
    }

    /// Points the assist service at the connected API (with a synthetic model id) or at the
    /// active local model.
    pub fn sync_assist_model(&self) {
        let model = match self.switch.active_api() {
            Some(_) => self.api_model_config(),
            None => self.active_model_config(),
        };
        self.assist.set_model(model);
    }

    /// Returns the currently active model ID (local or API), or `"unknown"`.
    pub fn current_model_id(&self) -> String {
        if self.switch.active_api().is_some()
            && let Some(cfg) = self.api_model_config()
        {
            return cfg.id;
        }
        self.active_model_config()
            .map(|c| c.id)
            .unwrap_or_else(|| "unknown".to_string())
    }

    /// Runs storage cleanup using the current preferences.
    pub fn run_storage_cleanup(
        &self,
    ) -> Result<handcraft_core::storage_cleaner::CleanReport, handcraft_core::db::DbError> {
        let prefs = self.prefs_now();
        let limit_bytes = u64::from(prefs.storage_limit_mb.clamp(20, 50)) * 1024 * 1024;
        handcraft_core::storage_cleaner::clean_storage(
            &self.db,
            handcraft_core::storage_cleaner::CleanOptions {
                auto_clean: prefs.storage_auto_clean,
                limit_bytes,
                only_marked: prefs.clean_only_marked,
                history_max_days: prefs.history_max_days,
            },
        )
    }

    /// Increments the write counter and schedules background cleanup every 20 writes.
    pub fn record_storage_write_and_maybe_clean(self: &Arc<Self>) {
        let count = self
            .storage_writes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        if count.is_multiple_of(20) {
            let st = Arc::clone(self);
            tokio::task::spawn_blocking(move || {
                if let Err(err) = st.run_storage_cleanup() {
                    tracing::warn!(error = %err, "periodic storage cleanup failed");
                }
            });
        }
    }

    fn api_model_config(&self) -> Option<ModelConfig> {
        let api = self.engine_cfg.api_settings().ok().flatten()?;
        let prompt_format = self
            .catalog
            .prompt_formats
            .get("qwen35_chatml")
            .or_else(|| self.catalog.prompt_formats.values().next())
            .cloned()?;
        Some(ModelConfig {
            id: format!("api:{}:{}", api.provider.id(), api.model),
            path: PathBuf::new(),
            sha256: String::new(),
            prompt_format,
            ram_required_mb: 0,
        })
    }

    /// What the active engine can do right now.
    pub fn readiness(&self) -> Readiness {
        let local = self.active_model_config().map(|c| c.id);
        self.engine_cfg
            .readiness(local.as_deref())
            .unwrap_or(Readiness::NeedsSetup)
    }

    /// Current preferences.
    pub fn prefs_now(&self) -> Prefs {
        match self.prefs_cache.read() {
            Ok(g) => g.clone(),
            Err(p) => p.into_inner().clone(),
        }
    }

    /// Saves preferences and updates the cache.
    pub fn set_prefs(&self, prefs: Prefs) {
        if let Err(err) = self.prefs.save(&prefs) {
            tracing::warn!(error = %err, "failed to save preferences");
        }
        match self.prefs_cache.write() {
            Ok(mut g) => *g = prefs,
            Err(p) => *p.into_inner() = prefs,
        }
    }

    /// Marks the next `millis` of input as ours (a paste or an undo), not the person typing.
    pub fn ignore_input_for(&self, millis: u64) {
        let until = std::time::Instant::now() + std::time::Duration::from_millis(millis);
        match self.quiet_until.lock() {
            Ok(mut g) => *g = until,
            Err(p) => *p.into_inner() = until,
        }
    }

    /// `true` while input should be treated as our own.
    pub fn input_is_ours(&self) -> bool {
        let until = match self.quiet_until.lock() {
            Ok(g) => *g,
            Err(p) => *p.into_inner(),
        };
        std::time::Instant::now() < until
    }

    /// Applies the stored engine choice: connects the API (freeing the local model) or
    /// returns to the local model.
    pub async fn apply_engine_choice(&self) -> Readiness {
        let wants_api = matches!(self.engine_cfg.choice(), Ok(EngineChoice::Api));
        let api: Option<ApiConfig> = if wants_api {
            self.engine_cfg.api_config().ok().flatten()
        } else {
            None
        };
        match api {
            Some(cfg) => {
                let cfg = cfg.with_command_hook(Arc::clone(&self.api_command_hook));
                if let Err(err) = self.switch.connect_api(cfg).await {
                    tracing::warn!(error = %err, "unloading the local model failed");
                }
            }
            None => self.switch.disconnect_api(),
        }
        self.sync_assist_model();
        self.readiness()
    }

    /// Resolves a [`ModelConfig`] for `installed` using [`Self::catalog`].
    pub fn model_config_for(&self, installed: &InstalledModel) -> Option<ModelConfig> {
        model_config_from_catalog(&self.catalog, installed)
    }
}

fn model_config_from_catalog(catalog: &Catalog, installed: &InstalledModel) -> Option<ModelConfig> {
    let catalog_model = catalog.models.iter().find(|m| m.id == installed.model_id);
    let prompt_format: PromptFormat = catalog_model
        .and_then(|m| catalog.prompt_formats.get(&m.prompt_format))
        .or_else(|| catalog.prompt_formats.get("qwen35_chatml"))
        .or_else(|| catalog.prompt_formats.values().next())
        .cloned()?;

    Some(ModelConfig {
        id: installed.model_id.clone(),
        path: installed.file_path.clone(),
        sha256: installed.sha256.clone(),
        prompt_format,
        ram_required_mb: catalog_model.map_or(0, |m| m.ram_required_mb),
    })
}

pub(crate) fn cpu_has_avx2() -> bool {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        std::arch::is_x86_feature_detected!("avx2")
    }
    #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
    {
        false
    }
}

/// `true` when the hardware probe reports a discrete-style GPU: any adapter whose name does
/// not contain "intel". Intel integrated graphics stay on the CPU worker by default (the
/// Vulkan worker would offload to shared RAM there); the `use_gpu` preference can still turn
/// GPU acceleration off explicitly.
///
/// Probe failures degrade to `false` so worker selection falls back to the CPU builds.
fn probe_has_discrete_gpu(probe: Option<&Arc<dyn HardwareProbe>>, data_dir: &Path) -> bool {
    let Some(probe) = probe else {
        tracing::debug!("no hardware probe configured; assuming no discrete GPU");
        return false;
    };
    match probe.probe(data_dir) {
        Ok(info) => {
            let discrete = info
                .gpu_names
                .iter()
                .any(|name| !name.to_ascii_lowercase().contains("intel"));
            if discrete {
                tracing::info!(gpus = ?info.gpu_names, "discrete GPU detected");
            }
            discrete
        }
        Err(err) => {
            tracing::warn!(error = %err, "hardware probe failed; assuming no discrete GPU");
            false
        }
    }
}
