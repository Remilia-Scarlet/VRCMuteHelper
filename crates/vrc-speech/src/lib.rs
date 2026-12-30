//! Speech-to-text and live translation provider traits and cloud/local adapters.
//!
//! Exposes three async provider traits ([`SpeechToTextProvider`], [`LiveTranslateProvider`],
//! [`TextTranslationProvider`]) plus factory construction and multi-provider adapters:
//! - [`factory`]: Resolves configured [`vrc_core::ResolvedModel`] entries into concrete providers.
//! - [`dashscope_paraformer`]: Aliyun Bailian duplex streaming ASR WebSocket adapter.
//! - [`dashscope_live_translate`]: Aliyun Bailian Realtime simultaneous translation adapter.
//! - [`dashscope_text_translate`]: OpenAI-compatible SSE & Bailian `qwen-mt-*` text translator.
//! - [`deepgram_asr`]: Deepgram native streaming ASR WebSocket adapter.
//! - [`openai_audio_http`]: Utterance-segmented HTTP multipart `/audio/transcriptions` adapter.
//! - [`pseudo_streaming`]: Single-flight, duty-cycle adaptive partial scheduler for local ASR.
//! - [`utterance_segmenter`]: Energy-aware soft/hard PCM16 utterance segmenter for offline ASR.
//! - [`probe`]: Provider connectivity testing and remote `/models` discovery.
//! - [`proxy`]: Per-endpoint system proxy routing (direct for domestic official APIs).
//! - [`local_gateway`]: Loopback OpenAI-compatible HTTP gateway backed by local runtimes.
//! - [`local_runtime`]: Managed `llama-server` lifecycle for local translation models.
//! - [`local_asr_runtime`]: Managed `sherpa-onnx` lifecycle and WebSocket client for local ASR.
//! - [`local_download`]: Resumable multi-mirror downloader and archive extractor for runtimes/models.
//! - `local_process`: Shared [`LocalRuntimeStatus`], loopback port picker, and `ManagedChild` guard.
//! - `transport`: Explicit cancellation, interruptible WebSocket writes and bounded shutdown.

pub mod dashscope_live_translate;
pub mod dashscope_paraformer;
pub mod dashscope_text_translate;
pub mod deepgram_asr;
pub mod factory;
pub mod local_asr_runtime;
pub mod local_download;
pub mod local_gateway;
mod local_process;
pub mod local_runtime;
pub mod openai_audio_http;
pub mod probe;
pub mod proxy;
pub mod pseudo_streaming;
mod transport;
pub mod utterance_segmenter;

use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::{mpsc, watch};

pub use dashscope_live_translate::DashScopeLiveTranslateProvider;
pub use dashscope_paraformer::DashScopeParaformerProvider;
pub use dashscope_text_translate::{
    build_translate_request_body_with_options, detect_rough_source_lang,
    looks_like_mandarin_chinese, DashScopeTextTranslator, TextTranslateResult,
    ThinkingDisableStyle,
};
pub use deepgram_asr::{
    build_deepgram_ws_url, parse_deepgram_event, DeepgramAsrConfig, DeepgramAsrProvider,
    DeepgramServerEvent,
};
pub use factory::{
    build_live_translate_provider, build_stt_provider, build_text_translator,
    build_translate_stt_provider,
};
pub use local_asr_runtime::LocalSherpaManager;
pub use local_download::{
    delete_local_model, download_local_model, ensure_llama_runtime, ensure_sherpa_runtime,
    ExpectedMagic, LocalDownloadProgress, LocalDownloadStage,
};
pub use local_gateway::{LocalGateway, DEFAULT_LOCAL_GATEWAY_PORT};
pub use local_process::LocalRuntimeStatus;
pub use local_runtime::{LocalLlamaEndpoint, LocalLlamaManager};
pub use openai_audio_http::{
    build_multipart_transcription_body, parse_transcription_response, pcm16_to_wav,
    OpenAiAudioHttpConfig, OpenAiAudioHttpProvider,
};
pub use probe::{parse_models_list_json, probe_provider, ProviderProbeResult};
pub use pseudo_streaming::{PartialOutcome, PseudoStreamingConfig, PseudoStreamingScheduler};
pub use utterance_segmenter::{UtteranceSegmenter, UtteranceSegmenterConfig};

/// Streaming STT event emitted for the Speak HUD.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SttEvent {
    pub sentence_id: String,
    pub text: String,
    pub is_final: bool,
}

/// Streaming speaker-diarized translation event emitted for the Translate HUD (Phase 4).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TranslateEvent {
    pub utterance_id: String,
    pub speaker_id: String,
    pub source_lang: String,
    pub original_text: String,
    pub translated_text: String,
    pub is_final: bool,
}

/// Audio/control input fed into an active `SpeechToTextProvider` session.
#[derive(Debug, Clone)]
pub enum SttAudioInput {
    /// 16 kHz / 16-bit / Mono Little-Endian PCM bytes.
    PcmBytes(Vec<u8>),
    /// Gracefully flush remaining audio, send `finish-task`, and wait for final results.
    Finish,
}

/// Server-reported token usage (either cumulative per task or incremental delta).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SttTokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

impl SttTokenUsage {
    /// Combined input and output token count (saturating on overflow).
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }

    /// Returns `true` when both input and output token counts are zero.
    pub fn is_empty(&self) -> bool {
        self.input_tokens == 0 && self.output_tokens == 0
    }
}

/// Events emitted by an active `SpeechToTextProvider` session.
#[derive(Debug, Clone)]
pub enum SttProviderEvent {
    /// Handshake + `task-started` succeeded; provider is actively transcribing.
    Connected,
    /// Partial or final sentence transcript.
    Transcript(SttEvent),
    /// Incremental token usage delta reported by the server for this recognition task.
    TokenUsageDelta(SttTokenUsage),
    /// Provider gracefully finished the task (`task-finished`).
    Finished,
    /// Provider encountered a fatal or transient error.
    Error(SpeechError),
}

/// Errors returned by speech recognition, live translation, and text translation providers.
#[derive(Debug, Clone, Error)]
pub enum SpeechError {
    #[error("missing API key for the selected model provider")]
    MissingApiKey,
    #[error("selected provider `{0}` is disabled")]
    ProviderDisabled(String),
    #[error("no {0} model configured")]
    ModelNotConfigured(String),
    #[error("authentication/authorization failed ({code}): {message}")]
    AuthFailed { code: String, message: String },
    #[error("invalid speech provider configuration: {0}")]
    InvalidConfig(String),
    #[error("websocket connection error: {0}")]
    Connection(String),
    #[error("speech protocol error: {0}")]
    Protocol(String),
    #[error("speech task failed ({code}): {message}")]
    TaskFailed { code: String, message: String },
    #[error("speech session cancelled")]
    Cancelled,
}

/// Maximum character length for a sanitized single-line error detail shown in HUD footers.
const MAX_HUD_ERROR_DETAIL_CHARS: usize = 180;

/// Normalize raw error text for display in HUD footers by collapsing whitespace/newlines
/// into single spaces and truncating overly long payloads with an ellipsis (`…`).
pub fn format_hud_error_detail(raw: &str) -> String {
    let mut normalized = String::new();
    let mut prev_ws = false;
    for ch in raw.trim().chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                normalized.push(' ');
                prev_ws = true;
            }
        } else {
            normalized.push(ch);
            prev_ws = false;
        }
    }
    if normalized.chars().count() <= MAX_HUD_ERROR_DETAIL_CHARS {
        return normalized;
    }
    let truncated: String = normalized
        .chars()
        .take(MAX_HUD_ERROR_DETAIL_CHARS.saturating_sub(1))
        .collect();
    format!("{}…", truncated.trim_end())
}

fn format_code_and_message(prefix: &str, code: &str, message: &str) -> String {
    let code = code.trim();
    let msg = message.trim();
    let raw = match (code.is_empty(), msg.is_empty()) {
        (true, true) => prefix.to_string(),
        (false, true) => format!("{prefix}（{code}）"),
        (true, false) => format!("{prefix}：{msg}"),
        (false, false) => format!("{prefix}（{code}）：{msg}"),
    };
    format_hud_error_detail(&raw)
}

impl SpeechError {
    /// Fatal errors must NOT be automatically retried in a loop.
    pub fn is_fatal(&self) -> bool {
        match self {
            SpeechError::MissingApiKey
            | SpeechError::ProviderDisabled(_)
            | SpeechError::ModelNotConfigured(_)
            | SpeechError::AuthFailed { .. }
            | SpeechError::InvalidConfig(_) => true,
            SpeechError::TaskFailed { code, .. } => is_fatal_dashscope_error_code(code),
            SpeechError::Connection(_) | SpeechError::Protocol(_) | SpeechError::Cancelled => false,
        }
    }

    /// Concise Chinese status text suitable for the Speak / Translate HUD header.
    pub fn hud_status_text(&self) -> &'static str {
        match self {
            SpeechError::MissingApiKey => "未配置 Key",
            SpeechError::ProviderDisabled(_) => "服务商已禁用",
            SpeechError::ModelNotConfigured(_) => "未配模型",
            SpeechError::AuthFailed { .. } => "鉴权失败",
            SpeechError::InvalidConfig(_) => "配置错误",
            SpeechError::Connection(_) => "连接异常",
            SpeechError::Protocol(_) => "协议异常",
            SpeechError::TaskFailed { code, .. } if is_fatal_dashscope_error_code(code) => {
                "权限/余额异常"
            }
            SpeechError::TaskFailed { .. } => "识别异常",
            SpeechError::Cancelled => "待命",
        }
    }

    /// Detailed Chinese error explanation suitable for the Speak / Translate HUD footer.
    ///
    /// Returns an empty string for `SpeechError::Cancelled`, which represents a normal
    /// user/system cancellation rather than a user-facing error.
    pub fn hud_error_detail(&self) -> String {
        match self {
            SpeechError::MissingApiKey => {
                "未配置 API Key，请前往「设置 -> 模型设置」填写对应服务商的 Key".to_string()
            }
            SpeechError::ProviderDisabled(provider) => format_hud_error_detail(&format!(
                "所选服务商「{}」已禁用，请前往「设置 -> 模型设置」启用或切换模型",
                provider.trim()
            )),
            SpeechError::ModelNotConfigured(role) => format_hud_error_detail(&format!(
                "尚未配置可用的 {} 模型，请前往「设置 -> 模型设置」选择",
                role.trim()
            )),
            SpeechError::AuthFailed { code, message } => {
                format_code_and_message("鉴权失败", code, message)
            }
            SpeechError::InvalidConfig(msg) => {
                format_code_and_message("配置错误", "", msg)
            }
            SpeechError::Connection(msg) => {
                format_code_and_message("网络连接异常", "", msg)
            }
            SpeechError::Protocol(msg) => {
                format_code_and_message("服务协议异常", "", msg)
            }
            SpeechError::TaskFailed { code, message } if is_fatal_dashscope_error_code(code) => {
                format_code_and_message("权限/余额异常", code, message)
            }
            SpeechError::TaskFailed { code, message } => {
                format_code_and_message("服务任务失败", code, message)
            }
            SpeechError::Cancelled => String::new(),
        }
    }
}

/// Classify server-returned error codes across DashScope, Deepgram, and OpenAI-compatible relays
/// that represent permanent auth/quota/config failures and must not trigger reconnect loops.
pub(crate) fn is_fatal_dashscope_error_code(code: &str) -> bool {
    let lower = code.to_lowercase();
    lower.contains("apikey")
        || lower.contains("api_key")
        || lower.contains("unauthorized")
        || lower.contains("invalid_auth")
        || lower.contains("authentication_error")
        || lower.contains("accessdenied")
        || lower.contains("access_denied")
        || lower.contains("insufficient_permissions")
        || lower.contains("permission_error")
        || lower.contains("arrearage")
        || lower.contains("insufficient_quota")
        || lower.contains("billing_hard_limit")
        || lower.contains("forbidden")
        || lower.contains("invalidparameter")
        || lower.contains("invalid_request")
        || lower.contains("bad_request")
        || lower.contains("model_not_found")
        || lower.contains("invalid_model")
        || lower.contains("unsupported_language")
}

/// Async streaming Speech-to-Text provider abstraction (Speak channel).
#[async_trait]
pub trait SpeechToTextProvider: Send + Sync {
    /// Run a single streaming recognition session.
    ///
    /// When `cancel` flips to `true`, the implementation must immediately abort any in-flight
    /// handshake/IO and close the underlying connection without waiting for `finish-task`.
    /// DashScope reports failures both as `Error` (used by Speak) and as `Err`. Consumers
    /// combining the two channels must not turn the return value into a second terminal event.
    async fn run_session(
        &self,
        audio_rx: mpsc::Receiver<SttAudioInput>,
        event_tx: mpsc::Sender<SttProviderEvent>,
        cancel: watch::Receiver<bool>,
    ) -> Result<(), SpeechError>;
}

/// Audio/control input fed into an active `LiveTranslateProvider` session.
#[derive(Debug, Clone)]
pub enum TranslateAudioInput {
    /// 16 kHz / 16-bit / Mono Little-Endian PCM bytes.
    PcmBytes(Vec<u8>),
    /// Explicitly commit buffered audio (used in Manual mode when `turn_detection` is `null`).
    Commit,
    /// Gracefully flush remaining audio, send `session.finish`, and wait for final responses.
    Finish,
}

/// Multimodal server-reported token usage delta for live translation billing.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TranslateTokenUsage {
    pub audio_input_tokens: u64,
    pub text_input_tokens: u64,
    pub text_output_tokens: u64,
    pub audio_output_tokens: u64,
}

impl TranslateTokenUsage {
    /// Sum of all audio and text input/output token counts (saturating on overflow).
    pub fn total_tokens(&self) -> u64 {
        self.audio_input_tokens
            .saturating_add(self.text_input_tokens)
            .saturating_add(self.text_output_tokens)
            .saturating_add(self.audio_output_tokens)
    }

    /// Returns `true` when all multimodal token counters are zero.
    pub fn is_empty(&self) -> bool {
        self.total_tokens() == 0
    }
}

/// Events emitted by an active `LiveTranslateProvider` session.
#[derive(Debug, Clone)]
pub enum TranslateProviderEvent {
    /// Handshake + `session.created` / `session.update` succeeded; provider is ready.
    Connected,
    /// Streaming or final speaker-attributed subtitle update.
    Update(TranslateEvent),
    /// Server-reported multimodal token usage delta for a completed translation turn.
    TokenUsageDelta(TranslateTokenUsage),
    /// Provider gracefully finished the session.
    Finished,
    /// Provider encountered a fatal or transient error.
    Error(SpeechError),
}

/// Async streaming speaker-diarized translation provider abstraction (Translate channel).
#[async_trait]
pub trait LiveTranslateProvider: Send + Sync {
    /// DashScope emits `Finished` on graceful shutdown and returns failures via `Err`.
    async fn run_session(
        &self,
        audio_rx: mpsc::Receiver<TranslateAudioInput>,
        event_tx: mpsc::Sender<TranslateProviderEvent>,
        cancel: watch::Receiver<bool>,
    ) -> Result<(), SpeechError>;
}

/// Text-only stage of a cascade. Deltas contain the accumulated translation, not a suffix.
#[async_trait]
pub trait TextTranslationProvider: Send + Sync {
    fn model(&self) -> &str;

    async fn translate_streaming(
        &self,
        source_text: &str,
        recent_context: &[String],
        cancel: watch::Receiver<bool>,
        on_delta: &mut (dyn for<'a> FnMut(&'a str) + Send),
    ) -> Result<TextTranslateResult, SpeechError>;
}

/// Lightweight local tracker for total PCM audio bytes streamed to cloud STT (16 kHz PCM16 = 32,000 B/s).
#[derive(Debug, Default)]
pub struct AudioUsageTracker {
    streamed_bytes: AtomicU64,
}

impl AudioUsageTracker {
    /// Add `bytes` of streamed PCM audio to the atomic byte counter.
    pub fn record_bytes(&self, bytes: usize) {
        self.streamed_bytes
            .fetch_add(bytes as u64, Ordering::Relaxed);
    }

    /// Total number of PCM bytes recorded so far.
    pub fn total_bytes(&self) -> u64 {
        self.streamed_bytes.load(Ordering::Relaxed)
    }

    /// Total audio duration sent in seconds assuming 16 kHz / 16-bit / Mono PCM (32,000 bytes/s).
    pub fn total_seconds(&self) -> f64 {
        self.total_bytes() as f64 / 32_000.0
    }
}

/// Convert a slice of `i16` samples into Little-Endian PCM16 bytes.
pub fn pcm16_to_le_bytes(samples: &[i16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 2);
    for &s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_hud_error_detail_collapses_whitespace_and_truncates_unicode() {
        assert_eq!(format_hud_error_detail(""), "");
        assert_eq!(format_hud_error_detail("   \n\t  "), "");
        assert_eq!(
            format_hud_error_detail("line 1\r\n  line 2\t\tline 3 "),
            "line 1 line 2 line 3"
        );

        let exact = "测".repeat(MAX_HUD_ERROR_DETAIL_CHARS);
        assert_eq!(format_hud_error_detail(&exact), exact);

        let over = "测".repeat(MAX_HUD_ERROR_DETAIL_CHARS + 25);
        let truncated = format_hud_error_detail(&over);
        assert_eq!(truncated.chars().count(), MAX_HUD_ERROR_DETAIL_CHARS);
        assert!(truncated.ends_with('…'));
    }

    #[test]
    fn speech_error_hud_error_detail_covers_all_variants() {
        assert!(SpeechError::MissingApiKey.hud_error_detail().contains("API Key"));
        assert!(SpeechError::ProviderDisabled("dashscope".into())
            .hud_error_detail()
            .contains("dashscope"));
        assert!(SpeechError::ModelNotConfigured("语音识别".into())
            .hud_error_detail()
            .contains("语音识别"));

        let auth = SpeechError::AuthFailed {
            code: "401".into(),
            message: "Invalid API key".into(),
        };
        assert_eq!(auth.hud_error_detail(), "鉴权失败（401）：Invalid API key");

        let fatal_task = SpeechError::TaskFailed {
            code: "Arrearage".into(),
            message: "Account overdue".into(),
        };
        assert_eq!(
            fatal_task.hud_error_detail(),
            "权限/余额异常（Arrearage）：Account overdue"
        );

        let transient_task = SpeechError::TaskFailed {
            code: "InternalError".into(),
            message: "temporary failure".into(),
        };
        assert_eq!(
            transient_task.hud_error_detail(),
            "服务任务失败（InternalError）：temporary failure"
        );

        let empty_code = SpeechError::TaskFailed {
            code: " ".into(),
            message: "rate limited".into(),
        };
        assert_eq!(empty_code.hud_error_detail(), "服务任务失败：rate limited");

        let empty_msg = SpeechError::AuthFailed {
            code: "403".into(),
            message: "".into(),
        };
        assert_eq!(empty_msg.hud_error_detail(), "鉴权失败（403）");

        assert!(SpeechError::Connection("timeout".into())
            .hud_error_detail()
            .contains("timeout"));
        assert!(SpeechError::Protocol("bad json".into())
            .hud_error_detail()
            .contains("bad json"));
        assert!(SpeechError::InvalidConfig("bad url".into())
            .hud_error_detail()
            .contains("bad url"));
        assert_eq!(SpeechError::Cancelled.hud_error_detail(), "");
    }
}
