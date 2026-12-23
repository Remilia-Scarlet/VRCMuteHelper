use std::time::Duration;

use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio::sync::watch;
use tracing::{debug, warn};
use vrc_core::{SpeakProviderConfig, TranslateProviderConfig};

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
/// - fast general LLMs (`deepseek-v4.1-flash`, `qwen3.8-flash`, etc., with concise VRChat spoken
///   translation system prompt + `enable_thinking: false` + optional recent 2-line context).
pub fn build_translate_request_body(
    model: &str,
    target_language: &str,
    source_text: &str,
    recent_context: &[String],
) -> Value {
    let model = model.trim();
    let lower = model.to_lowercase();
    let target_name = target_language_english_name(target_language);

    if lower.starts_with("qwen-mt") {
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

        json!({
            "model": model,
            "messages": [
                { "role": "system", "content": system_prompt },
                { "role": "user", "content": user_content }
            ],
            "temperature": 0.2,
            "enable_thinking": false,
            "stream": true,
            "stream_options": { "include_usage": true }
        })
    }
}

/// Fast streaming SSE translator against DashScope OpenAI-compatible `/chat/completions` (Plan B).
#[derive(Debug, Clone)]
pub struct DashScopeTextTranslator {
    client: reqwest::Client,
    endpoint: String,
    api_key: String,
    model: String,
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

    pub fn from_speak_config(cfg: &SpeakProviderConfig) -> Result<Self, SpeechError> {
        let api_key = cfg.resolve_api_key().ok_or(SpeechError::MissingApiKey)?;
        Self::new(
            &cfg.translate_base_url,
            api_key,
            &cfg.translate_model,
            "en",
        )
    }

    pub fn new(
        base_url: &str,
        api_key: String,
        model: &str,
        target_language: &str,
    ) -> Result<Self, SpeechError> {
        let base = base_url.trim().trim_end_matches('/');
        if base.is_empty() {
            return Err(SpeechError::InvalidConfig(
                "translate base_url is empty".to_string(),
            ));
        }
        let endpoint = if base.ends_with("/chat/completions") {
            base.to_string()
        } else {
            format!("{base}/chat/completions")
        };
        let model = if model.trim().is_empty() {
            "deepseek-v4.1-flash".to_string()
        } else {
            model.trim().to_string()
        };
        let target_language = if target_language.trim().is_empty() {
            "zh".to_string()
        } else {
            target_language.trim().to_string()
        };
        let client = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(|e| SpeechError::InvalidConfig(format!("HTTP client build failed: {e}")))?;

        Ok(Self {
            client,
            endpoint,
            api_key,
            model,
            target_language,
        })
    }

    pub fn model(&self) -> &str {
        &self.model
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

        let body = build_translate_request_body(
            &self.model,
            target_language,
            source_text,
            recent_context,
        );

        let send_fut = self
            .client
            .post(&self.endpoint)
            .bearer_auth(&self.api_key)
            .json(&body)
            .send();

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
            if status.as_u16() == 401 || status.as_u16() == 403 {
                return Err(SpeechError::AuthFailed {
                    code: status.as_u16().to_string(),
                    message: err_body,
                });
            }
            let code = serde_json::from_str::<Value>(&err_body)
                .ok()
                .and_then(|v| {
                    v.pointer("/error/code")
                        .or_else(|| v.get("code"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .unwrap_or_else(|| format!("HTTP_{}", status.as_u16()));
            let message = serde_json::from_str::<Value>(&err_body)
                .ok()
                .and_then(|v| {
                    v.pointer("/error/message")
                        .or_else(|| v.get("message"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .unwrap_or(err_body);
            if is_fatal_dashscope_error_code(&code) {
                return Err(SpeechError::TaskFailed { code, message });
            }
            return Err(SpeechError::Connection(format!("{code}: {message}")));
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

                if process_sse_line(&self.model, &raw_line, &mut accumulated, &mut usage, &mut on_delta) {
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
            let _ = process_sse_line(&self.model, &raw_line, &mut accumulated, &mut usage, &mut on_delta);
        }

        Ok(TextTranslateResult {
            translated_text: accumulated.trim().to_string(),
            usage,
        })
    }
}

/// Wait until the cancellation watch channel explicitly transitions to `true`.
/// If the sender is dropped while `false`, pend forever instead of spuriously cancelling.
async fn wait_cancelled(cancel: &mut watch::Receiver<bool>) {
    if *cancel.borrow() {
        return;
    }
    while cancel.changed().await.is_ok() {
        if *cancel.borrow() {
            return;
        }
    }
    std::future::pending::<()>().await;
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
