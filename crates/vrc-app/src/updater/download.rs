//! Streaming release archive/executable download, zip path-traversal validation, and payload staging.

use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Context, Result};
use futures_util::StreamExt;

use super::powershell::extract_zip_archive;
use super::release::GitHubAsset;
use super::{PreparedPayload, UpdateSnapshot, UpdateStage};

/// Windows PE executables always start with the DOS `"MZ"` header (at least 64 bytes).
const MIN_PE_HEADER_LEN: usize = 64;

/// Validate that a remote release asset name is a single safe filename without path traversal.
pub(super) fn sanitize_asset_filename(name: &str) -> Result<&str> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed != name
        || trimmed.contains(['/', '\\', ':', '\0'])
        || trimmed.chars().any(char::is_control)
    {
        return Err(anyhow!("非法的更新包文件名: {name}"));
    }

    let mut components = Path::new(trimmed).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => Ok(trimmed),
        _ => Err(anyhow!("非法的更新包文件名（疑似路径穿越）: {name}")),
    }
}

/// Verify downloaded payload size and basic executable magic header before marking it Ready.
pub(super) fn validate_downloaded_payload(
    downloaded: u64,
    expected_bytes: Option<u64>,
    is_exe: bool,
    header_bytes: &[u8],
) -> Result<()> {
    if downloaded == 0 {
        return Err(anyhow!("下载的文件为空"));
    }
    if let Some(expected) = expected_bytes {
        if expected > 0 && downloaded != expected {
            return Err(anyhow!(
                "下载文件不完整（已下载 {downloaded} 字节，预期 {expected} 字节），已中止覆盖"
            ));
        }
    }
    if is_exe && (downloaded < MIN_PE_HEADER_LEN as u64 || !header_bytes.starts_with(b"MZ")) {
        return Err(anyhow!(
            "下载的 .exe 更新包校验失败（文件头无效，可能被代理/网络劫持或截断）"
        ));
    }
    Ok(())
}

pub(super) async fn download_and_prepare(
    client: &reqwest::Client,
    version: &str,
    asset: &GitHubAsset,
    state: &Arc<Mutex<UpdateSnapshot>>,
) -> Result<(PreparedPayload, PathBuf)> {
    let safe_asset_name = sanitize_asset_filename(&asset.name)?;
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

    let asset_path = temp_root.join(safe_asset_name);
    let part_path = temp_root.join(format!("{safe_asset_name}.part"));

    let resp = client
        .get(&asset.browser_download_url)
        .send()
        .await
        .context("连接下载服务器失败")?;
    if !resp.status().is_success() {
        return Err(anyhow!("下载服务器返回 HTTP {}", resp.status()));
    }

    let total_bytes = resp.content_length().or(if asset.size > 0 {
        Some(asset.size)
    } else {
        None
    });
    if let Ok(mut g) = state.lock() {
        g.total_bytes = total_bytes;
    }

    let mut file = tokio::fs::File::create(&part_path)
        .await
        .context("创建临时下载文件失败")?;
    let mut stream = resp.bytes_stream();
    let mut downloaded: u64 = 0;
    let mut last_reported: u64 = 0;
    let mut header_bytes: Vec<u8> = Vec::with_capacity(MIN_PE_HEADER_LEN);

    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res.context("读取下载数据流失败")?;
        if header_bytes.len() < MIN_PE_HEADER_LEN {
            let take = (MIN_PE_HEADER_LEN - header_bytes.len()).min(chunk.len());
            header_bytes.extend_from_slice(&chunk[..take]);
        }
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

    let lower = safe_asset_name.to_ascii_lowercase();
    if let Err(err) = validate_downloaded_payload(
        downloaded,
        total_bytes,
        lower.ends_with(".exe"),
        &header_bytes,
    ) {
        let _ = std::fs::remove_file(&part_path);
        return Err(err);
    }

    if let Ok(mut g) = state.lock() {
        g.downloaded_bytes = downloaded;
        if g.total_bytes.is_none() && downloaded > 0 {
            g.total_bytes = Some(downloaded);
        }
    }

    std::fs::rename(&part_path, &asset_path).context("重命名下载文件失败")?;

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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct ExtractDir(PathBuf);

    impl ExtractDir {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            loop {
                let id = NEXT.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir()
                    .join(format!("vrc-updater-test-{}-{id}", std::process::id()));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(err) => panic!("cannot create {}: {err}", path.display()),
                }
            }
        }
    }

    impl Drop for ExtractDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn packaged_release_root_keeps_openvr_assets_beside_executable() {
        let extracted = ExtractDir::new();
        // scripts/package-release.ps1 archives the staging directory itself.
        let package = extracted.0.join("VRCMuteHelper");
        fs::create_dir_all(package.join("assets/openvr")).unwrap();
        fs::write(package.join("assets/openvr/actions.json"), b"{}").unwrap();
        fs::write(package.join("VRCMuteHelper.exe"), b"").unwrap();

        let root = resolve_extracted_root(&extracted.0).unwrap();
        assert_eq!(root, package);
        assert!(root.join("assets/openvr/actions.json").is_file());
    }

    #[test]
    fn flat_executable_takes_priority_over_wrapped_package() {
        let extracted = ExtractDir::new();
        let root = &extracted.0;
        fs::create_dir(root.join("wrapper")).unwrap();
        fs::write(root.join("wrapper/VRCMuteHelper.exe"), b"").unwrap();
        fs::write(root.join("VRCMuteHelper.exe"), b"").unwrap();

        assert_eq!(resolve_extracted_root(root).as_ref(), Some(root));
    }

    #[test]
    fn rejects_missing_executable_directory_impostors_and_deeper_nesting() {
        let extracted = ExtractDir::new();
        let root = &extracted.0;
        assert_eq!(resolve_extracted_root(root), None);
        fs::create_dir(root.join("VRCMuteHelper.exe")).unwrap();
        fs::create_dir_all(root.join("outer/inner")).unwrap();
        fs::write(root.join("outer/inner/VRCMuteHelper.exe"), b"").unwrap();
        assert_eq!(resolve_extracted_root(root), None);
    }

    #[test]
    fn sanitize_asset_filename_blocks_path_traversal_and_separators() {
        assert_eq!(
            sanitize_asset_filename("VRCMuteHelper-v1.0.3-win64.zip").unwrap(),
            "VRCMuteHelper-v1.0.3-win64.zip"
        );
        for bad in [
            "",
            ".",
            "..",
            "../evil.exe",
            "..\\evil.exe",
            "sub/VRCMuteHelper.exe",
            "C:\\Windows\\evil.exe",
            "bad\0name.exe",
            " leading.zip",
        ] {
            assert!(
                sanitize_asset_filename(bad).is_err(),
                "expected `{bad:?}` to be rejected"
            );
        }
    }

    #[test]
    fn validate_downloaded_payload_rejects_truncated_and_non_pe_executables() {
        let mut fake_pe = vec![0u8; 64];
        fake_pe[0] = b'M';
        fake_pe[1] = b'Z';

        // Exact length + MZ header passes for .exe
        assert!(validate_downloaded_payload(1024, Some(1024), true, &fake_pe).is_ok());
        // Truncated download is rejected
        assert!(validate_downloaded_payload(512, Some(1024), true, &fake_pe).is_err());
        // Oversized mismatch is rejected
        assert!(validate_downloaded_payload(2048, Some(1024), false, b"PK").is_err());
        // Zero bytes rejected
        assert!(validate_downloaded_payload(0, None, false, b"").is_err());
        // HTML error page masquerading as .exe rejected even when Content-Length matches
        let html = b"<!DOCTYPE html><html><body>502 Bad Gateway</body></html>          ";
        assert!(validate_downloaded_payload(html.len() as u64, Some(html.len() as u64), true, html).is_err());
        // Unknown Content-Length still allows valid zip
        assert!(validate_downloaded_payload(4096, None, false, b"PK\x03\x04").is_ok());
    }
}
