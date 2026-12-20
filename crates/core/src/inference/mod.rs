//! Inference protocol, engine trait, and worker client.

pub mod api_client;
pub mod engine;
pub mod error;
pub mod protocol;
pub mod worker_client;

pub use api_client::{
    ApiConfig, ApiInferenceEngine, ApiProvider, ApiUsage, ApiUsageSnapshot, CommandHook,
    SwitchableEngine, normalize_model_name,
};
pub use engine::{
    BenchRequest, BenchResult, DEFAULT_N_CTX, EngineStatus, GenerateEvent, GenerateRequest,
    InferenceEngine, InferenceEvent, LoadInfo, ModelConfig, RuntimeParams,
};
pub use error::{ApiFailure, InferenceError};
pub use protocol::{SamplingConfig, TextSegment, WorkerCommand, WorkerEvent};
pub use worker_client::{
    WorkerClient, WorkerEngine, prefix_file_id, prefix_sha8, prune_stale_prefix_files,
    resolve_worker_exe,
};
