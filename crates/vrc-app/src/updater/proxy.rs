//! Proxy-aware HTTP client builder for GitHub Releases queries and asset downloads.

use std::time::Duration;

use anyhow::{Context, Result};
use tracing::{info, warn};

use super::CURRENT_VERSION;

pub(super) fn build_updater_http_client() -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .user_agent(format!("VRCMuteHelper/{}", CURRENT_VERSION))
        .connect_timeout(Duration::from_secs(15));

    if let Some(proxy_url) = vrc_speech::proxy::detect_system_http_proxy() {
        let redacted = vrc_speech::proxy::redact_proxy_url(&proxy_url);
        match reqwest::Proxy::all(&proxy_url) {
            Ok(proxy) => {
                info!(proxy = %redacted, "Updater detected system proxy; routing GitHub update traffic through proxy");
                builder = builder.proxy(proxy);
            }
            Err(err) => {
                warn!(proxy = %redacted, %err, "Ignoring invalid system proxy URL for updater");
            }
        }
    }

    builder.build().context("创建更新器 HTTP 客户端失败")
}
