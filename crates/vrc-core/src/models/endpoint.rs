//! Derive concrete transport endpoints without losing custom paths or query strings.
use super::*;

/// Split a URL into `(path_without_query, optional_non_empty_query)`.
fn split_url_query(url: &str) -> (&str, Option<&str>) {
    match url.split_once('?') {
        Some((path, query)) if !query.is_empty() => (path, Some(query)),
        Some((path, _)) => (path, None),
        None => (url, None),
    }
}

/// Re-attach an optional query string onto `path`.
fn rejoin_url_query(path: &str, query: Option<&str>) -> String {
    match query {
        Some(q) if !q.is_empty() => format!("{path}?{q}"),
        _ => path.to_string(),
    }
}

/// Returns `true` when `path_without_query` looks like an HTTP API base/version prefix
/// (bare host root or ending in `/v1`, `/v2`, `/v1beta`, etc.) rather than a custom full endpoint.
fn is_http_base_prefix(path_without_query: &str) -> bool {
    let trimmed = path_without_query.trim_end_matches('/');
    let after_scheme = trimmed
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(trimmed);
    let Some((_, path)) = after_scheme.split_once('/') else {
        // Bare `scheme://host[:port]` with no path segment.
        return true;
    };
    let path = path.trim_matches('/');
    if path.is_empty() {
        return true;
    }
    let last_seg = path.rsplit('/').next().unwrap_or("");
    matches!(
        last_seg.to_ascii_lowercase().as_str(),
        "v1" | "v2" | "v3" | "v1beta" | "v1alpha" | "openai" | "compatible-mode"
    )
}

/// Derive a concrete HTTP endpoint URL while preserving `?query` parameters, supporting `#`
/// verbatim escapes, and keeping non-standard full paths in `model_override` intact.
fn resolve_http_endpoint(
    provider_base_url: &str,
    model_override: &str,
    default_full_url: &str,
    target_suffix: &str,
    sibling_suffix: &str,
) -> String {
    if !model_override.is_empty() {
        if let Some(verbatim) = model_override.strip_suffix('#') {
            return verbatim.trim().to_string();
        }
        let (path_part, query_part) = split_url_query(model_override);
        let path_trimmed = path_part.trim_end_matches('/');
        if path_trimmed.is_empty() {
            return default_full_url.to_string();
        }
        if path_trimmed.ends_with(target_suffix) {
            return rejoin_url_query(path_trimmed, query_part);
        }
        if is_http_base_prefix(path_trimmed) {
            return rejoin_url_query(&format!("{path_trimmed}{target_suffix}"), query_part);
        }
        // Preserve explicit non-standard full endpoint overrides (e.g. whisper.cpp `/inference`,
        // custom proxy paths, or Azure deployment URLs) verbatim.
        return rejoin_url_query(path_trimmed, query_part);
    }

    if provider_base_url.is_empty() {
        return default_full_url.to_string();
    }
    if let Some(verbatim) = provider_base_url.strip_suffix('#') {
        return verbatim.trim().to_string();
    }
    let (path_part, query_part) = split_url_query(provider_base_url);
    let path_trimmed = path_part.trim_end_matches('/');
    let path_trimmed = path_trimmed
        .strip_suffix(sibling_suffix)
        .unwrap_or(path_trimmed)
        .trim_end_matches('/');
    if path_trimmed.is_empty() {
        return default_full_url.to_string();
    }
    let final_path = if path_trimmed.ends_with(target_suffix) {
        path_trimmed.to_string()
    } else {
        format!("{path_trimmed}{target_suffix}")
    };
    rejoin_url_query(&final_path, query_part)
}

/// Derive the concrete request URL for a model given its parent provider's base URL, optional
/// model-level override, and wire protocol.
///
/// - For HTTP protocols (`OpenAiChat`, `DashScopeMt`, `OpenAiAudioHttp`):
///   - Preserves `?query` parameters (e.g. Azure `?api-version=...` or gateway routing params)
///     instead of appending path suffixes after the query string.
///   - Appends the standard OpenAI path (`/chat/completions` or `/audio/transcriptions`) to
///     `provider_base_url` (or base/version prefixes in `model_override`) if not already present,
///     stripping any mismatched sibling endpoint suffix first.
///   - Preserves explicit non-standard full endpoint paths in `model_override` verbatim (and
///     supports a trailing `#` escape on either URL to disable automatic path appending).
/// - For DashScope WebSocket protocols (`DashScopeAsrWs`, `DashScopeLiveTranslate`), uses an explicit
///   `model_override` verbatim, inherits `provider_base_url` only when it is already a `ws://`/`wss://`
///   URL, and otherwise falls back to the official Bailian WebSocket endpoint (so Bailian's HTTP
///   `compatible-mode/v1` base URL is never mistakenly used for WebSocket handshakes).
pub fn resolve_endpoint_url(
    provider_base_url: &str,
    model_override: &str,
    protocol: ModelProtocol,
) -> String {
    let override_url = model_override.trim();
    let base_url = provider_base_url.trim();
    let is_ws = |u: &str| u.starts_with("wss://") || u.starts_with("ws://");

    match protocol {
        ModelProtocol::DashScopeAsrWs => {
            if !override_url.is_empty() {
                override_url.to_string()
            } else if is_ws(base_url) {
                base_url.to_string()
            } else {
                BAILIAN_ASR_WS_URL.to_string()
            }
        }
        ModelProtocol::DashScopeLiveTranslate => {
            if !override_url.is_empty() {
                override_url.to_string()
            } else if is_ws(base_url) {
                base_url.to_string()
            } else {
                BAILIAN_LIVE_WS_URL.to_string()
            }
        }
        ModelProtocol::DeepgramAsrWs => {
            let raw = if !override_url.is_empty() {
                override_url
            } else {
                base_url
            };
            if raw.is_empty() {
                return DEEPGRAM_LISTEN_WS_URL.to_string();
            }
            let ws_base = if let Some(rest) = raw.strip_prefix("https://") {
                format!("wss://{rest}")
            } else if let Some(rest) = raw.strip_prefix("http://") {
                format!("ws://{rest}")
            } else {
                raw.to_string()
            };
            let (path_part, query_part) = ws_base
                .split_once('?')
                .map(|(p, q)| (p.trim_end_matches('/'), Some(q)))
                .unwrap_or((ws_base.trim_end_matches('/'), None));
            let full_path = if path_part.contains("/listen") {
                path_part.to_string()
            } else if path_part.ends_with("/v1") {
                format!("{path_part}/listen")
            } else {
                format!("{path_part}/v1/listen")
            };
            rejoin_url_query(&full_path, query_part)
        }
        ModelProtocol::OpenAiChat | ModelProtocol::DashScopeMt => resolve_http_endpoint(
            base_url,
            override_url,
            &format!("{BAILIAN_COMPAT_BASE_URL}/chat/completions"),
            "/chat/completions",
            "/audio/transcriptions",
        ),
        ModelProtocol::OpenAiAudioHttp => resolve_http_endpoint(
            base_url,
            override_url,
            "https://api.openai.com/v1/audio/transcriptions",
            "/audio/transcriptions",
            "/chat/completions",
        ),
    }
}

/// Derive the OpenAI-compatible `GET /models` URL from a provider's base URL, preserving any
/// `?query` parameters present on `provider_base_url`.
pub fn resolve_models_list_url(provider_base_url: &str) -> Option<String> {
    let raw = provider_base_url.trim();
    let raw = raw.strip_suffix('#').unwrap_or(raw).trim();
    if raw.is_empty() || (!raw.starts_with("http://") && !raw.starts_with("https://")) {
        return None;
    }
    let (path_part, query_part) = split_url_query(raw);
    let trimmed = path_part.trim_end_matches('/');
    let root = trimmed
        .strip_suffix("/chat/completions")
        .or_else(|| trimmed.strip_suffix("/audio/transcriptions"))
        .or_else(|| trimmed.strip_suffix("/models"))
        .unwrap_or(trimmed)
        .trim_end_matches('/');
    Some(rejoin_url_query(&format!("{root}/models"), query_part))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_derivation_handles_trailing_slashes_and_overrides() {
        assert_eq!(
            resolve_endpoint_url(
                "https://relay.example.com/v1/",
                "",
                ModelProtocol::OpenAiChat
            ),
            "https://relay.example.com/v1/chat/completions"
        );
        assert_eq!(
            resolve_endpoint_url(
                "https://relay.example.com/v1/chat/completions",
                "",
                ModelProtocol::OpenAiChat
            ),
            "https://relay.example.com/v1/chat/completions"
        );
        assert_eq!(
            resolve_endpoint_url(
                "https://api.groq.com/openai/v1",
                "",
                ModelProtocol::OpenAiAudioHttp
            ),
            "https://api.groq.com/openai/v1/audio/transcriptions"
        );
        assert_eq!(
            resolve_endpoint_url(
                "https://relay.example.com/v1",
                "https://stt.custom.net/audio/transcriptions",
                ModelProtocol::OpenAiAudioHttp
            ),
            "https://stt.custom.net/audio/transcriptions"
        );
        assert_eq!(
            resolve_endpoint_url(
                "https://api.deepgram.com/v1",
                "",
                ModelProtocol::DeepgramAsrWs
            ),
            "wss://api.deepgram.com/v1/listen"
        );
        assert_eq!(
            resolve_endpoint_url(
                "wss://api.deepgram.com/v1/listen?language=zh",
                "",
                ModelProtocol::DeepgramAsrWs
            ),
            "wss://api.deepgram.com/v1/listen?language=zh"
        );
        assert_eq!(
            resolve_endpoint_url(BAILIAN_COMPAT_BASE_URL, "", ModelProtocol::DashScopeAsrWs),
            BAILIAN_ASR_WS_URL
        );
        assert_eq!(
            resolve_endpoint_url(
                BAILIAN_COMPAT_BASE_URL,
                "",
                ModelProtocol::DashScopeLiveTranslate
            ),
            BAILIAN_LIVE_WS_URL
        );
        assert_eq!(
            resolve_endpoint_url(
                "wss://custom-ws.example.com/inference",
                "",
                ModelProtocol::DashScopeAsrWs
            ),
            "wss://custom-ws.example.com/inference"
        );
        assert_eq!(
            resolve_endpoint_url(
                "https://relay.example.com/v1/chat/completions",
                "",
                ModelProtocol::OpenAiAudioHttp
            ),
            "https://relay.example.com/v1/audio/transcriptions"
        );
        assert_eq!(
            resolve_endpoint_url(
                "https://relay.example.com/v1/audio/transcriptions",
                "",
                ModelProtocol::OpenAiChat
            ),
            "https://relay.example.com/v1/chat/completions"
        );
        assert_eq!(
            resolve_endpoint_url(
                "https://api.deepgram.com/v1?language=ja",
                "",
                ModelProtocol::DeepgramAsrWs
            ),
            "wss://api.deepgram.com/v1/listen?language=ja"
        );
        assert_eq!(
            resolve_models_list_url("https://relay.example.com/v1/chat/completions").as_deref(),
            Some("https://relay.example.com/v1/models")
        );
        assert_eq!(resolve_models_list_url("wss://example.com/ws"), None);

        // HTTP URLs with `?query` parameters must keep the query after the derived path.
        assert_eq!(
            resolve_endpoint_url(
                "https://xxx.openai.azure.com/openai/deployments/gpt4/chat/completions?api-version=2024-10-21",
                "",
                ModelProtocol::OpenAiChat
            ),
            "https://xxx.openai.azure.com/openai/deployments/gpt4/chat/completions?api-version=2024-10-21"
        );
        assert_eq!(
            resolve_endpoint_url(
                "https://relay.example.com/v1?group=fast",
                "",
                ModelProtocol::OpenAiChat
            ),
            "https://relay.example.com/v1/chat/completions?group=fast"
        );
        assert_eq!(
            resolve_endpoint_url(
                "https://relay.example.com/v1/chat/completions?group=fast",
                "",
                ModelProtocol::OpenAiAudioHttp
            ),
            "https://relay.example.com/v1/audio/transcriptions?group=fast"
        );
        assert_eq!(
            resolve_models_list_url("https://relay.example.com/v1/chat/completions?group=fast")
                .as_deref(),
            Some("https://relay.example.com/v1/models?group=fast")
        );

        // Non-standard full endpoint overrides (e.g. whisper.cpp `/inference` or custom proxy path)
        // must be preserved verbatim, while version-prefix overrides still derive standard paths.
        assert_eq!(
            resolve_endpoint_url(
                "https://relay.example.com/v1",
                "http://127.0.0.1:8080/inference",
                ModelProtocol::OpenAiAudioHttp
            ),
            "http://127.0.0.1:8080/inference"
        );
        assert_eq!(
            resolve_endpoint_url(
                "https://relay.example.com/v1",
                "https://my.proxy.com/api/translate?route=jp",
                ModelProtocol::OpenAiChat
            ),
            "https://my.proxy.com/api/translate?route=jp"
        );
        assert_eq!(
            resolve_endpoint_url(
                "https://relay.example.com/v1",
                "https://other-relay.example.com/v1",
                ModelProtocol::OpenAiChat
            ),
            "https://other-relay.example.com/v1/chat/completions"
        );
        // Trailing `#` forces verbatim endpoint without path suffix appending.
        assert_eq!(
            resolve_endpoint_url(
                "https://my.proxy.com/custom-chat#",
                "",
                ModelProtocol::OpenAiChat
            ),
            "https://my.proxy.com/custom-chat"
        );
    }
}
