use std::time::Duration;

use anyhow::{Context, Result};
use tracing::{info, warn};

use super::CURRENT_VERSION;

pub(super) fn build_updater_http_client() -> Result<reqwest::Client> {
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
    if let Some(raw) = vrc_platform::proxy::read_windows_registry_proxy_raw() {
        if let Some(win_proxy) = parse_windows_proxy_server(&raw) {
            return Some(win_proxy);
        }
    }

    for key in [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ] {
        if let Ok(val) = std::env::var(key) {
            if let Some(url) = parse_windows_proxy_server(&val) {
                return Some(url);
            }
        }
    }
    None
}

fn parse_windows_proxy_server(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Full URL with an explicit scheme (e.g. `http://user:pa=ss@127.0.0.1:7890` or
    // `socks5://127.0.0.1:7898`). Check this BEFORE `contains('=')` so passwords
    // containing `=` are never misparsed as Windows `proto=addr;...` registry syntax.
    if let Some(normalized) = normalize_explicit_scheme_url(trimmed) {
        return Some(normalized);
    }

    // Per-protocol Windows registry format:
    // "http=127.0.0.1:7897;https=127.0.0.1:7897;socks=127.0.0.1:7898"
    if trimmed.contains('=') {
        let mut https_entry: Option<&str> = None;
        let mut http_entry: Option<&str> = None;
        let mut socks_entry: Option<&str> = None;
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
                } else if p == "socks" || p == "socks5" || p == "socks5h" {
                    socks_entry = Some(a);
                }
            }
        }
        if let Some(chosen) = https_entry.or(http_entry) {
            return Some(ensure_http_scheme(chosen));
        }
        if let Some(socks) = socks_entry {
            return Some(ensure_socks_scheme(socks));
        }
        return None;
    }

    // Bare `host:port` (Clash/v2rayN mixed ports accept HTTP CONNECT).
    Some(ensure_http_scheme(trimmed))
}

fn normalize_explicit_scheme_url(addr: &str) -> Option<String> {
    let lower = addr.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        Some(addr.to_string())
    } else if lower.starts_with("socks5h://")
        || lower.starts_with("socks5://")
        || lower.starts_with("socks4://")
        || lower.starts_with("socks4a://")
    {
        Some(addr.to_string())
    } else if let Some(rest) = addr
        .strip_prefix("socks://")
        .or_else(|| addr.strip_prefix("SOCKS://"))
    {
        Some(format!("socks5h://{rest}"))
    } else {
        None
    }
}

fn ensure_http_scheme(addr: &str) -> String {
    normalize_explicit_scheme_url(addr).unwrap_or_else(|| format!("http://{addr}"))
}

fn ensure_socks_scheme(addr: &str) -> String {
    normalize_explicit_scheme_url(addr).unwrap_or_else(|| format!("socks5h://{addr}"))
}

#[cfg(test)]
mod tests {
    use super::*;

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
            parse_windows_proxy_server("http://user:pa=ss=word@127.0.0.1:7890").as_deref(),
            Some("http://user:pa=ss=word@127.0.0.1:7890")
        );
        assert_eq!(
            parse_windows_proxy_server("socks5://user:p=w@127.0.0.1:7898").as_deref(),
            Some("socks5://user:p=w@127.0.0.1:7898")
        );
        assert_eq!(
            parse_windows_proxy_server("http=127.0.0.1:7890;https=127.0.0.1:7891").as_deref(),
            Some("http://127.0.0.1:7891")
        );
        assert_eq!(
            parse_windows_proxy_server("http=127.0.0.1:7890;socks=127.0.0.1:7892").as_deref(),
            Some("http://127.0.0.1:7890")
        );
        let socks_url = parse_windows_proxy_server("socks=127.0.0.1:7892").unwrap();
        assert_eq!(socks_url, "socks5h://127.0.0.1:7892");
        assert!(
            reqwest::Proxy::all(&socks_url).is_ok(),
            "reqwest must accept parsed socks5h proxy URL"
        );
        assert!(
            reqwest::Proxy::all("socks5://user:p=w@127.0.0.1:7898").is_ok(),
            "reqwest must accept socks5 proxy URL with `=` in password"
        );
        assert_eq!(parse_windows_proxy_server(""), None);
    }
}
