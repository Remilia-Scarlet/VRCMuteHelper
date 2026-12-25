//! Provider connectivity test and OpenAI-compatible `GET /models` catalog discovery.

use std::collections::BTreeSet;
use std::time::Duration;

use serde_json::Value;
use vrc_core::{resolve_models_list_url, ProviderConfig, ProviderPreset};

const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_FETCHED_MODELS: usize = 2_000;

/// Result of testing a provider's credentials and fetching its advertised model list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderProbeResult {
    /// `true` when the provider accepted credentials and responded cleanly.
    pub ok: bool,
    /// Concise Chinese status message suitable for the model manager dialog banner.
    pub message: String,
    /// Sorted, deduplicated wire model IDs returned by `/models` (may be empty if endpoint omits it).
    pub models: Vec<String>,
}

/// Parse OpenAI-compatible `GET /models` JSON (`{"data": [{"id": "..."}]}`) into sorted unique IDs.
pub fn parse_models_list_json(body: &str) -> Result<Vec<String>, String> {
    let val: Value = serde_json::from_str(body).map_err(|e| format!("响应 JSON 解析失败: {e}"))?;
    let Some(arr) = val.get("data").and_then(Value::as_array) else {
        return Err("响应中缺少 data 数组".to_string());
    };
    let mut set = BTreeSet::new();
    for item in arr {
        if let Some(id) = item
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            set.insert(id.to_string());
            if set.len() >= MAX_FETCHED_MODELS {
                break;
            }
        }
    }
    Ok(set.into_iter().collect())
}

/// Derive Deepgram's REST `GET /v1/projects` probe URL from a configured WebSocket or HTTP base URL.
fn resolve_deepgram_projects_url(base_url: &str) -> String {
    let raw = base_url.trim();
    if raw.is_empty() {
        return "https://api.deepgram.com/v1/projects".to_string();
    }
    let http = if let Some(rest) = raw.strip_prefix("wss://") {
        format!("https://{rest}")
    } else if let Some(rest) = raw.strip_prefix("ws://") {
        format!("http://{rest}")
    } else {
        raw.to_string()
    };
    let no_query = http.split('?').next().unwrap_or(&http).trim_end_matches('/');
    let root = no_query
        .strip_suffix("/listen")
        .or_else(|| no_query.strip_suffix("/projects"))
        .unwrap_or(no_query)
        .trim_end_matches('/');
    if root.ends_with("/v1") {
        format!("{root}/projects")
    } else {
        format!("{root}/v1/projects")
    }
}

async fn probe_deepgram_provider(provider: &ProviderConfig, api_key: &str) -> ProviderProbeResult {
    let url = resolve_deepgram_projects_url(&provider.base_url);
    let client = match crate::proxy::build_http_client_for_url(&url, PROBE_TIMEOUT) {
        Ok(c) => c,
        Err(e) => {
            return ProviderProbeResult {
                ok: false,
                message: format!("创建 HTTP 客户端失败: {e}"),
                models: Vec::new(),
            };
        }
    };
    let resp = match client
        .get(&url)
        .header(reqwest::header::AUTHORIZATION, format!("Token {api_key}"))
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return ProviderProbeResult {
                ok: false,
                message: format!("网络请求失败: {e}"),
                models: Vec::new(),
            };
        }
    };
    let status = resp.status();
    if status.as_u16() == 401 || status.as_u16() == 403 {
        return ProviderProbeResult {
            ok: false,
            message: format!(
                "Deepgram 鉴权失败（HTTP {}），请检查 API Key 是否有效",
                status.as_u16()
            ),
            models: Vec::new(),
        };
    }
    if !status.is_success() {
        return ProviderProbeResult {
            ok: false,
            message: format!("Deepgram 接口返回 HTTP {}", status.as_u16()),
            models: Vec::new(),
        };
    }
    ProviderProbeResult {
        ok: true,
        message: "Deepgram 连接成功！以下为常用流式语音识别模型（点击选用）".to_string(),
        models: vec![
            "nova-3".to_string(),
            "nova-2".to_string(),
            "nova-2-general".to_string(),
            "nova-2-conversationalai".to_string(),
            "enhanced".to_string(),
        ],
    }
}

/// Test a [`ProviderConfig`]'s connectivity and attempt to fetch its OpenAI-compatible `/models` list.
pub async fn probe_provider(provider: &ProviderConfig) -> ProviderProbeResult {
    let Some(api_key) = provider.resolve_api_key() else {
        return ProviderProbeResult {
            ok: false,
            message: "请先填写 API Key 再测试连接".to_string(),
            models: Vec::new(),
        };
    };

    if provider.preset == ProviderPreset::Deepgram
        || provider.base_url.to_lowercase().contains("deepgram.com")
    {
        return probe_deepgram_provider(provider, &api_key).await;
    }

    let Some(url) = resolve_models_list_url(&provider.base_url) else {
        return ProviderProbeResult {
            ok: false,
            message: "Base URL 格式无效，请填写以 http:// 或 https:// 开头的地址".to_string(),
            models: Vec::new(),
        };
    };

    let client = match crate::proxy::build_http_client_for_url(&url, PROBE_TIMEOUT) {
        Ok(c) => c,
        Err(e) => {
            return ProviderProbeResult {
                ok: false,
                message: format!("创建 HTTP 客户端失败: {e}"),
                models: Vec::new(),
            };
        }
    };

    let resp = match client.get(&url).bearer_auth(&api_key).send().await {
        Ok(r) => r,
        Err(e) => {
            return ProviderProbeResult {
                ok: false,
                message: format!("网络请求失败: {e}"),
                models: Vec::new(),
            };
        }
    };

    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if status.as_u16() == 401 || status.as_u16() == 403 {
        return ProviderProbeResult {
            ok: false,
            message: format!("鉴权失败（HTTP {}），请检查 API Key 是否有效", status.as_u16()),
            models: Vec::new(),
        };
    }
    if !status.is_success() {
        return ProviderProbeResult {
            ok: false,
            message: format!(
                "接口返回 HTTP {}（部分中转站不支持 /models，但仍可手动添加模型名）",
                status.as_u16()
            ),
            models: Vec::new(),
        };
    }

    match parse_models_list_json(&body) {
        Ok(models) if !models.is_empty() => ProviderProbeResult {
            ok: true,
            message: format!(
                "连接成功，获取到 {} 个可用模型（可搜索过滤并点击选用）",
                models.len()
            ),
            models,
        },
        Ok(_) => ProviderProbeResult {
            ok: true,
            message: "连接成功，但接口未返回模型列表，请手动填写模型名".to_string(),
            models: Vec::new(),
        },
        Err(_) => ProviderProbeResult {
            ok: true,
            message: "连接成功（HTTP 200），但返回格式非标准 /models 列表，请手动添加模型"
                .to_string(),
            models: Vec::new(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_models_list_deduplicates_and_sorts() {
        let raw = r#"{
            "object": "list",
            "data": [
                {"id": "whisper-1"},
                {"id": "gpt-4o-mini"},
                {"id": "whisper-1"},
                {"id": "  "},
                {"id": "deepseek-chat"}
            ]
        }"#;
        let ids = parse_models_list_json(raw).expect("valid models list");
        assert_eq!(ids, vec!["deepseek-chat", "gpt-4o-mini", "whisper-1"]);
    }

    #[test]
    fn parse_models_list_rejects_missing_data_array() {
        assert!(parse_models_list_json("{}").is_err());
        assert!(parse_models_list_json("not json").is_err());
    }

    #[tokio::test]
    async fn probe_rejects_missing_key_and_invalid_url_before_network() {
        let mut p = ProviderConfig::default();
        let r1 = probe_provider(&p).await;
        assert!(!r1.ok);
        assert!(r1.message.contains("API Key"));

        p.api_key = "sk-test".into();
        p.base_url = "wss://not-http.example.com".into();
        let r2 = probe_provider(&p).await;
        assert!(!r2.ok);
        assert!(r2.message.contains("Base URL"));
    }
}
