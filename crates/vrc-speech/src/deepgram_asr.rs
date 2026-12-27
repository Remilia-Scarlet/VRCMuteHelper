//! Deepgram live streaming WebSocket speech-to-text provider (`wss://api.deepgram.com/v1/listen`).
//!
//! Streams raw 16 kHz / 16-bit / Mono Little-Endian PCM binary frames over WebSocket with
//! `Authorization: Token <API_KEY>` and emits incremental interim & final [`SttEvent`] updates.
//! Graceful finish shares a 2.5 s budget across control writes and final replies. Explicit
//! cancellation skips interim promotion; socket cleanup is bounded separately.

use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use serde_json::Value;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::{HeaderValue, AUTHORIZATION, USER_AGENT};
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tracing::{debug, info, warn};
use vrc_core::DEEPGRAM_LISTEN_WS_URL;

use crate::transport::{best_effort_close, send_ws_cancellable, wait_cancelled};
use crate::{SpeechError, SpeechToTextProvider, SttAudioInput, SttEvent, SttProviderEvent};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const FINISH_WAIT_TIMEOUT: Duration = Duration::from_millis(2500);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(8);
const KEEPALIVE_JSON: &str = r#"{"type":"KeepAlive"}"#;
const FINALIZE_JSON: &str = r#"{"type":"Finalize"}"#;
const CLOSE_STREAM_JSON: &str = r#"{"type":"CloseStream"}"#;

/// Default Nova-3 `language_hint` soft-bias languages when running in `language=multi` mode.
///
/// Biases auto-detection toward Chinese, Japanese, and English to prevent short or noisy
/// utterances from drifting into unrelated scripts (e.g. Turkish, Arabic/Persian), while
/// still allowing Nova-3 to transcribe other supported languages when clearly spoken.
const DEFAULT_NOVA3_LANGUAGE_HINTS: &[&str] = &["zh", "ja", "en"];

/// Percent-encode a single query parameter value per RFC 3986 unreserved characters.
fn percent_encode_query_value(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(*byte, b'-' | b'_' | b'.' | b'~') {
            out.push(*byte as char);
        } else {
            out.push_str(&format!("%{:02X}", byte));
        }
    }
    out
}

/// Configuration for [`DeepgramAsrProvider`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeepgramAsrConfig {
    /// WebSocket listen endpoint (e.g. `wss://api.deepgram.com/v1/listen`).
    pub endpoint_url: String,
    /// Deepgram API key sent via `Authorization: Token <api_key>`.
    pub api_key: String,
    /// Wire model ID (e.g. `"nova-3"`, `"nova-2"`).
    pub model_name: String,
    /// Optional explicit language parameter override (when empty, `nova-3` uses `multi` and `nova-2` uses `zh`).
    pub language: Option<String>,
}

/// Parsed incoming JSON event from Deepgram Live Streaming WebSocket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeepgramServerEvent {
    Results {
        transcript: String,
        is_final: bool,
        speech_final: bool,
    },
    Metadata,
    Error {
        code: String,
        message: String,
    },
    Ignored,
}

/// Build the full Deepgram streaming WebSocket URL with PCM16/16kHz/mono & interim parameters.
///
/// Preserves any query parameters already supplied in `endpoint_url` (such as a custom `language=...`,
/// `language_hint=...`, or `endpointing=...`) and appends sensible defaults for missing required
/// parameters. When a `nova-3` model resolves to `language=multi` and no custom `language_hint`
/// is present in `endpoint_url`, appends `language_hint=zh`, `language_hint=ja`, and
/// `language_hint=en` as soft biases.
pub fn build_deepgram_ws_url(
    endpoint_url: &str,
    model_name: &str,
    language_override: Option<&str>,
) -> String {
    let base = endpoint_url.trim();
    let base = if base.is_empty() {
        DEEPGRAM_LISTEN_WS_URL
    } else {
        base
    };
    let model = model_name.trim();
    let model = if model.is_empty() { "nova-3" } else { model };
    let model_lower = model.to_ascii_lowercase();

    let default_lang = if let Some(lang) = language_override.map(str::trim).filter(|s| !s.is_empty()) {
        lang
    } else if model_lower.starts_with("nova-2") {
        // Nova-2 does not support `language=multi` for Mandarin Chinese; default to `zh`.
        "zh"
    } else {
        // Nova-3 multilingual supports Chinese (Mandarin/Cantonese), Japanese, Korean, English, etc.
        "multi"
    };

    let existing_query = base.split_once('?').map(|(_, q)| q).unwrap_or("");
    let existing_param = |key: &str| {
        existing_query
            .split('&')
            .filter_map(|pair| pair.split_once('='))
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v)
    };
    let has_param = |key: &str| existing_param(key).is_some();

    let effective_model_lower = existing_param("model")
        .map(str::to_ascii_lowercase)
        .unwrap_or(model_lower);
    let effective_lang = existing_param("language").unwrap_or(default_lang);

    let mut additions = Vec::new();
    if !has_param("model") {
        additions.push(format!("model={}", percent_encode_query_value(model)));
    }
    if !has_param("language") {
        additions.push(format!(
            "language={}",
            percent_encode_query_value(default_lang)
        ));
    }
    // Nova-3 `language=multi` accepts repeated `language_hint` soft biases; skip for monolingual
    // modes, non-Nova-3 models (e.g. Nova-2), or when the caller already supplied custom hints.
    if effective_model_lower.starts_with("nova-3")
        && effective_lang.eq_ignore_ascii_case("multi")
        && !has_param("language_hint")
    {
        for hint in DEFAULT_NOVA3_LANGUAGE_HINTS {
            additions.push(format!("language_hint={}", percent_encode_query_value(hint)));
        }
    }
    if !has_param("encoding") {
        additions.push("encoding=linear16".to_string());
    }
    if !has_param("sample_rate") {
        additions.push("sample_rate=16000".to_string());
    }
    if !has_param("channels") {
        additions.push("channels=1".to_string());
    }
    if !has_param("interim_results") {
        additions.push("interim_results=true".to_string());
    }
    if !has_param("smart_format") {
        additions.push("smart_format=true".to_string());
    }
    if !has_param("punctuate") {
        additions.push("punctuate=true".to_string());
    }

    if additions.is_empty() {
        base.to_string()
    } else if let Some(trimmed) = base.strip_suffix('?').or_else(|| base.strip_suffix('&')) {
        let sep = if base.ends_with('?') { '?' } else { '&' };
        format!("{trimmed}{sep}{}", additions.join("&"))
    } else if base.contains('?') {
        format!("{base}&{}", additions.join("&"))
    } else {
        format!("{base}?{}", additions.join("&"))
    }
}

/// Parse one JSON text frame emitted by Deepgram `/v1/listen`.
pub fn parse_deepgram_event(text: &str) -> DeepgramServerEvent {
    let Ok(val) = serde_json::from_str::<Value>(text) else {
        return DeepgramServerEvent::Ignored;
    };
    let ev_type = val.get("type").and_then(Value::as_str).unwrap_or("");
    match ev_type {
        "Results" => {
            let transcript = val
                .pointer("/channel/alternatives/0/transcript")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let is_final = val
                .get("is_final")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let speech_final = val
                .get("speech_final")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            DeepgramServerEvent::Results {
                transcript,
                is_final,
                speech_final,
            }
        }
        "Metadata" => DeepgramServerEvent::Metadata,
        "Error" => {
            let code = val
                .get("err_code")
                .or_else(|| val.get("code"))
                .and_then(Value::as_str)
                .unwrap_or("DEEPGRAM_ERROR")
                .to_string();
            let message = val
                .get("err_msg")
                .or_else(|| val.get("message"))
                .or_else(|| val.get("description"))
                .and_then(Value::as_str)
                .unwrap_or("Deepgram streaming error")
                .to_string();
            DeepgramServerEvent::Error { code, message }
        }
        _ => DeepgramServerEvent::Ignored,
    }
}

/// Full-duplex streaming ASR adapter for Deepgram `/v1/listen`.
pub struct DeepgramAsrProvider {
    cfg: DeepgramAsrConfig,
}

impl DeepgramAsrProvider {
    /// Construct a new Deepgram streaming ASR provider.
    pub fn new(cfg: DeepgramAsrConfig) -> Self {
        Self { cfg }
    }
}

fn classify_ws_connect_error(err: WsError) -> SpeechError {
    if let WsError::Http(resp) = &err {
        let status = resp.status().as_u16();
        let body = resp
            .body()
            .as_deref()
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .unwrap_or_default();
        if status == 401 || status == 403 {
            return SpeechError::AuthFailed {
                code: status.to_string(),
                message: if body.trim().is_empty() {
                    "Deepgram API key unauthorized".to_string()
                } else {
                    body
                },
            };
        }
        if status == 400 || status == 404 || status == 422 {
            return SpeechError::TaskFailed {
                code: format!("InvalidParameter_{status}"),
                message: body,
            };
        }
    }
    SpeechError::Connection(err.to_string())
}

fn classify_deepgram_server_error(code: String, message: String) -> SpeechError {
    let lower = code.to_lowercase();
    if lower.contains("auth")
        || lower.contains("unauthorized")
        || lower.contains("permission")
        || lower.contains("forbidden")
    {
        SpeechError::AuthFailed { code, message }
    } else {
        SpeechError::TaskFailed { code, message }
    }
}

/// Settle a published interim exactly once, whether Deepgram sends an empty final or
/// finishes without a final. An empty cache means the interim was retracted: send an
/// empty final for the same sentence before `Finished` can promote stale text upstream.
async fn flush_pending_interim(
    event_tx: &mpsc::Sender<SttProviderEvent>,
    sentence_seq: &mut u64,
    current_seq_emitted: &mut bool,
    last_interim_text: &mut String,
) {
    if *current_seq_emitted {
        let sid = format!("dg_{}", *sentence_seq);
        let final_text = std::mem::take(last_interim_text);
        let _ = event_tx
            .send(SttProviderEvent::Transcript(SttEvent {
                sentence_id: sid,
                text: final_text,
                is_final: true,
            }))
            .await;
        *sentence_seq = sentence_seq.saturating_add(1);
        *current_seq_emitted = false;
    }
}

#[async_trait]
impl SpeechToTextProvider for DeepgramAsrProvider {
    async fn run_session(
        &self,
        mut audio_rx: mpsc::Receiver<SttAudioInput>,
        event_tx: mpsc::Sender<SttProviderEvent>,
        mut cancel: watch::Receiver<bool>,
    ) -> Result<(), SpeechError> {
        let api_key = self.cfg.api_key.trim();
        if api_key.is_empty() {
            let err = SpeechError::MissingApiKey;
            let _ = event_tx.send(SttProviderEvent::Error(err.clone())).await;
            return Err(err);
        }

        let ws_url = build_deepgram_ws_url(
            &self.cfg.endpoint_url,
            &self.cfg.model_name,
            self.cfg.language.as_deref(),
        );

        let mut req = match ws_url.as_str().into_client_request() {
            Ok(r) => r,
            Err(e) => {
                let err = SpeechError::InvalidConfig(format!("invalid Deepgram WS URL: {e}"));
                let _ = event_tx.send(SttProviderEvent::Error(err.clone())).await;
                return Err(err);
            }
        };
        let auth_val = match HeaderValue::from_str(&format!("Token {api_key}")) {
            Ok(v) => v,
            Err(e) => {
                let err = SpeechError::InvalidConfig(format!("invalid Deepgram API key: {e}"));
                let _ = event_tx.send(SttProviderEvent::Error(err.clone())).await;
                return Err(err);
            }
        };
        req.headers_mut().insert(AUTHORIZATION, auth_val);
        req.headers_mut()
            .insert(USER_AGENT, HeaderValue::from_static("VRCMuteHelper/1.1"));

        debug!(model = %self.cfg.model_name, "Connecting to Deepgram streaming ASR WebSocket");

        let ws_stream = tokio::select! {
            biased;
            _ = wait_cancelled(&mut cancel) => {
                return Err(SpeechError::Cancelled);
            }
            res = tokio::time::timeout(
                CONNECT_TIMEOUT,
                crate::proxy::connect_ws_with_system_proxy(&ws_url, req),
            ) => {
                match res {
                    Ok(Ok((stream, _))) => stream,
                    Ok(Err(ws_err)) => {
                        let err = classify_ws_connect_error(ws_err);
                        warn!(%err, "Deepgram WS handshake failed");
                        let _ = event_tx.send(SttProviderEvent::Error(err.clone())).await;
                        return Err(err);
                    }
                    Err(_) => {
                        let err = SpeechError::Connection("Deepgram WebSocket connect timeout".to_string());
                        let _ = event_tx.send(SttProviderEvent::Error(err.clone())).await;
                        return Err(err);
                    }
                }
            }
        };

        info!(model = %self.cfg.model_name, "Connected to Deepgram live streaming ASR");
        let _ = event_tx.send(SttProviderEvent::Connected).await;

        let (mut ws_write, mut ws_read) = ws_stream.split();
        let mut finish_deadline: Option<Instant> = None;
        let mut sentence_seq: u64 = 1;
        let mut current_seq_emitted = false;
        let mut last_interim_text = String::new();
        let mut keepalive_deadline = Instant::now() + KEEPALIVE_INTERVAL;

        // Only graceful exits break to the shared finalizer. Hard cancellation and
        // errors must not promote an interrupted interim into a sendable sentence.
        'stream: loop {
            let finishing = finish_deadline.is_some();
            let finish_timeout = async {
                match finish_deadline {
                    Some(dl) => tokio::time::sleep_until(dl).await,
                    None => std::future::pending::<()>().await,
                }
            };
            let keepalive_sleep = async {
                if finishing {
                    std::future::pending::<()>().await
                } else {
                    tokio::time::sleep_until(keepalive_deadline).await
                }
            };

            tokio::select! {
                biased;
                _ = wait_cancelled(&mut cancel) => {
                    best_effort_close(&mut ws_write).await;
                    return Err(SpeechError::Cancelled);
                }
                _ = finish_timeout => {
                    debug!("Deepgram finish wait timeout reached; completing session cleanly");
                    break;
                }
                _ = keepalive_sleep => {
                    keepalive_deadline = Instant::now() + KEEPALIVE_INTERVAL;
                    let _ = send_ws_cancellable(&mut ws_write, Message::Text(KEEPALIVE_JSON.into()), &mut cancel).await;
                }
                maybe_input = audio_rx.recv(), if !finishing => {
                    match maybe_input {
                        Some(SttAudioInput::PcmBytes(pcm)) => {
                            if !pcm.is_empty() {
                                keepalive_deadline = Instant::now() + KEEPALIVE_INTERVAL;
                                match send_ws_cancellable(&mut ws_write, Message::Binary(pcm.into()), &mut cancel).await {
                                    Ok(()) => {}
                                    Err(SpeechError::Cancelled) => continue,
                                    Err(SpeechError::Connection(e)) => {
                                        let err = SpeechError::Connection(format!("Deepgram send audio failed: {e}"));
                                        let _ = event_tx.send(SttProviderEvent::Error(err.clone())).await;
                                        return Err(err);
                                    }
                                    Err(other) => return Err(other),
                                }
                            }
                        }
                        Some(SttAudioInput::Finish) | None => {
                            let deadline = Instant::now() + FINISH_WAIT_TIMEOUT;
                            finish_deadline = Some(deadline);
                            // Backpressure during either write counts against the same finish budget.
                            for frame in [FINALIZE_JSON, CLOSE_STREAM_JSON] {
                                let send = send_ws_cancellable(&mut ws_write, Message::Text(frame.into()), &mut cancel);
                                match tokio::time::timeout_at(deadline, send).await {
                                    Ok(Ok(())) => {}
                                    Ok(Err(SpeechError::Cancelled)) => continue 'stream,
                                    _ => break 'stream,
                                }
                            }
                        }
                    }
                }
                maybe_msg = ws_read.next() => {
                    match maybe_msg {
                        Some(Ok(Message::Text(text))) => {
                            match parse_deepgram_event(text.as_str()) {
                                DeepgramServerEvent::Results { transcript, is_final, .. } => {
                                    if !transcript.is_empty() {
                                        let sid = format!("dg_{sentence_seq}");
                                        if is_final {
                                            sentence_seq = sentence_seq.saturating_add(1);
                                            current_seq_emitted = false;
                                            last_interim_text.clear();
                                        } else {
                                            current_seq_emitted = true;
                                            last_interim_text = transcript.clone();
                                        }
                                        let _ = event_tx
                                            .send(SttProviderEvent::Transcript(SttEvent {
                                                sentence_id: sid,
                                                text: transcript,
                                                is_final,
                                            }))
                                            .await;
                                    } else if is_final {
                                        flush_pending_interim(
                                            &event_tx,
                                            &mut sentence_seq,
                                            &mut current_seq_emitted,
                                            &mut last_interim_text,
                                        )
                                        .await;
                                    } else {
                                        // Keep the sentence open: Deepgram may revise it again before finalization.
                                        last_interim_text.clear();
                                    }
                                }
                                DeepgramServerEvent::Metadata => {
                                    if finishing {
                                        break;
                                    }
                                }
                                DeepgramServerEvent::Error { code, message } => {
                                    let err = classify_deepgram_server_error(code, message);
                                    let _ = event_tx.send(SttProviderEvent::Error(err.clone())).await;
                                    return Err(err);
                                }
                                DeepgramServerEvent::Ignored => {}
                            }
                        }
                        Some(Ok(Message::Ping(payload))) => {
                            let pong = send_ws_cancellable(&mut ws_write, Message::Pong(payload), &mut cancel);
                            if let Some(deadline) = finish_deadline {
                                let _ = tokio::time::timeout_at(deadline, pong).await;
                            } else {
                                let _ = pong.await;
                            }
                        }
                        Some(Ok(Message::Close(_))) | None => {
                            if finishing {
                                break;
                            }
                            let err = SpeechError::Connection(
                                "Deepgram WebSocket closed unexpectedly".to_string(),
                            );
                            let _ = event_tx.send(SttProviderEvent::Error(err.clone())).await;
                            return Err(err);
                        }
                        Some(Ok(_)) => {}
                        Some(Err(ws_err)) => {
                            if finishing {
                                break;
                            }
                            let err = SpeechError::Connection(format!("Deepgram WS read error: {ws_err}"));
                            let _ = event_tx.send(SttProviderEvent::Error(err.clone())).await;
                            return Err(err);
                        }
                    }
                }
            }
        }

        best_effort_close(&mut ws_write).await;
        if *cancel.borrow() {
            return Err(SpeechError::Cancelled);
        }
        flush_pending_interim(
            &event_tx,
            &mut sentence_seq,
            &mut current_seq_emitted,
            &mut last_interim_text,
        )
        .await;
        let _ = event_tx.send(SttProviderEvent::Finished).await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::SinkExt;
    use tokio::net::TcpListener;
    use tokio_tungstenite::accept_hdr_async;
    use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};

    #[test]
    fn build_ws_url_selects_default_language_and_preserves_custom_query() {
        let u1 = build_deepgram_ws_url("", "nova-3", None);
        assert!(u1.starts_with("wss://api.deepgram.com/v1/listen?"));
        assert!(u1.contains("model=nova-3"));
        assert!(u1.contains("language=multi"));
        assert!(u1.contains("language_hint=zh&language_hint=ja&language_hint=en"));
        assert!(u1.contains("encoding=linear16"));
        assert!(u1.contains("sample_rate=16000"));
        assert!(u1.contains("interim_results=true"));

        let u2 = build_deepgram_ws_url("wss://api.deepgram.com/v1/listen", "nova-2", None);
        assert!(u2.contains("model=nova-2"));
        assert!(u2.contains("language=zh"));
        assert!(!u2.contains("language_hint="));

        // Nova-2 does not support `language_hint` even if `language=multi` is forced manually.
        let u2_multi = build_deepgram_ws_url(
            "wss://api.deepgram.com/v1/listen?language=multi",
            "nova-2",
            None,
        );
        assert!(!u2_multi.contains("language_hint="));

        let u3 = build_deepgram_ws_url(
            "wss://api.deepgram.com/v1/listen?language=ja&endpointing=300",
            "nova-3",
            None,
        );
        assert!(u3.contains("language=ja"));
        assert!(!u3.contains("language=multi"));
        assert!(!u3.contains("language_hint="));
        assert!(u3.contains("endpointing=300"));
        assert!(u3.contains("model=nova-3"));

        // Explicit language override on Nova-3 disables `multi` and default hints.
        let u3_override = build_deepgram_ws_url(
            "wss://api.deepgram.com/v1/listen",
            "nova-3",
            Some("ja"),
        );
        assert!(u3_override.contains("language=ja"));
        assert!(!u3_override.contains("language_hint="));

        // Caller-supplied `language_hint` must be preserved without appending defaults.
        let u3_custom_hint = build_deepgram_ws_url(
            "wss://api.deepgram.com/v1/listen?language_hint=ko",
            "nova-3",
            None,
        );
        assert!(u3_custom_hint.contains("language=multi"));
        assert!(u3_custom_hint.contains("language_hint=ko"));
        assert!(!u3_custom_hint.contains("language_hint=zh"));
        assert!(!u3_custom_hint.contains("language_hint=ja"));
        assert!(!u3_custom_hint.contains("language_hint=en"));

        // Special characters in model name must be percent-encoded so they cannot inject query params.
        let u4 = build_deepgram_ws_url("wss://api.deepgram.com/v1/listen", "nova 3&foo=bar", None);
        assert!(u4.contains("model=nova%203%26foo%3Dbar"));

        // Trailing `?` or `&` must not produce malformed `?&` or `&&`.
        let u5 = build_deepgram_ws_url("wss://api.deepgram.com/v1/listen?", "nova-3", None);
        assert!(!u5.contains("?&"));
        let u6 = build_deepgram_ws_url("wss://api.deepgram.com/v1/listen?language=zh&", "nova-3", None);
        assert!(!u6.contains("&&"));
        assert!(!u6.contains("language_hint="));
    }

    #[test]
    fn deepgram_server_errors_classify_auth_and_fatal_codes() {
        let auth = classify_deepgram_server_error("INVALID_AUTH".into(), "bad token".into());
        assert!(matches!(auth, SpeechError::AuthFailed { .. }));
        assert!(auth.is_fatal());

        let bad_req = classify_deepgram_server_error("BAD_REQUEST".into(), "bad model".into());
        assert!(matches!(bad_req, SpeechError::TaskFailed { .. }));
        assert!(bad_req.is_fatal());

        let model_not_found = SpeechError::TaskFailed {
            code: "model_not_found".into(),
            message: "missing".into(),
        };
        assert!(model_not_found.is_fatal());

        let quota = SpeechError::TaskFailed {
            code: "insufficient_quota".into(),
            message: "out of credit".into(),
        };
        assert!(quota.is_fatal());
    }

    #[tokio::test]
    async fn invalid_url_and_header_key_emit_error_event_before_returning() {
        let p_bad_url = DeepgramAsrProvider::new(DeepgramAsrConfig {
            endpoint_url: "not a valid ws url".into(),
            api_key: "dg-ok".into(),
            model_name: "nova-3".into(),
            language: None,
        });
        let (_atx, arx) = mpsc::channel(4);
        let (etx, mut erx) = mpsc::channel(4);
        let (_ctx, crx) = watch::channel(false);
        let err = p_bad_url.run_session(arx, etx, crx).await.unwrap_err();
        assert!(matches!(err, SpeechError::InvalidConfig(_)));
        assert!(matches!(
            erx.recv().await,
            Some(SttProviderEvent::Error(SpeechError::InvalidConfig(_)))
        ));

        let p_bad_key = DeepgramAsrProvider::new(DeepgramAsrConfig {
            endpoint_url: "wss://api.deepgram.com/v1/listen".into(),
            api_key: "bad\nkey".into(),
            model_name: "nova-3".into(),
            language: None,
        });
        let (_atx2, arx2) = mpsc::channel(4);
        let (etx2, mut erx2) = mpsc::channel(4);
        let (_ctx2, crx2) = watch::channel(false);
        let err2 = p_bad_key.run_session(arx2, etx2, crx2).await.unwrap_err();
        assert!(matches!(err2, SpeechError::InvalidConfig(_)));
        assert!(matches!(
            erx2.recv().await,
            Some(SttProviderEvent::Error(SpeechError::InvalidConfig(_)))
        ));
    }

    #[tokio::test]
    async fn finishing_metadata_without_final_flushes_pending_interim_transcript() {
        check_pending_interim(End::Metadata).await;
    }

    #[tokio::test]
    async fn finishing_metadata_without_final_clears_retracted_interim() {
        check_pending_interim(End::Retracted).await;
    }

    #[tokio::test]
    async fn cancellation_does_not_promote_an_interim_or_emit_finished() {
        tokio::time::timeout(Duration::from_secs(5), check_pending_interim(End::Cancel))
            .await
            .expect("cancellation must not wait for a server final");
    }

    #[derive(Clone, Copy)]
    enum End {
        Metadata,
        Retracted,
        Cancel,
    }

    async fn check_pending_interim(end: End) {
        let retract = matches!(end, End::Retracted);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let ws = accept_hdr_async(tcp, |_req: &Request, resp: Response| Ok(resp))
                .await
                .unwrap();
            let (mut tx, mut rx) = ws.split();
            let _ = rx.next().await;
            tx.send(Message::Text(
                r#"{"type":"Results","is_final":false,"speech_final":false,"channel":{"alternatives":[{"transcript":"半句话"}]}}"#.into(),
            ))
            .await
            .unwrap();
            while let Some(Ok(msg)) = rx.next().await {
                if let Message::Text(t) = msg {
                    if t.contains("CloseStream") {
                        // Both paths omit a final result. Only a retracted hypothesis should be cleared.
                        if retract {
                            tx.send(Message::Text(
                                r#"{"type":"Results","is_final":false,"channel":{"alternatives":[{"transcript":""}]}}"#.into(),
                            ))
                            .await
                            .unwrap();
                        }
                        tx.send(Message::Text(r#"{"type":"Metadata","duration":0.8}"#.into()))
                            .await
                            .unwrap();
                        break;
                    }
                }
            }
        });

        let provider = DeepgramAsrProvider::new(DeepgramAsrConfig {
            endpoint_url: format!("ws://{addr}/v1/listen"),
            api_key: "dg-test-key".into(),
            model_name: "nova-3".into(),
            language: None,
        });

        let (audio_tx, audio_rx) = mpsc::channel(8);
        let (event_tx, mut event_rx) = mpsc::channel(8);
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let runner = tokio::spawn(async move {
            provider.run_session(audio_rx, event_tx, cancel_rx).await
        });

        assert!(matches!(event_rx.recv().await, Some(SttProviderEvent::Connected)));
        audio_tx.send(SttAudioInput::PcmBytes(vec![1u8; 640])).await.unwrap();
        let interim_id = match event_rx.recv().await {
            Some(SttProviderEvent::Transcript(ev)) => {
                assert_eq!(ev.text, "半句话");
                assert!(!ev.is_final);
                ev.sentence_id
            }
            other => panic!("expected interim transcript, got {other:?}"),
        };

        if matches!(end, End::Cancel) {
            cancel_tx.send(true).unwrap();
            assert!(matches!(runner.await.unwrap(), Err(SpeechError::Cancelled)));
            assert!(event_rx.recv().await.is_none());
            server.await.unwrap();
            return;
        }
        // Releasing the sender without signalling must still allow a graceful final.
        drop(cancel_tx);
        audio_tx.send(SttAudioInput::Finish).await.unwrap();
        match event_rx.recv().await {
            Some(SttProviderEvent::Transcript(ev)) => {
                assert_eq!(ev.sentence_id, interim_id);
                assert_eq!(ev.text, if retract { "" } else { "半句话" });
                assert!(ev.is_final);
            }
            other => panic!("expected flushed final transcript before Finished, got {other:?}"),
        }
        assert!(matches!(event_rx.recv().await, Some(SttProviderEvent::Finished)));
        assert!(runner.await.unwrap().is_ok());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn retracted_empty_interim_is_not_promoted_to_final_on_empty_close() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let ws = accept_hdr_async(tcp, |_req: &Request, resp: Response| Ok(resp))
                .await
                .unwrap();
            let (mut tx, mut rx) = ws.split();
            let _ = rx.next().await;
            // 1) Initial noise hypothesis
            tx.send(Message::Text(
                r#"{"type":"Results","is_final":false,"speech_final":false,"channel":{"alternatives":[{"transcript":"噪音误识别"}]}}"#.into(),
            ))
            .await
            .unwrap();
            // 2) Deepgram retracts the hypothesis to empty interim
            tx.send(Message::Text(
                r#"{"type":"Results","is_final":false,"speech_final":false,"channel":{"alternatives":[{"transcript":""}]}}"#.into(),
            ))
            .await
            .unwrap();
            // 3) Deepgram finalizes segment as empty
            tx.send(Message::Text(
                r#"{"type":"Results","is_final":true,"speech_final":true,"channel":{"alternatives":[{"transcript":""}]}}"#.into(),
            ))
            .await
            .unwrap();
            while let Some(Ok(msg)) = rx.next().await {
                if let Message::Text(t) = msg {
                    if t.contains("CloseStream") {
                        tx.send(Message::Text(r#"{"type":"Metadata","duration":0.5}"#.into()))
                            .await
                            .unwrap();
                        break;
                    }
                }
            }
        });

        let provider = DeepgramAsrProvider::new(DeepgramAsrConfig {
            endpoint_url: format!("ws://{addr}/v1/listen"),
            api_key: "dg-test-key".into(),
            model_name: "nova-3".into(),
            language: None,
        });

        let (audio_tx, audio_rx) = mpsc::channel(8);
        let (event_tx, mut event_rx) = mpsc::channel(8);
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let runner = tokio::spawn(async move {
            provider.run_session(audio_rx, event_tx, cancel_rx).await
        });

        assert!(matches!(event_rx.recv().await, Some(SttProviderEvent::Connected)));
        audio_tx.send(SttAudioInput::PcmBytes(vec![1u8; 640])).await.unwrap();
        match event_rx.recv().await {
            Some(SttProviderEvent::Transcript(ev)) => {
                assert_eq!(ev.text, "噪音误识别");
                assert!(!ev.is_final);
            }
            other => panic!("expected interim transcript, got {other:?}"),
        }
        // Retracted segment must emit an empty final to clear upstream partial, never promoting "噪音误识别".
        match event_rx.recv().await {
            Some(SttProviderEvent::Transcript(ev)) => {
                assert!(ev.text.is_empty());
                assert!(ev.is_final);
            }
            other => panic!("expected empty final retraction event, got {other:?}"),
        }

        audio_tx.send(SttAudioInput::Finish).await.unwrap();
        assert!(matches!(event_rx.recv().await, Some(SttProviderEvent::Finished)));
        assert!(runner.await.unwrap().is_ok());
        server.await.unwrap();
    }

    #[test]
    fn parse_deepgram_events_handles_results_metadata_and_error() {
        let res = parse_deepgram_event(
            r#"{"type":"Results","is_final":true,"speech_final":true,"channel":{"alternatives":[{"transcript":" 你好世界 "}]}}"#,
        );
        assert_eq!(
            res,
            DeepgramServerEvent::Results {
                transcript: "你好世界".to_string(),
                is_final: true,
                speech_final: true,
            }
        );

        assert_eq!(
            parse_deepgram_event(r#"{"type":"Metadata","duration":3.2}"#),
            DeepgramServerEvent::Metadata
        );

        assert_eq!(
            parse_deepgram_event(r#"{"type":"Error","err_code":"INVALID_AUTH","err_msg":"bad key"}"#),
            DeepgramServerEvent::Error {
                code: "INVALID_AUTH".to_string(),
                message: "bad key".to_string(),
            }
        );
    }

    #[tokio::test]
    async fn mock_server_streams_interim_final_and_closes_cleanly() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut saw_auth = String::new();
            let ws = accept_hdr_async(tcp, |req: &Request, resp: Response| {
                if let Some(val) = req.headers().get("authorization") {
                    saw_auth = val.to_str().unwrap_or("").to_string();
                }
                Ok(resp)
            })
            .await
            .unwrap();
            assert_eq!(saw_auth, "Token dg-test-key");

            let (mut tx, mut rx) = ws.split();
            // Receive first binary audio chunk and reply with an interim transcript.
            let msg1 = rx.next().await.unwrap().unwrap();
            assert!(matches!(msg1, Message::Binary(_)));
            tx.send(Message::Text(
                r#"{"type":"Results","is_final":false,"speech_final":false,"channel":{"alternatives":[{"transcript":"你好"}]}}"#.into(),
            ))
            .await
            .unwrap();

            // Wait for Finalize / CloseStream and send final transcript + Metadata.
            while let Some(Ok(msg)) = rx.next().await {
                if let Message::Text(t) = msg {
                    if t.contains("CloseStream") {
                        tx.send(Message::Text(
                            r#"{"type":"Results","is_final":true,"speech_final":true,"channel":{"alternatives":[{"transcript":"你好，VRChat！"}]}}"#.into(),
                        ))
                        .await
                        .unwrap();
                        tx.send(Message::Text(r#"{"type":"Metadata","duration":1.2}"#.into()))
                            .await
                            .unwrap();
                        break;
                    }
                }
            }
        });

        let provider = DeepgramAsrProvider::new(DeepgramAsrConfig {
            endpoint_url: format!("ws://{addr}/v1/listen"),
            api_key: "dg-test-key".into(),
            model_name: "nova-3".into(),
            language: None,
        });

        let (audio_tx, audio_rx) = mpsc::channel(8);
        let (event_tx, mut event_rx) = mpsc::channel(8);
        let (_cancel_tx, cancel_rx) = watch::channel(false);

        let runner = tokio::spawn(async move {
            provider.run_session(audio_rx, event_tx, cancel_rx).await
        });

        assert!(matches!(
            event_rx.recv().await,
            Some(SttProviderEvent::Connected)
        ));
        audio_tx
            .send(SttAudioInput::PcmBytes(vec![1u8; 640]))
            .await
            .unwrap();

        match event_rx.recv().await {
            Some(SttProviderEvent::Transcript(ev)) => {
                assert_eq!(ev.text, "你好");
                assert!(!ev.is_final);
                assert_eq!(ev.sentence_id, "dg_1");
            }
            other => panic!("expected interim transcript, got {other:?}"),
        }

        audio_tx.send(SttAudioInput::Finish).await.unwrap();
        match event_rx.recv().await {
            Some(SttProviderEvent::Transcript(ev)) => {
                assert_eq!(ev.text, "你好，VRChat！");
                assert!(ev.is_final);
                assert_eq!(ev.sentence_id, "dg_1");
            }
            other => panic!("expected final transcript, got {other:?}"),
        }
        assert!(matches!(
            event_rx.recv().await,
            Some(SttProviderEvent::Finished)
        ));
        assert!(runner.await.unwrap().is_ok());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn mock_server_http_401_is_classified_as_fatal_auth_failed() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let _ = accept_hdr_async(tcp, |_req: &Request, _resp: Response| {
                let mut err = ErrorResponse::new(Some("Invalid credentials".to_string()));
                *err.status_mut() = tokio_tungstenite::tungstenite::http::StatusCode::UNAUTHORIZED;
                Err(err)
            })
            .await;
        });

        let provider = DeepgramAsrProvider::new(DeepgramAsrConfig {
            endpoint_url: format!("ws://{addr}/v1/listen"),
            api_key: "bad-key".into(),
            model_name: "nova-3".into(),
            language: None,
        });

        let (_audio_tx, audio_rx) = mpsc::channel(4);
        let (event_tx, mut event_rx) = mpsc::channel(4);
        let (_cancel_tx, cancel_rx) = watch::channel(false);

        let err = provider
            .run_session(audio_rx, event_tx, cancel_rx)
            .await
            .unwrap_err();
        assert!(matches!(err, SpeechError::AuthFailed { .. }));
        assert!(err.is_fatal());
        assert!(matches!(
            event_rx.recv().await,
            Some(SttProviderEvent::Error(SpeechError::AuthFailed { .. }))
        ));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn mock_server_empty_final_after_interim_finalizes_previous_text() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let ws = accept_hdr_async(tcp, |_req: &Request, resp: Response| Ok(resp))
                .await
                .unwrap();
            let (mut tx, mut rx) = ws.split();
            let _ = rx.next().await;
            tx.send(Message::Text(
                r#"{"type":"Results","is_final":false,"speech_final":false,"channel":{"alternatives":[{"transcript":"测试一下"}]}}"#.into(),
            ))
            .await
            .unwrap();
            tx.send(Message::Text(
                r#"{"type":"Results","is_final":true,"speech_final":true,"channel":{"alternatives":[{"transcript":""}]}}"#.into(),
            ))
            .await
            .unwrap();
            while let Some(Ok(msg)) = rx.next().await {
                if let Message::Text(t) = msg {
                    if t.contains("CloseStream") {
                        tx.send(Message::Text(r#"{"type":"Metadata","duration":0.5}"#.into()))
                            .await
                            .unwrap();
                        break;
                    }
                }
            }
        });

        let provider = DeepgramAsrProvider::new(DeepgramAsrConfig {
            endpoint_url: format!("ws://{addr}/v1/listen"),
            api_key: "dg-test-key".into(),
            model_name: "nova-3".into(),
            language: None,
        });

        let (audio_tx, audio_rx) = mpsc::channel(8);
        let (event_tx, mut event_rx) = mpsc::channel(8);
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let runner = tokio::spawn(async move {
            provider.run_session(audio_rx, event_tx, cancel_rx).await
        });

        assert!(matches!(event_rx.recv().await, Some(SttProviderEvent::Connected)));
        audio_tx.send(SttAudioInput::PcmBytes(vec![1u8; 640])).await.unwrap();

        match event_rx.recv().await {
            Some(SttProviderEvent::Transcript(ev)) => {
                assert_eq!(ev.sentence_id, "dg_1");
                assert_eq!(ev.text, "测试一下");
                assert!(!ev.is_final);
            }
            other => panic!("expected interim transcript, got {other:?}"),
        }
        match event_rx.recv().await {
            Some(SttProviderEvent::Transcript(ev)) => {
                assert_eq!(ev.sentence_id, "dg_1");
                assert_eq!(ev.text, "测试一下");
                assert!(ev.is_final);
            }
            other => panic!("expected finalized transcript from last interim, got {other:?}"),
        }

        audio_tx.send(SttAudioInput::Finish).await.unwrap();
        assert!(matches!(event_rx.recv().await, Some(SttProviderEvent::Finished)));
        assert!(runner.await.unwrap().is_ok());
        server.await.unwrap();
    }
}
