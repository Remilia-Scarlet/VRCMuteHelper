//! Streaming text translation client (`TextTranslationProvider`) for OpenAI Chat SSE and Bailian `qwen-mt-*`.
//!
//! Also provides lightweight source-language heuristics (including Mandarin vs. Cantonese checks)
//! so Mandarin speech can skip unnecessary text translation in cascade mode.

use std::time::Duration;

use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio::sync::watch;
use tracing::{debug, warn};
use vrc_core::{
    resolve_endpoint_url, ModelProtocol, ProviderPreset, ResolvedModel, SpeakProviderConfig,
    TranslateProviderConfig,
};

use crate::transport::wait_cancelled;
use crate::{is_fatal_dashscope_error_code, SpeechError, SttTokenUsage, TextTranslationProvider};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

/// Final outcome of a single cascade text translation call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextTranslateResult {
    pub translated_text: String,
    pub usage: SttTokenUsage,
}

/// Map short language code (`"zh"`, `"en"`, `"ja"`, ...) to full English language name expected by
/// `qwen-mt-*` `translation_options.target_lang` and LLM translation prompts.
pub fn target_language_english_name(code: &str) -> &'static str {
    match code.trim().to_lowercase().as_str() {
        "zh" | "zh-cn" | "chinese" => "Chinese",
        "en" | "english" => "English",
        "ja" | "jp" | "japanese" => "Japanese",
        "ko" | "kr" | "korean" => "Korean",
        "yue" | "cantonese" => "Cantonese",
        _ => "Chinese",
    }
}

/// Cantonese-distinctive characters/particles that strongly indicate the utterance is Cantonese
/// rather than standard Mandarin Chinese, so `skip_chinese_translation` should NOT skip it.
const CANTONESE_MARKERS: &[char] = &[
    '係', '唔', '咁', '咗', '佢', '啲', '嘅', '冇', '喺', '嚟', '嘢', '咩', '㗎', '喎', '囉', '畀',
    '睇', '諗', '點', '邊', '嗰', '啱', '靚', '咗',
];

/// Rough script-based language tag for Plan B subtitles (`"ja"`, `"ko"`, `"en"`, `"yue"`, `"zh"`).
pub fn detect_rough_source_lang(text: &str) -> &'static str {
    let mut hiragana_katakana = 0usize;
    let mut hangul = 0usize;
    let mut latin = 0usize;
    let mut cjk = 0usize;
    let mut cantonese_hits = 0usize;

    for ch in text.chars() {
        let cp = ch as u32;
        if (0x3040..=0x30FF).contains(&cp) || (0x31F0..=0x31FF).contains(&cp) {
            hiragana_katakana += 1;
        } else if (0xAC00..=0xD7AF).contains(&cp) || (0x1100..=0x11FF).contains(&cp) {
            hangul += 1;
        } else if ch.is_ascii_alphabetic() {
            latin += 1;
        } else if (0x4E00..=0x9FFF).contains(&cp) || (0x3400..=0x4DBF).contains(&cp) {
            cjk += 1;
            if CANTONESE_MARKERS.contains(&ch) {
                cantonese_hits += 1;
            }
        }
    }

    if hiragana_katakana > 0 {
        return "ja";
    }
    if hangul > 0 {
        return "ko";
    }
    if cantonese_hits > 0 {
        return "yue";
    }
    if cjk > 0 {
        // Mixed short English loanwords inside Chinese still count as Chinese unless English dominates.
        if latin > cjk * 3 {
            return "en";
        }
        return "zh";
    }
    if latin > 0 {
        return "en";
    }
    ""
}

/// Returns `true` when `text` is already predominantly standard Mandarin Chinese (not Japanese,
/// Korean, English, or Cantonese), allowing Plan B to skip redundant translation at ¥0 cost.
pub fn looks_like_mandarin_chinese(text: &str) -> bool {
    detect_rough_source_lang(text) == "zh"
}

/// Build the OpenAI-compatible `/chat/completions` JSON request body for either:
/// - `qwen-mt-*` specialized translation models (uses `translation_options`, no system role), or
/// - fast general LLMs (`deepseek-v4.1-flash`, `qwen3.8-flash`, `gpt-4o-mini`, etc., with concise
///   VRChat spoken translation system prompt + optional `enable_thinking: false` + recent context).
pub fn build_translate_request_body(
    model: &str,
    target_language: &str,
    source_text: &str,
    recent_context: &[String],
) -> Value {
    let lower = model.trim().to_lowercase();
    let protocol = if lower.starts_with("qwen-mt") {
        ModelProtocol::DashScopeMt
    } else {
        ModelProtocol::OpenAiChat
    };
    build_translate_request_body_with_options(
        model,
        protocol,
        true,
        target_language,
        source_text,
        recent_context,
    )
}

/// Wire format used to disable chain-of-thought reasoning for low-latency spoken translation.
///
/// Different providers use distinct extension fields on OpenAI-compatible `/chat/completions`:
/// - Aliyun DashScope (and DashScope-compatible relays) accept `"enable_thinking": false`.
/// - DeepSeek official API (`https://api.deepseek.com/v1`) uses `"thinking": { "type": "disabled" }`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThinkingDisableStyle {
    /// Do not attach any provider-specific thinking control field.
    None,
    /// Attach `"enable_thinking": false` (Aliyun Bailian / DashScope convention).
    DashScopeEnableThinking,
    /// Attach `"thinking": { "type": "disabled" }` (DeepSeek official API convention).
    DeepSeekThinkingObject,
    /// Attach `"chat_template_kwargs": { "enable_thinking": false }` (`llama-server` Qwen3 convention).
    LlamaCppChatTemplateKwargs,
}

impl ThinkingDisableStyle {
    /// Resolve the appropriate thinking-disable wire format for a [`ResolvedModel`].
    ///
    /// Strict official endpoints that reject unknown top-level request fields (OpenAI, Groq,
    /// Anthropic, Gemini) never receive DashScope's proprietary `enable_thinking` flag even if
    /// `disable_thinking` was toggled on by the user.
    pub fn from_resolved(resolved: &ResolvedModel) -> Self {
        if !resolved.disable_thinking || resolved.protocol != ModelProtocol::OpenAiChat {
            return Self::None;
        }
        let endpoint_lower = resolved.endpoint_url.to_lowercase();
        if resolved.provider_preset == ProviderPreset::Local {
            Self::LlamaCppChatTemplateKwargs
        } else if resolved.provider_preset == ProviderPreset::DeepSeek
            || endpoint_lower.contains("api.deepseek.com")
        {
            Self::DeepSeekThinkingObject
        } else if resolved.provider_preset == ProviderPreset::Groq
            || endpoint_lower.contains("api.openai.com")
            || endpoint_lower.contains("api.groq.com")
            || endpoint_lower.contains("api.anthropic.com")
            || endpoint_lower.contains("generativelanguage.googleapis.com")
        {
            Self::None
        } else {
            Self::DashScopeEnableThinking
        }
    }
}

/// Protocol-aware variant of [`build_translate_request_body`] allowing explicit control over
/// `DashScopeMt` vs standard `OpenAiChat` and whether to attach `enable_thinking: false`.
pub fn build_translate_request_body_with_options(
    model: &str,
    protocol: ModelProtocol,
    disable_thinking: bool,
    target_language: &str,
    source_text: &str,
    recent_context: &[String],
) -> Value {
    let style = if disable_thinking && protocol == ModelProtocol::OpenAiChat {
        ThinkingDisableStyle::DashScopeEnableThinking
    } else {
        ThinkingDisableStyle::None
    };
    build_translate_request_body_with_thinking(
        model,
        protocol,
        style,
        target_language,
        source_text,
        recent_context,
    )
}

/// Full protocol- and provider-aware request body builder supporting both DashScope's
/// `enable_thinking: false` and DeepSeek official API's `thinking: { "type": "disabled" }`.
pub fn build_translate_request_body_with_thinking(
    model: &str,
    protocol: ModelProtocol,
    thinking_disable: ThinkingDisableStyle,
    target_language: &str,
    source_text: &str,
    recent_context: &[String],
) -> Value {
    let model = model.trim();
    let target_name = target_language_english_name(target_language);

    if protocol == ModelProtocol::DashScopeMt {
        json!({
            "model": model,
            "messages": [
                { "role": "user", "content": source_text }
            ],
            "translation_options": {
                "source_lang": "auto",
                "target_lang": target_name
            },
            "stream": true,
            "stream_options": { "include_usage": true }
        })
    } else {
        let system_prompt = format!(
            "You are a real-time VRChat spoken subtitle translator. Translate the user's latest spoken utterance naturally and concisely into {target_name}. Output ONLY the translation text with no quotes, notes, or explanations."
        );

        let user_content = if recent_context.is_empty() {
            source_text.to_string()
        } else {
            let ctx = recent_context
                .iter()
                .rev()
                .take(2)
                .rev()
                .cloned()
                .collect::<Vec<_>>()
                .join("\n");
            format!("Recent context (for reference only, do NOT translate):\n{ctx}\n\nTranslate this line:\n{source_text}")
        };

        let mut payload = serde_json::Map::new();
        payload.insert("model".to_string(), json!(model));
        payload.insert(
            "messages".to_string(),
            json!([
                { "role": "system", "content": system_prompt },
                { "role": "user", "content": user_content }
            ]),
        );
        payload.insert("temperature".to_string(), json!(0.2));
        match thinking_disable {
            ThinkingDisableStyle::None => {}
            ThinkingDisableStyle::DashScopeEnableThinking => {
                payload.insert("enable_thinking".to_string(), json!(false));
            }
            ThinkingDisableStyle::DeepSeekThinkingObject => {
                payload.insert("thinking".to_string(), json!({ "type": "disabled" }));
            }
            ThinkingDisableStyle::LlamaCppChatTemplateKwargs => {
                payload.insert(
                    "chat_template_kwargs".to_string(),
                    json!({ "enable_thinking": false }),
                );
            }
        }
        payload.insert("stream".to_string(), json!(true));
        payload.insert(
            "stream_options".to_string(),
            json!({ "include_usage": true }),
        );
        Value::Object(payload)
    }
}

/// Fast streaming SSE translator against DashScope / OpenAI-compatible `/chat/completions`.
#[derive(Debug, Clone)]
pub struct DashScopeTextTranslator {
    client: reqwest::Client,
    endpoint: String,
    api_key: String,
    wire_model: String,
    billing_model: String,
    protocol: ModelProtocol,
    thinking_disable: ThinkingDisableStyle,
    target_language: String,
}

#[async_trait::async_trait]
impl TextTranslationProvider for DashScopeTextTranslator {
    fn model(&self) -> &str {
        self.model()
    }

    async fn translate_streaming(
        &self,
        source_text: &str,
        recent_context: &[String],
        cancel: watch::Receiver<bool>,
        on_delta: &mut (dyn for<'a> FnMut(&'a str) + Send),
    ) -> Result<TextTranslateResult, SpeechError> {
        self.translate_streaming(source_text, recent_context, cancel, on_delta)
            .await
    }
}

impl DashScopeTextTranslator {
    /// Construct a cascade text translator from legacy [`TranslateProviderConfig`] fields.
    pub fn from_config(
        cfg: &TranslateProviderConfig,
        fallback_speak_api_key: &str,
    ) -> Result<Self, SpeechError> {
        let api_key = cfg
            .resolve_api_key(fallback_speak_api_key)
            .ok_or(SpeechError::MissingApiKey)?;
        Self::new(
            &cfg.cascade_translate_base_url,
            api_key,
            &cfg.cascade_translate_model,
            &cfg.target_language,
        )
    }

    /// Construct an outbound Speak text translator from legacy [`SpeakProviderConfig`] fields.
    pub fn from_speak_config(cfg: &SpeakProviderConfig) -> Result<Self, SpeechError> {
        let api_key = cfg.resolve_api_key().ok_or(SpeechError::MissingApiKey)?;
        Self::new(
            &cfg.translate_base_url,
            api_key,
            &cfg.translate_model,
            "en",
        )
    }

    /// Build a translator from a resolved multi-provider [`ResolvedModel`].
    ///
    /// Uses `resolved.endpoint_url` verbatim so `?query` parameters, non-standard custom full
    /// endpoint overrides, and `#`-escaped endpoints resolved by [`vrc_core::resolve_endpoint_url`]
    /// are never re-suffixed.
    pub fn from_resolved(
        resolved: &ResolvedModel,
        target_language: &str,
    ) -> Result<Self, SpeechError> {
        if resolved.provider_preset != ProviderPreset::Local && resolved.api_key.trim().is_empty() {
            return Err(SpeechError::MissingApiKey);
        }
        Self::from_exact_endpoint(
            &resolved.endpoint_url,
            resolved.api_key.clone(),
            &resolved.model_name,
            resolved.billing_key(),
            resolved.protocol,
            ThinkingDisableStyle::from_resolved(resolved),
            target_language,
        )
    }

    /// Construct a text translator from an explicit `base_url`, `api_key`, `model`, and `target_language`.
    pub fn new(
        base_url: &str,
        api_key: String,
        model: &str,
        target_language: &str,
    ) -> Result<Self, SpeechError> {
        let base = base_url.trim();
        if base.is_empty() {
            return Err(SpeechError::InvalidConfig(
                "translate base_url is empty".to_string(),
            ));
        }
        let wire_model = if model.trim().is_empty() {
            "deepseek-v4.1-flash".to_string()
        } else {
            model.trim().to_string()
        };
        let protocol = if wire_model.to_lowercase().starts_with("qwen-mt") {
            ModelProtocol::DashScopeMt
        } else {
            ModelProtocol::OpenAiChat
        };
        let endpoint = resolve_endpoint_url(base, "", protocol);
        let thinking_disable = if protocol == ModelProtocol::OpenAiChat {
            ThinkingDisableStyle::DashScopeEnableThinking
        } else {
            ThinkingDisableStyle::None
        };
        Self::from_exact_endpoint(
            &endpoint,
            api_key,
            &wire_model,
            wire_model.clone(),
            protocol,
            thinking_disable,
            target_language,
        )
    }

    fn from_exact_endpoint(
        endpoint: &str,
        api_key: String,
        model: &str,
        billing_model: String,
        protocol: ModelProtocol,
        thinking_disable: ThinkingDisableStyle,
        target_language: &str,
    ) -> Result<Self, SpeechError> {
        let endpoint = endpoint.trim();
        if endpoint.is_empty() {
            return Err(SpeechError::InvalidConfig(
                "translate endpoint is empty".to_string(),
            ));
        }
        let wire_model = if model.trim().is_empty() {
            "deepseek-v4.1-flash".to_string()
        } else {
            model.trim().to_string()
        };
        let billing_model = if billing_model.trim().is_empty() {
            wire_model.clone()
        } else {
            billing_model
        };
        let target_language = if target_language.trim().is_empty() {
            "zh".to_string()
        } else {
            target_language.trim().to_string()
        };
        let client = crate::proxy::build_http_client_for_url(endpoint, REQUEST_TIMEOUT)
            .map_err(|e| SpeechError::InvalidConfig(format!("HTTP client build failed: {e}")))?;

        Ok(Self {
            client,
            endpoint: endpoint.to_string(),
            api_key,
            billing_model,
            wire_model,
            protocol,
            thinking_disable,
            target_language,
        })
    }

    /// Concrete HTTP endpoint URL used for translation requests.
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Model billing key recorded in usage statistics (`[Provider] model` for third-party relays,
    /// bare model ID for official Bailian models).
    pub fn model(&self) -> &str {
        &self.billing_model
    }

    /// Translate `source_text` into `self.target_language` via SSE streaming, invoking `on_delta`
    /// with the accumulated text on every incoming chunk so the HUD updates live in place.
    pub async fn translate_streaming<F>(
        &self,
        source_text: &str,
        recent_context: &[String],
        cancel: watch::Receiver<bool>,
        on_delta: F,
    ) -> Result<TextTranslateResult, SpeechError>
    where
        F: FnMut(&str),
    {
        self.translate_streaming_to(
            &self.target_language,
            source_text,
            recent_context,
            cancel,
            on_delta,
        )
        .await
    }

    /// Translate `source_text` into an explicit `target_language` (`"en"`, `"ja"`, `"ko"`, `"zh"`, ...)
    /// via SSE streaming, reusing this client's connection pool.
    pub async fn translate_streaming_to<F>(
        &self,
        target_language: &str,
        source_text: &str,
        recent_context: &[String],
        mut cancel: watch::Receiver<bool>,
        mut on_delta: F,
    ) -> Result<TextTranslateResult, SpeechError>
    where
        F: FnMut(&str),
    {
        if *cancel.borrow() {
            return Err(SpeechError::Cancelled);
        }

        let body = build_translate_request_body_with_thinking(
            &self.wire_model,
            self.protocol,
            self.thinking_disable,
            target_language,
            source_text,
            recent_context,
        );

        let mut req = self.client.post(&self.endpoint).json(&body);
        if !self.api_key.trim().is_empty() {
            req = req.bearer_auth(&self.api_key);
        }
        let send_fut = req.send();

        let resp = tokio::select! {
            _ = wait_cancelled(&mut cancel) => {
                return Err(SpeechError::Cancelled);
            }
            res = send_fut => {
                res.map_err(|e| SpeechError::Connection(format!("translate HTTP request failed: {e}")))?
            }
        };

        let status = resp.status();
        if !status.is_success() {
            let err_body = resp.text().await.unwrap_or_default();
            return Err(classify_translate_http_error(status.as_u16(), &err_body));
        }

        // Buffer raw bytes until `\n` (0x0A, never part of a UTF-8 continuation byte) so
        // multibyte CJK characters split across HTTP/TCP chunks are never corrupted.
        let mut stream = resp.bytes_stream();
        let mut line_buf: Vec<u8> = Vec::new();
        let mut accumulated = String::new();
        let mut usage = SttTokenUsage::default();

        loop {
            let next_chunk = tokio::select! {
                _ = wait_cancelled(&mut cancel) => {
                    return Err(SpeechError::Cancelled);
                }
                chunk = stream.next() => chunk,
            };

            let Some(chunk_res) = next_chunk else {
                break;
            };
            let bytes = chunk_res
                .map_err(|e| SpeechError::Connection(format!("SSE stream read error: {e}")))?;
            line_buf.extend_from_slice(&bytes);

            while let Some(nl_idx) = line_buf.iter().position(|&b| b == b'\n') {
                let raw_line = String::from_utf8_lossy(&line_buf[..nl_idx]).trim().to_string();
                line_buf.drain(..=nl_idx);

                if process_sse_line(&self.wire_model, &raw_line, &mut accumulated, &mut usage, &mut on_delta) {
                    return Ok(TextTranslateResult {
                        translated_text: accumulated.trim().to_string(),
                        usage,
                    });
                }
            }
        }

        // Flush any final SSE line delivered right before EOF without a trailing newline.
        if !line_buf.is_empty() {
            let raw_line = String::from_utf8_lossy(&line_buf).trim().to_string();
            let _ = process_sse_line(&self.wire_model, &raw_line, &mut accumulated, &mut usage, &mut on_delta);
        }

        Ok(TextTranslateResult {
            translated_text: accumulated.trim().to_string(),
            usage,
        })
    }
}

/// Classify a non-2xx HTTP response from DashScope or an OpenAI-compatible `/chat/completions`
/// endpoint into a fatal auth/config error or a retryable connection/rate-limit error.
fn classify_translate_http_error(status_code: u16, err_body: &str) -> SpeechError {
    if status_code == 401 || status_code == 403 {
        return SpeechError::AuthFailed {
            code: status_code.to_string(),
            message: err_body.to_string(),
        };
    }
    let parsed = serde_json::from_str::<Value>(err_body).ok();
    let raw_code = parsed.as_ref().and_then(|v| {
        v.pointer("/error/code")
            .or_else(|| v.pointer("/error/type"))
            .or_else(|| v.get("code"))
            .or_else(|| v.get("type"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    });
    let message = parsed
        .as_ref()
        .and_then(|v| {
            v.pointer("/error/message")
                .or_else(|| v.get("message"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| err_body.to_string());

    if let Some(code) = raw_code {
        if is_fatal_dashscope_error_code(&code) {
            return SpeechError::TaskFailed { code, message };
        }
        if matches!(status_code, 400 | 404 | 422) {
            return SpeechError::TaskFailed {
                code: format!("InvalidParameter_{status_code}"),
                message: format!("{code}: {message}"),
            };
        }
        return SpeechError::Connection(format!("{code}: {message}"));
    }

    if matches!(status_code, 400 | 404 | 422) {
        return SpeechError::TaskFailed {
            code: format!("InvalidParameter_{status_code}"),
            message,
        };
    }
    SpeechError::Connection(format!("HTTP_{status_code}: {message}"))
}

/// Parse one trimmed SSE line; returns `true` if `data: [DONE]` was received.
fn process_sse_line<F>(
    model: &str,
    raw_line: &str,
    accumulated: &mut String,
    usage: &mut SttTokenUsage,
    on_delta: &mut F,
) -> bool
where
    F: FnMut(&str),
{
    if raw_line.is_empty() || raw_line.starts_with(':') {
        return false;
    }
    let Some(data) = raw_line.strip_prefix("data:") else {
        return false;
    };
    let data = data.trim();
    if data == "[DONE]" {
        debug!(
            model = %model,
            in_tok = usage.input_tokens,
            out_tok = usage.output_tokens,
            "Cascade text translation completed"
        );
        return true;
    }

    match serde_json::from_str::<Value>(data) {
        Ok(val) => {
            if let Some(delta) = val
                .pointer("/choices/0/delta/content")
                .and_then(Value::as_str)
            {
                if !delta.is_empty() {
                    accumulated.push_str(delta);
                    on_delta(accumulated.trim());
                }
            }
            if let Some(u) = val.get("usage").and_then(Value::as_object) {
                let inp = u
                    .get("prompt_tokens")
                    .or_else(|| u.get("input_tokens"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let out = u
                    .get("completion_tokens")
                    .or_else(|| u.get("output_tokens"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                if inp > 0 || out > 0 {
                    *usage = SttTokenUsage {
                        input_tokens: inp,
                        output_tokens: out,
                    };
                }
            }
        }
        Err(e) => {
            warn!(%e, snippet = %data, "Failed to parse SSE translation chunk");
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn language_detector_distinguishes_mandarin_from_cantonese_and_foreign() {
        assert_eq!(detect_rough_source_lang("今天晚上去哪个世界玩？"), "zh");
        assert!(looks_like_mandarin_chinese("今天晚上去哪个世界玩？"));

        // Cantonese must NOT be skipped as Mandarin!
        assert_eq!(detect_rough_source_lang("係呀，不如一陣間影張相啦！"), "yue");
        assert!(!looks_like_mandarin_chinese("係呀，不如一陣間影張相啦！"));

        assert_eq!(detect_rough_source_lang("こんばんは！きれいですね。"), "ja");
        assert!(!looks_like_mandarin_chinese("こんばんは！きれいですね。"));

        assert_eq!(detect_rough_source_lang("Hello everyone!"), "en");
        assert!(!looks_like_mandarin_chinese("Hello everyone!"));

        assert_eq!(detect_rough_source_lang("안녕하세요!"), "ko");
        assert!(!looks_like_mandarin_chinese("안녕하세요!"));
    }

    #[test]
    fn request_body_adapts_for_qwen_mt_vs_general_llm() {
        let mt = build_translate_request_body("qwen-mt-flash", "zh", "ありがとう", &[]);
        assert_eq!(mt["model"], "qwen-mt-flash");
        assert_eq!(mt["translation_options"]["source_lang"], "auto");
        assert_eq!(mt["translation_options"]["target_lang"], "Chinese");
        assert_eq!(mt["messages"].as_array().unwrap().len(), 1);

        let ds = build_translate_request_body(
            "deepseek-v4.1-flash",
            "zh",
            "Let's go!",
            &["Hey guys".to_string()],
        );
        assert_eq!(ds["model"], "deepseek-v4.1-flash");
        assert_eq!(ds["enable_thinking"], false);
        assert!(ds.get("translation_options").is_none());
        assert_eq!(ds["messages"][0]["role"], "system");
        assert!(ds["messages"][1]["content"]
            .as_str()
            .unwrap()
            .contains("Hey guys"));

        // DeepSeek official API uses `thinking: { "type": "disabled" }` instead of `enable_thinking`.
        let mut reg = vrc_core::ModelRegistry::default();
        let mut ds_official = vrc_core::ProviderConfig::new_from_preset(
            "deepseek-1".into(),
            ProviderPreset::DeepSeek,
            None,
        );
        ds_official.api_key = "sk-ds".into();
        reg.providers.push(ds_official);
        let resolved_ds = reg.resolve("deepseek-1::deepseek-flash").unwrap();
        assert_eq!(
            ThinkingDisableStyle::from_resolved(&resolved_ds),
            ThinkingDisableStyle::DeepSeekThinkingObject
        );
        let ds_official_body = build_translate_request_body_with_thinking(
            &resolved_ds.model_name,
            resolved_ds.protocol,
            ThinkingDisableStyle::from_resolved(&resolved_ds),
            "zh",
            "Hello",
            &[],
        );
        assert_eq!(ds_official_body["thinking"]["type"], "disabled");
        assert!(ds_official_body.get("enable_thinking").is_none());

        // Bailian official thinking models continue using `enable_thinking: false`.
        let resolved_bailian = reg.resolve("bailian::deepseek-v4.1-flash").unwrap();
        assert_eq!(
            ThinkingDisableStyle::from_resolved(&resolved_bailian),
            ThinkingDisableStyle::DashScopeEnableThinking
        );

        // Third-party OpenAI models with `disable_thinking: false` emit neither extension field.
        let mut openai_p = vrc_core::ProviderConfig::new_from_preset(
            "openai-1".into(),
            ProviderPreset::OpenAiCompatible,
            None,
        );
        openai_p.api_key = "sk-oa".into();
        openai_p.models.push(vrc_core::ModelConfig {
            id: "gpt-4o-mini".into(),
            capability: vrc_core::ModelCapability::Translate,
            model_name: "gpt-4o-mini".into(),
            display_name: String::new(),
            protocol: ModelProtocol::OpenAiChat,
            endpoint_override: String::new(),
            disable_thinking: false,
            description: String::new(),
            builtin: false,
        });
        reg.providers.push(openai_p);
        let resolved_oa = reg.resolve("openai-1::gpt-4o-mini").unwrap();
        assert_eq!(
            ThinkingDisableStyle::from_resolved(&resolved_oa),
            ThinkingDisableStyle::None
        );
        let oa_body = build_translate_request_body_with_thinking(
            &resolved_oa.model_name,
            resolved_oa.protocol,
            ThinkingDisableStyle::from_resolved(&resolved_oa),
            "zh",
            "Hello",
            &[],
        );
        assert!(oa_body.get("enable_thinking").is_none());
        assert!(oa_body.get("thinking").is_none());

        // Strict official OpenAI / Groq endpoints must NOT receive DashScope's `enable_thinking`
        // even if `disable_thinking` is manually toggled on.
        let mut resolved_oa_toggled = resolved_oa.clone();
        resolved_oa_toggled.disable_thinking = true;
        assert_eq!(
            ThinkingDisableStyle::from_resolved(&resolved_oa_toggled),
            ThinkingDisableStyle::None
        );

        let mut groq_p = vrc_core::ProviderConfig::new_from_preset(
            "groq-1".into(),
            ProviderPreset::Groq,
            None,
        );
        groq_p.api_key = "gsk-test".into();
        groq_p.models.push(vrc_core::ModelConfig {
            id: "openai/gpt-oss-120b".into(),
            capability: vrc_core::ModelCapability::Translate,
            model_name: "openai/gpt-oss-120b".into(),
            display_name: String::new(),
            protocol: ModelProtocol::OpenAiChat,
            endpoint_override: String::new(),
            disable_thinking: true,
            description: String::new(),
            builtin: false,
        });
        reg.providers.push(groq_p);
        let resolved_groq = reg.resolve("groq-1::openai/gpt-oss-120b").unwrap();
        assert_eq!(
            ThinkingDisableStyle::from_resolved(&resolved_groq),
            ThinkingDisableStyle::None
        );
    }

    #[test]
    fn http_error_classifier_handles_openai_error_types_and_4xx_fatality() {
        let auth = classify_translate_http_error(401, r#"{"error":{"message":"invalid key"}}"#);
        assert!(matches!(auth, SpeechError::AuthFailed { .. }));
        assert!(auth.is_fatal());

        // OpenAI/Anthropic-style payload with `error.type` (no `error.code`) must be fatal.
        let bad_req = classify_translate_http_error(
            400,
            r#"{"error":{"type":"invalid_request_error","message":"unknown param"}}"#,
        );
        assert!(matches!(bad_req, SpeechError::TaskFailed { .. }));
        assert!(bad_req.is_fatal());

        // Plain-text 404 or unrecognized 422 code must also classify as fatal config error.
        let not_found = classify_translate_http_error(404, "Not Found");
        assert!(matches!(not_found, SpeechError::TaskFailed { .. }));
        assert!(not_found.is_fatal());

        // 429 and 502 remain transient/retryable.
        let rate_limit = classify_translate_http_error(
            429,
            r#"{"error":{"type":"rate_limit_error","message":"slow down"}}"#,
        );
        assert!(matches!(rate_limit, SpeechError::Connection(_)));
        assert!(!rate_limit.is_fatal());
    }

    #[tokio::test]
    async fn from_resolved_preserves_query_and_custom_endpoint_without_resuffixing() {
        let mut reg = vrc_core::ModelRegistry::default();
        let mut p = vrc_core::ProviderConfig::new_from_preset(
            "relay-1".into(),
            ProviderPreset::OpenAiCompatible,
            Some("自定义网关".into()),
        );
        p.api_key = "sk-custom".into();
        p.base_url = "https://relay.example.com/v1?group=fast".into();
        p.models.push(vrc_core::ModelConfig {
            id: "gpt-4o-mini".into(),
            capability: vrc_core::ModelCapability::Translate,
            model_name: "gpt-4o-mini".into(),
            display_name: String::new(),
            protocol: ModelProtocol::OpenAiChat,
            endpoint_override: String::new(),
            disable_thinking: false,
            description: String::new(),
            builtin: false,
        });
        p.models.push(vrc_core::ModelConfig {
            id: "azure-mt".into(),
            capability: vrc_core::ModelCapability::Translate,
            model_name: "gpt-4o-mini".into(),
            display_name: String::new(),
            protocol: ModelProtocol::OpenAiChat,
            endpoint_override:
                "https://xxx.openai.azure.com/openai/deployments/gpt4/chat/completions?api-version=2024-10-21"
                    .into(),
            disable_thinking: false,
            description: String::new(),
            builtin: false,
        });
        p.models.push(vrc_core::ModelConfig {
            id: "proxy-mt".into(),
            capability: vrc_core::ModelCapability::Translate,
            model_name: "proxy-model".into(),
            display_name: String::new(),
            protocol: ModelProtocol::OpenAiChat,
            endpoint_override: "https://my.proxy.com/api/translate".into(),
            disable_thinking: false,
            description: String::new(),
            builtin: false,
        });
        reg.providers.push(p);

        let tr_query = DashScopeTextTranslator::from_resolved(
            &reg.resolve("relay-1::gpt-4o-mini").unwrap(),
            "zh",
        )
        .unwrap();
        assert_eq!(
            tr_query.endpoint(),
            "https://relay.example.com/v1/chat/completions?group=fast"
        );

        let tr_azure = DashScopeTextTranslator::from_resolved(
            &reg.resolve("relay-1::azure-mt").unwrap(),
            "zh",
        )
        .unwrap();
        assert_eq!(
            tr_azure.endpoint(),
            "https://xxx.openai.azure.com/openai/deployments/gpt4/chat/completions?api-version=2024-10-21"
        );

        let tr_custom = DashScopeTextTranslator::from_resolved(
            &reg.resolve("relay-1::proxy-mt").unwrap(),
            "zh",
        )
        .unwrap();
        assert_eq!(tr_custom.endpoint(), "https://my.proxy.com/api/translate");

        // Legacy `Self::new` also preserves `?query` and `#` verbatim escapes.
        let tr_legacy_q = DashScopeTextTranslator::new(
            "https://relay.example.com/v1?group=fast",
            "sk-k".into(),
            "deepseek-v4.1-flash",
            "zh",
        )
        .unwrap();
        assert_eq!(
            tr_legacy_q.endpoint(),
            "https://relay.example.com/v1/chat/completions?group=fast"
        );
        let tr_legacy_hash = DashScopeTextTranslator::new(
            "https://my.proxy.com/api/translate#",
            "sk-k".into(),
            "deepseek-v4.1-flash",
            "zh",
        )
        .unwrap();
        assert_eq!(tr_legacy_hash.endpoint(), "https://my.proxy.com/api/translate");

        // End-to-end check against a local mock server verifying exact custom path + query on wire.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let req_str = String::from_utf8_lossy(&buf[..n]);
            assert!(
                req_str.starts_with("POST /api/translate?api-version=2024-10-21 HTTP/1.1"),
                "unexpected request line: {req_str}"
            );
            let sse_body = "data: {\"choices\":[{\"delta\":{\"content\":\"你好\"}}]}\n\ndata: [DONE]\n\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse_body.len(),
                sse_body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let mut live_resolved = reg.resolve("relay-1::proxy-mt").unwrap();
        live_resolved.endpoint_url = format!("http://{addr}/api/translate?api-version=2024-10-21");
        let live_tr = DashScopeTextTranslator::from_resolved(&live_resolved, "zh").unwrap();
        let (_tx, rx) = watch::channel(false);
        let res = live_tr.translate_streaming("hello", &[], rx, |_| {}).await.unwrap();
        server.await.unwrap();
        assert_eq!(res.translated_text, "你好");
    }

    #[tokio::test]
    async fn mock_sse_server_streams_translation_and_usage() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let req_str = String::from_utf8_lossy(&buf[..n]);
            assert!(req_str.contains("POST /compatible-mode/v1/chat/completions"));
            assert!(req_str.contains("Bearer sk-mock"));

            let sse_body = concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"晚上好\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"！\"}}]}\n\n",
                "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":4}}\n\n",
                "data: [DONE]\n\n"
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse_body.len(),
                sse_body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let mut cfg = TranslateProviderConfig::default();
        cfg.api_key = "sk-mock".to_string();
        cfg.cascade_translate_base_url = format!("http://{addr}/compatible-mode/v1");
        cfg.cascade_translate_model = "qwen-mt-flash".to_string();

        let translator = DashScopeTextTranslator::from_config(&cfg, "").unwrap();
        let (_tx, rx) = watch::channel(false);
        let mut partials = Vec::new();
        let res = translator
            .translate_streaming("こんばんは！", &[], rx, |acc| {
                partials.push(acc.to_string());
            })
            .await
            .unwrap();

        server.await.unwrap();
        assert_eq!(partials, vec!["晚上好", "晚上好！"]);
        assert_eq!(res.translated_text, "晚上好！");
        assert_eq!(res.usage.input_tokens, 12);
        assert_eq!(res.usage.output_tokens, 4);
    }

    /// Bug #5: Multibyte UTF-8 characters split across HTTP/TCP chunks must not corrupt
    /// into U+FFFD, and a final `data:` line without a trailing `\n` before EOF must still
    /// be processed.
    #[tokio::test]
    async fn mock_sse_server_preserves_multibyte_utf8_across_chunks_and_trailing_line_without_newline()
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await.unwrap();

            let line1 = b"data: {\"choices\":[{\"delta\":{\"content\":\"\xE6\x99\x9A\xE4\xB8\x8A\xE5\xA5\xBD\"}}]}\n\n";
            // Split right inside the 3-byte UTF-8 sequence for '晚' (0xE6 | 0x99 0x9A).
            let split_at = line1.iter().position(|&b| b == 0xE6).unwrap() + 1;
            let part1 = &line1[..split_at];
            let part2 = &line1[split_at..];
            // Trailing line intentionally has NO '\n' before connection EOF.
            let part3 = b"data: {\"choices\":[{\"delta\":{\"content\":\"\xEF\xBC\x81\"}}],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":4}}";

            let write_chunk = |data: &[u8]| -> Vec<u8> {
                let mut out = format!("{:x}\r\n", data.len()).into_bytes();
                out.extend_from_slice(data);
                out.extend_from_slice(b"\r\n");
                out
            };

            let headers = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
            sock.write_all(headers).await.unwrap();
            sock.write_all(&write_chunk(part1)).await.unwrap();
            sock.flush().await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;

            sock.write_all(&write_chunk(part2)).await.unwrap();
            sock.flush().await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;

            sock.write_all(&write_chunk(part3)).await.unwrap();
            sock.write_all(b"0\r\n\r\n").await.unwrap();
            sock.flush().await.unwrap();
        });

        let mut cfg = TranslateProviderConfig::default();
        cfg.api_key = "sk-mock".to_string();
        cfg.cascade_translate_base_url = format!("http://{addr}/compatible-mode/v1");
        cfg.cascade_translate_model = "qwen-mt-flash".to_string();

        let translator = DashScopeTextTranslator::from_config(&cfg, "").unwrap();
        let (_tx, rx) = watch::channel(false);
        let res = translator
            .translate_streaming("こんばんは！", &[], rx, |_| {})
            .await
            .unwrap();

        server.await.unwrap();
        assert!(
            !res.translated_text.contains('\u{FFFD}'),
            "multibyte UTF-8 split across chunks corrupted into replacement char: {:?}",
            res.translated_text
        );
        assert_eq!(res.translated_text, "晚上好！");
        assert_eq!(res.usage.input_tokens, 12);
        assert_eq!(res.usage.output_tokens, 4);
    }

    /// Manual diagnostic test against live DashScope `qwen-mt-flash`.
    /// `cargo test -p vrc-speech -- --ignored --nocapture cascade_translate_smoke`
    #[tokio::test]
    #[ignore]
    async fn cascade_translate_smoke() {
        let cfg_path = vrc_core::AppConfig::resolve_path().expect("resolve config");
        let app_cfg = vrc_core::AppConfig::load_or_create(&cfg_path).expect("load config");
        let translator = DashScopeTextTranslator::from_config(
            &app_cfg.translate_provider,
            &app_cfg.speak_provider.api_key,
        )
        .expect("build translator");

        let (_tx, rx) = watch::channel(false);
        let res = translator
            .translate_streaming("こんばんは！このワールドきれいですね。", &[], rx, |acc| {
                println!("[cascade_translate_smoke] partial: {acc}");
            })
            .await
            .expect("live translation succeeded");
        println!("[cascade_translate_smoke] final: {res:?}");
        assert!(!res.translated_text.is_empty());
    }
}
