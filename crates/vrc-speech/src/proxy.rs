//! System proxy detection, provider bypass policy, and proxy-aware HTTP / WebSocket builders.
//!
//! All third-party and overseas providers (such as Groq, OpenAI, Deepgram, and custom relays)
//! automatically route through the active Windows system proxy (or standard `HTTPS_PROXY` /
//! `HTTP_PROXY` / `ALL_PROXY` environment variables) when one is enabled. Domestic direct
//! providers (Alibaba Cloud Bailian / DashScope, `deepseek.com`, and `modelscope.cn`) as well as
//! loopback endpoints always bypass the proxy to avoid unnecessary proxy hops and latency.

use std::time::Duration;

use base64::Engine as _;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::Request;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use tracing::{debug, info, warn};

/// Default `User-Agent` header attached to outgoing provider HTTP requests.
///
/// Many CDN/WAF edges (notably Cloudflare in front of `api.groq.com`) reject requests that omit
/// a `User-Agent` header with HTTP 403 (`error code: 1010`).
pub const SPEECH_HTTP_USER_AGENT: &str = concat!("VRCMuteHelper/", env!("CARGO_PKG_VERSION"));

const MAX_PROXY_CONNECT_HEADER_BYTES: usize = 16 * 1024;

/// Return `true` if requests to `url` must connect directly and bypass any system proxy.
///
/// Bypassed targets:
/// - Alibaba Cloud Bailian / DashScope (`aliyuncs.com` and subdomains such as `dashscope.aliyuncs.com`)
/// - DeepSeek official endpoints (`deepseek.com` and subdomains such as `api.deepseek.com`)
/// - ModelScope domestic mirror (`modelscope.cn` and subdomains such as `www.modelscope.cn`)
/// - Local loopback servers (`localhost`, `127.0.0.1`, `::1`)
pub fn should_bypass_system_proxy(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url.trim()) else {
        return false;
    };
    let Some(raw_host) = parsed.host_str() else {
        return false;
    };
    let host = raw_host
        .trim_matches(|c| c == '[' || c == ']')
        .trim_end_matches('.')
        .to_ascii_lowercase();

    if host.is_empty() {
        return false;
    }

    host == "localhost"
        || host == "127.0.0.1"
        || host == "::1"
        || host == "aliyuncs.com"
        || host.ends_with(".aliyuncs.com")
        || host == "deepseek.com"
        || host.ends_with(".deepseek.com")
        || host == "modelscope.cn"
        || host.ends_with(".modelscope.cn")
}

/// Detect the active system HTTP/SOCKS proxy URL, if any.
///
/// Checks the Windows `HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings`
/// registry key first (when `ProxyEnable != 0`), then falls back to standard proxy environment
/// variables (`HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY`, case-insensitive).
pub fn detect_system_http_proxy() -> Option<String> {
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

/// Parse a Windows `ProxyServer` registry value or proxy environment variable into a normalized
/// proxy URL accepted by `reqwest::Proxy::all` and the WebSocket tunnel helper.
///
/// Handles bare `host:port` (Clash/v2rayN mixed ports), explicit scheme URLs (including
/// credentials whose passwords contain `=`), and Windows per-protocol syntax such as
/// `http=127.0.0.1:7890;https=127.0.0.1:7891;socks=127.0.0.1:7892`.
pub fn parse_windows_proxy_server(raw: &str) -> Option<String> {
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

/// Build a [`reqwest::Client`] tailored for `target_url` with `timeout` and the standard
/// `VRCMuteHelper` `User-Agent`.
///
/// - If [`should_bypass_system_proxy`] is `true` (Bailian, `deepseek.com`, `modelscope.cn`, or
///   loopback), explicitly disables all proxies (`no_proxy`) so requests always connect directly.
/// - Otherwise checks [`detect_system_http_proxy`] and routes through the system proxy when
///   enabled.
pub fn build_http_client_for_url(
    target_url: &str,
    timeout: Duration,
) -> Result<reqwest::Client, reqwest::Error> {
    let mut builder = reqwest::Client::builder()
        .user_agent(SPEECH_HTTP_USER_AGENT)
        .timeout(timeout);

    if should_bypass_system_proxy(target_url) {
        builder = builder.no_proxy();
    } else if let Some(proxy_url) = detect_system_http_proxy() {
        match reqwest::Proxy::all(&proxy_url) {
            Ok(proxy) => {
                debug!(
                    proxy = %redact_proxy_url(&proxy_url),
                    "Routing provider HTTP request through system proxy"
                );
                builder = builder.proxy(proxy);
            }
            Err(err) => {
                warn!(
                    proxy = %redact_proxy_url(&proxy_url),
                    %err,
                    "Ignoring invalid system proxy URL for provider HTTP client"
                );
            }
        }
    }

    builder.build()
}

/// Connect a `tokio-tungstenite` WebSocket request, automatically tunneling through the active
/// system proxy when `target_url` is not bypassed by [`should_bypass_system_proxy`].
///
/// Supports HTTP `CONNECT` proxies (`http://`) and SOCKS5 proxies (`socks5://`, `socks5h://`).
/// Falls back to direct `tokio_tungstenite::connect_async` when no system proxy is configured
/// or when the target URL is bypassed.
pub async fn connect_ws_with_system_proxy(
    target_url: &str,
    request: Request<()>,
) -> Result<
    (
        WebSocketStream<MaybeTlsStream<TcpStream>>,
        tokio_tungstenite::tungstenite::handshake::client::Response,
    ),
    tokio_tungstenite::tungstenite::Error,
> {
    if should_bypass_system_proxy(target_url) {
        return tokio_tungstenite::connect_async(request).await;
    }

    let Some(proxy_url) = detect_system_http_proxy() else {
        return tokio_tungstenite::connect_async(request).await;
    };

    let target = reqwest::Url::parse(target_url).map_err(|e| {
        tokio_tungstenite::tungstenite::Error::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid WebSocket target URL: {e}"),
        ))
    })?;
    let target_host = target
        .host_str()
        .ok_or_else(|| {
            tokio_tungstenite::tungstenite::Error::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "WebSocket target URL missing host",
            ))
        })?
        .trim_matches(|c| c == '[' || c == ']')
        .to_string();
    let target_port = target.port_or_known_default().unwrap_or(443);

    info!(
        proxy = %redact_proxy_url(&proxy_url),
        host = %target_host,
        "Routing provider WebSocket connection through system proxy"
    );

    let stream = establish_proxy_tunnel(&proxy_url, &target_host, target_port)
        .await
        .map_err(tokio_tungstenite::tungstenite::Error::Io)?;

    // Ensure the request still satisfies IntoClientRequest when upgrading the tunneled stream.
    let client_req = request.into_client_request()?;
    tokio_tungstenite::client_async_tls(client_req, stream).await
}

/// Establish a raw TCP tunnel to `target_host:target_port` via an HTTP CONNECT or SOCKS5 proxy.
async fn establish_proxy_tunnel(
    proxy_url: &str,
    target_host: &str,
    target_port: u16,
) -> std::io::Result<TcpStream> {
    let parsed = reqwest::Url::parse(proxy_url).map_err(|e| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid proxy URL: {e}"),
        )
    })?;
    let proxy_host = parsed.host_str().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "proxy URL missing host")
    })?;
    let scheme = parsed.scheme().to_ascii_lowercase();
    let default_port = match scheme.as_str() {
        "http" => 80,
        "https" => 443,
        "socks5" | "socks5h" | "socks4" | "socks4a" => 1080,
        other => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                format!("unsupported WebSocket proxy scheme: {other}"),
            ));
        }
    };
    let proxy_port = parsed.port().unwrap_or(default_port);

    let mut stream = TcpStream::connect((proxy_host, proxy_port)).await?;

    let username = (!parsed.username().is_empty()).then(|| parsed.username().to_string());
    let password = parsed.password().map(ToString::to_string);

    match scheme.as_str() {
        "http" => {
            http_connect_handshake(
                &mut stream,
                target_host,
                target_port,
                username.as_deref(),
                password.as_deref(),
            )
            .await?;
            Ok(stream)
        }
        "socks5" | "socks5h" => {
            socks5_connect_handshake(
                &mut stream,
                target_host,
                target_port,
                username.as_deref(),
                password.as_deref(),
            )
            .await?;
            Ok(stream)
        }
        other => Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            format!("unsupported WebSocket proxy scheme: {other}"),
        )),
    }
}

/// Perform an HTTP/1.1 `CONNECT` handshake over `stream` to tunnel to `target_host:target_port`.
async fn http_connect_handshake(
    stream: &mut TcpStream,
    target_host: &str,
    target_port: u16,
    username: Option<&str>,
    password: Option<&str>,
) -> std::io::Result<()> {
    let authority = if target_host.contains(':') {
        format!("[{target_host}]:{target_port}")
    } else {
        format!("{target_host}:{target_port}")
    };

    let mut req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if let Some(user) = username {
        let creds = format!("{user}:{}", password.unwrap_or(""));
        let encoded = base64::engine::general_purpose::STANDARD.encode(creds.as_bytes());
        req.push_str(&format!("Proxy-Authorization: Basic {encoded}\r\n"));
    }
    req.push_str("\r\n");

    stream.write_all(req.as_bytes()).await?;
    stream.flush().await?;

    // Read response headers byte-by-byte until `\r\n\r\n` so we never over-read TLS bytes
    // sent immediately after the tunnel opens.
    let mut buf = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        if buf.len() >= MAX_PROXY_CONNECT_HEADER_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "HTTP proxy CONNECT response headers exceeded limit",
            ));
        }
        let n = stream.read(&mut byte).await?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "HTTP proxy closed connection during CONNECT handshake",
            ));
        }
        buf.push(byte[0]);
    }

    let header_text = String::from_utf8_lossy(&buf);
    let status_line = header_text.lines().next().unwrap_or_default().trim();
    let status_code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok());
    if status_code != Some(200) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            format!("HTTP proxy CONNECT rejected: {status_line}"),
        ));
    }

    Ok(())
}

/// Perform an RFC 1928 / RFC 1929 SOCKS5 `CONNECT` handshake over `stream`.
async fn socks5_connect_handshake(
    stream: &mut TcpStream,
    target_host: &str,
    target_port: u16,
    username: Option<&str>,
    password: Option<&str>,
) -> std::io::Result<()> {
    // 1. Greeting: offer NO AUTH (0x00), plus USERNAME/PASSWORD (0x02) if credentials exist.
    if username.is_some() {
        stream.write_all(&[0x05, 0x02, 0x00, 0x02]).await?;
    } else {
        stream.write_all(&[0x05, 0x01, 0x00]).await?;
    }
    stream.flush().await?;

    let mut method_resp = [0u8; 2];
    stream.read_exact(&mut method_resp).await?;
    if method_resp[0] != 0x05 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid SOCKS5 server version",
        ));
    }

    match method_resp[1] {
        0x00 => {}
        0x02 => {
            let user = username.unwrap_or("").as_bytes();
            let pass = password.unwrap_or("").as_bytes();
            if user.len() > 255 || pass.len() > 255 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "SOCKS5 credentials exceed 255 bytes",
                ));
            }
            let mut auth = Vec::with_capacity(3 + user.len() + pass.len());
            auth.push(0x01);
            auth.push(user.len() as u8);
            auth.extend_from_slice(user);
            auth.push(pass.len() as u8);
            auth.extend_from_slice(pass);
            stream.write_all(&auth).await?;
            stream.flush().await?;

            let mut auth_resp = [0u8; 2];
            stream.read_exact(&mut auth_resp).await?;
            if auth_resp[1] != 0x00 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "SOCKS5 username/password authentication failed",
                ));
            }
        }
        other => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("SOCKS5 proxy rejected auth methods (code 0x{other:02x})"),
            ));
        }
    }

    // 2. CONNECT request using ATYP=0x03 (domain name) so DNS resolution happens on the proxy.
    let host_bytes = target_host.as_bytes();
    if host_bytes.is_empty() || host_bytes.len() > 255 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "target host length invalid for SOCKS5",
        ));
    }
    let mut req = Vec::with_capacity(7 + host_bytes.len());
    req.extend_from_slice(&[0x05, 0x01, 0x00, 0x03, host_bytes.len() as u8]);
    req.extend_from_slice(host_bytes);
    req.extend_from_slice(&target_port.to_be_bytes());
    stream.write_all(&req).await?;
    stream.flush().await?;

    let mut reply_head = [0u8; 4];
    stream.read_exact(&mut reply_head).await?;
    if reply_head[0] != 0x05 || reply_head[1] != 0x00 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            format!("SOCKS5 CONNECT failed with reply code 0x{:02x}", reply_head[1]),
        ));
    }

    // Drain BND.ADDR + BND.PORT before returning the stream for TLS upgrade.
    let drain_len = match reply_head[3] {
        0x01 => 4 + 2,
        0x04 => 16 + 2,
        0x03 => {
            let mut len = [0u8; 1];
            stream.read_exact(&mut len).await?;
            usize::from(len[0]) + 2
        }
        other => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("SOCKS5 reply returned unknown ATYP 0x{other:02x}"),
            ));
        }
    };
    let mut discard = vec![0u8; drain_len];
    stream.read_exact(&mut discard).await?;

    Ok(())
}

/// Strip embedded username/password credentials from a proxy URL before logging.
///
/// Returns the original string unchanged if `proxy_url` is not a valid URL, or the normalized
/// URL with credentials replaced by `***` when present.
pub fn redact_proxy_url(proxy_url: &str) -> String {
    let Ok(mut parsed) = reqwest::Url::parse(proxy_url) else {
        return proxy_url.to_string();
    };
    if !parsed.username().is_empty() || parsed.password().is_some() {
        let _ = parsed.set_username("***");
        let _ = parsed.set_password(None);
    }
    parsed.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn bypass_policy_matches_bailian_deepseek_and_loopback_only() {
        // Alibaba Cloud Bailian / DashScope
        assert!(should_bypass_system_proxy(
            "https://dashscope.aliyuncs.com/compatible-mode/v1/chat/completions"
        ));
        assert!(should_bypass_system_proxy(
            "wss://dashscope.aliyuncs.com/api-ws/v1/inference"
        ));
        assert!(should_bypass_system_proxy(
            "https://dashscope-intl.aliyuncs.com/compatible-mode/v1/models"
        ));
        assert!(should_bypass_system_proxy("https://ALIYUNCS.COM./v1"));

        // DeepSeek official
        assert!(should_bypass_system_proxy(
            "https://api.deepseek.com/v1/chat/completions"
        ));
        assert!(should_bypass_system_proxy("https://deepseek.com/models"));
        assert!(should_bypass_system_proxy("https://API.DEEPSEEK.COM./v1"));

        // ModelScope domestic mirror
        assert!(should_bypass_system_proxy("https://modelscope.cn/models"));
        assert!(should_bypass_system_proxy(
            "https://www.modelscope.cn/api/v1/models"
        ));
        assert!(should_bypass_system_proxy("https://MODELSCOPE.CN./models"));

        // Local loopback
        assert!(should_bypass_system_proxy("http://127.0.0.1:8000/v1/models"));
        assert!(should_bypass_system_proxy("http://localhost:11434/v1/chat/completions"));
        assert!(should_bypass_system_proxy("http://[::1]:8080/v1/audio/transcriptions"));

        // Other providers MUST NOT bypass
        assert!(!should_bypass_system_proxy(
            "https://api.groq.com/openai/v1/models"
        ));
        assert!(!should_bypass_system_proxy(
            "https://api.openai.com/v1/audio/transcriptions"
        ));
        assert!(!should_bypass_system_proxy(
            "wss://api.deepgram.com/v1/listen"
        ));
        assert!(!should_bypass_system_proxy(
            "https://relay.example.com/v1/chat/completions"
        ));

        // Suffix look-alikes MUST NOT bypass
        assert!(!should_bypass_system_proxy("https://not-deepseek.com/v1"));
        assert!(!should_bypass_system_proxy(
            "https://deepseek.com.evil.example/v1"
        ));
        assert!(!should_bypass_system_proxy("https://my-aliyuncs.com/v1"));
        assert!(!should_bypass_system_proxy("https://not-modelscope.cn/models"));
        assert!(!should_bypass_system_proxy(
            "https://modelscope.cn.evil.example/models"
        ));

        // Invalid / empty URLs default to false
        assert!(!should_bypass_system_proxy(""));
        assert!(!should_bypass_system_proxy("not a url"));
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
        assert!(reqwest::Proxy::all(&socks_url).is_ok());
        assert_eq!(parse_windows_proxy_server(""), None);
    }

    #[test]
    fn redact_proxy_url_hides_credentials() {
        assert_eq!(
            redact_proxy_url("http://alice:secret@127.0.0.1:7890"),
            "http://***@127.0.0.1:7890/"
        );
        assert_eq!(
            redact_proxy_url("http://127.0.0.1:7890"),
            "http://127.0.0.1:7890/"
        );
    }

    #[tokio::test]
    async fn http_connect_handshake_succeeds_and_preserves_payload() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 512];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(req.starts_with("CONNECT api.deepgram.com:443 HTTP/1.1\r\n"));
            assert!(req.contains("Proxy-Authorization: Basic "));
            sock.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\nPING")
                .await
                .unwrap();
        });

        let proxy_url = format!("http://user:pass@127.0.0.1:{}", addr.port());
        let mut tunnel = establish_proxy_tunnel(&proxy_url, "api.deepgram.com", 443)
            .await
            .expect("HTTP CONNECT tunnel");
        let mut payload = [0u8; 4];
        tunnel.read_exact(&mut payload).await.unwrap();
        assert_eq!(&payload, b"PING");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn socks5_connect_handshake_succeeds_without_auth() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut greeting = [0u8; 3];
            sock.read_exact(&mut greeting).await.unwrap();
            assert_eq!(greeting, [0x05, 0x01, 0x00]);
            sock.write_all(&[0x05, 0x00]).await.unwrap();

            let mut head = [0u8; 5];
            sock.read_exact(&mut head).await.unwrap();
            assert_eq!(&head[..4], &[0x05, 0x01, 0x00, 0x03]);
            let mut rest = vec![0u8; usize::from(head[4]) + 2];
            sock.read_exact(&mut rest).await.unwrap();
            assert_eq!(&rest[..usize::from(head[4])], b"api.deepgram.com");
            assert_eq!(&rest[usize::from(head[4])..], &443u16.to_be_bytes());

            sock.write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0x10, 0x00])
                .await
                .unwrap();
            sock.write_all(b"OK").await.unwrap();
        });

        let proxy_url = format!("socks5h://127.0.0.1:{}", addr.port());
        let mut tunnel = establish_proxy_tunnel(&proxy_url, "api.deepgram.com", 443)
            .await
            .expect("SOCKS5 tunnel");
        let mut payload = [0u8; 2];
        tunnel.read_exact(&mut payload).await.unwrap();
        assert_eq!(&payload, b"OK");
        server.await.unwrap();
    }
}
