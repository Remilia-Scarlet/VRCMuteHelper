use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use futures_util::StreamExt;
use serde::Deserialize;
use tracing::{debug, info, warn};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub const CURRENT_VERSION: &str = env!("APP_VERSION");
pub const RELEASES_PAGE_URL: &str = "https://github.com/Remilia-Scarlet/VRCMuteHelper/releases";
const GITHUB_LATEST_RELEASE_WEB: &str =
    "https://github.com/Remilia-Scarlet/VRCMuteHelper/releases/latest";
const GITHUB_EXPANDED_ASSETS_PREFIX: &str =
    "https://github.com/Remilia-Scarlet/VRCMuteHelper/releases/expanded_assets";
const GITHUB_LATEST_RELEASE_API: &str =
    "https://api.github.com/repos/Remilia-Scarlet/VRCMuteHelper/releases/latest";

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

#[derive(Debug, Clone)]
pub enum PreparedPayload {
    /// Directory containing `VRCMuteHelper.exe` (and optional `assets/`).
    Directory(PathBuf),
    /// Single standalone executable file.
    SingleExe(PathBuf),
}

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

    pub fn progress_text(&self) -> String {
        match self.stage {
            UpdateStage::Downloading => {
                let dl_mb = self.downloaded_bytes as f64 / (1024.0 * 1024.0);
                if let Some(total) = self.total_bytes.filter(|&t| t > 0) {
                    let pct = ((self.downloaded_bytes as f64 / total as f64) * 100.0)
                        .clamp(0.0, 100.0);
                    let total_mb = total as f64 / (1024.0 * 1024.0);
                    format!("正在后台下载更新... {:.0}% ({:.1} MB / {:.1} MB)", pct, dl_mb, total_mb)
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

#[derive(Debug, Deserialize)]
struct GitHubRelease {
    tag_name: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    assets: Vec<GitHubAsset>,
}

#[derive(Debug, Clone, Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
}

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

    pub fn snapshot(&self) -> UpdateSnapshot {
        self.state
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| UpdateSnapshot::new())
    }

    pub fn retry_download(&self) {
        if let Ok(mut g) = self.state.lock() {
            if matches!(g.stage, UpdateStage::Downloading | UpdateStage::Extracting | UpdateStage::Applying) {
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

        let current_exe =
            std::env::current_exe().context("无法获取当前程序路径")?;
        let app_dir = current_exe
            .parent()
            .ok_or_else(|| anyhow!("无法获取当前程序所在目录"))?
            .to_path_buf();

        let script_dir = std::env::temp_dir().join("VRCMuteHelper-update");
        std::fs::create_dir_all(&script_dir).context("创建更新脚本目录失败")?;
        let script_path = script_dir.join("apply_update.ps1");

        let script_content = build_apply_script(
            std::process::id(),
            &current_exe,
            &app_dir,
            &payload,
            temp_root.as_deref(),
        );

        // Write UTF-8 with BOM so Windows PowerShell 5.1 handles Chinese/Unicode paths properly.
        let mut bytes = Vec::with_capacity(3 + script_content.len());
        bytes.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
        bytes.extend_from_slice(script_content.as_bytes());
        std::fs::write(&script_path, bytes).context("写入更新脚本失败")?;

        let mut cmd = Command::new("powershell.exe");
        cmd.args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-WindowStyle",
            "Hidden",
            "-File",
        ])
        .arg(&script_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

        #[cfg(windows)]
        {
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        cmd.spawn().context("启动更新替换脚本失败")?;
        info!(
            target = %current_exe.display(),
            script = %script_path.display(),
            "Spawned self-update helper script; exiting current process"
        );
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
                g.stage = if is_retry { UpdateStage::Failed } else { UpdateStage::Idle };
                g.error_message = Some(format!("初始化网络客户端失败: {err}"));
            }
            return;
        }
    };

    debug!(
        current = CURRENT_VERSION,
        url = GITHUB_LATEST_RELEASE_WEB,
        "Checking GitHub Releases for updates"
    );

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

    let release_url = if release.html_url.trim().is_empty() {
        RELEASES_PAGE_URL.to_string()
    } else {
        release.html_url.clone()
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
            g.total_bytes = if asset.size > 0 { Some(asset.size) } else { None };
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

async fn fetch_latest_release(client: &reqwest::Client) -> Result<GitHubRelease> {
    match fetch_latest_release_via_web(client).await {
        Ok(rel) => Ok(rel),
        Err(web_err) => {
            warn!(%web_err, "Web release check failed; falling back to GitHub REST API");
            fetch_latest_release_via_api(client).await
        }
    }
}

/// Primary check via `github.com/.../releases/latest` redirect + `expanded_assets/<tag>`.
/// Avoids `api.github.com`'s strict 60 req/hr per-IP limit that commonly triggers HTTP 403
/// on shared proxy nodes.
async fn fetch_latest_release_via_web(client: &reqwest::Client) -> Result<GitHubRelease> {
    let resp = client
        .get(GITHUB_LATEST_RELEASE_WEB)
        .send()
        .await
        .context("请求 GitHub Releases 页面失败")?;
    if !resp.status().is_success() {
        return Err(anyhow!("GitHub Releases 页面返回 HTTP {}", resp.status()));
    }

    let final_url = resp.url().as_str().to_string();
    let tag_name = extract_tag_from_release_url(&final_url)
        .ok_or_else(|| anyhow!("无法从重定向地址解析最新版本号: {final_url}"))?;
    let page_html = resp.text().await.unwrap_or_default();
    let body = extract_release_notes_from_html(&page_html);

    let assets_url = format!("{GITHUB_EXPANDED_ASSETS_PREFIX}/{tag_name}");
    let assets_resp = client
        .get(&assets_url)
        .send()
        .await
        .context("获取 Release 附件列表失败")?;
    if !assets_resp.status().is_success() {
        return Err(anyhow!(
            "Release 附件列表返回 HTTP {}",
            assets_resp.status()
        ));
    }
    let html = assets_resp.text().await.context("读取 Release 附件列表失败")?;
    let assets = parse_expanded_assets_html(&html);

    Ok(GitHubRelease {
        tag_name,
        html_url: final_url,
        body,
        assets,
    })
}

async fn fetch_latest_release_via_api(client: &reqwest::Client) -> Result<GitHubRelease> {
    let resp = client
        .get(GITHUB_LATEST_RELEASE_API)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .context("请求 GitHub API 失败")?;
    if !resp.status().is_success() {
        return Err(anyhow!("GitHub API 返回状态码 {}", resp.status()));
    }
    resp.json::<GitHubRelease>()
        .await
        .context("解析 GitHub API 版本信息失败")
}

fn extract_tag_from_release_url(url: &str) -> Option<String> {
    let (_, after) = url.split_once("/releases/tag/")?;
    let tag = after.split(['?', '#', '/']).next()?.trim();
    if tag.is_empty() {
        None
    } else {
        Some(tag.to_string())
    }
}

fn extract_release_notes_from_html(html: &str) -> Option<String> {
    let marker = "data-test-selector=\"body-content\"";
    let marker_pos = html.find(marker)?;
    let after_marker = &html[marker_pos..];
    let content_start = after_marker.find('>')? + 1;
    let body_slice = &after_marker[content_start..];

    // Find matching closing </div> accounting for nested <div> tags
    let mut depth: usize = 1;
    let mut idx: usize = 0;
    let bytes = body_slice.as_bytes();
    let mut end_pos = body_slice.len();
    while idx < bytes.len() {
        if bytes[idx] == b'<' {
            let rest = &body_slice[idx..];
            if rest.starts_with("<div")
                && rest
                    .as_bytes()
                    .get(4)
                    .map_or(false, |&b| b == b'>' || b.is_ascii_whitespace())
            {
                depth += 1;
                idx += 4;
                continue;
            } else if rest.starts_with("</div>") {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    end_pos = idx;
                    break;
                }
                idx += 6;
                continue;
            }
        }
        idx += 1;
    }

    let inner = &body_slice[..end_pos];
    let plain = html_fragment_to_plain_text(inner);
    if plain.is_empty() {
        None
    } else {
        Some(plain)
    }
}

fn html_fragment_to_plain_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut in_tag = false;
    let mut tag_buf = String::new();

    for ch in html.chars() {
        if ch == '<' {
            in_tag = true;
            tag_buf.clear();
            continue;
        }
        if in_tag {
            if ch == '>' {
                in_tag = false;
                let tag = tag_buf
                    .trim()
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                match tag.as_str() {
                    "br" | "br/" | "/p" | "/h1" | "/h2" | "/h3" | "/h4" | "/li" | "/ul" | "/ol" => {
                        if !out.ends_with('\n') {
                            out.push('\n');
                        }
                    }
                    "h1" | "h2" | "h3" | "h4" => {
                        if !out.is_empty() && !out.ends_with("\n\n") {
                            if !out.ends_with('\n') {
                                out.push('\n');
                            }
                            out.push('\n');
                        }
                    }
                    "li" => {
                        if !out.is_empty() && !out.ends_with('\n') {
                            out.push('\n');
                        }
                        out.push_str("• ");
                    }
                    _ => {}
                }
            } else {
                tag_buf.push(ch);
            }
        } else {
            out.push(ch);
        }
    }

    let decoded = out
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ");

    // Normalize line whitespace and collapse excessive blank lines
    let mut lines: Vec<String> = Vec::new();
    let mut prev_blank = true;
    for raw_line in decoded.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            if !prev_blank {
                lines.push(String::new());
                prev_blank = true;
            }
        } else {
            lines.push(trimmed.to_string());
            prev_blank = false;
        }
    }
    while lines.last().map_or(false, |l| l.is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

fn parse_expanded_assets_html(html: &str) -> Vec<GitHubAsset> {
    let mut assets = Vec::new();
    let needle = "/releases/download/";
    let mut rest = html;
    while let Some(pos) = rest.find(needle) {
        let prefix_start = rest[..pos].rfind("href=\"").map(|i| i + 6);
        let after_needle = &rest[pos..];
        let end_quote = after_needle.find('"');
        if let (Some(start), Some(rel_end)) = (prefix_start, end_quote) {
            let href = &rest[start..pos + rel_end];
            let full_url = if href.starts_with("http://") || href.starts_with("https://") {
                href.to_string()
            } else {
                format!("https://github.com{href}")
            };
            if let Some(name) = href.rsplit('/').next().filter(|s| !s.is_empty()) {
                if !assets
                    .iter()
                    .any(|a: &GitHubAsset| a.browser_download_url == full_url)
                {
                    assets.push(GitHubAsset {
                        name: name.to_string(),
                        browser_download_url: full_url,
                        size: 0,
                    });
                }
            }
            rest = &rest[pos + rel_end..];
        } else {
            rest = &rest[pos + needle.len()..];
        }
    }
    assets
}

fn build_updater_http_client() -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .user_agent(format!("VRCMuteHelper/{}", CURRENT_VERSION))
        .connect_timeout(Duration::from_secs(15));

    if let Some(proxy_url) = detect_system_http_proxy() {
        match reqwest::Proxy::all(&proxy_url) {
            Ok(proxy) => {
                info!(proxy = %proxy_url, "Updater detected system proxy; routing GitHub update traffic through proxy");
                builder = builder.proxy(proxy);
            }
            Err(err) => {
                warn!(proxy = %proxy_url, %err, "Ignoring invalid system proxy URL for updater");
            }
        }
    }

    builder.build().context("创建更新器 HTTP 客户端失败")
}

fn detect_system_http_proxy() -> Option<String> {
    #[cfg(windows)]
    {
        if let Some(win_proxy) = read_windows_registry_proxy() {
            return Some(win_proxy);
        }
    }

    for key in ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"] {
        if let Ok(val) = std::env::var(key) {
            if let Some(url) = parse_windows_proxy_server(&val) {
                return Some(url);
            }
        }
    }
    None
}

#[cfg(windows)]
fn read_windows_registry_proxy() -> Option<String> {
    use windows::core::PCWSTR;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, REG_DWORD,
        REG_EXPAND_SZ, REG_SZ, REG_VALUE_TYPE,
    };

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    unsafe {
        let subkey = to_wide(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings");
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            KEY_READ,
            &mut hkey,
        )
        .is_err()
        {
            return None;
        }

        let result = (|| {
            // Check ProxyEnable (REG_DWORD == 1)
            let enable_name = to_wide("ProxyEnable");
            let mut val_type = REG_VALUE_TYPE::default();
            let mut enable_val: u32 = 0;
            let mut enable_len = std::mem::size_of::<u32>() as u32;
            if RegQueryValueExW(
                hkey,
                PCWSTR(enable_name.as_ptr()),
                None,
                Some(&mut val_type),
                Some(&mut enable_val as *mut u32 as *mut u8),
                Some(&mut enable_len),
            )
            .is_err()
                || val_type != REG_DWORD
                || enable_val == 0
            {
                return None;
            }

            // Read ProxyServer (REG_SZ / REG_EXPAND_SZ)
            let server_name = to_wide("ProxyServer");
            let mut buf_len: u32 = 0;
            if RegQueryValueExW(
                hkey,
                PCWSTR(server_name.as_ptr()),
                None,
                Some(&mut val_type),
                None,
                Some(&mut buf_len),
            )
            .is_err()
                || (val_type != REG_SZ && val_type != REG_EXPAND_SZ)
                || buf_len < 2
            {
                return None;
            }

            let mut buf = vec![0u16; (buf_len as usize).div_ceil(2)];
            if RegQueryValueExW(
                hkey,
                PCWSTR(server_name.as_ptr()),
                None,
                Some(&mut val_type),
                Some(buf.as_mut_ptr() as *mut u8),
                Some(&mut buf_len),
            )
            .is_err()
            {
                return None;
            }

            let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            let raw = String::from_utf16_lossy(&buf[..end]);
            parse_windows_proxy_server(&raw)
        })();

        let _ = RegCloseKey(hkey);
        result
    }
}

fn parse_windows_proxy_server(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Per-protocol format: "http=127.0.0.1:7897;https=127.0.0.1:7897;socks=127.0.0.1:7898"
    if trimmed.contains('=') {
        let mut https_entry: Option<&str> = None;
        let mut http_entry: Option<&str> = None;
        for part in trimmed.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            if let Some((proto, addr)) = part.split_once('=') {
                let p = proto.trim().to_ascii_lowercase();
                let a = addr.trim();
                if a.is_empty() {
                    continue;
                }
                if p == "https" {
                    https_entry = Some(a);
                } else if p == "http" {
                    http_entry = Some(a);
                }
            }
        }
        let chosen = https_entry.or(http_entry)?;
        return Some(ensure_http_scheme(chosen));
    }

    // Ignore bare socks-only proxies if reqwest socks feature is not enabled,
    // otherwise normalize host:port -> http://host:port (Clash/v2rayN mixed ports accept HTTP CONNECT).
    if trimmed.to_ascii_lowercase().starts_with("socks") {
        return None;
    }
    Some(ensure_http_scheme(trimmed))
}

fn ensure_http_scheme(addr: &str) -> String {
    let lower = addr.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        addr.to_string()
    } else {
        format!("http://{addr}")
    }
}

async fn download_and_prepare(
    client: &reqwest::Client,
    version: &str,
    asset: &GitHubAsset,
    state: &Arc<Mutex<UpdateSnapshot>>,
) -> Result<(PreparedPayload, PathBuf)> {
    let safe_ver: String = version
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let temp_root = std::env::temp_dir()
        .join("VRCMuteHelper-update")
        .join(format!("v{safe_ver}"));
    if temp_root.exists() {
        let _ = std::fs::remove_dir_all(&temp_root);
    }
    std::fs::create_dir_all(&temp_root).context("创建更新临时目录失败")?;

    let asset_path = temp_root.join(&asset.name);
    let part_path = temp_root.join(format!("{}.part", asset.name));

    let resp = client
        .get(&asset.browser_download_url)
        .send()
        .await
        .context("连接下载服务器失败")?;
    if !resp.status().is_success() {
        return Err(anyhow!("下载服务器返回 HTTP {}", resp.status()));
    }

    let total_bytes = resp
        .content_length()
        .or(if asset.size > 0 { Some(asset.size) } else { None });
    if let Ok(mut g) = state.lock() {
        g.total_bytes = total_bytes;
    }

    let mut file = tokio::fs::File::create(&part_path)
        .await
        .context("创建临时下载文件失败")?;
    let mut stream = resp.bytes_stream();
    let mut downloaded: u64 = 0;
    let mut last_reported: u64 = 0;

    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res.context("读取下载数据流失败")?;
        tokio::io::AsyncWriteExt::write_all(&mut file, &chunk)
            .await
            .context("写入临时下载文件失败")?;
        downloaded = downloaded.saturating_add(chunk.len() as u64);

        if downloaded.saturating_sub(last_reported) >= 64 * 1024
            || total_bytes.map_or(false, |t| downloaded >= t)
        {
            last_reported = downloaded;
            if let Ok(mut g) = state.lock() {
                g.downloaded_bytes = downloaded;
            }
        }
    }
    tokio::io::AsyncWriteExt::flush(&mut file)
        .await
        .context("刷新下载文件缓冲失败")?;
    drop(file);

    if let Ok(mut g) = state.lock() {
        g.downloaded_bytes = downloaded;
        if g.total_bytes.is_none() && downloaded > 0 {
            g.total_bytes = Some(downloaded);
        }
    }

    if downloaded == 0 {
        return Err(anyhow!("下载的文件为空"));
    }

    std::fs::rename(&part_path, &asset_path).context("重命名下载文件失败")?;

    let lower = asset.name.to_ascii_lowercase();
    if lower.ends_with(".zip") {
        if let Ok(mut g) = state.lock() {
            g.stage = UpdateStage::Extracting;
        }
        let extract_dir = temp_root.join("extracted");
        std::fs::create_dir_all(&extract_dir).context("创建解压目录失败")?;

        let zip_clone = asset_path.clone();
        let extract_clone = extract_dir.clone();
        tokio::task::spawn_blocking(move || extract_zip_archive(&zip_clone, &extract_clone))
            .await
            .context("解压任务异常终止")??;

        let payload_dir = resolve_extracted_root(&extract_dir)
            .ok_or_else(|| anyhow!("更新压缩包中未找到 VRCMuteHelper.exe"))?;
        Ok((PreparedPayload::Directory(payload_dir), temp_root))
    } else if lower.ends_with(".exe") {
        Ok((PreparedPayload::SingleExe(asset_path), temp_root))
    } else {
        Err(anyhow!("不支持的更新包格式: {}", asset.name))
    }
}

fn extract_zip_archive(zip_path: &Path, dest_dir: &Path) -> Result<()> {
    let ps_cmd = format!(
        "Expand-Archive -LiteralPath {} -DestinationPath {} -Force",
        ps_single_quote(&zip_path.to_string_lossy()),
        ps_single_quote(&dest_dir.to_string_lossy()),
    );

    let mut cmd = Command::new("powershell.exe");
    cmd.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", &ps_cmd])
        .stdin(Stdio::null());

    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let output = cmd.output().context("调用 PowerShell 解压更新包失败")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(anyhow!(
            "解压更新包失败 (exit {:?}): {}",
            output.status.code(),
            stderr
        ));
    }
    Ok(())
}

fn resolve_extracted_root(extract_dir: &Path) -> Option<PathBuf> {
    if extract_dir.join("VRCMuteHelper.exe").is_file() {
        return Some(extract_dir.to_path_buf());
    }
    let entries = std::fs::read_dir(extract_dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() && path.join("VRCMuteHelper.exe").is_file() {
            return Some(path);
        }
    }
    None
}

fn select_release_asset(assets: &[GitHubAsset]) -> Option<&GitHubAsset> {
    let valid: Vec<&GitHubAsset> = assets
        .iter()
        .filter(|a| !a.browser_download_url.trim().is_empty())
        .collect();

    valid
        .iter()
        .copied()
        .find(|a| {
            let n = a.name.to_ascii_lowercase();
            n.ends_with(".zip")
                && n.contains("vrcmutehelper")
                && (n.contains("win") || n.contains("x64") || n.contains("64"))
        })
        .or_else(|| {
            valid.iter().copied().find(|a| {
                let n = a.name.to_ascii_lowercase();
                n.ends_with(".zip") && n.contains("win")
            })
        })
        .or_else(|| {
            valid
                .iter()
                .copied()
                .find(|a| a.name.to_ascii_lowercase().ends_with(".zip"))
        })
        .or_else(|| {
            valid.iter().copied().find(|a| {
                let n = a.name.to_ascii_lowercase();
                n.ends_with(".exe") && n.contains("vrcmutehelper")
            })
        })
        .or_else(|| {
            valid
                .iter()
                .copied()
                .find(|a| a.name.to_ascii_lowercase().ends_with(".exe"))
        })
}

pub fn normalize_version(raw: &str) -> String {
    raw.trim().trim_start_matches(['v', 'V']).to_string()
}

fn parse_semver(raw: &str) -> Option<(u64, u64, u64, bool)> {
    let clean = normalize_version(raw);
    if clean.is_empty() {
        return None;
    }
    let (core, has_prerelease) = match clean.split_once('-') {
        Some((c, _)) => (c, true),
        None => (clean.as_str(), false),
    };
    let core = core.split('+').next().unwrap_or(core);
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts
        .next()
        .map(|s| s.parse::<u64>().ok())
        .unwrap_or(Some(0))?;
    let patch = parts
        .next()
        .map(|s| s.parse::<u64>().ok())
        .unwrap_or(Some(0))?;
    Some((major, minor, patch, has_prerelease))
}

pub fn is_newer_version(current: &str, latest: &str) -> bool {
    let Some((c_maj, c_min, c_pat, c_pre)) = parse_semver(current) else {
        return false;
    };
    let Some((l_maj, l_min, l_pat, l_pre)) = parse_semver(latest) else {
        return false;
    };
    match (l_maj, l_min, l_pat).cmp(&(c_maj, c_min, c_pat)) {
        std::cmp::Ordering::Greater => true,
        std::cmp::Ordering::Less => false,
        std::cmp::Ordering::Equal => c_pre && !l_pre,
    }
}

fn ps_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn build_apply_script(
    target_pid: u32,
    current_exe: &Path,
    app_dir: &Path,
    payload: &PreparedPayload,
    temp_root: Option<&Path>,
) -> String {
    let exe_q = ps_single_quote(&current_exe.to_string_lossy());
    let app_dir_q = ps_single_quote(&app_dir.to_string_lossy());
    let temp_cleanup = match temp_root {
        Some(dir) => format!(
            "Remove-Item -LiteralPath {} -Recurse -Force -ErrorAction SilentlyContinue",
            ps_single_quote(&dir.to_string_lossy())
        ),
        None => String::new(),
    };

    let copy_body = match payload {
        PreparedPayload::Directory(src_dir) => {
            let src_q = ps_single_quote(&src_dir.to_string_lossy());
            format!(
                r#"        $srcDir = {src_q}
        $srcPrefix = $srcDir.TrimEnd('\', '/') + '\'
        Get-ChildItem -LiteralPath $srcDir -Recurse -File -Force | ForEach-Object {{
            $rel = $_.FullName.Substring($srcPrefix.Length)
            $dest = Join-Path $appDir $rel
            $destParent = Split-Path -Parent $dest
            if (-not (Test-Path -LiteralPath $destParent)) {{
                New-Item -ItemType Directory -Path $destParent -Force | Out-Null
            }}
            Copy-Item -LiteralPath $_.FullName -Destination $dest -Force
        }}"#
            )
        }
        PreparedPayload::SingleExe(src_exe) => {
            let src_q = ps_single_quote(&src_exe.to_string_lossy());
            format!(
                r#"        Copy-Item -LiteralPath {src_q} -Destination $currentExe -Force"#
            )
        }
    };

    format!(
        r#"$ErrorActionPreference = 'Stop'
$targetPid = {target_pid}
$currentExe = {exe_q}
$appDir = {app_dir_q}

# Wait for the running VRCMuteHelper process to exit and release file locks
for ($i = 0; $i -lt 100; $i++) {{
    if (-not (Get-Process -Id $targetPid -ErrorAction SilentlyContinue)) {{
        break
    }}
    Start-Sleep -Milliseconds 200
}}
Start-Sleep -Milliseconds 350

# Overwrite files with retries in case Windows/AV briefly holds the binary lock
$copied = $false
for ($attempt = 0; $attempt -lt 15; $attempt++) {{
    try {{
{copy_body}
        $copied = $true
        break
    }} catch {{
        Start-Sleep -Milliseconds 400
    }}
}}

if ($copied) {{
    Start-Process -FilePath $currentExe -WorkingDirectory $appDir
    {temp_cleanup}
}}
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_comparison_handles_v_prefix_and_prerelease() {
        assert!(is_newer_version("1.0.0", "1.0.1"));
        assert!(is_newer_version("1.0.0", "v1.1.0"));
        assert!(is_newer_version("v1.0.9", "v1.0.10"));
        assert!(is_newer_version("1.0.0", "2.0.0"));
        assert!(is_newer_version("1.0.1-beta.1", "1.0.1"));

        assert!(!is_newer_version("1.0.0", "1.0.0"));
        assert!(!is_newer_version("1.0.0", "v1.0.0"));
        assert!(!is_newer_version("1.2.0", "1.1.9"));
        assert!(!is_newer_version("1.0.1", "1.0.1-rc.1"));
    }

    #[test]
    fn asset_selection_prefers_windows_zip_then_exe() {
        let assets = vec![
            GitHubAsset {
                name: "checksums.txt".into(),
                browser_download_url: "https://example.com/checksums.txt".into(),
                size: 128,
            },
            GitHubAsset {
                name: "VRCMuteHelper-v1.1.0-win64.zip".into(),
                browser_download_url: "https://example.com/VRCMuteHelper-v1.1.0-win64.zip".into(),
                size: 15_000_000,
            },
            GitHubAsset {
                name: "VRCMuteHelper.exe".into(),
                browser_download_url: "https://example.com/VRCMuteHelper.exe".into(),
                size: 10_000_000,
            },
        ];
        let picked = select_release_asset(&assets).expect("should pick win64 zip");
        assert_eq!(picked.name, "VRCMuteHelper-v1.1.0-win64.zip");

        let exe_only = vec![assets[0].clone(), assets[2].clone()];
        let picked_exe = select_release_asset(&exe_only).expect("should fallback to exe");
        assert_eq!(picked_exe.name, "VRCMuteHelper.exe");
    }

    #[test]
    fn ps_single_quote_escapes_apostrophes() {
        assert_eq!(ps_single_quote("C:\\Users\\O'Brien\\app"), "'C:\\Users\\O''Brien\\app'");
    }

    #[test]
    fn windows_proxy_parser_handles_clash_and_per_protocol_formats() {
        assert_eq!(
            parse_windows_proxy_server("127.0.0.1:7897").as_deref(),
            Some("http://127.0.0.1:7897")
        );
        assert_eq!(
            parse_windows_proxy_server("http://127.0.0.1:7890").as_deref(),
            Some("http://127.0.0.1:7890")
        );
        assert_eq!(
            parse_windows_proxy_server("http=127.0.0.1:7890;https=127.0.0.1:7891").as_deref(),
            Some("http://127.0.0.1:7891")
        );
        assert_eq!(
            parse_windows_proxy_server("http=127.0.0.1:7890;socks=127.0.0.1:7892").as_deref(),
            Some("http://127.0.0.1:7890")
        );
        assert_eq!(parse_windows_proxy_server(""), None);
    }

    #[test]
    fn web_release_url_and_expanded_assets_parser_work() {
        assert_eq!(
            extract_tag_from_release_url(
                "https://github.com/Remilia-Scarlet/VRCMuteHelper/releases/tag/1.0.1"
            )
            .as_deref(),
            Some("1.0.1")
        );
        assert_eq!(
            extract_tag_from_release_url(
                "https://github.com/Remilia-Scarlet/VRCMuteHelper/releases/tag/v1.2.3?foo=1"
            )
            .as_deref(),
            Some("v1.2.3")
        );
        assert_eq!(
            extract_tag_from_release_url(
                "https://github.com/Remilia-Scarlet/VRCMuteHelper/releases"
            ),
            None
        );

        let sample_html = r#"
          <a href="/Remilia-Scarlet/VRCMuteHelper/releases/download/1.0.1/VRCMuteHelper-v1.0.1-win64.zip" rel="nofollow">
        "#;
        let assets = parse_expanded_assets_html(sample_html);
        assert_eq!(assets.len(), 1);
        assert_eq!(assets[0].name, "VRCMuteHelper-v1.0.1-win64.zip");
        assert_eq!(
            assets[0].browser_download_url,
            "https://github.com/Remilia-Scarlet/VRCMuteHelper/releases/download/1.0.1/VRCMuteHelper-v1.0.1-win64.zip"
        );

        let sample_page = r#"
          <div data-test-selector="body-content" class="markdown-body"><h2>更新内容</h2>
          <ul><li><strong>自动更新</strong>：支持代理 &amp; 一键覆盖</li></ul></div>
        "#;
        let notes = extract_release_notes_from_html(sample_page).expect("should extract notes");
        assert!(notes.contains("更新内容"));
        assert!(notes.contains("• 自动更新：支持代理 & 一键覆盖"));
    }
}
