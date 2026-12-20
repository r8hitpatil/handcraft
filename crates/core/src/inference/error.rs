//! Errors from the inference worker and protocol client.

use thiserror::Error;

/// Failure while starting, communicating with, or running the model worker.
#[derive(Debug, Error)]
pub enum InferenceError {
    /// The worker executable was not found.
    #[error("Inference worker executable not found.")]
    WorkerMissing,

    /// The model file does not exist or failed to load.
    #[error("Model file not found or couldn't be loaded: {0}")]
    LoadFailed(String),

    /// The worker exited unexpectedly or closed its pipe.
    #[error("The model stopped unexpectedly. Try again.")]
    WorkerExited,

    /// The worker exited unexpectedly or closed its pipe.
    #[error("The model stopped unexpectedly. Try again.")]
    WorkerCrashed(String),

    /// The worker reported an execution error.
    #[error("Inference error ({code}): {message}")]
    WorkerError {
        /// Machine-readable error code from the worker.
        code: String,
        /// Human-readable error message.
        message: String,
    },

    /// Protocol serialization or I/O failure.
    #[error("Worker communication error: {0}")]
    Io(#[from] std::io::Error),

    /// Malformed JSON line from the worker.
    #[error("Malformed worker message: {0}")]
    Protocol(String),

    /// A third-party API request failed.
    #[error("{0}")]
    Api(ApiFailure),
}

/// Why a third-party API request failed. Messages are safe to show to the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ApiFailure {
    /// No network or the host could not be reached.
    #[error("Can't reach the API. Check your connection.")]
    Offline,
    /// The request took too long.
    #[error("The API took too long to answer.")]
    Timeout,
    /// The provider is rate limiting requests.
    #[error("The API is rate limiting requests. Try again in a moment.")]
    RateLimited,
    /// The key was refused (401/403).
    #[error("The API key was rejected.")]
    KeyRejected,
    /// The requested model name was not found or is deprecated.
    #[error("That model name wasn't found for this provider. Check the spelling.")]
    ModelNotFound,
    /// The provider failed (5xx).
    #[error("The API had a problem. Try again later.")]
    Server,
    /// The endpoint address is not allowed (must be https, or http on this PC).
    #[error("The API address must start with https://.")]
    InsecureUrl,
    /// Anything else.
    #[error("The API request failed.")]
    Other,
}

impl ApiFailure {
    /// Maps an HTTP status code to a failure kind.
    pub fn from_status(status: u16) -> Self {
        match status {
            401 | 403 => Self::KeyRejected,
            404 => Self::ModelNotFound,
            408 => Self::Timeout,
            429 => Self::RateLimited,
            500..=599 => Self::Server,
            _ => Self::Other,
        }
    }

    /// Short label for the pill.
    pub fn short_label(self) -> &'static str {
        match self {
            Self::Offline => "API unreachable",
            Self::Timeout => "API timed out",
            Self::RateLimited => "Rate limited · pausing",
            Self::KeyRejected => "API key rejected",
            Self::ModelNotFound => "Model not found",
            Self::Server => "API unavailable",
            Self::InsecureUrl => "API address not allowed",
            Self::Other => "API error",
        }
    }
}
