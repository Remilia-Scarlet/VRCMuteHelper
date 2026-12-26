//! Aliyun Bailian Realtime LiveTranslate WebSocket client (`LiveTranslateProvider`) and event parser.
//!
//! Streams 16 kHz PCM16 audio as Base64 `input_audio_buffer.append` messages, enforces text-only
//! output modalities, correlates source transcripts with translated deltas per utterance/speaker
//! (`S1`, `S2`, ...), and deduplicates cumulative session token usage into per-turn deltas.

use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use async_trait::async_trait;
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::{HeaderValue, AUTHORIZATION, USER_AGENT};
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tracing::{debug, info};
use uuid::Uuid;
use vrc_core::TranslateProviderConfig;

use crate::{
    LiveTranslateProvider, SpeechError, TranslateAudioInput, TranslateEvent,
    TranslateProviderEvent, TranslateTokenUsage,
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const SESSION_CREATED_TIMEOUT: Duration = Duration::from_secs(10);
const FINISH_WAIT_TIMEOUT: Duration = Duration::from_millis(3000);
/// Cap pre-ready buffered audio to ~10 seconds (320 KB @ 16 kHz PCM16).
const MAX_PREREADY_BUFFER_BYTES: usize = 320_000;

/// Build WebSocket endpoint URL ensuring `?model=<model>` query parameter is present.
pub fn build_realtime_ws_url(base_url: &str, model: &str) -> String {
    let base = base_url.trim().trim_end_matches('/');
    let model = model.trim();
    if base.contains("model=") || model.is_empty() {
        base.to_string()
    } else if base.contains('?') {
        format!("{base}&model={model}")
    } else {
        format!("{base}?model={model}")
    }
}

/// Build the `session.update` JSON payload for DashScope `qwen3.8-livetranslate-flash-realtime`.
///
/// Explicitly forces text-only output (`["text"]`) so the server NEVER synthesizes audio
/// (saving ¥160 / 1M audio output tokens).
pub fn build_session_update_json(cfg: &TranslateProviderConfig) -> String {
    let event_id = format!("evt_{}", Uuid::new_v4().simple());
    let target_lang = if cfg.target_language.trim().is_empty() {
        "zh"
    } else {
        cfg.target_language.trim()
    };

    let turn_detection = if cfg.enable_speaker_diarization {
        json!({
            "type": "speaker_detection",
            "threshold": 0.5
        })
    } else {
        Value::Null
    };

    json!({
        "event_id": event_id,
        "type": "session.update",
        "session": {
            "output_modalities": ["text"],
            "audio": {
                "input": {
                    "format": {
                        "type": "audio/pcm",
                        "rate": 16000
                    },
                    "turn_detection": turn_detection
                }
            },
            "translation": {
                "language": target_lang
            }
        }
    })
    .to_string()
}

/// Build an `input_audio_buffer.append` JSON frame containing Base64 PCM16 audio.
pub fn build_audio_append_json(pcm_bytes: &[u8]) -> String {
    let encoded = BASE64.encode(pcm_bytes);
    json!({
        "event_id": format!("evt_{}", Uuid::new_v4().simple()),
        "type": "input_audio_buffer.append",
        "audio": encoded
    })
    .to_string()
}

/// Build a Realtime `input_audio_buffer.commit` client event JSON string.
pub fn build_audio_commit_json() -> String {
    json!({
        "event_id": format!("evt_{}", Uuid::new_v4().simple()),
        "type": "input_audio_buffer.commit"
    })
    .to_string()
}

/// Build a Realtime `session.finish` client event JSON string to gracefully close the stream.
pub fn build_session_finish_json() -> String {
    json!({
        "event_id": format!("evt_{}", Uuid::new_v4().simple()),
        "type": "session.finish"
    })
    .to_string()
}

fn raw_speaker_key(val: &Value) -> Option<String> {
    if let Some(n) = val.as_i64() {
        return Some(n.to_string());
    }
    if let Some(u) = val.as_u64() {
        return Some(u.to_string());
    }
    if let Some(s) = val.as_str() {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    None
}

fn parse_usage_from_response(val: &Value) -> Option<TranslateTokenUsage> {
    let usage = val
        .pointer("/response/usage")
        .or_else(|| val.get("usage"))
        .and_then(Value::as_object)?;

    let in_details = usage
        .get("input_tokens_details")
        .and_then(Value::as_object);
    let out_details = usage
        .get("output_tokens_details")
        .and_then(Value::as_object);

    let total_in = usage
        .get("input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total_out = usage
        .get("output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);

    let (audio_input_tokens, text_input_tokens) = if let Some(d) = in_details {
        let a = d.get("audio_tokens").and_then(Value::as_u64).unwrap_or(0);
        let t = d.get("text_tokens").and_then(Value::as_u64).unwrap_or(0);
        if a > 0 || t > 0 {
            (a, t)
        } else {
            (total_in, 0)
        }
    } else {
        (total_in, 0)
    };

    let (text_output_tokens, audio_output_tokens) = if let Some(d) = out_details {
        let t = d.get("text_tokens").and_then(Value::as_u64).unwrap_or(0);
        let a = d.get("audio_tokens").and_then(Value::as_u64).unwrap_or(0);
        if t > 0 || a > 0 {
            (t, a)
        } else {
            (total_out, 0)
        }
    } else {
        (total_out, 0)
    };

    let out = TranslateTokenUsage {
        audio_input_tokens,
        text_input_tokens,
        text_output_tokens,
        audio_output_tokens,
    };
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

#[derive(Debug, Default, Clone)]
struct UtteranceState {
    speaker_id: String,
    source_lang: String,
    original_text: String,
    translated_text: String,
    is_final: bool,
}

/// Stateful parser that correlates Realtime server events (`speech_started`, source transcription,
/// `previous_item_id`, and streaming translation text deltas) into clean `TranslateEvent` updates.
#[derive(Debug, Default)]
pub struct LiveTranslateParser {
    utterances: HashMap<String, UtteranceState>,
    output_item_to_source: HashMap<String, String>,
    response_to_source: HashMap<String, String>,
    speaker_labels: HashMap<String, String>,
    reported_cumulative_usage: TranslateTokenUsage,
    last_source_item_id: Option<String>,
    fallback_seq: u64,
}

impl LiveTranslateParser {
    /// Create a fresh stateful parser for a single Realtime WebSocket session.
    pub fn new() -> Self {
        Self::default()
    }

    fn resolve_speaker_label(&mut self, val: &Value) -> Option<String> {
        let raw_key = raw_speaker_key(val)?;
        if let Some(existing) = self.speaker_labels.get(&raw_key) {
            return Some(existing.clone());
        }
        let next_num = self.speaker_labels.len() + 1;
        let label = format!("S{next_num}");
        self.speaker_labels.insert(raw_key, label.clone());
        Some(label)
    }

    fn next_fallback_id(&mut self) -> String {
        self.fallback_seq += 1;
        format!("lt_utt_{}", self.fallback_seq)
    }

    fn resolve_source_id(&mut self, val: &Value) -> String {
        if let Some(item_id) = val.get("item_id").and_then(Value::as_str) {
            if let Some(src) = self.output_item_to_source.get(item_id) {
                return src.clone();
            }
            if self.utterances.contains_key(item_id) {
                return item_id.to_string();
            }
        }
        if let Some(resp_id) = val.get("response_id").and_then(Value::as_str) {
            if let Some(src) = self.response_to_source.get(resp_id) {
                return src.clone();
            }
        }
        if let Some(item_id) = val.get("item_id").and_then(Value::as_str) {
            if let Some(last) = &self.last_source_item_id {
                self.output_item_to_source
                    .insert(item_id.to_string(), last.clone());
                return last.clone();
            }
            return item_id.to_string();
        }
        if let Some(last) = &self.last_source_item_id {
            return last.clone();
        }
        let id = self.next_fallback_id();
        self.last_source_item_id = Some(id.clone());
        id
    }

    fn build_event(&self, utterance_id: &str) -> Option<TranslateEvent> {
        let u = self.utterances.get(utterance_id)?;
        if u.original_text.trim().is_empty() && u.translated_text.trim().is_empty() {
            return None;
        }
        Some(TranslateEvent {
            utterance_id: utterance_id.to_string(),
            speaker_id: if u.speaker_id.is_empty() {
                "S1".to_string()
            } else {
                u.speaker_id.clone()
            },
            source_lang: u.source_lang.clone(),
            original_text: u.original_text.trim().to_string(),
            translated_text: u.translated_text.trim().to_string(),
            is_final: u.is_final,
        })
    }

    /// Parse one JSON frame from the Realtime WebSocket server into zero or more provider events.
    pub fn parse_frame(&mut self, raw: &str) -> Result<Vec<LiveTranslateServerEvent>, SpeechError> {
        let val: Value = serde_json::from_str(raw)
            .map_err(|e| SpeechError::Protocol(format!("invalid realtime JSON: {e}")))?;
        let ev_type = val
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();

        let mut out = Vec::new();
        match ev_type {
            "session.created" => {
                out.push(LiveTranslateServerEvent::SessionCreated);
            }
            "session.updated" => {
                debug!(raw = %raw, "Realtime session.updated received");
                out.push(LiveTranslateServerEvent::SessionUpdated);
            }
            "session.finished" => {
                out.push(LiveTranslateServerEvent::SessionFinished);
            }
            "input_audio_buffer.speech_started" | "input_audio_buffer.committed" => {
                debug!(event_type = %ev_type, raw = %raw, "Realtime speech boundary event");
                if let Some(item_id) = val.get("item_id").and_then(Value::as_str) {
                    let spk = val
                        .get("speaker_id")
                        .and_then(|v| self.resolve_speaker_label(v));
                    let entry = self.utterances.entry(item_id.to_string()).or_default();
                    if let Some(s) = spk {
                        entry.speaker_id = s;
                    } else if entry.speaker_id.is_empty() {
                        entry.speaker_id = "S1".to_string();
                    }
                    self.last_source_item_id = Some(item_id.to_string());
                }
            }
            "conversation.item.created" => {
                debug!(raw = %raw, "Realtime conversation.item.created");
                let item_id = val
                    .pointer("/item/id")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let prev_id = val
                    .get("previous_item_id")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let role = val
                    .pointer("/item/role")
                    .and_then(Value::as_str)
                    .unwrap_or_default();

                if let Some(id) = item_id {
                    if role == "assistant" {
                        if let Some(prev) = prev_id
                            .filter(|p| !p.is_empty() && self.utterances.contains_key(p))
                        {
                            self.output_item_to_source.insert(id, prev);
                        } else if let Some(last) = self.last_source_item_id.clone() {
                            self.output_item_to_source.insert(id, last);
                        }
                    } else {
                        let spk = val
                            .pointer("/item/speaker_id")
                            .or_else(|| val.get("speaker_id"))
                            .and_then(|v| self.resolve_speaker_label(v));
                        let entry = self.utterances.entry(id.clone()).or_default();
                        if let Some(s) = spk {
                            entry.speaker_id = s;
                        } else if entry.speaker_id.is_empty() {
                            entry.speaker_id = "S1".to_string();
                        }
                        self.last_source_item_id = Some(id);
                    }
                }
            }
            "response.output_item.added" => {
                let out_item_id = val
                    .pointer("/item/id")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let resp_id = val
                    .get("response_id")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let prev_id = val
                    .get("previous_item_id")
                    .or_else(|| val.pointer("/item/previous_item_id"))
                    .and_then(Value::as_str)
                    .map(str::to_string);

                let source_id = prev_id
                    .filter(|p| !p.is_empty() && self.utterances.contains_key(p))
                    .or_else(|| {
                        out_item_id
                            .as_ref()
                            .and_then(|id| self.output_item_to_source.get(id).cloned())
                    })
                    .or_else(|| self.last_source_item_id.clone());

                if let Some(src) = source_id {
                    if let Some(oid) = out_item_id {
                        self.output_item_to_source.insert(oid, src.clone());
                    }
                    if let Some(rid) = resp_id {
                        self.response_to_source.insert(rid, src);
                    }
                }
            }
            "conversation.item.input_audio_transcription.delta" => {
                let item_id = val
                    .get("item_id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        self.last_source_item_id
                            .clone()
                            .unwrap_or_else(|| self.next_fallback_id())
                    });
                // Only advance `last_source_item_id` for brand-new turns; late deltas for an
                // older item must not rewind the cursor away from a newer overlapping speaker.
                if self.last_source_item_id.is_none() || !self.utterances.contains_key(&item_id) {
                    self.last_source_item_id = Some(item_id.clone());
                }
                let spk = val
                    .get("speaker_id")
                    .and_then(|v| self.resolve_speaker_label(v));
                let entry = self.utterances.entry(item_id.clone()).or_default();
                if let Some(s) = spk {
                    entry.speaker_id = s;
                }
                if let Some(lang) = val
                    .get("language")
                    .or_else(|| val.get("source_language"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    entry.source_lang = lang.to_string();
                }
                if let Some(delta) = val.get("delta").and_then(Value::as_str) {
                    entry.original_text.push_str(delta);
                }
                if let Some(ev) = self.build_event(&item_id) {
                    out.push(LiveTranslateServerEvent::Update(ev));
                }
            }
            "conversation.item.input_audio_transcription.text" => {
                // qwen3.5 format: `text` (committed) + `stash` (unstable tail)
                let item_id = val
                    .get("item_id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        self.last_source_item_id
                            .clone()
                            .unwrap_or_else(|| self.next_fallback_id())
                    });
                if self.last_source_item_id.is_none() || !self.utterances.contains_key(&item_id) {
                    self.last_source_item_id = Some(item_id.clone());
                }
                let entry = self.utterances.entry(item_id.clone()).or_default();
                if let Some(lang) = val
                    .get("language")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    entry.source_lang = lang.to_string();
                }
                let text = val.get("text").and_then(Value::as_str).unwrap_or_default();
                let stash = val.get("stash").and_then(Value::as_str).unwrap_or_default();
                let combined = format!("{text}{stash}");
                if !combined.trim().is_empty() {
                    entry.original_text = combined;
                }
                if let Some(ev) = self.build_event(&item_id) {
                    out.push(LiveTranslateServerEvent::Update(ev));
                }
            }
            "conversation.item.input_audio_transcription.completed" => {
                let item_id = val
                    .get("item_id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        self.last_source_item_id
                            .clone()
                            .unwrap_or_else(|| self.next_fallback_id())
                    });
                // Late `completed` for an earlier turn must never rewind `last_source_item_id`
                // while a newer turn is already active, or the newer turn's fallback translation
                // deltas would attach to the wrong utterance.
                if self.last_source_item_id.is_none() || !self.utterances.contains_key(&item_id) {
                    self.last_source_item_id = Some(item_id.clone());
                }
                let spk = val
                    .get("speaker_id")
                    .and_then(|v| self.resolve_speaker_label(v));
                let entry = self.utterances.entry(item_id.clone()).or_default();
                if let Some(s) = spk {
                    entry.speaker_id = s;
                }
                if let Some(lang) = val
                    .get("language")
                    .or_else(|| val.get("source_language"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    entry.source_lang = lang.to_string();
                }
                if let Some(transcript) = val
                    .get("transcript")
                    .or_else(|| val.get("text"))
                    .and_then(Value::as_str)
                {
                    if !transcript.trim().is_empty() {
                        entry.original_text = transcript.to_string();
                    }
                }
                if let Some(ev) = self.build_event(&item_id) {
                    out.push(LiveTranslateServerEvent::Update(ev));
                }
            }
            "response.text.delta" | "response.audio_transcript.delta" => {
                let src_id = self.resolve_source_id(&val);
                let entry = self.utterances.entry(src_id.clone()).or_default();
                if let Some(delta) = val.get("delta").and_then(Value::as_str) {
                    entry.translated_text.push_str(delta);
                }
                if let Some(ev) = self.build_event(&src_id) {
                    out.push(LiveTranslateServerEvent::Update(ev));
                }
            }
            "response.text.text" | "response.audio_transcript.text" => {
                // qwen3.5 format: `text` + `stash`
                let src_id = self.resolve_source_id(&val);
                let entry = self.utterances.entry(src_id.clone()).or_default();
                let text = val.get("text").and_then(Value::as_str).unwrap_or_default();
                let stash = val.get("stash").and_then(Value::as_str).unwrap_or_default();
                let combined = format!("{text}{stash}");
                if !combined.trim().is_empty() {
                    entry.translated_text = combined;
                }
                if let Some(ev) = self.build_event(&src_id) {
                    out.push(LiveTranslateServerEvent::Update(ev));
                }
            }
            "response.text.done" | "response.audio_transcript.done" => {
                let src_id = self.resolve_source_id(&val);
                let entry = self.utterances.entry(src_id.clone()).or_default();
                if let Some(text) = val
                    .get("text")
                    .or_else(|| val.get("transcript"))
                    .and_then(Value::as_str)
                {
                    if !text.trim().is_empty() {
                        entry.translated_text = text.to_string();
                    }
                }
                entry.is_final = true;
                if let Some(ev) = self.build_event(&src_id) {
                    out.push(LiveTranslateServerEvent::Update(ev));
                }
            }
            "response.done" => {
                debug!(raw = %raw, "Realtime response.done received");
                if let Some(cum) = parse_usage_from_response(&val) {
                    // Per DashScope Realtime API spec, `response.done.response.usage` is a
                    // SESSION-CUMULATIVE total (NOT per-response delta). Diff against previously
                    // reported cumulative counts so multi-turn sessions never quadratic-overcount.
                    let delta = TranslateTokenUsage {
                        audio_input_tokens: cum
                            .audio_input_tokens
                            .saturating_sub(self.reported_cumulative_usage.audio_input_tokens),
                        text_input_tokens: cum
                            .text_input_tokens
                            .saturating_sub(self.reported_cumulative_usage.text_input_tokens),
                        text_output_tokens: cum
                            .text_output_tokens
                            .saturating_sub(self.reported_cumulative_usage.text_output_tokens),
                        audio_output_tokens: cum
                            .audio_output_tokens
                            .saturating_sub(self.reported_cumulative_usage.audio_output_tokens),
                    };
                    self.reported_cumulative_usage.audio_input_tokens = self
                        .reported_cumulative_usage
                        .audio_input_tokens
                        .max(cum.audio_input_tokens);
                    self.reported_cumulative_usage.text_input_tokens = self
                        .reported_cumulative_usage
                        .text_input_tokens
                        .max(cum.text_input_tokens);
                    self.reported_cumulative_usage.text_output_tokens = self
                        .reported_cumulative_usage
                        .text_output_tokens
                        .max(cum.text_output_tokens);
                    self.reported_cumulative_usage.audio_output_tokens = self
                        .reported_cumulative_usage
                        .audio_output_tokens
                        .max(cum.audio_output_tokens);
                    if !delta.is_empty() {
                        out.push(LiveTranslateServerEvent::Usage(delta));
                    }
                }
                let resp_id = val
                    .pointer("/response/id")
                    .or_else(|| val.get("response_id"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                if let Some(src_id) = resp_id
                    .as_ref()
                    .and_then(|rid| self.response_to_source.get(rid).cloned())
                {
                    let needs_emit = self
                        .utterances
                        .get_mut(&src_id)
                        .map(|u| {
                            if !u.is_final {
                                u.is_final = true;
                                true
                            } else {
                                false
                            }
                        })
                        .unwrap_or(false);
                    if needs_emit {
                        if let Some(ev) = self.build_event(&src_id) {
                            out.push(LiveTranslateServerEvent::Update(ev));
                        }
                    }
                }
            }
            "error" => {
                let code = val
                    .pointer("/error/code")
                    .or_else(|| val.pointer("/error/type"))
                    .and_then(Value::as_str)
                    .unwrap_or("REALTIME_ERROR")
                    .to_string();
                let message = val
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown realtime error")
                    .to_string();
                out.push(LiveTranslateServerEvent::Error { code, message });
            }
            _ => {
                debug!(event_type = %ev_type, "Ignoring auxiliary realtime server event");
            }
        }
        Ok(out)
    }
}

/// Parsed server-sent events from DashScope Realtime LiveTranslate WebSocket frames.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveTranslateServerEvent {
    SessionCreated,
    SessionUpdated,
    SessionFinished,
    Update(TranslateEvent),
    Usage(TranslateTokenUsage),
    Error { code: String, message: String },
}

/// Aliyun Bailian (DashScope) Qwen LiveTranslate Realtime provider (Plan A).
#[derive(Debug, Clone)]
pub struct DashScopeLiveTranslateProvider {
    config: TranslateProviderConfig,
    fallback_speak_api_key: String,
}

impl DashScopeLiveTranslateProvider {
    /// Create a Realtime LiveTranslate provider using `config` and an optional fallback API key.
    pub fn new(config: TranslateProviderConfig, fallback_speak_api_key: String) -> Self {
        Self {
            config,
            fallback_speak_api_key,
        }
    }

    fn resolve_auth(&self) -> Result<(String, String), SpeechError> {
        let api_key = self
            .config
            .resolve_api_key(&self.fallback_speak_api_key)
            .ok_or(SpeechError::MissingApiKey)?;
        let base_url = self.config.base_url.trim();
        if base_url.is_empty() {
            return Err(SpeechError::InvalidConfig(
                "translate_provider.base_url is empty".to_string(),
            ));
        }
        let ws_url = build_realtime_ws_url(base_url, &self.config.model);
        Ok((ws_url, api_key))
    }
}

#[async_trait]
impl LiveTranslateProvider for DashScopeLiveTranslateProvider {
    async fn run_session(
        &self,
        mut audio_rx: mpsc::Receiver<TranslateAudioInput>,
        event_tx: mpsc::Sender<TranslateProviderEvent>,
        mut cancel: watch::Receiver<bool>,
    ) -> Result<(), SpeechError> {
        if *cancel.borrow() {
            return Err(SpeechError::Cancelled);
        }

        let (ws_url, api_key) = self.resolve_auth()?;

        let mut request = ws_url
            .as_str()
            .into_client_request()
            .map_err(|e| SpeechError::InvalidConfig(format!("invalid websocket URL: {e}")))?;

        let auth_val = HeaderValue::from_str(&format!("Bearer {api_key}"))
            .map_err(|e| SpeechError::InvalidConfig(format!("invalid API key header: {e}")))?;
        request.headers_mut().insert(AUTHORIZATION, auth_val);
        request.headers_mut().insert(
            USER_AGENT,
            HeaderValue::from_static("VRCMuteHelper/0.1 (DashScope-LiveTranslate)"),
        );

        let connect_fut = connect_async(request);
        let ws_stream = tokio::select! {
            biased;
            _ = wait_cancelled(&mut cancel) => {
                return Err(SpeechError::Cancelled);
            }
            res = tokio::time::timeout(CONNECT_TIMEOUT, connect_fut) => {
                match res {
                    Ok(Ok((stream, _resp))) => stream,
                    Ok(Err(WsError::Http(resp))) => {
                        let status = resp.status();
                        let body = resp
                            .body()
                            .as_ref()
                            .map(|b| String::from_utf8_lossy(b).to_string())
                            .unwrap_or_default();
                        if status.as_u16() == 401 || status.as_u16() == 403 {
                            return Err(SpeechError::AuthFailed {
                                code: status.as_u16().to_string(),
                                message: if body.is_empty() {
                                    status.to_string()
                                } else {
                                    body
                                },
                            });
                        }
                        return Err(SpeechError::Connection(format!("HTTP {status}: {body}")));
                    }
                    Ok(Err(e)) => return Err(SpeechError::Connection(e.to_string())),
                    Err(_) => return Err(SpeechError::Connection("WebSocket connect timed out".to_string())),
                }
            }
        };

        let (mut ws_write, mut ws_read) = ws_stream.split();
        let mut parser = LiveTranslateParser::new();

        // Wait for `session.created` while buffering incoming audio frames so onset is never lost.
        let mut pre_ready_audio: VecDeque<Vec<u8>> = VecDeque::new();
        let mut pre_ready_bytes: usize = 0;
        let mut pending_commit = false;
        let mut pending_finish = false;
        let ready_deadline = Instant::now() + SESSION_CREATED_TIMEOUT;

        loop {
            tokio::select! {
                biased;
                _ = wait_cancelled(&mut cancel) => {
                    best_effort_close(&mut ws_write).await;
                    return Err(SpeechError::Cancelled);
                }
                _ = tokio::time::sleep_until(ready_deadline) => {
                    best_effort_close(&mut ws_write).await;
                    return Err(SpeechError::Connection("timed out waiting for session.created".to_string()));
                }
                maybe_audio = audio_rx.recv(), if !pending_finish => {
                    match maybe_audio {
                        Some(TranslateAudioInput::PcmBytes(bytes)) => {
                            if !bytes.is_empty() {
                                pre_ready_bytes += bytes.len();
                                pre_ready_audio.push_back(bytes);
                                while pre_ready_bytes > MAX_PREREADY_BUFFER_BYTES {
                                    if let Some(old) = pre_ready_audio.pop_front() {
                                        pre_ready_bytes = pre_ready_bytes.saturating_sub(old.len());
                                    } else {
                                        break;
                                    }
                                }
                            }
                        }
                        Some(TranslateAudioInput::Commit) => {
                            pending_commit = true;
                        }
                        Some(TranslateAudioInput::Finish) | None => {
                            pending_finish = true;
                        }
                    }
                }
                maybe_msg = ws_read.next() => {
                    match maybe_msg {
                        Some(Ok(Message::Text(txt))) => {
                            let events = parser.parse_frame(txt.as_str())?;
                            let mut created = false;
                            for ev in events {
                                match ev {
                                    LiveTranslateServerEvent::SessionCreated => {
                                        created = true;
                                    }
                                    LiveTranslateServerEvent::Error { code, message } => {
                                        return Err(classify_realtime_error(code, message));
                                    }
                                    _ => {}
                                }
                            }
                            if created {
                                break;
                            }
                        }
                        Some(Ok(Message::Ping(p))) => {
                            if let Err(SpeechError::Cancelled) =
                                send_ws_cancellable(&mut ws_write, Message::Pong(p), &mut cancel)
                                    .await
                            {
                                best_effort_close(&mut ws_write).await;
                                return Err(SpeechError::Cancelled);
                            }
                        }
                        Some(Ok(Message::Close(frame))) => {
                            return Err(SpeechError::Connection(format!(
                                "server closed before session.created: {frame:?}"
                            )));
                        }
                        Some(Err(e)) => return Err(SpeechError::Connection(e.to_string())),
                        None => {
                            return Err(SpeechError::Connection(
                                "server disconnected before session.created".to_string(),
                            ));
                        }
                        _ => {}
                    }
                }
            }
        }

        // Configure session (text-only output + speaker_detection or manual mode)
        let update_json = build_session_update_json(&self.config);
        debug!(model = %self.config.model, "Sending realtime session.update (text-only)");
        if let Err(e) =
            send_ws_cancellable(&mut ws_write, Message::Text(update_json.into()), &mut cancel).await
        {
            best_effort_close(&mut ws_write).await;
            return Err(match e {
                SpeechError::Cancelled => SpeechError::Cancelled,
                SpeechError::Connection(msg) => {
                    SpeechError::Connection(format!("failed to send session.update: {msg}"))
                }
                other => other,
            });
        }

        info!(
            model = %self.config.model,
            target_lang = %self.config.target_language,
            diarization = self.config.enable_speaker_diarization,
            "DashScope LiveTranslate session connected"
        );
        let _ = event_tx.send(TranslateProviderEvent::Connected).await;

        // Flush buffered audio frames queued during handshake (abort immediately on cancel)
        while let Some(chunk) = pre_ready_audio.pop_front() {
            let frame = build_audio_append_json(&chunk);
            if let Err(e) =
                send_ws_cancellable(&mut ws_write, Message::Text(frame.into()), &mut cancel).await
            {
                best_effort_close(&mut ws_write).await;
                return Err(match e {
                    SpeechError::Cancelled => SpeechError::Cancelled,
                    SpeechError::Connection(msg) => {
                        SpeechError::Connection(format!("failed to flush audio: {msg}"))
                    }
                    other => other,
                });
            }
        }
        if pending_commit {
            if let Err(e) = send_ws_cancellable(
                &mut ws_write,
                Message::Text(build_audio_commit_json().into()),
                &mut cancel,
            )
            .await
            {
                best_effort_close(&mut ws_write).await;
                return Err(match e {
                    SpeechError::Cancelled => SpeechError::Cancelled,
                    SpeechError::Connection(msg) => {
                        SpeechError::Connection(format!("failed to send commit: {msg}"))
                    }
                    other => other,
                });
            }
        }

        let mut finish_sent = false;
        let mut finish_deadline: Option<Instant> = None;

        if pending_finish {
            if let Err(e) = send_ws_cancellable(
                &mut ws_write,
                Message::Text(build_session_finish_json().into()),
                &mut cancel,
            )
            .await
            {
                best_effort_close(&mut ws_write).await;
                return Err(match e {
                    SpeechError::Cancelled => SpeechError::Cancelled,
                    SpeechError::Connection(msg) => {
                        SpeechError::Connection(format!("failed to send session.finish: {msg}"))
                    }
                    other => other,
                });
            }
            finish_sent = true;
            finish_deadline = Some(Instant::now() + FINISH_WAIT_TIMEOUT);
        }

        // Full-duplex streaming loop
        loop {
            let finish_timer = async {
                if let Some(dl) = finish_deadline {
                    tokio::time::sleep_until(dl).await;
                } else {
                    std::future::pending::<()>().await;
                }
            };

            tokio::select! {
                biased;
                _ = wait_cancelled(&mut cancel) => {
                    best_effort_close(&mut ws_write).await;
                    return Err(SpeechError::Cancelled);
                }
                _ = finish_timer => {
                    debug!("LiveTranslate finish wait window elapsed; closing session");
                    best_effort_close(&mut ws_write).await;
                    let _ = event_tx.send(TranslateProviderEvent::Finished).await;
                    return Ok(());
                }
                maybe_audio = audio_rx.recv(), if !finish_sent => {
                    match maybe_audio {
                        Some(TranslateAudioInput::PcmBytes(bytes)) => {
                            if !bytes.is_empty() {
                                let frame = build_audio_append_json(&bytes);
                                if let Err(e) = send_ws_cancellable(
                                    &mut ws_write,
                                    Message::Text(frame.into()),
                                    &mut cancel,
                                )
                                .await
                                {
                                    best_effort_close(&mut ws_write).await;
                                    return Err(match e {
                                        SpeechError::Cancelled => SpeechError::Cancelled,
                                        SpeechError::Connection(msg) => SpeechError::Connection(
                                            format!("send audio failed: {msg}"),
                                        ),
                                        other => other,
                                    });
                                }
                            }
                        }
                        Some(TranslateAudioInput::Commit) => {
                            debug!("Sending input_audio_buffer.commit");
                            if let Err(e) = send_ws_cancellable(
                                &mut ws_write,
                                Message::Text(build_audio_commit_json().into()),
                                &mut cancel,
                            )
                            .await
                            {
                                best_effort_close(&mut ws_write).await;
                                return Err(match e {
                                    SpeechError::Cancelled => SpeechError::Cancelled,
                                    SpeechError::Connection(msg) => SpeechError::Connection(
                                        format!("send commit failed: {msg}"),
                                    ),
                                    other => other,
                                });
                            }
                        }
                        Some(TranslateAudioInput::Finish) | None => {
                            debug!("Sending session.finish to LiveTranslate");
                            if let Err(e) = send_ws_cancellable(
                                &mut ws_write,
                                Message::Text(build_session_finish_json().into()),
                                &mut cancel,
                            )
                            .await
                            {
                                best_effort_close(&mut ws_write).await;
                                return Err(match e {
                                    SpeechError::Cancelled => SpeechError::Cancelled,
                                    SpeechError::Connection(msg) => SpeechError::Connection(
                                        format!("send session.finish failed: {msg}"),
                                    ),
                                    other => other,
                                });
                            }
                            finish_sent = true;
                            finish_deadline = Some(Instant::now() + FINISH_WAIT_TIMEOUT);
                        }
                    }
                }
                maybe_msg = ws_read.next() => {
                    match maybe_msg {
                        Some(Ok(Message::Text(txt))) => {
                            let events = parser.parse_frame(txt.as_str())?;
                            for ev in events {
                                match ev {
                                    LiveTranslateServerEvent::Update(tr) => {
                                        let _ = event_tx.send(TranslateProviderEvent::Update(tr)).await;
                                    }
                                    LiveTranslateServerEvent::Usage(u) => {
                                        let _ = event_tx.send(TranslateProviderEvent::TokenUsageDelta(u)).await;
                                    }
                                    LiveTranslateServerEvent::SessionFinished => {
                                        best_effort_close(&mut ws_write).await;
                                        let _ = event_tx.send(TranslateProviderEvent::Finished).await;
                                        return Ok(());
                                    }
                                    LiveTranslateServerEvent::Error { code, message } => {
                                        best_effort_close(&mut ws_write).await;
                                        return Err(classify_realtime_error(code, message));
                                    }
                                    LiveTranslateServerEvent::SessionCreated
                                    | LiveTranslateServerEvent::SessionUpdated => {}
                                }
                            }
                        }
                        Some(Ok(Message::Ping(p))) => {
                            if let Err(SpeechError::Cancelled) =
                                send_ws_cancellable(&mut ws_write, Message::Pong(p), &mut cancel)
                                    .await
                            {
                                best_effort_close(&mut ws_write).await;
                                return Err(SpeechError::Cancelled);
                            }
                        }
                        Some(Ok(Message::Close(frame))) => {
                            if finish_sent {
                                let _ = event_tx.send(TranslateProviderEvent::Finished).await;
                                return Ok(());
                            }
                            return Err(SpeechError::Connection(format!(
                                "LiveTranslate server closed unexpectedly: {frame:?}"
                            )));
                        }
                        Some(Err(e)) => {
                            if finish_sent {
                                let _ = event_tx.send(TranslateProviderEvent::Finished).await;
                                return Ok(());
                            }
                            return Err(SpeechError::Connection(e.to_string()));
                        }
                        None => {
                            if finish_sent {
                                let _ = event_tx.send(TranslateProviderEvent::Finished).await;
                                return Ok(());
                            }
                            return Err(SpeechError::Connection(
                                "LiveTranslate websocket stream ended unexpectedly".to_string(),
                            ));
                        }
                        _ => {}
                    }
                }
            }
        }
    }
}

fn classify_realtime_error(code: String, message: String) -> SpeechError {
    let lower = code.to_lowercase();
    if lower.contains("auth")
        || lower.contains("apikey")
        || lower.contains("api_key")
        || lower.contains("unauthorized")
        || lower.contains("forbidden")
    {
        SpeechError::AuthFailed { code, message }
    } else {
        SpeechError::TaskFailed { code, message }
    }
}

/// Wait until the cancellation watch channel becomes `true`.
/// If the sender is dropped while still `false`, pend forever so callers are not falsely cancelled.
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

/// Send one WebSocket frame while remaining immediately abortable on cancellation.
async fn send_ws_cancellable<S>(
    ws_write: &mut S,
    msg: Message,
    cancel: &mut watch::Receiver<bool>,
) -> Result<(), SpeechError>
where
    S: SinkExt<Message, Error = WsError> + Unpin,
{
    if *cancel.borrow() {
        return Err(SpeechError::Cancelled);
    }
    tokio::select! {
        biased;
        _ = wait_cancelled(cancel) => Err(SpeechError::Cancelled),
        res = ws_write.send(msg) => res.map_err(|e| SpeechError::Connection(e.to_string())),
    }
}

/// Attempt a bounded WebSocket close handshake so half-open sockets cannot stall cancellation.
async fn best_effort_close<S>(ws_write: &mut S)
where
    S: SinkExt<Message, Error = WsError> + Unpin,
{
    let _ = tokio::time::timeout(Duration::from_millis(100), ws_write.close()).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;
    use tokio_tungstenite::accept_async;

    #[test]
    fn session_update_forces_text_only_and_speaker_detection() {
        let cfg = TranslateProviderConfig::default();
        let raw = build_session_update_json(&cfg);
        let val: Value = serde_json::from_str(&raw).expect("valid json");
        assert_eq!(val["type"], "session.update");
        assert_eq!(val["session"]["output_modalities"], json!(["text"]));
        assert_eq!(
            val["session"]["audio"]["input"]["turn_detection"]["type"],
            "speaker_detection"
        );
        assert_eq!(val["session"]["translation"]["language"], "zh");
    }

    #[test]
    fn session_update_manual_mode_sets_null_turn_detection() {
        let mut cfg = TranslateProviderConfig::default();
        cfg.enable_speaker_diarization = false;
        let raw = build_session_update_json(&cfg);
        let val: Value = serde_json::from_str(&raw).expect("valid json");
        assert!(val["session"]["audio"]["input"]["turn_detection"].is_null());
    }

    #[test]
    fn parser_correlates_multi_speaker_items_and_usage() {
        let mut p = LiveTranslateParser::new();

        // Speaker 0 speaks item_1
        p.parse_frame(
            r#"{"type":"input_audio_buffer.speech_started","item_id":"item_1","speaker_id":0}"#,
        )
        .unwrap();
        let evs = p
            .parse_frame(
                r#"{"type":"conversation.item.input_audio_transcription.completed","item_id":"item_1","transcript":"こんばんは！","language":"ja"}"#,
            )
            .unwrap();
        assert_eq!(evs.len(), 1);
        assert!(matches!(
            &evs[0],
            LiveTranslateServerEvent::Update(u)
                if u.utterance_id == "item_1" && u.speaker_id == "S1" && u.source_lang == "ja" && u.original_text == "こんばんは！"
        ));

        // Assistant response item maps back to item_1 via previous_item_id
        p.parse_frame(
            r#"{"type":"conversation.item.created","previous_item_id":"item_1","item":{"id":"out_1","role":"assistant"}}"#,
        )
        .unwrap();
        let evs = p
            .parse_frame(
                r#"{"type":"response.text.delta","item_id":"out_1","delta":"晚上好"}"#,
            )
            .unwrap();
        assert!(matches!(
            &evs[0],
            LiveTranslateServerEvent::Update(u)
                if u.utterance_id == "item_1" && u.speaker_id == "S1" && u.translated_text == "晚上好" && !u.is_final
        ));
        let evs = p
            .parse_frame(
                r#"{"type":"response.text.done","item_id":"out_1","text":"晚上好！"}"#,
            )
            .unwrap();
        assert!(matches!(
            &evs[0],
            LiveTranslateServerEvent::Update(u)
                if u.utterance_id == "item_1" && u.translated_text == "晚上好！" && u.is_final
        ));

        // Speaker 1 speaks item_2
        p.parse_frame(
            r#"{"type":"input_audio_buffer.speech_started","item_id":"item_2","speaker_id":1}"#,
        )
        .unwrap();
        let evs = p
            .parse_frame(
                r#"{"type":"response.done","response":{"id":"resp_1","usage":{"input_tokens":20,"output_tokens":6,"input_tokens_details":{"audio_tokens":14,"text_tokens":6},"output_tokens_details":{"text_tokens":6,"audio_tokens":0}}}}"#,
            )
            .unwrap();
        assert!(matches!(
            &evs[0],
            LiveTranslateServerEvent::Usage(u)
                if u.audio_input_tokens == 14 && u.text_input_tokens == 6 && u.text_output_tokens == 6 && u.audio_output_tokens == 0
        ));

        // Second response.done reports cumulative session totals (NOT delta):
        // audio_tokens grew from 14 -> 28 (+14), text_tokens grew from 6 -> 10 (+4),
        // output text_tokens grew from 6 -> 15 (+9). Parser MUST emit only the delta!
        let evs2 = p
            .parse_frame(
                r#"{"type":"response.done","response":{"id":"resp_2","usage":{"input_tokens":38,"output_tokens":15,"input_tokens_details":{"audio_tokens":28,"text_tokens":10},"output_tokens_details":{"text_tokens":15,"audio_tokens":0}}}}"#,
            )
            .unwrap();
        assert!(matches!(
            &evs2[0],
            LiveTranslateServerEvent::Usage(u)
                if u.audio_input_tokens == 14 && u.text_input_tokens == 4 && u.text_output_tokens == 9 && u.audio_output_tokens == 0
        ));
    }

    #[tokio::test]
    async fn mock_realtime_server_end_to_end_streaming() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();

            ws.send(Message::Text(r#"{"type":"session.created"}"#.into()))
                .await
                .unwrap();

            // Expect session.update with text-only output
            let update_txt = match ws.next().await.unwrap().unwrap() {
                Message::Text(t) => t,
                other => panic!("expected session.update text frame, got {other:?}"),
            };
            let update_val: Value = serde_json::from_str(&update_txt).unwrap();
            assert_eq!(update_val["type"], "session.update");
            assert_eq!(update_val["session"]["output_modalities"], json!(["text"]));

            ws.send(Message::Text(r#"{"type":"session.updated"}"#.into()))
                .await
                .unwrap();

            // Expect at least one audio append frame
            let audio_txt = match ws.next().await.unwrap().unwrap() {
                Message::Text(t) => t,
                other => panic!("expected audio append text frame, got {other:?}"),
            };
            let audio_val: Value = serde_json::from_str(&audio_txt).unwrap();
            assert_eq!(audio_val["type"], "input_audio_buffer.append");
            assert!(!audio_val["audio"].as_str().unwrap().is_empty());

            // Emit diarized source + translation + usage
            ws.send(Message::Text(
                r#"{"type":"input_audio_buffer.speech_started","item_id":"src_1","speaker_id":1}"#
                    .into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                r#"{"type":"conversation.item.input_audio_transcription.completed","item_id":"src_1","transcript":"ありがとう！","language":"ja"}"#
                    .into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                r#"{"type":"conversation.item.created","previous_item_id":"src_1","item":{"id":"tr_1","role":"assistant"}}"#
                    .into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                r#"{"type":"response.text.delta","item_id":"tr_1","delta":"谢谢"}"#.into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                r#"{"type":"response.text.done","item_id":"tr_1","text":"谢谢！"}"#.into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                r#"{"type":"response.done","response":{"id":"r1","usage":{"input_tokens_details":{"audio_tokens":7,"text_tokens":0},"output_tokens_details":{"text_tokens":3,"audio_tokens":0}}}}"#
                    .into(),
            ))
            .await
            .unwrap();

            // Wait for session.finish
            while let Some(Ok(msg)) = ws.next().await {
                if let Message::Text(t) = msg {
                    if t.contains("session.finish") {
                        ws.send(Message::Text(r#"{"type":"session.finished"}"#.into()))
                            .await
                            .unwrap();
                        break;
                    }
                }
            }
        });

        let mut cfg = TranslateProviderConfig::default();
        cfg.base_url = format!("ws://{addr}/api-ws/v1/realtime");
        cfg.api_key = "sk-mock-key".to_string();

        let provider = DashScopeLiveTranslateProvider::new(cfg, String::new());
        let (audio_tx, audio_rx) = mpsc::channel(16);
        let (event_tx, mut event_rx) = mpsc::channel(32);
        let (_cancel_tx, cancel_rx) = watch::channel(false);

        let runner = tokio::spawn(async move {
            provider.run_session(audio_rx, event_tx, cancel_rx).await
        });

        audio_tx
            .send(TranslateAudioInput::PcmBytes(vec![0u8; 2048]))
            .await
            .unwrap();
        audio_tx.send(TranslateAudioInput::Finish).await.unwrap();

        let mut saw_connected = false;
        let mut saw_final_tr = false;
        let mut saw_usage = false;
        while let Some(ev) = event_rx.recv().await {
            match ev {
                TranslateProviderEvent::Connected => saw_connected = true,
                TranslateProviderEvent::Update(u) => {
                    if u.is_final && u.translated_text == "谢谢！" {
                        assert_eq!(u.speaker_id, "S1");
                        assert_eq!(u.source_lang, "ja");
                        assert_eq!(u.original_text, "ありがとう！");
                        saw_final_tr = true;
                    }
                }
                TranslateProviderEvent::TokenUsageDelta(u) => {
                    assert_eq!(u.audio_input_tokens, 7);
                    assert_eq!(u.text_output_tokens, 3);
                    saw_usage = true;
                }
                TranslateProviderEvent::Finished => break,
                TranslateProviderEvent::Error(e) => panic!("unexpected error: {e}"),
            }
        }

        runner.await.unwrap().expect("session succeeded");
        server.await.unwrap();
        assert!(saw_connected && saw_final_tr && saw_usage);
    }

    /// Manual diagnostic test against live Aliyun Bailian `qwen3.8-livetranslate-flash-realtime`.
    /// Run explicitly only when diagnosing live protocol compatibility:
    /// `cargo test -p vrc-speech -- --ignored --nocapture live_translate_smoke`
    #[tokio::test]
    #[ignore]
    async fn live_translate_smoke() {
        let cfg_path = vrc_core::AppConfig::resolve_path().expect("resolve config");
        let app_cfg = vrc_core::AppConfig::load_or_create(&cfg_path).expect("load config");
        let key = app_cfg
            .translate_provider
            .resolve_api_key(&app_cfg.speak_provider.api_key)
            .expect("configure Bailian API key in config.json");

        let mut tr_cfg = app_cfg.translate_provider.clone();
        tr_cfg.api_key = key;
        tr_cfg.model = "qwen3.8-livetranslate-flash-realtime".to_string();
        println!(
            "[live_translate_smoke] connecting model={} url={}",
            tr_cfg.model, tr_cfg.base_url
        );

        let provider = DashScopeLiveTranslateProvider::new(tr_cfg, String::new());
        let (audio_tx, audio_rx) = mpsc::channel(32);
        let (event_tx, mut event_rx) = mpsc::channel(64);
        let (_cancel_tx, cancel_rx) = watch::channel(false);

        let runner = tokio::spawn(async move {
            provider.run_session(audio_rx, event_tx, cancel_rx).await
        });

        // Send 1 second of low-level silence just to verify handshake + session.update acceptance
        for _ in 0..10 {
            audio_tx
                .send(TranslateAudioInput::PcmBytes(vec![0u8; 3200]))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
        audio_tx.send(TranslateAudioInput::Finish).await.unwrap();

        let mut connected = false;
        while let Some(ev) = event_rx.recv().await {
            println!("[live_translate_smoke] event: {ev:?}");
            if matches!(ev, TranslateProviderEvent::Connected) {
                connected = true;
            }
            if matches!(ev, TranslateProviderEvent::Finished) {
                break;
            }
        }
        let res = runner.await.unwrap();
        println!("[live_translate_smoke] result: {res:?}");
        assert!(connected, "expected LiveTranslate session to connect");
        res.expect("live translate smoke succeeded");
    }

    #[test]
    fn late_completed_for_older_speaker_does_not_rewind_last_source_item_id() {
        let mut parser = LiveTranslateParser::new();

        // Speaker 1 starts item_1.
        parser
            .parse_frame(
                r#"{"type":"conversation.item.created","item":{"id":"item_1","role":"user","speaker_id":"1"}}"#,
            )
            .unwrap();
        parser
            .parse_frame(
                r#"{"type":"conversation.item.input_audio_transcription.delta","item_id":"item_1","delta":"Hello"}"#,
            )
            .unwrap();

        // Speaker 2 jumps in with item_2 before item_1's transcription.completed arrives.
        parser
            .parse_frame(
                r#"{"type":"conversation.item.created","item":{"id":"item_2","role":"user","speaker_id":"2"}}"#,
            )
            .unwrap();
        parser
            .parse_frame(
                r#"{"type":"conversation.item.input_audio_transcription.delta","item_id":"item_2","delta":"Bonjour"}"#,
            )
            .unwrap();

        // Late transcription.completed for older item_1 arrives.
        parser
            .parse_frame(
                r#"{"type":"conversation.item.input_audio_transcription.completed","item_id":"item_1","transcript":"Hello world"}"#,
            )
            .unwrap();

        // Subsequent fallback translation delta (without previous_item_id) must still attach to item_2.
        let events = parser
            .parse_frame(
                r#"{"type":"response.text.delta","item_id":"out_2","delta":"你好(法)"}"#,
            )
            .unwrap();
        let tr = match events.into_iter().next() {
            Some(LiveTranslateServerEvent::Update(tr)) => tr,
            other => panic!("expected Update event, got {other:?}"),
        };
        assert_eq!(tr.utterance_id, "item_2");
        assert_eq!(tr.speaker_id, "S2");
        assert_eq!(tr.translated_text, "你好(法)");
    }
}
