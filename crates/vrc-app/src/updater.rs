//! Background GitHub Releases update checker, downloader, package extractor, and restart applier.
//!
//! Submodules separate release discovery (`release`), semantic version comparison (`version`),
//! proxy-aware HTTP client setup (`proxy`), zip/exe download staging (`download`), and detached
//! PowerShell self-replacement (`powershell`).

mod download;
mod powershell;
mod proxy;
mod release;
mod version;

use std::path::PathBuf;
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Result};
use tracing::{info, warn};

use download::download_and_prepare;
use proxy::build_updater_http_client;
use release::{fetch_latest_release, select_release_asset};
pub use version::{is_newer_version, normalize_version};

/// Compile-time application version injected by `build.rs` (from `VRCMUTEHELPER_VERSION` or workspace `Cargo.toml`).
pub const CURRENT_VERSION: &str = env!("APP_VERSION");
/// Public GitHub Releases fallback URL opened when the user chooses manual download.
pub const RELEASES_PAGE_URL: &str = "https://github.com/Remilia-Scarlet/VRCMuteHelper/releases";

/// Lifecycle phase of the background auto-updater state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateStage {
    Idle,
    Checking,
    UpToDate,
    Downloading,
    Extracting,
    Ready,
    Applying,
    Failed,
}

/// Verified downloaded update artifact staged in a temporary directory awaiting restart.
#[derive(Debug, Clone)]
pub enum PreparedPayload {
    /// Directory containing `VRCMuteHelper.exe` (and optional `assets/`).
    Directory(PathBuf),
    /// Single standalone executable file.
    SingleExe(PathBuf),
}

/// Immutable UI-facing snapshot of updater stage, release metadata, and download progress.
#[derive(Debug, Clone)]
pub struct UpdateSnapshot {
    pub stage: UpdateStage,
    pub current_version: String,
    pub latest_version: Option<String>,
    pub release_url: String,
    pub release_notes: String,
    pub asset_name: Option<String>,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub error_message: Option<String>,
    pub prepared_payload: Option<PreparedPayload>,
    pub temp_root: Option<PathBuf>,
}

impl UpdateSnapshot {
    fn new() -> Self {
        Self {
            stage: UpdateStage::Idle,
            current_version: CURRENT_VERSION.to_string(),
            latest_version: None,
            release_url: RELEASES_PAGE_URL.to_string(),
            release_notes: String::new(),
            asset_name: None,
            downloaded_bytes: 0,
            total_bytes: None,
            error_message: None,
            prepared_payload: None,
            temp_root: None,
        }
    }

    /// Returns `true` when a newer release was discovered and is downloading, extracting, ready, applying, or failed.
    pub fn has_new_version(&self) -> bool {
        self.latest_version.is_some()
            && matches!(
                self.stage,
                UpdateStage::Downloading
                    | UpdateStage::Extracting
                    | UpdateStage::Ready
                    | UpdateStage::Applying
                    | UpdateStage::Failed
            )
    }

    /// Normalized progress bar fill ratio in `0.0..=1.0` for the update dialog.
    pub fn progress_ratio(&self) -> f32 {
        match self.stage {
            UpdateStage::Ready | UpdateStage::Applying | UpdateStage::Extracting => 1.0,
            UpdateStage::Downloading => match self.total_bytes {
                Some(total) if total > 0 => {
                    (self.downloaded_bytes as f64 / total as f64).clamp(0.0, 1.0) as f32
                }
                _ => 0.0,
            },
            _ => 0.0,
        }
    }

    /// Localized Chinese status line summarizing current download, extraction, readiness, or error state.
    pub fn progress_text(&self) -> String {
        match self.stage {
            UpdateStage::Downloading => {
                let dl_mb = self.downloaded_bytes as f64 / (1024.0 * 1024.0);
                if let Some(total) = self.total_bytes.filter(|&t| t > 0) {
                    let pct =
                        ((self.downloaded_bytes as f64 / total as f64) * 100.0).clamp(0.0, 100.0);
                    let total_mb = total as f64 / (1024.0 * 1024.0);
                    format!(
                        "正在后台下载更新... {:.0}% ({:.1} MB / {:.1} MB)",
                        pct, dl_mb, total_mb
                    )
                } else {
                    format!("正在后台下载更新... {:.1} MB", dl_mb)
                }
            }
            UpdateStage::Extracting => "下载完成，正在解压校验更新包...".to_string(),
            UpdateStage::Ready => "新版本已下载完成，点击即可覆盖更新并重启".to_string(),
            UpdateStage::Applying => "正在退出并覆盖当前程序，请稍候...".to_string(),
            UpdateStage::Failed => self
                .error_message
                .clone()
                .unwrap_or_else(|| "下载更新失败，请重试".to_string()),
            _ => String::new(),
        }
    }
}

/// Background thread handle polling GitHub Releases and staging verified updates.
pub struct UpdateController {
    state: Arc<Mutex<UpdateSnapshot>>,
    retry_tx: Sender<()>,
}

impl UpdateController {
    /// Start the background updater thread immediately on application startup.
    pub fn start() -> Self {
        let state = Arc::new(Mutex::new(UpdateSnapshot::new()));
        let (retry_tx, retry_rx) = mpsc::channel::<()>();

        let thread_state = Arc::clone(&state);
        let spawn_res = std::thread::Builder::new()
            .name("vrc-updater".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(err) => {
                        warn!(%err, "Failed to create tokio runtime for background updater");
                        return;
                    }
                };

                rt.block_on(async move {
                    check_and_download(&thread_state, false).await;
                    while retry_rx.recv().is_ok() {
                        check_and_download(&thread_state, true).await;
                    }
                });
            });

        if let Err(err) = spawn_res {
            warn!(%err, "Failed to spawn background updater thread");
        }

        Self { state, retry_tx }
    }

    /// Return a cloned [`UpdateSnapshot`] reflecting the latest updater progress.
    pub fn snapshot(&self) -> UpdateSnapshot {
        self.state
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| UpdateSnapshot::new())
    }

    /// Trigger a fresh check/download attempt when not already downloading, extracting, or applying.
    pub fn retry_download(&self) {
        if let Ok(mut g) = self.state.lock() {
            if matches!(
                g.stage,
                UpdateStage::Downloading | UpdateStage::Extracting | UpdateStage::Applying
            ) {
                return;
            }
            g.stage = UpdateStage::Downloading;
            g.downloaded_bytes = 0;
            g.error_message = None;
        }
        let _ = self.retry_tx.send(());
    }

    /// Spawn a hidden PowerShell helper that waits for this process to exit,
    /// overwrites the current executable (and bundled assets) with the downloaded update,
    /// and relaunches the application.
    pub fn apply_prepared_update(&self) -> Result<()> {
        self.apply_prepared_update_with(|payload, temp_root| {
            powershell::spawn_apply_script(payload, temp_root)
        })
    }

    fn apply_prepared_update_with<F>(&self, spawner: F) -> Result<()>
    where
        F: FnOnce(&PreparedPayload, Option<&std::path::Path>) -> Result<()>,
    {
        let (payload, temp_root) = {
            let mut g = self
                .state
                .lock()
                .map_err(|_| anyhow!("updater state lock poisoned"))?;
            if g.stage != UpdateStage::Ready {
                return Err(anyhow!("更新尚未下载完成"));
            }
            let payload = g
                .prepared_payload
                .clone()
                .ok_or_else(|| anyhow!("未找到已准备好的更新文件"))?;
            let temp_root = g.temp_root.clone();
            g.stage = UpdateStage::Applying;
            (payload, temp_root)
        };

        let res = spawner(&payload, temp_root.as_deref());
        if let Err(err) = res {
            // Spawning PowerShell failed (e.g., antivirus blocked it): roll back stage to Ready
            // so the user can retry applying or re-download instead of getting wedged in Applying.
            if let Ok(mut g) = self.state.lock() {
                if g.stage == UpdateStage::Applying {
                    g.stage = UpdateStage::Ready;
                }
            }
            return Err(err);
        }
        Ok(())
    }
}

async fn check_and_download(state: &Arc<Mutex<UpdateSnapshot>>, is_retry: bool) {
    {
        if let Ok(mut g) = state.lock() {
            if !is_retry {
                g.stage = UpdateStage::Checking;
            }
            g.error_message = None;
        }
    }

    let client = match build_updater_http_client() {
        Ok(c) => c,
        Err(err) => {
            warn!(%err, "Failed to build HTTP client for update check");
            if let Ok(mut g) = state.lock() {
                g.stage = if is_retry {
                    UpdateStage::Failed
                } else {
                    UpdateStage::Idle
                };
                g.error_message = Some(format!("初始化网络客户端失败: {err}"));
            }
            return;
        }
    };

    let release = match fetch_latest_release(&client).await {
        Ok(r) => r,
        Err(err) => {
            warn!(%err, "Update check failed");
            if let Ok(mut g) = state.lock() {
                if is_retry {
                    g.stage = UpdateStage::Failed;
                    g.error_message = Some(format!("检查更新失败: {err}"));
                } else {
                    g.stage = UpdateStage::Idle;
                }
            }
            return;
        }
    };

    let latest_ver = normalize_version(&release.tag_name);
    if !is_newer_version(CURRENT_VERSION, &latest_ver) {
        info!(
            current = CURRENT_VERSION,
            latest = %latest_ver,
            "VRCMuteHelper is already up to date"
        );
        if let Ok(mut g) = state.lock() {
            g.stage = UpdateStage::UpToDate;
        }
        return;
    }

    info!(
        current = CURRENT_VERSION,
        latest = %latest_ver,
        "New version detected on GitHub Releases; starting automatic background download"
    );

    let release_url = {
        let trimmed = release.html_url.trim();
        if trimmed.to_ascii_lowercase().starts_with("https://") {
            trimmed.to_string()
        } else {
            RELEASES_PAGE_URL.to_string()
        }
    };
    let release_notes = release.body.unwrap_or_default().trim().to_string();

    let Some(asset) = select_release_asset(&release.assets).cloned() else {
        warn!(latest = %latest_ver, "No Windows zip/exe asset found in GitHub release");
        if let Ok(mut g) = state.lock() {
            g.latest_version = Some(latest_ver);
            g.release_url = release_url;
            g.release_notes = release_notes;
            g.stage = UpdateStage::Failed;
            g.error_message =
                Some("最新版本未附带可自动更新的 Windows 程序包，请前往发布页手动下载".to_string());
        }
        return;
    };

    {
        if let Ok(mut g) = state.lock() {
            g.latest_version = Some(latest_ver.clone());
            g.release_url = release_url;
            g.release_notes = release_notes;
            g.asset_name = Some(asset.name.clone());
            g.downloaded_bytes = 0;
            g.total_bytes = if asset.size > 0 {
                Some(asset.size)
            } else {
                None
            };
            g.error_message = None;
            g.prepared_payload = None;
            g.stage = UpdateStage::Downloading;
        }
    }

    match download_and_prepare(&client, &latest_ver, &asset, state).await {
        Ok((payload, temp_root)) => {
            info!(
                latest = %latest_ver,
                asset = %asset.name,
                "Background update download and preparation completed"
            );
            if let Ok(mut g) = state.lock() {
                g.prepared_payload = Some(payload);
                g.temp_root = Some(temp_root);
                g.stage = UpdateStage::Ready;
            }
        }
        Err(err) => {
            warn!(%err, latest = %latest_ver, "Background update download failed");
            if let Ok(mut g) = state.lock() {
                g.stage = UpdateStage::Failed;
                g.error_message = Some(format!("下载失败: {err}"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_apply_spawn_rolls_back_stage_from_applying_to_ready() {
        let mut snap = UpdateSnapshot::new();
        snap.stage = UpdateStage::Ready;
        snap.prepared_payload = Some(PreparedPayload::SingleExe(PathBuf::from("fake.exe")));
        let (retry_tx, _retry_rx) = mpsc::channel();
        let ctrl = UpdateController {
            state: Arc::new(Mutex::new(snap)),
            retry_tx,
        };

        let err = ctrl
            .apply_prepared_update_with(|_, _| Err(anyhow!("antivirus blocked powershell")))
            .expect_err("spawn failure should return error");
        assert!(err.to_string().contains("antivirus"));
        assert_eq!(ctrl.snapshot().stage, UpdateStage::Ready);

        // Retrying after unblocking should succeed and transition to Applying.
        ctrl.apply_prepared_update_with(|_, _| Ok(()))
            .expect("retry after rollback should succeed");
        assert_eq!(ctrl.snapshot().stage, UpdateStage::Applying);
    }
}
