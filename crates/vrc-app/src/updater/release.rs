//! GitHub Releases API discovery, HTML fallback parsing, and Windows release asset selection.

mod html;

use anyhow::{anyhow, Context, Result};
use serde::Deserialize;
use tracing::{debug, warn};

use super::CURRENT_VERSION;
use html::{
    extract_release_notes_from_html, extract_tag_from_release_url, parse_expanded_assets_html,
};

const GITHUB_LATEST_RELEASE_WEB: &str =
    "https://github.com/Remilia-Scarlet/VRCMuteHelper/releases/latest";
const GITHUB_EXPANDED_ASSETS_PREFIX: &str =
    "https://github.com/Remilia-Scarlet/VRCMuteHelper/releases/expanded_assets";
const GITHUB_LATEST_RELEASE_API: &str =
    "https://api.github.com/repos/Remilia-Scarlet/VRCMuteHelper/releases/latest";

#[derive(Debug, Deserialize)]
pub(super) struct GitHubRelease {
    pub(super) tag_name: String,
    #[serde(default)]
    pub(super) html_url: String,
    #[serde(default)]
    pub(super) body: Option<String>,
    #[serde(default)]
    pub(super) assets: Vec<GitHubAsset>,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct GitHubAsset {
    pub(super) name: String,
    pub(super) browser_download_url: String,
    #[serde(default)]
    pub(super) size: u64,
}

pub(super) async fn fetch_latest_release(client: &reqwest::Client) -> Result<GitHubRelease> {
    debug!(
        current = CURRENT_VERSION,
        url = GITHUB_LATEST_RELEASE_WEB,
        "Checking GitHub Releases for updates"
    );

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
    let html = assets_resp
        .text()
        .await
        .context("读取 Release 附件列表失败")?;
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

pub(super) fn select_release_asset(assets: &[GitHubAsset]) -> Option<&GitHubAsset> {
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

#[cfg(test)]
mod tests {
    use super::*;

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
    fn asset_selection_follows_package_priority_regardless_of_listing_order() {
        let names = [
            "setup.exe",
            "VRCMuteHelper.EXE",
            "portable.zip",
            "other-windows.ZIP",
            "VRCMuteHelper-v1.2.3-win64.zip",
        ];
        let assets = names.map(|name| GitHubAsset {
            name: name.into(),
            browser_download_url: format!("https://example.com/{name}"),
            size: 0,
        });
        for (index, name) in names.iter().enumerate() {
            let candidates = &assets[..=index];
            assert_eq!(select_release_asset(candidates).unwrap().name, *name);
            let reversed: Vec<_> = candidates.iter().rev().cloned().collect();
            assert_eq!(select_release_asset(&reversed).unwrap().name, *name);
        }
    }

    #[test]
    fn api_assets_skip_empty_urls_and_unsupported_formats() {
        let release: GitHubRelease = serde_json::from_str(r#"{
            "tag_name": "v1.2.3",
            "assets": [
                {"name": "VRCMuteHelper-win64.zip", "browser_download_url": "  "},
                {"name": "VRCMuteHelper.zip.sha256", "browser_download_url": "https://example.com/hash"},
                {"name": "app.exe", "browser_download_url": "https://example.com/app.exe"}
            ]
        }"#).unwrap();
        assert!(select_release_asset(&release.assets[..2]).is_none());
        let picked = select_release_asset(&release.assets).unwrap();
        assert_eq!(picked.name, "app.exe");
        assert_eq!(picked.size, 0);
    }
}
