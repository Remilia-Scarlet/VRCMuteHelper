//! On-demand resumable downloader for managed local runtimes (`llama-server`, `sherpa-onnx`) and
//! model weights (GGUF / ONNX).
//!
//! Submodule organization:
//! - `single_flight`: Process-wide per-runtime single-flight coordinator preventing concurrent
//!   model/engine download requests from racing on shared runtime `.part`, archive, staging, and
//!   binary files.
//! - `transfer`: Resumable HTTP `Range` transfer with magic-header verification, strict HTTP 416
//!   parity checks, and atomic file replacement.
//! - `archive`: Archive extraction (`zip` / `.tar.bz2`) and unique-path atomic directory/file
//!   installation helpers.

mod archive;
mod single_flight;
mod transfer;

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use tokio::sync::watch;
use tracing::{info, warn};
use vrc_core::{
    join_mirror_file_url, LocalDownloadCandidate, LocalDownloadPayload, LocalModelMirrorFile,
    LocalModelSpec, LocalModelsConfig, LocalRuntimeKind, LLAMA_CPP_PINNED_ASSET_NAME,
    LLAMA_CPP_PINNED_DOWNLOAD_URL, LLAMA_CPP_PINNED_TAG, SHERPA_ONNX_PINNED_ASSET_NAME,
    SHERPA_ONNX_PINNED_DOWNLOAD_URL, SHERPA_ONNX_PINNED_TAG,
};

use archive::{
    extract_asr_model_tar_bz2, extract_llama_runtime_zip, extract_sherpa_runtime_tar_bz2,
    install_dir_atomic,
};
use single_flight::SingleFlightCoordinator;
use transfer::verify_file_magic;

pub use transfer::{download_file_resumable, parse_content_range_total};

/// Expected file header magic bytes used to reject HTML error pages or corrupted downloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpectedMagic {
    /// GGUF model weight header (`"GGUF"`).
    Gguf,
    /// Standard ZIP archive local file header (`PK\x03\x04`).
    Zip,
    /// Bzip2 compressed archive header (`"BZh"`, used by `.tar.bz2` bundles).
    Bzip2,
    /// Any non-empty file that is not an HTML error/login page (used for unpacked ONNX/tokenizer files).
    AnyNonHtml,
}

impl ExpectedMagic {
    /// Returns `true` if `header` begins with the expected file signature.
    pub fn matches(self, header: &[u8]) -> bool {
        match self {
            Self::Gguf => header.starts_with(b"GGUF"),
            Self::Zip => header.starts_with(&[0x50, 0x4B, 0x03, 0x04]),
            Self::Bzip2 => header.starts_with(b"BZh"),
            Self::AnyNonHtml => !header.is_empty() && !looks_like_html_header(header),
        }
    }

    pub(super) fn min_header_len(self) -> usize {
        match self {
            Self::AnyNonHtml => 1,
            Self::Gguf | Self::Zip | Self::Bzip2 => 4,
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Gguf => "GGUF 模型文件",
            Self::Zip => "ZIP 压缩包",
            Self::Bzip2 => "TAR.BZ2 压缩包",
            Self::AnyNonHtml => "有效模型文件",
        }
    }
}

fn looks_like_html_header(header: &[u8]) -> bool {
    let stripped = header.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(header);
    let trimmed = stripped
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .map(|idx| &stripped[idx..])
        .unwrap_or(&[]);
    let prefix_len = trimmed.len().min(16);
    let lower = trimmed[..prefix_len].to_ascii_lowercase();
    lower.starts_with(b"<!doctype html") || lower.starts_with(b"<html")
}

/// High-level stage of an active local model/runtime download task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalDownloadStage {
    Preparing,
    DownloadingRuntime,
    ExtractingRuntime,
    DownloadingModel,
    ExtractingModel,
    Verifying,
    Done,
    Cancelled,
    Failed(String),
}

/// Live progress snapshot emitted during a local model/runtime download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalDownloadProgress {
    pub model_id: String,
    pub stage: LocalDownloadStage,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub speed_bps: u64,
    pub mirror_label: String,
}

impl LocalDownloadProgress {
    /// Compute download percentage in `0.0..=1.0`, or `0.0` if total length is unknown.
    pub fn fraction(&self) -> f32 {
        match self.total_bytes {
            Some(total) if total > 0 => (self.downloaded_bytes as f64 / total as f64)
                .clamp(0.0, 1.0) as f32,
            _ => 0.0,
        }
    }
}

/// Static recipe describing how to download, verify, and extract a managed local runtime.
struct RuntimeDownloadSpec {
    kind: LocalRuntimeKind,
    tag: &'static str,
    asset_name: &'static str,
    download_url: &'static str,
    magic: ExpectedMagic,
    exe_name: &'static str,
    log_label: &'static str,
    extract_task_label: &'static str,
    runtime_dir_fn: fn(&LocalModelsConfig) -> PathBuf,
    exe_path_fn: fn(&LocalModelsConfig) -> PathBuf,
    is_installed_fn: fn(&LocalModelsConfig) -> bool,
    extract_fn: fn(&Path, &Path) -> Result<(), String>,
}

const LLAMA_RUNTIME_SPEC: RuntimeDownloadSpec = RuntimeDownloadSpec {
    kind: LocalRuntimeKind::LlamaServer,
    tag: LLAMA_CPP_PINNED_TAG,
    asset_name: LLAMA_CPP_PINNED_ASSET_NAME,
    download_url: LLAMA_CPP_PINNED_DOWNLOAD_URL,
    magic: ExpectedMagic::Zip,
    exe_name: "llama-server.exe",
    log_label: "llama.cpp",
    extract_task_label: "解压任务异常中断",
    runtime_dir_fn: LocalModelsConfig::llama_runtime_dir,
    exe_path_fn: LocalModelsConfig::llama_server_exe_path,
    is_installed_fn: LocalModelsConfig::is_llama_runtime_installed,
    extract_fn: extract_llama_runtime_zip,
};

const SHERPA_RUNTIME_SPEC: RuntimeDownloadSpec = RuntimeDownloadSpec {
    kind: LocalRuntimeKind::SherpaOnnxAsr,
    tag: SHERPA_ONNX_PINNED_TAG,
    asset_name: SHERPA_ONNX_PINNED_ASSET_NAME,
    download_url: SHERPA_ONNX_PINNED_DOWNLOAD_URL,
    magic: ExpectedMagic::Bzip2,
    exe_name: "sherpa-onnx-offline-websocket-server.exe",
    log_label: "sherpa-onnx",
    extract_task_label: "解压语音引擎任务异常中断",
    runtime_dir_fn: LocalModelsConfig::sherpa_runtime_dir,
    exe_path_fn: LocalModelsConfig::sherpa_server_exe_path,
    is_installed_fn: LocalModelsConfig::is_sherpa_runtime_installed,
    extract_fn: extract_sherpa_runtime_tar_bz2,
};

type RuntimeFlightKey = (LocalRuntimeKind, PathBuf);

fn runtime_coordinator() -> &'static SingleFlightCoordinator<
    RuntimeFlightKey,
    LocalDownloadProgress,
    PathBuf,
> {
    static COORD: OnceLock<
        SingleFlightCoordinator<RuntimeFlightKey, LocalDownloadProgress, PathBuf>,
    > = OnceLock::new();
    COORD.get_or_init(SingleFlightCoordinator::new)
}

/// Shared single-flight resumable downloader and extractor for pinned local inference runtimes.
///
/// Concurrent callers targeting the same `(runtime, runtime_dir)` share one underlying download
/// and extraction worker while keeping independent cancellation handles and receiving progress
/// updates tagged with their own `model_id`.
async fn ensure_runtime(
    cfg: &LocalModelsConfig,
    spec: &'static RuntimeDownloadSpec,
    model_id: &str,
    cancel: &mut watch::Receiver<bool>,
    on_progress: &mut (dyn FnMut(LocalDownloadProgress) + Send),
) -> Result<PathBuf, String> {
    let exe_path = (spec.exe_path_fn)(cfg);
    if (spec.is_installed_fn)(cfg) {
        return Ok(exe_path);
    }

    let runtime_dir = (spec.runtime_dir_fn)(cfg);
    let key = (spec.kind, runtime_dir);
    let mirror_label = format!("GitHub ({})", spec.tag);
    let initial = LocalDownloadProgress {
        model_id: String::new(),
        stage: LocalDownloadStage::DownloadingRuntime,
        downloaded_bytes: 0,
        total_bytes: None,
        speed_bps: 0,
        mirror_label: mirror_label.clone(),
    };
    let cfg_owned = cfg.clone();

    runtime_coordinator()
        .run(
            key,
            initial,
            cancel,
            |mut prog| {
                prog.model_id = model_id.to_string();
                on_progress(prog);
            },
            move |progress_tx, mut inner_cancel| async move {
                download_and_extract_runtime_exclusive(
                    &cfg_owned,
                    spec,
                    &mirror_label,
                    &progress_tx,
                    &mut inner_cancel,
                )
                .await
            },
        )
        .await
}

async fn download_and_extract_runtime_exclusive(
    cfg: &LocalModelsConfig,
    spec: &RuntimeDownloadSpec,
    mirror_label: &str,
    progress_tx: &watch::Sender<LocalDownloadProgress>,
    cancel: &mut watch::Receiver<bool>,
) -> Result<PathBuf, String> {
    // Re-check under the coordinator's per-key serialization lock in case a preceding cancelled
    // flight already completed extraction right before exiting.
    let exe_path = (spec.exe_path_fn)(cfg);
    if (spec.is_installed_fn)(cfg) {
        return Ok(exe_path);
    }

    info!(
        tag = spec.tag,
        asset = spec.asset_name,
        runtime = spec.log_label,
        "Downloading pinned local runtime"
    );

    let archive_dest = cfg.downloads_dir().join(spec.asset_name);
    let archive_part = cfg
        .downloads_dir()
        .join(format!("{}.part", spec.asset_name));

    let mut progress_cb = |downloaded: u64, total: Option<u64>, speed_bps: u64| {
        let _ = progress_tx.send(LocalDownloadProgress {
            model_id: String::new(),
            stage: LocalDownloadStage::DownloadingRuntime,
            downloaded_bytes: downloaded,
            total_bytes: total,
            speed_bps,
            mirror_label: mirror_label.to_string(),
        });
    };

    download_file_resumable(
        spec.download_url,
        &archive_dest,
        &archive_part,
        spec.magic,
        cancel,
        &mut progress_cb,
    )
    .await?;

    let _ = progress_tx.send(LocalDownloadProgress {
        model_id: String::new(),
        stage: LocalDownloadStage::ExtractingRuntime,
        downloaded_bytes: 0,
        total_bytes: None,
        speed_bps: 0,
        mirror_label: String::new(),
    });

    let runtime_dir = (spec.runtime_dir_fn)(cfg);
    let archive_for_extract = archive_dest.clone();
    let extract_fn = spec.extract_fn;
    let extract_res =
        tokio::task::spawn_blocking(move || extract_fn(&archive_for_extract, &runtime_dir))
            .await
            .map_err(|e| format!("{}: {e}", spec.extract_task_label))
            .and_then(|inner| inner);

    // Always remove the downloaded runtime archive after extraction attempt so corrupt bundles
    // never linger on disk.
    let _ = tokio::fs::remove_file(&archive_dest).await;
    extract_res?;

    if !exe_path.is_file() {
        return Err(format!("解压完成但未找到 {}", spec.exe_name));
    }
    Ok(exe_path)
}

/// Ensure the managed `llama-server` runtime is installed under `cfg.llama_runtime_dir()`.
///
/// Safe to invoke concurrently from multiple model/engine download tasks: concurrent callers share
/// a single download/extraction flight while preserving independent cancellation.
pub async fn ensure_llama_runtime(
    cfg: &LocalModelsConfig,
    model_id: &str,
    cancel: &mut watch::Receiver<bool>,
    on_progress: &mut (dyn FnMut(LocalDownloadProgress) + Send),
) -> Result<PathBuf, String> {
    ensure_runtime(cfg, &LLAMA_RUNTIME_SPEC, model_id, cancel, on_progress).await
}

/// Ensure the managed `sherpa-onnx` offline ASR server is installed under `cfg.sherpa_runtime_dir()`.
///
/// Safe to invoke concurrently from multiple model/engine download tasks: concurrent callers share
/// a single download/extraction flight while preserving independent cancellation.
pub async fn ensure_sherpa_runtime(
    cfg: &LocalModelsConfig,
    model_id: &str,
    cancel: &mut watch::Receiver<bool>,
    on_progress: &mut (dyn FnMut(LocalDownloadProgress) + Send),
) -> Result<PathBuf, String> {
    ensure_runtime(cfg, &SHERPA_RUNTIME_SPEC, model_id, cancel, on_progress).await
}

/// Download a built-in local model (ensuring its runtime is present first) with mirror fallback.
pub async fn download_local_model(
    cfg: &LocalModelsConfig,
    spec: &LocalModelSpec,
    cancel: &mut watch::Receiver<bool>,
    on_progress: &mut (dyn FnMut(LocalDownloadProgress) + Send),
) -> Result<PathBuf, String> {
    on_progress(LocalDownloadProgress {
        model_id: spec.id.to_string(),
        stage: LocalDownloadStage::Preparing,
        downloaded_bytes: 0,
        total_bytes: None,
        speed_bps: 0,
        mirror_label: String::new(),
    });

    match spec.runtime {
        LocalRuntimeKind::LlamaServer => {
            ensure_llama_runtime(cfg, spec.id, cancel, on_progress).await?;
        }
        LocalRuntimeKind::SherpaOnnxAsr => {
            ensure_sherpa_runtime(cfg, spec.id, cancel, on_progress).await?;
        }
    }

    let model_dir = cfg.model_dir(spec.id);
    let installed_target = match spec.asr_layout {
        Some(layout) => model_dir.join(layout.marker_file()),
        None => cfg.model_file_path(spec),
    };
    if cfg.is_model_installed(spec) {
        on_progress(LocalDownloadProgress {
            model_id: spec.id.to_string(),
            stage: LocalDownloadStage::Done,
            downloaded_bytes: 1,
            total_bytes: Some(1),
            speed_bps: 0,
            mirror_label: "已安装".to_string(),
        });
        return Ok(installed_target);
    }

    let candidates = cfg.resolve_download_candidates(spec);
    download_model_from_candidates(cfg, spec, &candidates, &installed_target, cancel, on_progress)
        .await
}

async fn download_model_from_candidates(
    cfg: &LocalModelsConfig,
    spec: &LocalModelSpec,
    candidates: &[LocalDownloadCandidate],
    installed_target: &Path,
    cancel: &mut watch::Receiver<bool>,
    on_progress: &mut (dyn FnMut(LocalDownloadProgress) + Send),
) -> Result<PathBuf, String> {
    let model_dir = cfg.model_dir(spec.id);
    let expected_magic = match spec.asr_layout {
        Some(_) => ExpectedMagic::Bzip2,
        None => ExpectedMagic::Gguf,
    };

    let mut last_err = String::from("未配置可用下载源");

    for candidate in candidates {
        if *cancel.borrow() {
            return Err("已取消下载".to_string());
        }
        let mirror_label = candidate.mirror_label;
        info!(model = %spec.id, mirror = %mirror_label, "Starting local model download");

        let attempt_res = match candidate.payload {
            LocalDownloadPayload::MultiFile { base_url, files } => {
                download_model_multi_file_resumable(
                    cfg,
                    spec,
                    mirror_label,
                    base_url,
                    files,
                    cancel,
                    on_progress,
                )
                .await
            }
            LocalDownloadPayload::SingleFile { url } => {
                download_single_file_candidate(
                    cfg,
                    spec,
                    mirror_label,
                    url,
                    expected_magic,
                    &model_dir,
                    cancel,
                    on_progress,
                )
                .await
            }
        };

        match attempt_res {
            Ok(bytes) => {
                // Model is now installed on disk; remove any leftover `.part`, archive, or
                // multi-file staging caches from earlier failed mirrors or source switches.
                let cfg_clean = cfg.clone();
                let model_id = spec.id;
                let filename = spec.filename;
                let _ = tokio::task::spawn_blocking(move || {
                    cleanup_model_download_caches(&cfg_clean, model_id, filename);
                })
                .await;
                on_progress(LocalDownloadProgress {
                    model_id: spec.id.to_string(),
                    stage: LocalDownloadStage::Done,
                    downloaded_bytes: bytes,
                    total_bytes: Some(bytes),
                    speed_bps: 0,
                    mirror_label: mirror_label.to_string(),
                });
                return Ok(installed_target.to_path_buf());
            }
            Err(err) => {
                if *cancel.borrow() {
                    return Err("已取消下载".to_string());
                }
                warn!(model = %spec.id, mirror = %mirror_label, %err, "Mirror download failed");
                last_err = format!("{mirror_label}: {err}");
            }
        }
    }

    Err(last_err)
}

#[allow(clippy::too_many_arguments)]
async fn download_single_file_candidate(
    cfg: &LocalModelsConfig,
    spec: &LocalModelSpec,
    mirror_label: &str,
    url: &str,
    expected_magic: ExpectedMagic,
    model_dir: &Path,
    cancel: &mut watch::Receiver<bool>,
    on_progress: &mut (dyn FnMut(LocalDownloadProgress) + Send),
) -> Result<u64, String> {
    // Isolate `.part` cache files per mirror so falling back from Mirror A to Mirror B never
    // sends Mirror A's byte offset in a `Range` request against a different mirror.
    let part_path = single_file_part_path(cfg, spec, mirror_label);
    let download_dest = match spec.asr_layout {
        Some(_) => single_file_archive_path(cfg, spec, mirror_label),
        None => cfg.model_file_path(spec),
    };

    let mut progress_cb = |downloaded: u64, total: Option<u64>, speed_bps: u64| {
        on_progress(LocalDownloadProgress {
            model_id: spec.id.to_string(),
            stage: LocalDownloadStage::DownloadingModel,
            downloaded_bytes: downloaded,
            total_bytes: total,
            speed_bps,
            mirror_label: mirror_label.to_string(),
        });
    };

    let bytes = download_file_resumable(
        url,
        &download_dest,
        &part_path,
        expected_magic,
        cancel,
        &mut progress_cb,
    )
    .await?;

    if let Some(layout) = spec.asr_layout {
        on_progress(LocalDownloadProgress {
            model_id: spec.id.to_string(),
            stage: LocalDownloadStage::ExtractingModel,
            downloaded_bytes: bytes,
            total_bytes: Some(bytes),
            speed_bps: 0,
            mirror_label: mirror_label.to_string(),
        });
        let archive_for_extract = download_dest.clone();
        let dest_dir = model_dir.to_path_buf();
        let marker = layout.marker_file();
        let extract_res = tokio::task::spawn_blocking(move || {
            extract_asr_model_tar_bz2(&archive_for_extract, &dest_dir, marker)
        })
        .await
        .map_err(|e| format!("解压模型任务异常中断: {e}"))
        .and_then(|inner| inner);

        // Always delete the downloaded archive after extraction attempt so corrupt archives are
        // cleaned up before falling back to the next mirror.
        let _ = tokio::fs::remove_file(&download_dest).await;
        extract_res?;

        if !cfg.is_model_installed(spec) {
            return Err("模型文件解压完成后校验未通过，请重试下载".to_string());
        }
    }

    Ok(bytes)
}

const MIRROR_CACHE_SLUGS: &[&str] = &["modelscope", "huggingface", "github", "mirror"];

fn mirror_cache_slug(mirror_label: &str) -> &'static str {
    match mirror_label {
        "魔搭社区" => "modelscope",
        "Hugging Face" => "huggingface",
        "GitHub" => "github",
        _ => "mirror",
    }
}

fn single_file_part_path(
    cfg: &LocalModelsConfig,
    spec: &LocalModelSpec,
    mirror_label: &str,
) -> PathBuf {
    let slug = mirror_cache_slug(mirror_label);
    cfg.downloads_dir()
        .join(format!("{}-{slug}-{}.part", spec.id, spec.filename))
}

fn single_file_archive_path(
    cfg: &LocalModelsConfig,
    spec: &LocalModelSpec,
    mirror_label: &str,
) -> PathBuf {
    let slug = mirror_cache_slug(mirror_label);
    cfg.downloads_dir()
        .join(format!("{}-{slug}-{}", spec.id, spec.filename))
}

/// Download all unpacked files from a multi-file mirror into a staging cache directory
/// with per-file HTTP `Range` resume, then atomically install into `<storage_dir>/models/<id>/`.
async fn download_model_multi_file_resumable(
    cfg: &LocalModelsConfig,
    spec: &LocalModelSpec,
    mirror_label: &str,
    base_url: &str,
    files: &[LocalModelMirrorFile],
    cancel: &mut watch::Receiver<bool>,
    on_progress: &mut (dyn FnMut(LocalDownloadProgress) + Send),
) -> Result<u64, String> {
    if files.is_empty() {
        return Err("未配置多文件镜像清单".to_string());
    }

    let staging_dir = multi_file_staging_dir(cfg, spec.id);
    tokio::fs::create_dir_all(&staging_dir)
        .await
        .map_err(|e| format!("创建模型缓存目录失败: {e}"))?;

    let total_files = files.len();
    let total_approx: u64 = files.iter().map(|f| f.approx_bytes).sum();
    let mut completed_bytes: u64 = 0;

    for (idx, entry) in files.iter().enumerate() {
        if *cancel.borrow() {
            return Err("已取消下载".to_string());
        }

        let dest_file = staging_dir.join(entry.rel_path);
        // Reuse already-finished files in the staging cache when resuming an interrupted download.
        if let Ok(meta) = tokio::fs::metadata(&dest_file).await {
            if meta.is_file()
                && meta.len() > 0
                && (entry.approx_bytes == 0 || meta.len() == entry.approx_bytes)
                && verify_file_magic(&dest_file, ExpectedMagic::AnyNonHtml)
                    .await
                    .is_ok()
            {
                completed_bytes = completed_bytes.saturating_add(meta.len());
                on_progress(LocalDownloadProgress {
                    model_id: spec.id.to_string(),
                    stage: LocalDownloadStage::DownloadingModel,
                    downloaded_bytes: completed_bytes,
                    total_bytes: Some(total_approx.max(completed_bytes)),
                    speed_bps: 0,
                    mirror_label: format!("{mirror_label} ({}/{})", idx + 1, total_files),
                });
                continue;
            }
        }

        let part_file = multi_file_part_path(&dest_file);
        let url = join_mirror_file_url(base_url, entry.remote_path);
        let step_label = format!("{mirror_label} ({}/{})", idx + 1, total_files);
        let base_completed = completed_bytes;

        let mut progress_cb = |downloaded: u64, file_total: Option<u64>, speed_bps: u64| {
            let agg_downloaded = base_completed.saturating_add(downloaded);
            let agg_total = total_approx
                .max(base_completed.saturating_add(file_total.unwrap_or(entry.approx_bytes)))
                .max(agg_downloaded);
            on_progress(LocalDownloadProgress {
                model_id: spec.id.to_string(),
                stage: LocalDownloadStage::DownloadingModel,
                downloaded_bytes: agg_downloaded,
                total_bytes: (agg_total > 0).then_some(agg_total),
                speed_bps,
                mirror_label: step_label.clone(),
            });
        };

        let bytes = download_file_resumable(
            &url,
            &dest_file,
            &part_file,
            ExpectedMagic::AnyNonHtml,
            cancel,
            &mut progress_cb,
        )
        .await
        .map_err(|err| format!("{} 下载失败: {err}", entry.rel_path))?;

        completed_bytes = completed_bytes.saturating_add(bytes);
    }

    let model_dir = cfg.model_dir(spec.id);
    let staging_for_install = staging_dir.clone();
    let dest_for_install = model_dir.clone();
    tokio::task::spawn_blocking(move || install_dir_atomic(&staging_for_install, &dest_for_install))
        .await
        .map_err(|e| format!("安装模型目录任务异常中断: {e}"))??;

    if !cfg.is_model_installed(spec) {
        return Err("模型文件安装完成后校验未通过，请重试下载".to_string());
    }

    Ok(completed_bytes)
}

fn multi_file_staging_dir(cfg: &LocalModelsConfig, model_id: &str) -> PathBuf {
    cfg.downloads_dir().join(format!("{model_id}-files"))
}

fn multi_file_part_path(dest_file: &Path) -> PathBuf {
    let mut name = dest_file
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(".part");
    dest_file.with_file_name(name)
}

/// Remove all legacy, per-mirror, and multi-file staging download caches belonging to a model.
fn cleanup_model_download_caches(cfg: &LocalModelsConfig, model_id: &str, filename: &str) {
    let downloads_dir = cfg.downloads_dir();
    // Remove exact legacy and per-mirror cache paths so models with prefix-related IDs
    // (e.g. `foo` vs `foo-fast`) can never delete each other's download caches.
    let legacy_paths = [
        downloads_dir.join(format!("{model_id}-{filename}.part")),
        downloads_dir.join(format!("{model_id}-{filename}")),
    ];
    for path in legacy_paths {
        if path.is_file() {
            let _ = std::fs::remove_file(&path);
        }
    }
    for slug in MIRROR_CACHE_SLUGS {
        for path in [
            downloads_dir.join(format!("{model_id}-{slug}-{filename}.part")),
            downloads_dir.join(format!("{model_id}-{slug}-{filename}")),
        ] {
            if path.is_file() {
                let _ = std::fs::remove_file(&path);
            }
        }
    }

    let staging_dir = multi_file_staging_dir(cfg, model_id);
    if staging_dir.exists() {
        let _ = std::fs::remove_dir_all(&staging_dir);
    }
}

/// Remove an installed local model's directory and any partial/archive download cache entries.
pub fn delete_local_model(cfg: &LocalModelsConfig, spec: &LocalModelSpec) -> Result<(), String> {
    let model_dir = cfg.model_dir(spec.id);
    if model_dir.exists() {
        std::fs::remove_dir_all(&model_dir).map_err(|e| format!("删除模型文件失败: {e}"))?;
    }

    cleanup_model_download_caches(cfg, spec.id, spec.filename);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use vrc_core::find_local_model_spec;

    fn make_temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "vrc-local-dl-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn pinned_runtime_constants_are_consistent() {
        assert!(LLAMA_CPP_PINNED_ASSET_NAME.contains(LLAMA_CPP_PINNED_TAG));
        assert!(LLAMA_CPP_PINNED_ASSET_NAME.ends_with(".zip"));
        assert!(LLAMA_CPP_PINNED_DOWNLOAD_URL.contains(LLAMA_CPP_PINNED_TAG));
        assert!(LLAMA_CPP_PINNED_DOWNLOAD_URL.ends_with(LLAMA_CPP_PINNED_ASSET_NAME));
        assert!(vrc_core::LLAMA_CPP_RELEASES_PAGE_URL.ends_with(LLAMA_CPP_PINNED_TAG));

        assert!(SHERPA_ONNX_PINNED_ASSET_NAME.contains(SHERPA_ONNX_PINNED_TAG));
        assert!(SHERPA_ONNX_PINNED_ASSET_NAME.ends_with(".tar.bz2"));
        assert!(SHERPA_ONNX_PINNED_DOWNLOAD_URL.contains(SHERPA_ONNX_PINNED_TAG));
        assert!(SHERPA_ONNX_PINNED_DOWNLOAD_URL.ends_with(SHERPA_ONNX_PINNED_ASSET_NAME));
        assert!(vrc_core::SHERPA_ONNX_RELEASES_PAGE_URL.ends_with(SHERPA_ONNX_PINNED_TAG));
    }

    #[test]
    fn expected_magic_validates_gguf_zip_bzip2_and_non_html_headers() {
        assert!(ExpectedMagic::Gguf.matches(b"GGUF\x03\x00\x00\x00"));
        assert!(!ExpectedMagic::Gguf.matches(b"<!DOCTYPE html>"));
        assert!(ExpectedMagic::Zip.matches(&[0x50, 0x4B, 0x03, 0x04, 0x14, 0x00]));
        assert!(!ExpectedMagic::Zip.matches(b"GGUF"));
        assert!(ExpectedMagic::Bzip2.matches(b"BZh91AY&SY"));
        assert!(!ExpectedMagic::Bzip2.matches(b"<!DOCTYPE html>"));
        assert!(ExpectedMagic::AnyNonHtml.matches(b"\x08\x0a\x12\x07pytorch"));
        assert!(ExpectedMagic::AnyNonHtml.matches(b"{\"vocab_size\": 151936}"));
        assert!(!ExpectedMagic::AnyNonHtml.matches(b""));
        assert!(!ExpectedMagic::AnyNonHtml.matches(b"  <!DOCTYPE html><html>"));
        assert!(!ExpectedMagic::AnyNonHtml.matches(b"\xEF\xBB\xBF<html><body>404</body></html>"));
    }

    #[test]
    fn multi_file_part_path_and_install_dir_atomic_work() {
        let root = make_temp_dir("multifile");
        let staging = root
            .join("downloads")
            .join("sherpa-qwen3-asr-1.7b-int8-files");
        let dest = root.join("models").join("sherpa-qwen3-asr-1.7b-int8");

        let vocab = staging.join("tokenizer").join("vocab.json");
        assert_eq!(
            multi_file_part_path(&vocab),
            staging.join("tokenizer").join("vocab.json.part")
        );

        std::fs::create_dir_all(staging.join("tokenizer")).unwrap();
        std::fs::write(staging.join("conv_frontend.onnx"), b"onnx").unwrap();
        std::fs::write(&vocab, b"{}").unwrap();

        install_dir_atomic(&staging, &dest).unwrap();
        assert!(!staging.exists());
        assert!(dest.join("conv_frontend.onnx").is_file());
        assert!(dest.join("tokenizer").join("vocab.json").is_file());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn per_mirror_part_paths_are_isolated_and_cleaned_by_delete_local_model() {
        let root = make_temp_dir("mirror-parts");
        let cfg = LocalModelsConfig {
            storage_dir: root.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let spec = find_local_model_spec("sherpa-funasr-nano-int8").unwrap();
        let ms_part = single_file_part_path(&cfg, spec, "魔搭社区");
        let gh_part = single_file_part_path(&cfg, spec, "GitHub");
        assert_ne!(ms_part, gh_part);

        let downloads_dir = cfg.downloads_dir();
        std::fs::create_dir_all(&downloads_dir).unwrap();
        std::fs::write(&ms_part, b"part1").unwrap();
        std::fs::write(&gh_part, b"part2").unwrap();
        let archive = single_file_archive_path(&cfg, spec, "魔搭社区");
        std::fs::write(&archive, b"BZh-stale").unwrap();
        let legacy_part = downloads_dir.join(format!("{}-{}.part", spec.id, spec.filename));
        std::fs::write(&legacy_part, b"legacy").unwrap();
        let prefix_sibling_part = downloads_dir.join(format!("{}-v2-modelscope-other.part", spec.id));
        std::fs::write(&prefix_sibling_part, b"keep-sibling").unwrap();
        let other_model_part = downloads_dir.join("qwen3-1.7b-q4-modelscope-x.part");
        std::fs::write(&other_model_part, b"keep").unwrap();

        delete_local_model(&cfg, spec).unwrap();
        assert!(!ms_part.exists());
        assert!(!gh_part.exists());
        assert!(!archive.exists());
        assert!(!legacy_part.exists());
        assert!(
            prefix_sibling_part.exists(),
            "deleting a model must not touch a sibling model whose ID shares a prefix"
        );
        assert!(
            other_model_part.exists(),
            "deleting one model must not remove another model's cache"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn download_stage_distinguishes_extracting_runtime_and_model() {
        assert_ne!(
            LocalDownloadStage::ExtractingRuntime,
            LocalDownloadStage::ExtractingModel
        );
    }

    #[tokio::test]
    async fn corrupt_asr_archive_is_cleaned_and_falls_back_to_next_mirror() {
        let root = make_temp_dir("extract-fallback");
        let cfg = LocalModelsConfig {
            storage_dir: root.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let spec = find_local_model_spec("sherpa-sensevoice-small-int8").unwrap();

        // Build a valid `.tar.bz2` archive using system `tar` for mirror 2.
        let src_bundle = root.join("bundle-src");
        let inner_dir = src_bundle.join("sensevoice-dir");
        std::fs::create_dir_all(&inner_dir).unwrap();
        std::fs::write(inner_dir.join("model.int8.onnx"), b"onnx-weights").unwrap();
        std::fs::write(inner_dir.join("tokens.txt"), b"a 0\nb 1\n").unwrap();
        let valid_archive_path = root.join("valid.tar.bz2");
        let tar_status = std::process::Command::new("tar")
            .args([
                "-cjf",
                valid_archive_path.to_str().unwrap(),
                "-C",
                src_bundle.to_str().unwrap(),
                "sensevoice-dir",
            ])
            .status()
            .expect("system tar must be available to build test archive");
        assert!(tar_status.success());
        let valid_bytes = std::fs::read(&valid_archive_path).unwrap();

        // Mirror 1 serves bytes starting with `"BZh"` (passes magic) but invalid bzip2 payload.
        let corrupt_bytes = b"BZh9not-a-valid-bzip2-stream-payload".to_vec();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let corrupt_clone = corrupt_bytes.clone();
        let valid_clone = valid_bytes.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let c = corrupt_clone.clone();
                let v = valid_clone.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 2048];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let body = if req.contains("GET /bad") { &c } else { &v };
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(hdr.as_bytes()).await;
                    let _ = socket.write_all(body).await;
                    let _ = socket.shutdown().await;
                });
            }
        });

        let bad_url: &'static str = Box::leak(format!("http://{addr}/bad.tar.bz2").into_boxed_str());
        let good_url: &'static str =
            Box::leak(format!("http://{addr}/good.tar.bz2").into_boxed_str());
        let candidates = vec![
            LocalDownloadCandidate {
                mirror_label: "魔搭社区",
                payload: LocalDownloadPayload::SingleFile { url: bad_url },
            },
            LocalDownloadCandidate {
                mirror_label: "GitHub",
                payload: LocalDownloadPayload::SingleFile { url: good_url },
            },
        ];

        let target = cfg.model_dir(spec.id).join("model.int8.onnx");
        let (_tx, mut cancel) = watch::channel(false);
        let mut stages = Vec::new();
        let res = download_model_from_candidates(
            &cfg,
            spec,
            &candidates,
            &target,
            &mut cancel,
            &mut |p| stages.push(p.stage),
        )
        .await;

        assert!(res.is_ok(), "expected fallback to mirror 2, got {res:?}");
        assert!(cfg.is_model_installed(spec));
        assert!(
            !single_file_archive_path(&cfg, spec, "魔搭社区").exists(),
            "corrupt mirror 1 archive must be removed"
        );
        assert!(
            !single_file_archive_path(&cfg, spec, "GitHub").exists(),
            "mirror 2 archive must be removed after extraction"
        );
        assert!(stages.contains(&LocalDownloadStage::Done));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn concurrent_ensure_runtime_downloads_and_extracts_once_without_collision() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let root = make_temp_dir("concurrent-runtime");
        let cfg = LocalModelsConfig {
            storage_dir: root.to_string_lossy().into_owned(),
            ..Default::default()
        };

        // Build a valid `.tar.bz2` bundle containing a PE-valid dummy exe and a companion DLL.
        let src_bundle = root.join("rt-src");
        let bin_dir = src_bundle.join("sherpa-pkg").join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let mut pe = vec![0u8; 128];
        pe[0] = b'M';
        pe[1] = b'Z';
        let exe_name = if cfg!(windows) {
            "sherpa-onnx-offline-websocket-server.exe"
        } else {
            "sherpa-onnx-offline-websocket-server"
        };
        std::fs::write(bin_dir.join(exe_name), &pe).unwrap();
        std::fs::write(bin_dir.join("onnxruntime.dll"), b"dummy-dll-bytes").unwrap();

        let archive_path = root.join("sherpa-test.tar.bz2");
        let tar_status = std::process::Command::new("tar")
            .args([
                "-cjf",
                archive_path.to_str().unwrap(),
                "-C",
                src_bundle.to_str().unwrap(),
                "sherpa-pkg",
            ])
            .status()
            .expect("system tar must be available");
        assert!(tar_status.success());
        let archive_bytes = std::fs::read(&archive_path).unwrap();

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = Arc::clone(&hits);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let body = archive_bytes.clone();
                let hits_bg = Arc::clone(&hits_bg);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 2048];
                    let _ = socket.read(&mut buf).await;
                    hits_bg.fetch_add(1, Ordering::SeqCst);
                    // Slight delay so all 3 concurrent tasks overlap and attach to the single flight.
                    tokio::time::sleep(std::time::Duration::from_millis(40)).await;
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(hdr.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                    let _ = socket.shutdown().await;
                });
            }
        });

        let url: &'static str =
            Box::leak(format!("http://{addr}/sherpa-test.tar.bz2").into_boxed_str());
        let spec: &'static RuntimeDownloadSpec = Box::leak(Box::new(RuntimeDownloadSpec {
            kind: LocalRuntimeKind::SherpaOnnxAsr,
            tag: "test-v1",
            asset_name: "sherpa-test.tar.bz2",
            download_url: url,
            magic: ExpectedMagic::Bzip2,
            exe_name,
            log_label: "sherpa-onnx-test",
            extract_task_label: "解压测试引擎任务异常中断",
            runtime_dir_fn: LocalModelsConfig::sherpa_runtime_dir,
            exe_path_fn: LocalModelsConfig::sherpa_server_exe_path,
            is_installed_fn: LocalModelsConfig::is_sherpa_runtime_installed,
            extract_fn: extract_sherpa_runtime_tar_bz2,
        }));

        let mut handles = Vec::new();
        for model_id in ["model-a", "model-b", "model-c"] {
            let cfg_clone = cfg.clone();
            handles.push(tokio::spawn(async move {
                let (_tx, mut cancel) = watch::channel(false);
                let mut seen_ids = Vec::new();
                let res = ensure_runtime(&cfg_clone, spec, model_id, &mut cancel, &mut |p| {
                    seen_ids.push(p.model_id);
                })
                .await;
                (model_id, res, seen_ids)
            }));
        }

        for h in handles {
            let (model_id, res, seen_ids) = h.await.unwrap();
            let installed = res.unwrap_or_else(|e| panic!("{model_id} failed: {e}"));
            assert_eq!(installed, cfg.sherpa_server_exe_path());
            assert!(!seen_ids.is_empty());
            assert!(seen_ids.iter().all(|id| id == model_id));
        }

        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "3 concurrent callers must share exactly 1 HTTP download & extraction"
        );
        assert!(cfg.is_sherpa_runtime_installed());
        assert!(cfg.sherpa_runtime_dir().join("onnxruntime.dll").is_file());
        assert!(!cfg.downloads_dir().join("sherpa-test.tar.bz2").exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn fallback_success_cleans_up_earlier_mirror_parts_and_staging_caches() {
        let root = make_temp_dir("fallback-cleanup");
        let cfg = LocalModelsConfig {
            storage_dir: root.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let spec = find_local_model_spec("qwen3-1.7b-q4").unwrap();

        // Pre-populate stale caches from an earlier interrupted ModelScope download, a legacy
        // `.part`, a multi-file staging dir, and an unrelated model's `.part` that must survive.
        let downloads_dir = cfg.downloads_dir();
        std::fs::create_dir_all(&downloads_dir).unwrap();
        let ms_part = single_file_part_path(&cfg, spec, "魔搭社区");
        std::fs::write(&ms_part, b"GGUF-partial-ms").unwrap();
        let legacy_part = downloads_dir.join(format!("{}-{}.part", spec.id, spec.filename));
        std::fs::write(&legacy_part, b"GGUF-legacy").unwrap();
        let staging_dir = multi_file_staging_dir(&cfg, spec.id);
        std::fs::create_dir_all(&staging_dir).unwrap();
        std::fs::write(staging_dir.join("stale.bin"), b"stale").unwrap();
        let other_part = downloads_dir.join("sherpa-funasr-nano-int8-modelscope-x.part");
        std::fs::write(&other_part, b"keep-other").unwrap();

        let valid_gguf = b"GGUF-valid-from-hf".to_vec();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let body_clone = valid_gguf.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let body = body_clone.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 2048];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if req.contains("GET /fail") {
                        let hdr = "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = socket.write_all(hdr.as_bytes()).await;
                    } else {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = socket.write_all(hdr.as_bytes()).await;
                        let _ = socket.write_all(&body).await;
                    }
                    let _ = socket.shutdown().await;
                });
            }
        });

        let fail_url: &'static str = Box::leak(format!("http://{addr}/fail.gguf").into_boxed_str());
        let ok_url: &'static str = Box::leak(format!("http://{addr}/ok.gguf").into_boxed_str());
        let candidates = vec![
            LocalDownloadCandidate {
                mirror_label: "魔搭社区",
                payload: LocalDownloadPayload::SingleFile { url: fail_url },
            },
            LocalDownloadCandidate {
                mirror_label: "Hugging Face",
                payload: LocalDownloadPayload::SingleFile { url: ok_url },
            },
        ];

        let target = cfg.model_file_path(spec);
        let (_tx, mut cancel) = watch::channel(false);
        let res = download_model_from_candidates(
            &cfg,
            spec,
            &candidates,
            &target,
            &mut cancel,
            &mut |_| {},
        )
        .await;

        assert!(res.is_ok(), "fallback to HF must succeed: {res:?}");
        assert_eq!(std::fs::read(&target).unwrap(), valid_gguf);
        assert!(!ms_part.exists(), "failed mirror 1 .part must be cleaned up");
        assert!(!legacy_part.exists(), "legacy .part must be cleaned up");
        assert!(!staging_dir.exists(), "stale multi-file staging dir must be cleaned up");
        assert!(
            other_part.exists(),
            "unrelated model download cache must remain untouched"
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
