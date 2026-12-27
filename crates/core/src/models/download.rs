//! Resumable, SHA-256-verified model downloader over OS `curl`.

use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tracing::{info, warn};

use crate::{BoxFuture, CancelFlag};

use super::error::ModelError;

const TRUSTED_HF_PREFIX: &str = "https://huggingface.co/";
const SHA256_CHUNK_BYTES: usize = 1024 * 1024;
const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Hook for applying OS-specific flags (e.g. `CREATE_NO_WINDOW`) to spawned commands.
pub type CommandConfigureHook = Arc<dyn Fn(&mut Command) + Send + Sync>;

/// Downloads a model file to a `.part` path with cooperative cancellation.
pub trait Downloader: Send + Sync {
    /// Fetches `url` into `part_path`, resuming if `part_path` already exists.
    fn fetch<'a>(
        &'a self,
        url: &'a str,
        part_path: &'a Path,
        cancel: CancelFlag,
    ) -> BoxFuture<'a, Result<(), ModelError>>;
}

/// [`Downloader`] implementation that shells out to the OS `curl` binary.
#[derive(Clone, Default)]
pub struct CurlDownloader {
    configure_cmd: Option<CommandConfigureHook>,
}

impl CurlDownloader {
    /// Creates a new downloader with an optional command-configuration hook.
    pub fn new(configure_cmd: Option<CommandConfigureHook>) -> Self {
        Self { configure_cmd }
    }
}

impl Downloader for CurlDownloader {
    fn fetch<'a>(
        &'a self,
        url: &'a str,
        part_path: &'a Path,
        cancel: CancelFlag,
    ) -> BoxFuture<'a, Result<(), ModelError>> {
        Box::pin(async move {
            validate_trusted_url(url)?;

            if let Some(parent) = part_path.parent() {
                tokio::fs::create_dir_all(parent).await?;
            }

            const MAX_ATTEMPTS: u32 = 5;
            let mut last_error = String::new();
            for attempt in 1..=MAX_ATTEMPTS {
                if cancel.is_cancelled() {
                    return Err(ModelError::Cancelled);
                }

                // Re-read the size for every attempt. curl's internal `--retry` combined
                // with `-C -` can append a whole second copy after a retry, so retries
                // are driven here instead and each one resumes from the current file size.
                let starting_offset = tokio::fs::metadata(part_path)
                    .await
                    .map(|m| m.len())
                    .unwrap_or(0);
                info!(attempt, starting_offset, "starting curl download");

                let args = build_curl_args(url, part_path);
                let mut cmd = Command::new("curl");
                cmd.args(&args)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::piped())
                    .kill_on_drop(true);

                if let Some(hook) = &self.configure_cmd {
                    hook(&mut cmd);
                }

                let mut child = cmd.spawn().map_err(|e| {
                    ModelError::DownloadPaused(format!("failed to spawn curl: {e}"))
                })?;

                let mut stderr_pipe = child.stderr.take();
                let stderr_task = tokio::spawn(async move {
                    let mut buf = Vec::new();
                    if let Some(ref mut pipe) = stderr_pipe {
                        // Intentionally ignore: best-effort stderr capture for diagnostics.
                        let _ = pipe.read_to_end(&mut buf).await;
                    }
                    String::from_utf8_lossy(&buf).into_owned()
                });

                let status = loop {
                    tokio::select! {
                        status_res = child.wait() => {
                            let status = status_res?;
                            break status;
                        }
                        _ = tokio::time::sleep(CANCEL_POLL_INTERVAL) => {
                            if cancel.is_cancelled() {
                                // Intentionally ignore: process may have just exited.
                                let _ = child.kill().await;
                                return Err(ModelError::Cancelled);
                            }
                        }
                    }
                };
                let stderr = stderr_task.await.unwrap_or_default();

                if status.success() || is_http_416(&stderr) {
                    return Ok(());
                }

                let summary = last_non_empty_line(&stderr)
                    .unwrap_or_else(|| format!("curl exited with {status}"));
                last_error = summary;
                let retryable = matches!(
                    status.code(),
                    Some(6 | 7 | 18 | 28 | 35 | 52 | 55 | 56 | 92)
                );
                if !retryable || attempt == MAX_ATTEMPTS {
                    break;
                }
                warn!(attempt, error = %last_error, "curl download interrupted; retrying from current size");
                tokio::time::sleep(Duration::from_secs(2)).await;
            }

            Err(ModelError::DownloadPaused(last_error))
        })
    }
}

/// Validates that `url` is a pinned Hugging Face resolve URL (`https://huggingface.co/.../resolve/<40-hex>/...`).
pub fn validate_trusted_url(url: &str) -> Result<(), ModelError> {
    if url.chars().any(char::is_whitespace) || !url.starts_with(TRUSTED_HF_PREFIX) {
        return Err(ModelError::UntrustedUrl(url.to_string()));
    }

    let rest = &url[TRUSTED_HF_PREFIX.len()..];
    let Some(pos) = rest.find("/resolve/") else {
        return Err(ModelError::UntrustedUrl(url.to_string()));
    };
    let after_resolve = &rest[pos + "/resolve/".len()..];
    let Some((commit, file_part)) = after_resolve.split_once('/') else {
        return Err(ModelError::UntrustedUrl(url.to_string()));
    };

    let is_40_hex = commit.len() == 40
        && commit
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if !is_40_hex || file_part.is_empty() {
        return Err(ModelError::UntrustedUrl(url.to_string()));
    }

    Ok(())
}

/// Builds the exact `curl` argument list (no `--max-time`, resume via `-C -`).
pub fn build_curl_args(url: &str, part_path: &Path) -> Vec<String> {
    vec![
        "-fL".to_string(),
        "-C".to_string(),
        "-".to_string(),
        "--speed-limit".to_string(),
        "1024".to_string(),
        "--speed-time".to_string(),
        "60".to_string(),
        "-A".to_string(),
        "Handcraft-ModelDownloader".to_string(),
        "-o".to_string(),
        part_path.to_string_lossy().into_owned(),
        url.to_string(),
    ]
}

/// Returns `true` if curl's stderr indicates HTTP 416 (Range Not Satisfiable).
pub fn is_http_416(stderr: &str) -> bool {
    stderr.contains("error: 416")
        || stderr.contains("HTTP/1.1 416")
        || stderr.contains("HTTP/2 416")
        || stderr.contains("Requested range was not satisfiable")
}

/// Computes the lowercase hex SHA-256 digest of `path` in 1 MiB blocks.
pub fn sha256_file_hex(path: &Path) -> Result<String, ModelError> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; SHA256_CHUNK_BYTES];
    loop {
        let read = file.read(&mut buf)?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    let digest = hasher.finalize();
    Ok(bytes_to_lower_hex(&digest))
}

/// Verifies `part_path` size and SHA-256, syncs to disk, and renames to `final_path`.
///
/// Deletes `part_path` on size or checksum mismatch.
pub async fn verify_sha256_and_finalize(
    part_path: &Path,
    final_path: &Path,
    expected_bytes: u64,
    expected_sha256: &str,
) -> Result<(), ModelError> {
    let actual_bytes = tokio::fs::metadata(part_path).await?.len();
    if actual_bytes != expected_bytes {
        warn!(
            actual_bytes,
            expected_bytes, "downloaded file size mismatch; deleting .part"
        );
        // Intentionally ignore: best-effort cleanup of corrupt .part.
        let _ = tokio::fs::remove_file(part_path).await;
        return Err(ModelError::Corrupted);
    }

    let part_owned = part_path.to_path_buf();
    let actual_hash = tokio::task::spawn_blocking(move || sha256_file_hex(&part_owned))
        .await
        .map_err(|e| ModelError::DownloadPaused(format!("hash task failed: {e}")))??;

    if actual_hash != expected_sha256 {
        warn!("downloaded file SHA-256 mismatch; deleting .part");
        // Intentionally ignore: best-effort cleanup of corrupt .part.
        let _ = tokio::fs::remove_file(part_path).await;
        return Err(ModelError::Corrupted);
    }

    let part_for_sync = part_path.to_path_buf();
    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&part_for_sync)?;
        file.sync_all()
    })
    .await
    .map_err(|e| ModelError::DownloadPaused(format!("sync task failed: {e}")))??;

    tokio::fs::rename(part_path, final_path).await?;
    Ok(())
}

fn bytes_to_lower_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn last_non_empty_line(text: &str) -> Option<String> {
    text.lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(ToString::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trusted_url_accepts_pinned_huggingface_commit() {
        let ok = "https://huggingface.co/unsloth/Qwen3.5-0.8B-GGUF/resolve/6ab461498e2023f6e3c1baea90a8f0fe38ab64d0/Qwen3.5-0.8B-Q4_K_M.gguf";
        assert!(validate_trusted_url(ok).is_ok());
    }

    #[test]
    fn trusted_url_rejects_unpinned_or_non_hf_urls() {
        let cases = [
            "http://huggingface.co/a/b/resolve/6ab461498e2023f6e3c1baea90a8f0fe38ab64d0/f.gguf",
            "https://example.com/a/b/resolve/6ab461498e2023f6e3c1baea90a8f0fe38ab64d0/f.gguf",
            "https://huggingface.co/a/b/resolve/main/f.gguf",
            "https://huggingface.co/a/b/resolve/6ab461498e2023f6e3c1baea90a8f0fe38ab64d0/",
            "https://huggingface.co/a/b/resolve/6AB461498E2023F6E3C1BAEA90A8F0FE38AB64D0/f.gguf",
        ];
        for url in cases {
            assert!(
                validate_trusted_url(url).is_err(),
                "expected rejection for {url}"
            );
        }
    }

    #[test]
    fn curl_args_include_resume_without_internal_retry() {
        let args = build_curl_args(
            "https://huggingface.co/x/y/resolve/0123456789abcdef0123456789abcdef01234567/m.gguf",
            Path::new("models/m.gguf.part"),
        );
        assert!(args.windows(2).any(|w| w == ["-C", "-"]));
        // Internal curl retries with `-C -` can append the whole file again; retries
        // are handled by the outer loop that re-reads the .part size each attempt.
        assert!(
            !args
                .iter()
                .any(|a| a == "--retry" || a == "--retry-all-errors")
        );
        assert!(args.windows(2).any(|w| w == ["--speed-limit", "1024"]));
        assert!(args.windows(2).any(|w| w == ["--speed-time", "60"]));
        assert!(!args.iter().any(|a| a == "--max-time"));
    }

    #[test]
    fn http_416_detection_matches_curl_messages() {
        assert!(is_http_416(
            "curl: (22) The requested URL returned error: 416"
        ));
        assert!(is_http_416(
            "curl: (33) HTTP server doesn't seem to support byte ranges. Requested range was not satisfiable"
        ));
        assert!(!is_http_416(
            "curl: (22) The requested URL returned error: 404"
        ));
    }
}
