//! On-demand resumable downloader for local runtimes (`llama-server`) and GGUF model weights.
//!
//! Downloads `llama.cpp` Windows Vulkan/CPU prebuilt binaries from GitHub Releases and model
//! weights from public mirrors (ModelScope direct in mainland China, Hugging Face fallback),
//! with HTTP `Range` resume, magic-header validation, atomic rename, and cancellation support.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio::sync::watch;
use tracing::{info, warn};
use vrc_core::{
    join_mirror_file_url, LocalDownloadPayload, LocalModelMirrorFile, LocalModelSpec,
    LocalModelsConfig, LocalRuntimeKind, LLAMA_CPP_PINNED_ASSET_NAME,
    LLAMA_CPP_PINNED_DOWNLOAD_URL, LLAMA_CPP_PINNED_TAG, SHERPA_ONNX_PINNED_ASSET_NAME,
    SHERPA_ONNX_PINNED_DOWNLOAD_URL, SHERPA_ONNX_PINNED_TAG,
};

use crate::proxy::build_http_client_for_url;
use crate::transport::wait_cancelled;

const STREAM_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(60 * 60);
const PROGRESS_REPORT_STEP_BYTES: u64 = 128 * 1024;
const PROGRESS_REPORT_MIN_INTERVAL: Duration = Duration::from_millis(120);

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

    fn min_header_len(self) -> usize {
        match self {
            Self::AnyNonHtml => 1,
            Self::Gguf | Self::Zip | Self::Bzip2 => 4,
        }
    }

    fn label(self) -> &'static str {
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

/// Download a single file with HTTP `Range` resume support, magic-byte validation, and atomic move.
pub async fn download_file_resumable(
    url: &str,
    dest_path: &Path,
    part_path: &Path,
    expected_magic: ExpectedMagic,
    cancel: &mut watch::Receiver<bool>,
    mut on_progress: impl FnMut(u64, Option<u64>, u64),
) -> Result<u64, String> {
    if *cancel.borrow() {
        return Err("已取消下载".to_string());
    }

    if let Some(parent) = part_path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| format!("创建下载缓存目录失败: {e}"))?;
    }
    if let Some(parent) = dest_path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| format!("创建目标目录失败: {e}"))?;
    }

    let existing_len = tokio::fs::metadata(part_path)
        .await
        .map(|m| if m.is_file() { m.len() } else { 0 })
        .unwrap_or(0);

    let client = build_http_client_for_url(url, STREAM_DOWNLOAD_TIMEOUT)
        .map_err(|e| format!("创建下载客户端失败: {e}"))?;

    let mut req = client.get(url);
    if existing_len > 0 {
        req = req.header("Range", format!("bytes={existing_len}-"));
    }

    let resp = tokio::select! {
        res = req.send() => res.map_err(|e| format!("连接下载源失败: {e}"))?,
        _ = wait_cancelled(cancel) => return Err("已取消下载".to_string()),
    };

    let status = resp.status();
    // Handle HTTP 416 (Range Not Satisfiable): existing .part may already be complete or stale.
    if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE && existing_len > 0 {
        if verify_file_magic(part_path, expected_magic).await.is_ok() {
            atomic_replace(part_path, dest_path).await?;
            return Ok(existing_len);
        }
        let _ = tokio::fs::remove_file(part_path).await;
        return Err("续传偏移无效，已清理缓存，请重试下载".to_string());
    }

    if !status.is_success() {
        return Err(format!("下载服务器返回 HTTP {}", status.as_u16()));
    }

    let resumed = status == reqwest::StatusCode::PARTIAL_CONTENT && existing_len > 0;
    let total_bytes = if resumed {
        parse_content_range_total(resp.headers().get("content-range"))
            .or_else(|| resp.content_length().map(|rem| existing_len.saturating_add(rem)))
    } else {
        resp.content_length()
    };

    let mut file = if resumed {
        let mut f = tokio::fs::OpenOptions::new()
            .write(true)
            .open(part_path)
            .await
            .map_err(|e| format!("打开续传文件失败: {e}"))?;
        f.seek(std::io::SeekFrom::End(0))
            .await
            .map_err(|e| format!("定位续传文件末尾失败: {e}"))?;
        f
    } else {
        tokio::fs::File::create(part_path)
            .await
            .map_err(|e| format!("创建临时下载文件失败: {e}"))?
    };

    let mut downloaded = if resumed { existing_len } else { 0 };
    let session_start_bytes = downloaded;
    let started_at = Instant::now();
    let mut last_reported_bytes = downloaded;
    let mut last_reported_at = Instant::now();

    on_progress(downloaded, total_bytes, 0);

    let mut stream = resp.bytes_stream();
    loop {
        if *cancel.borrow() {
            let _ = file.flush().await;
            return Err("已取消下载".to_string());
        }
        let next_chunk = tokio::select! {
            biased;
            _ = wait_cancelled(cancel) => {
                let _ = file.flush().await;
                return Err("已取消下载".to_string());
            }
            chunk = stream.next() => chunk,
        };

        let Some(chunk_res) = next_chunk else {
            break;
        };
        let chunk = chunk_res.map_err(|e| format!("读取下载数据流失败: {e}"))?;
        file.write_all(&chunk)
            .await
            .map_err(|e| format!("写入本地文件失败（请检查磁盘空间）: {e}"))?;
        downloaded = downloaded.saturating_add(chunk.len() as u64);

        let should_report = downloaded.saturating_sub(last_reported_bytes)
            >= PROGRESS_REPORT_STEP_BYTES
            || last_reported_at.elapsed() >= PROGRESS_REPORT_MIN_INTERVAL
            || total_bytes.is_some_and(|t| downloaded >= t);
        if should_report {
            let elapsed = started_at.elapsed().as_secs_f64().max(0.05);
            let speed_bps =
                (downloaded.saturating_sub(session_start_bytes) as f64 / elapsed) as u64;
            on_progress(downloaded, total_bytes, speed_bps);
            last_reported_bytes = downloaded;
            last_reported_at = Instant::now();
        }
    }

    file.flush()
        .await
        .map_err(|e| format!("刷新文件缓冲失败: {e}"))?;
    drop(file);

    if downloaded == 0 {
        let _ = tokio::fs::remove_file(part_path).await;
        return Err("下载文件为空".to_string());
    }
    if let Some(expected) = total_bytes {
        if expected > 0 && downloaded != expected {
            return Err(format!(
                "文件下载不完整（{downloaded}/{expected} 字节），请点击继续续传"
            ));
        }
    }

    if let Err(err) = verify_file_magic(part_path, expected_magic).await {
        let _ = tokio::fs::remove_file(part_path).await;
        return Err(err);
    }

    atomic_replace(part_path, dest_path).await?;
    Ok(downloaded)
}

/// Static recipe describing how to download, verify, and extract a managed local runtime.
struct RuntimeDownloadSpec {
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

/// Shared resumable downloader and extractor for pinned local inference runtimes.
async fn ensure_runtime(
    cfg: &LocalModelsConfig,
    spec: &RuntimeDownloadSpec,
    model_id: &str,
    cancel: &mut watch::Receiver<bool>,
    on_progress: &mut (dyn FnMut(LocalDownloadProgress) + Send),
) -> Result<PathBuf, String> {
    let exe_path = (spec.exe_path_fn)(cfg);
    if (spec.is_installed_fn)(cfg) {
        return Ok(exe_path);
    }

    let mirror_label = format!("GitHub ({})", spec.tag);
    on_progress(LocalDownloadProgress {
        model_id: model_id.to_string(),
        stage: LocalDownloadStage::DownloadingRuntime,
        downloaded_bytes: 0,
        total_bytes: None,
        speed_bps: 0,
        mirror_label: mirror_label.clone(),
    });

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
        on_progress(LocalDownloadProgress {
            model_id: model_id.to_string(),
            stage: LocalDownloadStage::DownloadingRuntime,
            downloaded_bytes: downloaded,
            total_bytes: total,
            speed_bps,
            mirror_label: mirror_label.clone(),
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

    on_progress(LocalDownloadProgress {
        model_id: model_id.to_string(),
        stage: LocalDownloadStage::ExtractingRuntime,
        downloaded_bytes: 0,
        total_bytes: None,
        speed_bps: 0,
        mirror_label: String::new(),
    });

    let runtime_dir = (spec.runtime_dir_fn)(cfg);
    let archive_for_extract = archive_dest.clone();
    let extract_fn = spec.extract_fn;
    tokio::task::spawn_blocking(move || extract_fn(&archive_for_extract, &runtime_dir))
        .await
        .map_err(|e| format!("{}: {e}", spec.extract_task_label))??;

    let _ = tokio::fs::remove_file(&archive_dest).await;

    if !exe_path.is_file() {
        return Err(format!("解压完成但未找到 {}", spec.exe_name));
    }
    Ok(exe_path)
}

/// Ensure the managed `llama-server` runtime is installed under `cfg.llama_runtime_dir()`.
pub async fn ensure_llama_runtime(
    cfg: &LocalModelsConfig,
    model_id: &str,
    cancel: &mut watch::Receiver<bool>,
    on_progress: &mut (dyn FnMut(LocalDownloadProgress) + Send),
) -> Result<PathBuf, String> {
    ensure_runtime(cfg, &LLAMA_RUNTIME_SPEC, model_id, cancel, on_progress).await
}

/// Ensure the managed `sherpa-onnx` offline ASR server is installed under `cfg.sherpa_runtime_dir()`.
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

    let part_path = cfg
        .downloads_dir()
        .join(format!("{}-{}.part", spec.id, spec.filename));
    let download_dest = match spec.asr_layout {
        Some(_) => cfg
            .downloads_dir()
            .join(format!("{}-{}", spec.id, spec.filename)),
        None => cfg.model_file_path(spec),
    };
    let expected_magic = match spec.asr_layout {
        Some(_) => ExpectedMagic::Bzip2,
        None => ExpectedMagic::Gguf,
    };

    let candidates = cfg.resolve_download_candidates(spec);
    let mut last_err = String::from("未配置可用下载源");

    for candidate in candidates {
        if *cancel.borrow() {
            return Err("已取消下载".to_string());
        }
        let mirror_label = candidate.mirror_label;
        info!(model = %spec.id, mirror = %mirror_label, "Starting local model download");

        match candidate.payload {
            LocalDownloadPayload::MultiFile { base_url, files } => {
                match download_model_multi_file_resumable(
                    cfg,
                    spec,
                    mirror_label,
                    base_url,
                    files,
                    cancel,
                    on_progress,
                )
                .await
                {
                    Ok(bytes) => {
                        on_progress(LocalDownloadProgress {
                            model_id: spec.id.to_string(),
                            stage: LocalDownloadStage::Done,
                            downloaded_bytes: bytes,
                            total_bytes: Some(bytes),
                            speed_bps: 0,
                            mirror_label: mirror_label.to_string(),
                        });
                        return Ok(installed_target);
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
            LocalDownloadPayload::SingleFile { url } => {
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

                match download_file_resumable(
                    url,
                    &download_dest,
                    &part_path,
                    expected_magic,
                    cancel,
                    &mut progress_cb,
                )
                .await
                {
                    Ok(bytes) => {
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
                            let dest_dir = model_dir.clone();
                            let marker = layout.marker_file();
                            tokio::task::spawn_blocking(move || {
                                extract_asr_model_tar_bz2(&archive_for_extract, &dest_dir, marker)
                            })
                            .await
                            .map_err(|e| format!("解压模型任务异常中断: {e}"))??;
                            let _ = tokio::fs::remove_file(&download_dest).await;
                        }
                        on_progress(LocalDownloadProgress {
                            model_id: spec.id.to_string(),
                            stage: LocalDownloadStage::Done,
                            downloaded_bytes: bytes,
                            total_bytes: Some(bytes),
                            speed_bps: 0,
                            mirror_label: mirror_label.to_string(),
                        });
                        return Ok(installed_target);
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
        }
    }

    Err(last_err)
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

fn install_dir_atomic(src_dir: &Path, dest_dir: &Path) -> Result<(), String> {
    if dest_dir.exists() {
        std::fs::remove_dir_all(dest_dir).map_err(|e| format!("清理旧模型目录失败: {e}"))?;
    }
    if let Some(parent) = dest_dir.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建模型目录失败: {e}"))?;
    }
    if std::fs::rename(src_dir, dest_dir).is_err() {
        copy_dir_recursive(src_dir, dest_dir)?;
        let _ = std::fs::remove_dir_all(src_dir);
    }
    Ok(())
}

/// Remove an installed local model's directory and any partial download cache.
pub fn delete_local_model(cfg: &LocalModelsConfig, spec: &LocalModelSpec) -> Result<(), String> {
    let model_dir = cfg.model_dir(spec.id);
    if model_dir.exists() {
        std::fs::remove_dir_all(&model_dir).map_err(|e| format!("删除模型文件失败: {e}"))?;
    }
    let part_path = cfg
        .downloads_dir()
        .join(format!("{}-{}.part", spec.id, spec.filename));
    if part_path.exists() {
        let _ = std::fs::remove_file(&part_path);
    }
    let staging_dir = multi_file_staging_dir(cfg, spec.id);
    if staging_dir.exists() {
        let _ = std::fs::remove_dir_all(&staging_dir);
    }
    Ok(())
}

/// Parse total entity length from an HTTP `Content-Range: bytes start-end/total` header.
pub fn parse_content_range_total(header: Option<&reqwest::header::HeaderValue>) -> Option<u64> {
    let s = header?.to_str().ok()?.trim();
    let (_, total_str) = s.rsplit_once('/')?;
    if total_str == "*" {
        return None;
    }
    total_str.trim().parse::<u64>().ok()
}

async fn verify_file_magic(path: &Path, expected: ExpectedMagic) -> Result<(), String> {
    let mut f = tokio::fs::File::open(path)
        .await
        .map_err(|e| format!("读取下载文件校验头失败: {e}"))?;
    let mut buf = [0u8; 64];
    let n = tokio::io::AsyncReadExt::read(&mut f, &mut buf)
        .await
        .map_err(|e| format!("读取下载文件头失败: {e}"))?;
    if n < expected.min_header_len() || !expected.matches(&buf[..n]) {
        return Err(format!(
            "下载校验失败：文件不是有效的 {}（可能被代理拦截或返回了错误页）",
            expected.label()
        ));
    }
    Ok(())
}

async fn atomic_replace(src: &Path, dest: &Path) -> Result<(), String> {
    if dest.exists() {
        let _ = tokio::fs::remove_file(dest).await;
    }
    tokio::fs::rename(src, dest)
        .await
        .map_err(|e| format!("移动下载文件到目标路径失败: {e}"))
}

/// RAII guard that removes a temporary extraction directory on drop.
struct TempDirGuard(PathBuf);

impl TempDirGuard {
    /// Remove any stale directory at `path`, recreate it cleanly, and own its cleanup.
    fn recreate(path: PathBuf) -> Result<Self, String> {
        if path.exists() {
            let _ = std::fs::remove_dir_all(&path);
        }
        std::fs::create_dir_all(&path).map_err(|e| format!("创建临时解压目录失败: {e}"))?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if self.0.exists() {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

/// Build a sibling temporary extraction directory by appending `.extract-tmp` to the full
/// directory name so dotted version segments (e.g. `1.7b-int8`) are never truncated.
fn extract_staging_dir(dest_dir: &Path) -> PathBuf {
    let mut name = dest_dir
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(".extract-tmp");
    dest_dir.with_file_name(name)
}

/// Copy `src` to a sibling `<filename>.tmp` and atomically move it onto `dst` so readers never
/// observe a half-written executable (e.g. `is_*_runtime_installed()` checks).
fn copy_file_via_tmp(src: &Path, dst: &Path) -> Result<(), String> {
    let mut tmp_name = dst
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    tmp_name.push(".tmp");
    let tmp_path = dst.with_file_name(tmp_name);
    if let Err(err) = std::fs::copy(src, &tmp_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("写入临时文件 {} 失败: {err}", tmp_path.display()));
    }
    if dst.exists() {
        let _ = std::fs::remove_file(dst);
    }
    if let Err(err) = std::fs::rename(&tmp_path, dst) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("替换目标文件 {} 失败: {err}", dst.display()));
    }
    Ok(())
}

/// Extract `llama-server.exe` and companion `.dll` files from a downloaded `llama.cpp` zip archive.
fn extract_llama_runtime_zip(zip_path: &Path, dest_dir: &Path) -> Result<(), String> {
    let staging = TempDirGuard::recreate(extract_staging_dir(dest_dir))?;

    let ps_cmd = format!(
        "Expand-Archive -LiteralPath {} -DestinationPath {} -Force",
        ps_single_quote(&zip_path.to_string_lossy()),
        ps_single_quote(&staging.path().to_string_lossy()),
    );

    let mut cmd = Command::new("powershell.exe");
    cmd.args([
        "-NoProfile",
        "-ExecutionPolicy",
        "Bypass",
        "-Command",
        &ps_cmd,
    ])
    .stdin(Stdio::null());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let output = cmd
        .output()
        .map_err(|e| format!("调用 PowerShell 解压运行时失败: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(format!("解压 llama.cpp 压缩包失败: {stderr}"));
    }

    let exe_name = if cfg!(windows) {
        "llama-server.exe"
    } else {
        "llama-server"
    };
    let found_dir = find_dir_containing_file(staging.path(), exe_name)
        .ok_or_else(|| format!("压缩包内未找到 {exe_name}"))?;

    std::fs::create_dir_all(dest_dir).map_err(|e| format!("创建运行时目录失败: {e}"))?;

    // Copy all companion DLLs first and install the executable last via tmp+rename so a partial
    // failure never leaves an executable that fools `is_llama_runtime_installed()`.
    let mut dlls: Vec<(String, PathBuf)> = Vec::new();
    let mut exe_src: Option<PathBuf> = None;
    let entries = std::fs::read_dir(&found_dir).map_err(|e| format!("读取解压目录失败: {e}"))?;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if lower == exe_name {
            exe_src = Some(path);
        } else if lower.ends_with(".dll") {
            dlls.push((name.to_string(), path));
        }
    }

    for (name, path) in dlls {
        let target = dest_dir.join(&name);
        std::fs::copy(&path, &target).map_err(|err| format!("安装运行时文件 {name} 失败: {err}"))?;
    }

    let exe_src = exe_src.ok_or_else(|| format!("压缩包内未找到 {exe_name}"))?;
    copy_file_via_tmp(&exe_src, &dest_dir.join(exe_name))
        .map_err(|err| format!("安装运行时文件 {exe_name} 失败: {err}"))?;

    Ok(())
}

/// Run the system `tar` binary (`bsdtar` built into Windows 10/11) to extract a `.tar.bz2` archive
/// into `staging_dir` (caller owns creating and cleaning up `staging_dir`).
fn run_tar_extract_bz2(archive_path: &Path, staging_dir: &Path) -> Result<(), String> {
    let mut cmd = Command::new("tar");
    cmd.arg("-xjf")
        .arg(archive_path)
        .arg("-C")
        .arg(staging_dir)
        .stdin(Stdio::null());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let output = cmd
        .output()
        .map_err(|e| format!("调用系统 tar 解压压缩包失败: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(format!("解压 tar.bz2 压缩包失败: {stderr}"));
    }
    Ok(())
}

/// Extract `sherpa-onnx-offline-websocket-server.exe` and all companion `.dll` libraries from
/// a downloaded `sherpa-onnx` `.tar.bz2` archive into `dest_dir`.
fn extract_sherpa_runtime_tar_bz2(archive_path: &Path, dest_dir: &Path) -> Result<(), String> {
    let staging = TempDirGuard::recreate(extract_staging_dir(dest_dir))?;
    run_tar_extract_bz2(archive_path, staging.path())?;

    let exe_name = if cfg!(windows) {
        "sherpa-onnx-offline-websocket-server.exe"
    } else {
        "sherpa-onnx-offline-websocket-server"
    };
    let found_dir = find_dir_containing_file(staging.path(), exe_name)
        .ok_or_else(|| format!("压缩包内未找到 {exe_name}"))?;

    std::fs::create_dir_all(dest_dir).map_err(|err| format!("创建语音引擎目录失败: {err}"))?;

    // Collect and install every companion DLL anywhere in the extracted tree (bin/ or lib/)
    // before installing the executable, so a partial failure never fools `is_sherpa_runtime_installed()`.
    let mut stack = vec![staging.path().to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.is_file() {
                if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                    if name.to_ascii_lowercase().ends_with(".dll") {
                        let target = dest_dir.join(name);
                        std::fs::copy(&p, &target)
                            .map_err(|err| format!("安装语音引擎依赖 {name} 失败: {err}"))?;
                    }
                }
            }
        }
    }

    // Install the server executable last via sibling tmp + rename.
    let src_exe = found_dir.join(exe_name);
    copy_file_via_tmp(&src_exe, &dest_dir.join(exe_name))
        .map_err(|err| format!("安装 {exe_name} 失败: {err}"))?;

    Ok(())
}

/// Extract an ONNX ASR model `.tar.bz2` archive and install the directory containing `marker_file`
/// into `dest_dir`.
fn extract_asr_model_tar_bz2(
    archive_path: &Path,
    dest_dir: &Path,
    marker_file: &str,
) -> Result<(), String> {
    let staging = TempDirGuard::recreate(extract_staging_dir(dest_dir))?;
    run_tar_extract_bz2(archive_path, staging.path())?;

    let found_dir = find_dir_containing_file(staging.path(), marker_file)
        .ok_or_else(|| format!("模型压缩包内未找到预期文件 {marker_file}"))?;

    install_dir_atomic(&found_dir, dest_dir)?;
    Ok(())
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dst).map_err(|e| format!("创建目录失败: {e}"))?;
    for entry in std::fs::read_dir(src)
        .map_err(|e| format!("读取解压目录失败: {e}"))?
        .flatten()
    {
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if from.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else if from.is_file() {
            std::fs::copy(&from, &to).map_err(|e| format!("复制模型文件失败: {e}"))?;
        }
    }
    Ok(())
}

fn find_dir_containing_file(root: &Path, filename: &str) -> Option<PathBuf> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file() {
                if p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.eq_ignore_ascii_case(filename))
                {
                    return Some(dir);
                }
            } else if p.is_dir() {
                stack.push(p);
            }
        }
    }
    None
}

/// Quote a literal string safely for Windows PowerShell 5.1 and PowerShell 7+, including
/// Unicode curly single quotes that PowerShell 5.1 treats as string delimiters.
fn ps_single_quote(s: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut cur = String::new();
    for ch in s.chars() {
        match ch {
            '\'' => cur.push_str("''"),
            '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => {
                if !cur.is_empty() {
                    parts.push(format!("'{cur}'"));
                    cur.clear();
                }
                parts.push(format!("[char]0x{:04X}", ch as u32));
            }
            _ => cur.push(ch),
        }
    }
    if !cur.is_empty() || parts.is_empty() {
        parts.push(format!("'{cur}'"));
    }
    parts.join("+")
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let root = std::env::temp_dir().join(format!(
            "vrc-multifile-install-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let staging = root.join("downloads").join("sherpa-qwen3-asr-1.7b-int8-files");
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
    fn extract_staging_dir_preserves_dotted_directory_names() {
        let dotted = PathBuf::from("D:\\local-models\\models\\sherpa-qwen3-asr-1.7b-int8");
        assert_eq!(
            extract_staging_dir(&dotted),
            PathBuf::from("D:\\local-models\\models\\sherpa-qwen3-asr-1.7b-int8.extract-tmp")
        );

        let plain = PathBuf::from("D:\\local-models\\runtimes\\llama-server");
        assert_eq!(
            extract_staging_dir(&plain),
            PathBuf::from("D:\\local-models\\runtimes\\llama-server.extract-tmp")
        );
    }

    #[test]
    fn copy_file_via_tmp_installs_and_replaces_without_leaving_tmp() {
        let root = std::env::temp_dir().join(format!(
            "vrc-copy-via-tmp-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let src_v1 = root.join("src-v1.exe");
        let src_v2 = root.join("src-v2.exe");
        let dst = root.join("llama-server.exe");
        let tmp = root.join("llama-server.exe.tmp");

        std::fs::write(&src_v1, b"MZ-v1").unwrap();
        std::fs::write(&src_v2, b"MZ-v2-updated").unwrap();

        // First install
        copy_file_via_tmp(&src_v1, &dst).unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), b"MZ-v1");
        assert!(!tmp.exists());

        // Overwrite existing file
        copy_file_via_tmp(&src_v2, &dst).unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), b"MZ-v2-updated");
        assert!(!tmp.exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn parse_content_range_extracts_total_bytes() {
        let val = reqwest::header::HeaderValue::from_static("bytes 100-199/1024");
        assert_eq!(parse_content_range_total(Some(&val)), Some(1024));

        let star = reqwest::header::HeaderValue::from_static("bytes 100-199/*");
        assert_eq!(parse_content_range_total(Some(&star)), None);
        assert_eq!(parse_content_range_total(None), None);
    }

    #[test]
    fn temp_dir_guard_recreates_and_cleans_up_on_drop() {
        let path = std::env::temp_dir().join(format!(
            "vrc-temp-dir-guard-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(path.join("stale")).unwrap();
        std::fs::write(path.join("stale").join("old.bin"), b"old").unwrap();

        {
            let guard = TempDirGuard::recreate(path.clone()).unwrap();
            assert!(guard.path().is_dir());
            assert!(!guard.path().join("stale").exists());
            std::fs::create_dir_all(guard.path().join("nested")).unwrap();
            std::fs::write(guard.path().join("nested").join("new.bin"), b"new").unwrap();
        }
        assert!(!path.exists());

        // Dropping after manual removal must be a safe no-op.
        let guard = TempDirGuard::recreate(path.clone()).unwrap();
        std::fs::remove_dir_all(&path).unwrap();
        drop(guard);
        assert!(!path.exists());
    }

    #[test]
    fn download_stage_distinguishes_extracting_runtime_and_model() {
        assert_ne!(
            LocalDownloadStage::ExtractingRuntime,
            LocalDownloadStage::ExtractingModel
        );
    }
}
