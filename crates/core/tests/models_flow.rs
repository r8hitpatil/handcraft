//! Integration tests for [`DefaultModelManager`] downloads, verification, cancellation, and deletion.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use handcraft_core::catalog::{
    Catalog, CatalogModel, LicenseInfo, ModelStatus, PromptFormat, RamSource,
};
use handcraft_core::db::Db;
use handcraft_core::hardware::{HardwareError, HardwareInfo, HardwareProbe};
use handcraft_core::inference::{
    BenchRequest, BenchResult, EngineStatus, GenerateRequest, InferenceEngine, InferenceError,
    InferenceEvent, LoadInfo, ModelConfig, RuntimeParams,
};
use handcraft_core::models::{
    DISK_SAFETY_MARGIN_BYTES, DefaultModelManager, DownloadJob, DownloadStatus, Downloader,
    ModelError, ModelManager,
};
use handcraft_core::{BoxFuture, CancelFlag};
use sha2::{Digest, Sha256};
use tokio::sync::{Notify, mpsc};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("handcraft-models-flow-{label}-{nanos}-{seq}"));
    std::fs::create_dir_all(&dir).expect("create test temp dir");
    dir
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn sample_catalog_model(id: &str, payload: &[u8]) -> CatalogModel {
    CatalogModel {
        id: id.to_string(),
        display_name: "Test Model".to_string(),
        family: "Qwen3".to_string(),
        params: "0.6B".to_string(),
        quant: "Q4_K_M".to_string(),
        file_name: format!("{id}.gguf"),
        url: format!(
            "https://huggingface.co/test/repo/resolve/0123456789abcdef0123456789abcdef01234567/{id}.gguf"
        ),
        size_bytes: payload.len() as u64,
        sha256: sha256_hex(payload),
        ram_required_mb: 512,
        ram_source: RamSource::Measured,
        languages: "English".to_string(),
        license: LicenseInfo {
            name: "Apache-2.0".to_string(),
            url: "https://www.apache.org/licenses/LICENSE-2.0".to_string(),
            commercial_use: true,
            note: String::new(),
        },
        context_length: 4096,
        prompt_format: "chatml".to_string(),
        description: String::new(),
        quality_rank: Some(1),
        status: ModelStatus::Approved,
        sampling: None,
    }
}

fn sample_catalog(models: Vec<CatalogModel>) -> Catalog {
    let mut prompt_formats = HashMap::new();
    prompt_formats.insert(
        "chatml".to_string(),
        PromptFormat {
            bos: String::new(),
            system: [
                "<|im_start|>system\n".to_string(),
                "<|im_end|>\n".to_string(),
            ],
            user: ["<|im_start|>user\n".to_string(), "<|im_end|>\n".to_string()],
            assistant_history: [
                "<|im_start|>assistant\n".to_string(),
                "<|im_end|>\n".to_string(),
            ],
            generation_prefix: "<|im_start|>assistant\n".to_string(),
            stop: vec!["<|im_end|>".to_string()],
        },
    );
    Catalog {
        schema_version: 2,
        prompt_formats,
        models,
    }
}

enum StubBehavior {
    WriteBytes(Vec<u8>),
    WritePartialAndWaitCancel {
        partial: Vec<u8>,
        started: Arc<Notify>,
    },
    ResumeRemaining(Vec<u8>),
}

struct StubDownloader {
    calls: AtomicUsize,
    behaviors: Mutex<Vec<StubBehavior>>,
}

impl StubDownloader {
    fn with_behaviors(behaviors: Vec<StubBehavior>) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            behaviors: Mutex::new(behaviors),
        }
    }

    fn call_count(&self) -> usize {
        self.calls.load(Ordering::Acquire)
    }
}

impl Downloader for StubDownloader {
    fn fetch<'a>(
        &'a self,
        _url: &'a str,
        part_path: &'a Path,
        cancel: CancelFlag,
    ) -> BoxFuture<'a, Result<(), ModelError>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::AcqRel);
            let behavior = {
                let mut guard = self.behaviors.lock().expect("lock stub behaviors");
                assert!(!guard.is_empty(), "unexpected extra downloader call");
                guard.remove(0)
            };

            match behavior {
                StubBehavior::WriteBytes(bytes) => {
                    tokio::fs::write(part_path, &bytes).await?;
                    Ok(())
                }
                StubBehavior::WritePartialAndWaitCancel { partial, started } => {
                    tokio::fs::write(part_path, &partial).await?;
                    started.notify_one();
                    while !cancel.is_cancelled() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    Err(ModelError::Cancelled)
                }
                StubBehavior::ResumeRemaining(full_bytes) => {
                    let existing_len = tokio::fs::metadata(part_path)
                        .await
                        .map(|m| m.len() as usize)
                        .unwrap_or(0);
                    assert!(
                        existing_len <= full_bytes.len(),
                        "partial file larger than expected full payload"
                    );
                    let mut current = if existing_len > 0 {
                        tokio::fs::read(part_path).await?
                    } else {
                        Vec::new()
                    };
                    current.extend_from_slice(&full_bytes[existing_len..]);
                    tokio::fs::write(part_path, &current).await?;
                    Ok(())
                }
            }
        })
    }
}

struct StubHardwareProbe {
    free_disk_bytes: u64,
}

impl HardwareProbe for StubHardwareProbe {
    fn probe(&self, _data_dir: &Path) -> Result<HardwareInfo, HardwareError> {
        Ok(HardwareInfo {
            total_ram_mb: 8192,
            avail_ram_mb: 4096,
            physical_cores: 4,
            logical_cores: 8,
            cpu_brand: "Test CPU".to_string(),
            has_avx2: true,
            has_fma: true,
            has_f16c: true,
            gpu_names: Vec::new(),
            free_disk_bytes: self.free_disk_bytes,
        })
    }
}

#[derive(Default)]
struct StubInferenceEngine {
    unload_calls: AtomicUsize,
}

impl StubInferenceEngine {
    fn unload_count(&self) -> usize {
        self.unload_calls.load(Ordering::Acquire)
    }
}

impl InferenceEngine for StubInferenceEngine {
    fn ensure_loaded<'a>(
        &'a self,
        _model: &'a ModelConfig,
        _params: RuntimeParams,
    ) -> BoxFuture<'a, Result<LoadInfo, InferenceError>> {
        Box::pin(async {
            Ok(LoadInfo {
                load_ms: 1,
                n_ctx_train: 4096,
                peak_rss_bytes: 100 * 1024 * 1024,
                already_loaded: false,
            })
        })
    }

    fn generate<'a>(
        &'a self,
        _req: GenerateRequest,
        _tx: mpsc::Sender<InferenceEvent>,
    ) -> BoxFuture<'a, Result<(), InferenceError>> {
        Box::pin(async { Ok(()) })
    }

    fn cancel(&self, _request_id: u64) {}

    fn unload(&self) -> BoxFuture<'_, Result<(), InferenceError>> {
        Box::pin(async move {
            self.unload_calls.fetch_add(1, Ordering::AcqRel);
            Ok(())
        })
    }

    fn bench(&self, _req: BenchRequest) -> BoxFuture<'_, Result<BenchResult, InferenceError>> {
        Box::pin(async {
            Ok(BenchResult {
                prefill_tokens: 100,
                prefill_ms: 1000,
                decode_tokens: 20,
                decode_ms: 1000,
                peak_rss_bytes: 100 * 1024 * 1024,
            })
        })
    }

    fn status(&self) -> EngineStatus {
        EngineStatus::Unloaded
    }
}

#[tokio::test]
async fn download_verifies_and_installs() {
    let dir = temp_dir("verify-install");
    let payload = b"GGUF-fake-valid-payload-for-download-test".to_vec();
    let model = sample_catalog_model("test-0.6b-q4km", &payload);

    let db = Arc::new(Db::open_in_memory().expect("open in-memory db"));
    let downloader = Arc::new(StubDownloader::with_behaviors(vec![
        StubBehavior::WriteBytes(payload.clone()),
    ]));
    let probe = Arc::new(StubHardwareProbe {
        free_disk_bytes: model.size_bytes + DISK_SAFETY_MARGIN_BYTES + 1024,
    });

    let manager = DefaultModelManager::new(db)
        .with_models_dir(&dir)
        .with_downloader(downloader)
        .with_hardware_probe(probe);

    let installed = manager.download(&model).await.expect("download succeeds");
    assert_eq!(installed.model_id, model.id);
    assert_eq!(installed.sha256, model.sha256);
    assert_eq!(installed.size_bytes, model.size_bytes);
    assert!(!installed.is_active);
    assert!(installed.file_path.exists());
    assert!(!dir.join(format!("{}.part", model.file_name)).exists());

    let listed = manager.installed().expect("list installed");
    assert_eq!(listed, vec![installed]);

    let job = manager
        .jobs()
        .get(&model.id)
        .expect("get job")
        .expect("job exists");
    assert_eq!(job.status, DownloadStatus::Completed);
    assert_eq!(job.downloaded_bytes, model.size_bytes);
    assert_eq!(job.error_message, None);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn checksum_mismatch_deletes_part() {
    let dir = temp_dir("checksum-mismatch");
    let expected_payload = b"GGUF-expected-payload-bytes".to_vec();
    let corrupted_payload = b"GGUF-corrupted-payload-byte".to_vec();
    assert_eq!(expected_payload.len(), corrupted_payload.len());

    let model = sample_catalog_model("corrupt-0.6b", &expected_payload);
    let db = Arc::new(Db::open_in_memory().expect("open in-memory db"));
    let downloader = Arc::new(StubDownloader::with_behaviors(vec![
        StubBehavior::WriteBytes(corrupted_payload),
    ]));

    let manager = DefaultModelManager::new(db)
        .with_models_dir(&dir)
        .with_downloader(downloader);

    let err = manager
        .download(&model)
        .await
        .expect_err("corrupted download must fail");
    assert!(matches!(err, ModelError::Corrupted));

    assert!(!dir.join(format!("{}.part", model.file_name)).exists());
    assert!(!dir.join(&model.file_name).exists());
    assert!(manager.installed().expect("installed empty").is_empty());

    let job = manager
        .jobs()
        .get(&model.id)
        .expect("get job")
        .expect("job exists");
    assert_eq!(job.status, DownloadStatus::Failed);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn cancel_keeps_part_for_resume() {
    let dir = temp_dir("cancel-resume");
    let full_payload = b"GGUF-part-one-and-part-two-combined-payload".to_vec();
    let partial_payload = full_payload[..14].to_vec();
    let model = sample_catalog_model("resume-0.6b", &full_payload);

    let started = Arc::new(Notify::new());
    let db = Arc::new(Db::open_in_memory().expect("open in-memory db"));
    let downloader = Arc::new(StubDownloader::with_behaviors(vec![
        StubBehavior::WritePartialAndWaitCancel {
            partial: partial_payload.clone(),
            started: Arc::clone(&started),
        },
        StubBehavior::ResumeRemaining(full_payload.clone()),
    ]));

    let manager = Arc::new(
        DefaultModelManager::new(db)
            .with_models_dir(&dir)
            .with_downloader(downloader),
    );

    let manager_for_task = Arc::clone(&manager);
    let model_for_task = model.clone();
    let handle = tokio::spawn(async move { manager_for_task.download(&model_for_task).await });

    started.notified().await;
    manager
        .cancel_download(&model.id)
        .expect("cancel_download succeeds");

    let err = handle
        .await
        .expect("join download task")
        .expect_err("cancelled download returns error");
    assert!(matches!(err, ModelError::Cancelled));

    let part_path = dir.join(format!("{}.part", model.file_name));
    assert!(part_path.exists(), ".part file must be kept on cancel");
    assert_eq!(
        std::fs::read(&part_path).expect("read .part"),
        partial_payload
    );

    let paused_job = manager
        .jobs()
        .get(&model.id)
        .expect("get job")
        .expect("job exists");
    assert_eq!(paused_job.status, DownloadStatus::Paused);
    assert_eq!(paused_job.downloaded_bytes, partial_payload.len() as u64);

    // Resume the download and verify it completes with the full payload.
    let installed = manager
        .download(&model)
        .await
        .expect("resumed download succeeds");
    assert_eq!(installed.model_id, model.id);
    assert!(!part_path.exists());
    assert_eq!(
        std::fs::read(&installed.file_path).expect("read final gguf"),
        full_payload
    );

    let completed_job = manager
        .jobs()
        .get(&model.id)
        .expect("get job")
        .expect("job exists");
    assert_eq!(completed_job.status, DownloadStatus::Completed);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn insufficient_disk_is_refused() {
    let dir = temp_dir("insufficient-disk");
    let payload = b"GGUF-disk-check-payload".to_vec();
    let model = sample_catalog_model("disk-0.6b", &payload);

    let db = Arc::new(Db::open_in_memory().expect("open in-memory db"));
    let downloader = Arc::new(StubDownloader::with_behaviors(Vec::new()));
    let available = model.size_bytes + DISK_SAFETY_MARGIN_BYTES - 1;
    let probe = Arc::new(StubHardwareProbe {
        free_disk_bytes: available,
    });

    let manager = DefaultModelManager::new(db)
        .with_models_dir(&dir)
        .with_downloader(Arc::clone(&downloader) as Arc<dyn Downloader>)
        .with_hardware_probe(probe);

    let err = manager
        .download(&model)
        .await
        .expect_err("insufficient disk space must be refused");
    match err {
        ModelError::InsufficientDiskSpace {
            needed_bytes,
            available_bytes,
        } => {
            assert_eq!(needed_bytes, model.size_bytes + DISK_SAFETY_MARGIN_BYTES);
            assert_eq!(available_bytes, available);
        }
        other => panic!("expected InsufficientDiskSpace, got {other:?}"),
    }

    assert_eq!(downloader.call_count(), 0);
    assert!(manager.jobs().get(&model.id).expect("get job").is_none());
    assert!(!dir.join(format!("{}.part", model.file_name)).exists());

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn delete_active_unloads_first() {
    let dir = temp_dir("delete-active");
    let payload = b"GGUF-active-model-to-delete".to_vec();
    let model = sample_catalog_model("active-0.6b", &payload);

    let db = Arc::new(Db::open_in_memory().expect("open in-memory db"));
    let downloader = Arc::new(StubDownloader::with_behaviors(vec![
        StubBehavior::WriteBytes(payload),
    ]));
    let engine = Arc::new(StubInferenceEngine::default());

    let manager = DefaultModelManager::new(db)
        .with_models_dir(&dir)
        .with_downloader(downloader)
        .with_engine(Arc::clone(&engine) as Arc<dyn InferenceEngine>);

    let installed = manager.download(&model).await.expect("download model");
    manager.set_active(&installed.model_id).expect("set active");
    assert_eq!(
        manager.active().expect("active").map(|m| m.model_id),
        Some(model.id.clone())
    );

    manager
        .delete(&model.id)
        .await
        .expect("delete active model");

    assert_eq!(engine.unload_count(), 1);
    assert_eq!(manager.active().expect("active cleared"), None);
    assert!(manager.installed().expect("installed empty").is_empty());
    assert!(!installed.file_path.exists());
    assert!(manager.jobs().get(&model.id).expect("get job").is_none());

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn resume_pending_downloads_completes_interrupted_job() {
    let dir = temp_dir("resume-pending");
    let full_payload = b"GGUF-interrupted-download-payload".to_vec();
    let partial_payload = full_payload[..10].to_vec();
    let model = sample_catalog_model("pending-0.6b", &full_payload);
    let catalog = sample_catalog(vec![model.clone()]);

    let part_path = dir.join(format!("{}.part", model.file_name));
    std::fs::write(&part_path, &partial_payload).expect("seed .part");

    let db = Arc::new(Db::open_in_memory().expect("open in-memory db"));
    let downloader = Arc::new(StubDownloader::with_behaviors(vec![
        StubBehavior::ResumeRemaining(full_payload.clone()),
    ]));
    let manager = DefaultModelManager::new(db)
        .with_models_dir(&dir)
        .with_downloader(downloader);

    manager
        .jobs()
        .upsert(&DownloadJob {
            model_id: model.id.clone(),
            url: model.url.clone(),
            part_path: part_path.clone(),
            total_bytes: model.size_bytes,
            downloaded_bytes: partial_payload.len() as u64,
            status: DownloadStatus::Downloading,
            error_message: None,
            updated_at: 100,
        })
        .expect("seed interrupted job");

    let resumed = manager
        .resume_pending_downloads(&catalog)
        .await
        .expect("resume pending downloads");
    assert_eq!(resumed.len(), 1);
    assert_eq!(resumed[0].model_id, model.id);
    assert!(!part_path.exists());
    assert_eq!(
        std::fs::read(&resumed[0].file_path).expect("read final gguf"),
        full_payload
    );

    let _ = std::fs::remove_dir_all(&dir);
}
