//! Speech-to-text and live translation provider traits and cloud/local adapters.

pub mod dashscope_live_translate;
pub mod dashscope_paraformer;
pub mod dashscope_text_translate;
pub mod deepgram_asr;
pub mod factory;
pub mod openai_audio_http;
pub mod probe;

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
pub use factory::{build_live_translate_provider, build_stt_provider, build_text_translator};
pub use openai_audio_http::{
    build_multipart_transcription_body, parse_transcription_response, pcm16_to_wav,
    OpenAiAudioHttpConfig, OpenAiAudioHttpProvider,
};
pub use probe::{parse_models_list_json, probe_provider, ProviderProbeResult};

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
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }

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
    pub fn total_tokens(&self) -> u64 {
        self.audio_input_tokens
            .saturating_add(self.text_input_tokens)
            .saturating_add(self.text_output_tokens)
            .saturating_add(self.audio_output_tokens)
    }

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
    pub fn record_bytes(&self, bytes: usize) {
        self.streamed_bytes
            .fetch_add(bytes as u64, Ordering::Relaxed);
    }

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
