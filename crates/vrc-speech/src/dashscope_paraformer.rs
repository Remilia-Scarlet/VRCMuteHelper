//! Aliyun Bailian (DashScope) duplex streaming ASR WebSocket provider (`SpeechToTextProvider`).
//!
//! Handles `run-task` / `task-started` handshake, pre-ready PCM buffering (capped at ~10 s),
//! `finish-task` graceful finalization, heartbeat filtering, and per-task token usage deltas.

use std::collections::VecDeque;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::{HeaderValue, AUTHORIZATION, USER_AGENT};
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tracing::{debug, info, warn};
use uuid::Uuid;
use vrc_core::SpeakProviderConfig;

use crate::{
    is_fatal_dashscope_error_code, SpeechError, SpeechToTextProvider, SttAudioInput, SttEvent,
    SttProviderEvent, SttTokenUsage,
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const TASK_STARTED_TIMEOUT: Duration = Duration::from_secs(10);
const FINISH_WAIT_TIMEOUT: Duration = Duration::from_millis(2500);
/// Cap pre-`task-started` buffered audio to ~10 seconds (320 KB @ 16 kHz PCM16).
const MAX_PRESTART_BUFFER_BYTES: usize = 320_000;

/// Parsed server-sent events from DashScope streaming ASR WebSocket API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParaformerServerEvent {
    TaskStarted,
    ResultGenerated {
        transcript: Option<SttEvent>,
        usage: Option<SttTokenUsage>,
    },
    TaskFinished {
        usage: Option<SttTokenUsage>,
    },
    TaskFailed { code: String, message: String },
    Unknown(String),
}

/// Build the DashScope `run-task` JSON payload for `qwen-audio-3.1-asr-flash-streaming`
/// and `qwen-audio-3.1-asr-flash-message`.
pub fn build_run_task_json(task_id: &str, cfg: &SpeakProviderConfig) -> String {
    let mut parameters = serde_json::Map::new();
    parameters.insert("format".to_string(), json!("pcm"));
    parameters.insert("sample_rate".to_string(), json!(16000));
    parameters.insert("intermediate_result_enabled".to_string(), json!(true));

    let model_lower = cfg.model.trim().to_lowercase();
    if model_lower.contains("streaming") {
        parameters.insert("vad_model".to_string(), json!("near_meeting_16k"));
        parameters.insert("keep_dialect".to_string(), json!(false));
    }

    let payload = json!({
        "header": {
            "action": "run-task",
            "task_id": task_id,
            "streaming": "duplex"
        },
        "payload": {
            "task_group": "audio",
            "task": "asr",
            "function": "recognition",
            "model": cfg.model,
            "parameters": Value::Object(parameters),
            "input": {}
        }
    });
    payload.to_string()
}

/// Build the DashScope `finish-task` JSON payload matching an active `task_id`.
pub fn build_finish_task_json(task_id: &str) -> String {
    json!({
        "header": {
            "action": "finish-task",
            "task_id": task_id,
            "streaming": "duplex"
        },
        "payload": {
            "input": {}
        }
    })
    .to_string()
}

fn parse_usage_from_payload(val: &Value) -> Option<SttTokenUsage> {
    let usage = val
        .pointer("/payload/usage")
        .or_else(|| val.get("usage"))
        .and_then(Value::as_object)?;
    let input_tokens = usage
        .get("input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output_tokens = usage
        .get("output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if input_tokens > 0 || output_tokens > 0 {
        return Some(SttTokenUsage {
            input_tokens,
            output_tokens,
        });
    }
    let total_tokens = usage
        .get("total_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if total_tokens > 0 {
        return Some(SttTokenUsage {
            input_tokens: total_tokens,
            output_tokens: 0,
        });
    }
    None
}

/// Parse a DashScope WebSocket text frame into a structured `ParaformerServerEvent`.
pub fn parse_server_event(
    raw: &str,
    fallback_sentence_seq: &mut u64,
) -> Result<ParaformerServerEvent, SpeechError> {
    let val: Value = serde_json::from_str(raw)
        .map_err(|e| SpeechError::Protocol(format!("invalid JSON from DashScope: {e}")))?;
    let header = val
        .get("header")
        .and_then(Value::as_object)
        .ok_or_else(|| SpeechError::Protocol("missing header object in server event".to_string()))?;
    let event = header
        .get("event")
        .and_then(Value::as_str)
        .unwrap_or_default();

    let usage = parse_usage_from_payload(&val);

    match event {
        "task-started" => Ok(ParaformerServerEvent::TaskStarted),
        "task-finished" => Ok(ParaformerServerEvent::TaskFinished { usage }),
        "task-failed" => {
            let code = header
                .get("error_code")
                .and_then(Value::as_str)
                .unwrap_or("UNKNOWN_ERROR")
                .to_string();
            let message = header
                .get("error_message")
                .and_then(Value::as_str)
                .unwrap_or("unknown server failure")
                .to_string();
            Ok(ParaformerServerEvent::TaskFailed { code, message })
        }
        "result-generated" => {
            let sentence = val
                .pointer("/payload/output/sentence")
                .and_then(Value::as_object);
            let Some(sentence) = sentence else {
                return Ok(ParaformerServerEvent::ResultGenerated {
                    transcript: None,
                    usage,
                });
            };
            // Filter Qwen-Audio 3.1 heartbeat frames (`heartbeat: true`, `sentence_id: 0`),
            // while still propagating any attached cumulative `usage`.
            if sentence.get("heartbeat").and_then(Value::as_bool) == Some(true) {
                return Ok(ParaformerServerEvent::ResultGenerated {
                    transcript: None,
                    usage,
                });
            }
            let text = sentence
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_string();
            if text.is_empty() {
                return Ok(ParaformerServerEvent::ResultGenerated {
                    transcript: None,
                    usage,
                });
            }
            let is_final = sentence
                .get("sentence_end")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let sentence_id = if let Some(sid) = sentence
                .get("sentence_id")
                .and_then(Value::as_i64)
                .filter(|&id| id > 0)
            {
                format!("sid:{sid}")
            } else if let Some(begin_time) = sentence.get("begin_time").and_then(Value::as_i64) {
                format!("bt:{begin_time}")
            } else {
                let id = format!("seq:{}", *fallback_sentence_seq);
                if is_final {
                    *fallback_sentence_seq += 1;
                }
                id
            };
            Ok(ParaformerServerEvent::ResultGenerated {
                transcript: Some(SttEvent {
                    sentence_id,
                    text,
                    is_final,
                }),
                usage,
            })
        }
        other => Ok(ParaformerServerEvent::Unknown(other.to_string())),
    }
}

/// Aliyun Bailian (DashScope) streaming STT client for `paraformer-realtime-v2`.
#[derive(Debug, Clone)]
pub struct DashScopeParaformerProvider {
    config: SpeakProviderConfig,
}

impl DashScopeParaformerProvider {
    /// Create a DashScope streaming ASR provider from `config`.
    pub fn new(config: SpeakProviderConfig) -> Self {
        Self { config }
    }

    fn build_request(&self, api_key: &str) -> Result<tokio_tungstenite::tungstenite::http::Request<()>, SpeechError> {
        let mut req = self
            .config
            .base_url
            .as_str()
            .into_client_request()
            .map_err(|e| SpeechError::InvalidConfig(format!("invalid base_url: {e}")))?;

        let auth_val = HeaderValue::from_str(&format!("Bearer {api_key}"))
            .map_err(|e| SpeechError::InvalidConfig(format!("invalid api_key header: {e}")))?;
        req.headers_mut().insert(AUTHORIZATION, auth_val);
        req.headers_mut().insert(
            USER_AGENT,
            HeaderValue::from_static("VRCMuteHelper/0.1"),
        );

        Ok(req)
    }
}

fn classify_ws_connect_error(err: WsError) -> SpeechError {
    if let WsError::Http(resp) = &err {
        let status = resp.status().as_u16();
        if status == 401 || status == 403 {
            return SpeechError::AuthFailed {
                code: format!("HTTP_{status}"),
                message: format!("DashScope rejected WebSocket handshake with HTTP {status}"),
            };
        }
    }
    SpeechError::Connection(err.to_string())
}

fn classify_task_failed(code: String, message: String) -> SpeechError {
    if is_fatal_dashscope_error_code(&code) {
        SpeechError::AuthFailed { code, message }
    } else {
        SpeechError::TaskFailed { code, message }
    }
}

async fn wait_cancelled(cancel: &mut watch::Receiver<bool>) {
    if *cancel.borrow() {
        return;
    }
    while cancel.changed().await.is_ok() {
        if *cancel.borrow() {
            return;
        }
    }
    // Sender dropped without setting `true` (e.g. graceful idle-sleep finish): do NOT hard-cancel.
    std::future::pending::<()>().await
}

#[async_trait]
impl SpeechToTextProvider for DashScopeParaformerProvider {
    async fn run_session(
        &self,
        audio_rx: mpsc::Receiver<SttAudioInput>,
        event_tx: mpsc::Sender<SttProviderEvent>,
        cancel: watch::Receiver<bool>,
    ) -> Result<(), SpeechError> {
        let result = self.run_stream(audio_rx, &event_tx, cancel).await;
        // Speak consumes the event stream only. Report each failure once there while
        // preserving the original Result for callers that await the session directly.
        if let Err(err) = &result {
            let _ = event_tx.send(SttProviderEvent::Error(err.clone())).await;
        }
        result
    }
}

impl DashScopeParaformerProvider {
    async fn run_stream(
        &self,
        mut audio_rx: mpsc::Receiver<SttAudioInput>,
        event_tx: &mpsc::Sender<SttProviderEvent>,
        mut cancel: watch::Receiver<bool>,
    ) -> Result<(), SpeechError> {
        if *cancel.borrow() {
            return Ok(());
        }

        let api_key = self
            .config
            .resolve_api_key()
            .ok_or(SpeechError::MissingApiKey)?;
        let request = self.build_request(&api_key)?;

        // Buffer audio arriving while TLS/WS handshake and `task-started` are in progress.
        let mut prestart_buf: VecDeque<Vec<u8>> = VecDeque::new();
        let mut prestart_bytes: usize = 0;
        let mut finish_requested_early = false;

        debug!(url = %self.config.base_url, model = %self.config.model, "Connecting to DashScope Paraformer WebSocket");

        let connect_fut = tokio::time::timeout(CONNECT_TIMEOUT, connect_async(request));
        tokio::pin!(connect_fut);

        let (ws_stream, _resp) = loop {
            tokio::select! {
                biased;
                _ = wait_cancelled(&mut cancel) => {
                    debug!("Paraformer session cancelled during WebSocket connect");
                    return Ok(());
                }
                res = &mut connect_fut => {
                    break res
                        .map_err(|_| SpeechError::Connection("WebSocket connect timeout".into()))?
                        .map_err(classify_ws_connect_error)?;
                }
                maybe_audio = audio_rx.recv(), if !finish_requested_early => {
                    match maybe_audio {
                        Some(SttAudioInput::PcmBytes(bytes)) => {
                            enqueue_prestart(&mut prestart_buf, &mut prestart_bytes, bytes);
                        }
                        Some(SttAudioInput::Finish) | None => {
                            finish_requested_early = true;
                        }
                    }
                }
            }
        };

        let (mut ws_write, mut ws_read) = ws_stream.split();
        let task_id = Uuid::new_v4().to_string();
        let run_task_payload = build_run_task_json(&task_id, &self.config);
        match send_ws_cancellable(&mut ws_write, Message::Text(run_task_payload.into()), &mut cancel)
            .await
        {
            Ok(()) => {}
            Err(SpeechError::Cancelled) => {
                best_effort_close(&mut ws_write).await;
                return Ok(());
            }
            Err(SpeechError::Connection(msg)) => {
                return Err(SpeechError::Connection(format!(
                    "failed to send run-task: {msg}"
                )));
            }
            Err(other) => return Err(other),
        }
        debug!(%task_id, "Sent DashScope run-task; awaiting task-started");

        let mut fallback_seq: u64 = 0;
        let started_deadline = tokio::time::sleep(TASK_STARTED_TIMEOUT);
        tokio::pin!(started_deadline);

        // Phase 1: wait for `task-started` while buffering incoming audio frames.
        loop {
            tokio::select! {
                biased;
                _ = wait_cancelled(&mut cancel) => {
                    debug!(%task_id, "Paraformer session cancelled while waiting for task-started");
                    best_effort_close(&mut ws_write).await;
                    return Ok(());
                }
                _ = &mut started_deadline => {
                    return Err(SpeechError::Connection("timed out waiting for task-started".into()));
                }
                maybe_audio = audio_rx.recv(), if !finish_requested_early => {
                    match maybe_audio {
                        Some(SttAudioInput::PcmBytes(bytes)) => {
                            enqueue_prestart(&mut prestart_buf, &mut prestart_bytes, bytes);
                        }
                        Some(SttAudioInput::Finish) | None => {
                            finish_requested_early = true;
                        }
                    }
                }
                maybe_msg = ws_read.next() => {
                    match maybe_msg {
                        Some(Ok(Message::Text(txt))) => {
                            match parse_server_event(&txt, &mut fallback_seq)? {
                                ParaformerServerEvent::TaskStarted => {
                                    info!(%task_id, buffered_bytes = prestart_bytes, "DashScope Paraformer task-started");
                                    let _ = event_tx.send(SttProviderEvent::Connected).await;
                                    break;
                                }
                                ParaformerServerEvent::TaskFailed { code, message } => {
                                    return Err(classify_task_failed(code, message));
                                }
                                ParaformerServerEvent::Unknown(ev) => {
                                    debug!(%task_id, event = %ev, "Ignored event before task-started");
                                }
                                _ => {}
                            }
                        }
                        Some(Ok(Message::Ping(p))) => {
                            if let Err(SpeechError::Cancelled) =
                                send_ws_cancellable(&mut ws_write, Message::Pong(p), &mut cancel)
                                    .await
                            {
                                best_effort_close(&mut ws_write).await;
                                return Ok(());
                            }
                        }
                        Some(Ok(Message::Close(_))) | None => {
                            return Err(SpeechError::Connection("server closed before task-started".into()));
                        }
                        Some(Err(e)) => return Err(SpeechError::Connection(e.to_string())),
                        _ => {}
                    }
                }
            }
        }

        // Flush all buffered pre-roll + handshake-window PCM bytes in exact order,
        // aborting immediately if cancelled while the socket write is backpressured.
        while let Some(chunk) = prestart_buf.pop_front() {
            match send_ws_cancellable(&mut ws_write, Message::Binary(chunk.into()), &mut cancel)
                .await
            {
                Ok(()) => {}
                Err(SpeechError::Cancelled) => {
                    best_effort_close(&mut ws_write).await;
                    return Ok(());
                }
                Err(SpeechError::Connection(msg)) => {
                    return Err(SpeechError::Connection(format!(
                        "failed to flush buffered audio: {msg}"
                    )));
                }
                Err(other) => return Err(other),
            }
        }

        let mut finish_sent = false;
        let mut finish_deadline: Option<Instant> = None;
        // Track cumulative token usage within this task so we emit exact non-duplicating deltas.
        let mut last_cumulative_usage = SttTokenUsage::default();

        if finish_requested_early {
            let finish_payload = build_finish_task_json(&task_id);
            match send_ws_cancellable(
                &mut ws_write,
                Message::Text(finish_payload.into()),
                &mut cancel,
            )
            .await
            {
                Ok(()) => {}
                Err(SpeechError::Cancelled) => {
                    best_effort_close(&mut ws_write).await;
                    return Ok(());
                }
                Err(SpeechError::Connection(msg)) => {
                    return Err(SpeechError::Connection(format!(
                        "failed to send finish-task: {msg}"
                    )));
                }
                Err(other) => return Err(other),
            }
            finish_sent = true;
            finish_deadline = Some(Instant::now() + FINISH_WAIT_TIMEOUT);
        }

        // Phase 2: full-duplex streaming loop.
        loop {
            let sleep_fut = async {
                match finish_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            };

            tokio::select! {
                biased;
                _ = wait_cancelled(&mut cancel) => {
                    debug!(%task_id, "Paraformer session hard-cancelled; closing WebSocket immediately");
                    best_effort_close(&mut ws_write).await;
                    return Ok(());
                }
                _ = sleep_fut => {
                    warn!(%task_id, "Timed out waiting for task-finished after finish-task; closing cleanly");
                    best_effort_close(&mut ws_write).await;
                    let _ = event_tx.send(SttProviderEvent::Finished).await;
                    return Ok(());
                }
                maybe_audio = audio_rx.recv(), if !finish_sent => {
                    match maybe_audio {
                        Some(SttAudioInput::PcmBytes(bytes)) => {
                            if !bytes.is_empty() {
                                match send_ws_cancellable(
                                    &mut ws_write,
                                    Message::Binary(bytes.into()),
                                    &mut cancel,
                                )
                                .await
                                {
                                    Ok(()) => {}
                                    Err(SpeechError::Cancelled) => {
                                        best_effort_close(&mut ws_write).await;
                                        return Ok(());
                                    }
                                    Err(SpeechError::Connection(msg)) => {
                                        return Err(SpeechError::Connection(format!(
                                            "failed to send audio frame: {msg}"
                                        )));
                                    }
                                    Err(other) => return Err(other),
                                }
                            }
                        }
                        Some(SttAudioInput::Finish) | None => {
                            let finish_payload = build_finish_task_json(&task_id);
                            match send_ws_cancellable(
                                &mut ws_write,
                                Message::Text(finish_payload.into()),
                                &mut cancel,
                            )
                            .await
                            {
                                Ok(()) => {}
                                Err(SpeechError::Cancelled) => {
                                    best_effort_close(&mut ws_write).await;
                                    return Ok(());
                                }
                                Err(SpeechError::Connection(msg)) => {
                                    return Err(SpeechError::Connection(format!(
                                        "failed to send finish-task: {msg}"
                                    )));
                                }
                                Err(other) => return Err(other),
                            }
                            debug!(%task_id, "Sent DashScope finish-task; awaiting task-finished");
                            finish_sent = true;
                            finish_deadline = Some(Instant::now() + FINISH_WAIT_TIMEOUT);
                        }
                    }
                }
                maybe_msg = ws_read.next() => {
                    match maybe_msg {
                        Some(Ok(Message::Text(txt))) => {
                            match parse_server_event(&txt, &mut fallback_seq)? {
                                ParaformerServerEvent::ResultGenerated { transcript, usage } => {
                                    if let Some(reported) = usage {
                                        let delta = compute_usage_delta(
                                            &mut last_cumulative_usage,
                                            reported,
                                        );
                                        if !delta.is_empty() {
                                            debug!(
                                                %task_id,
                                                delta_in = delta.input_tokens,
                                                delta_out = delta.output_tokens,
                                                cum_in = last_cumulative_usage.input_tokens,
                                                cum_out = last_cumulative_usage.output_tokens,
                                                "DashScope token usage updated"
                                            );
                                            let _ = event_tx
                                                .send(SttProviderEvent::TokenUsageDelta(delta))
                                                .await;
                                        }
                                    }
                                    if let Some(ev) = transcript {
                                        debug!(
                                            %task_id,
                                            sentence_id = %ev.sentence_id,
                                            is_final = ev.is_final,
                                            text = %ev.text,
                                            "DashScope transcript received"
                                        );
                                        let _ = event_tx.send(SttProviderEvent::Transcript(ev)).await;
                                    }
                                }
                                ParaformerServerEvent::TaskFinished { usage } => {
                                    if let Some(reported) = usage {
                                        let delta = compute_usage_delta(
                                            &mut last_cumulative_usage,
                                            reported,
                                        );
                                        if !delta.is_empty() {
                                            let _ = event_tx
                                                .send(SttProviderEvent::TokenUsageDelta(delta))
                                                .await;
                                        }
                                    }
                                    info!(
                                        %task_id,
                                        input_tokens = last_cumulative_usage.input_tokens,
                                        output_tokens = last_cumulative_usage.output_tokens,
                                        "DashScope task-finished"
                                    );
                                    best_effort_close(&mut ws_write).await;
                                    let _ = event_tx.send(SttProviderEvent::Finished).await;
                                    return Ok(());
                                }
                                ParaformerServerEvent::TaskFailed { code, message } => {
                                    return Err(classify_task_failed(code, message));
                                }
                                ParaformerServerEvent::TaskStarted => {}
                                ParaformerServerEvent::Unknown(ev) => {
                                    debug!(%task_id, event = %ev, "Ignored unknown DashScope event");
                                }
                            }
                        }
                        Some(Ok(Message::Ping(p))) => {
                            if let Err(SpeechError::Cancelled) =
                                send_ws_cancellable(&mut ws_write, Message::Pong(p), &mut cancel)
                                    .await
                            {
                                best_effort_close(&mut ws_write).await;
                                return Ok(());
                            }
                        }
                        Some(Ok(Message::Close(_))) | None => {
                            if finish_sent {
                                let _ = event_tx.send(SttProviderEvent::Finished).await;
                                return Ok(());
                            }
                            return Err(SpeechError::Connection("WebSocket closed unexpectedly by server".into()));
                        }
                        Some(Err(e)) => return Err(SpeechError::Connection(e.to_string())),
                        _ => {}
                    }
                }
            }
        }
    }
}

fn compute_usage_delta(
    last_cumulative: &mut SttTokenUsage,
    reported: SttTokenUsage,
) -> SttTokenUsage {
    let delta_in = reported
        .input_tokens
        .saturating_sub(last_cumulative.input_tokens);
    let delta_out = reported
        .output_tokens
        .saturating_sub(last_cumulative.output_tokens);
    last_cumulative.input_tokens = last_cumulative.input_tokens.max(reported.input_tokens);
    last_cumulative.output_tokens = last_cumulative.output_tokens.max(reported.output_tokens);
    SttTokenUsage {
        input_tokens: delta_in,
        output_tokens: delta_out,
    }
}

fn enqueue_prestart(buf: &mut VecDeque<Vec<u8>>, total_bytes: &mut usize, bytes: Vec<u8>) {
    if bytes.is_empty() {
        return;
    }
    *total_bytes += bytes.len();
    buf.push_back(bytes);
    while *total_bytes > MAX_PRESTART_BUFFER_BYTES {
        if let Some(old) = buf.pop_front() {
            *total_bytes = total_bytes.saturating_sub(old.len());
        } else {
            break;
        }
    }
}

/// Send one WebSocket frame while remaining immediately abortable on cancellation.
async fn send_ws_cancellable<S>(
    ws_write: &mut S,
    msg: Message,
    cancel: &mut watch::Receiver<bool>,
) -> Result<(), SpeechError>
where
    S: SinkExt<Message, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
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
    S: SinkExt<Message, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
{
    let _ = tokio::time::timeout(Duration::from_millis(100), ws_write.close()).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;
    use tokio_tungstenite::accept_hdr_async;
    use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};

    #[test]
    fn run_task_and_finish_task_json_match_dashscope_spec() {
        let cfg = SpeakProviderConfig::default();
        let run_raw = build_run_task_json("task-123", &cfg);
        let run_val: Value = serde_json::from_str(&run_raw).expect("parse run-task json");
        assert_eq!(run_val["header"]["action"], "run-task");
        assert_eq!(run_val["header"]["task_id"], "task-123");
        assert_eq!(run_val["header"]["streaming"], "duplex");
        assert_eq!(
            run_val["payload"]["model"],
            "qwen-audio-3.1-asr-flash-streaming"
        );
        assert_eq!(run_val["payload"]["parameters"]["format"], "pcm");
        assert_eq!(run_val["payload"]["parameters"]["sample_rate"], 16000);
        assert_eq!(
            run_val["payload"]["parameters"]["intermediate_result_enabled"],
            true
        );
        assert_eq!(
            run_val["payload"]["parameters"]["vad_model"],
            "near_meeting_16k"
        );
        assert_eq!(run_val["payload"]["parameters"]["keep_dialect"], false);

        let finish_raw = build_finish_task_json("task-123");
        let fin_val: Value = serde_json::from_str(&finish_raw).expect("parse finish-task json");
        assert_eq!(fin_val["header"]["action"], "finish-task");
        assert_eq!(fin_val["header"]["task_id"], "task-123");
        assert_eq!(fin_val["payload"]["input"], json!({}));

        let mut qwen_msg_cfg = SpeakProviderConfig::default();
        qwen_msg_cfg.model = "qwen-audio-3.1-asr-flash-message".to_string();
        let qm_val: Value =
            serde_json::from_str(&build_run_task_json("task-790", &qwen_msg_cfg))
                .expect("parse qwen31 message");
        assert_eq!(
            qm_val["payload"]["model"],
            "qwen-audio-3.1-asr-flash-message"
        );
        assert_eq!(
            qm_val["payload"]["parameters"]["intermediate_result_enabled"],
            true
        );
        assert!(qm_val["payload"]["parameters"].get("vad_model").is_none());
    }

    #[test]
    fn parse_result_generated_and_task_failed_events() {
        let mut seq = 0u64;
        let partial = r#"{
            "header": {"task_id": "t1", "event": "result-generated"},
            "payload": {
                "output": {
                    "sentence": {
                        "begin_time": 120,
                        "end_time": null,
                        "text": "你好世界",
                        "sentence_end": false
                    }
                }
            }
        }"#;
        let ev = parse_server_event(partial, &mut seq).expect("parse partial");
        assert_eq!(
            ev,
            ParaformerServerEvent::ResultGenerated {
                transcript: Some(SttEvent {
                    sentence_id: "bt:120".to_string(),
                    text: "你好世界".to_string(),
                    is_final: false,
                }),
                usage: None,
            }
        );

        let failed = r#"{
            "header": {
                "task_id": "t1",
                "event": "task-failed",
                "error_code": "AccessDenied.Unpurchased",
                "error_message": "model not enabled"
            },
            "payload": {}
        }"#;
        let ev = parse_server_event(failed, &mut seq).expect("parse failed");
        match ev {
            ParaformerServerEvent::TaskFailed { code, message } => {
                let err = classify_task_failed(code, message);
                assert!(err.is_fatal());
                assert_eq!(err.hud_status_text(), "鉴权失败");
            }
            other => panic!("unexpected event: {other:?}"),
        }

        // Qwen-Audio 3.1 heartbeat frame must ignore text, while still preserving attached usage
        let hb = r#"{
            "header": {"task_id": "t1", "event": "result-generated"},
            "payload": {
                "output": {"sentence": {
                    "sentence_id": 0,
                    "text": "ignored",
                    "heartbeat": true,
                    "sentence_end": false
                }},
                "usage": {
                    "input_tokens": 50,
                    "output_tokens": 0,
                    "total_tokens": 50
                }
            }
        }"#;
        assert_eq!(
            parse_server_event(hb, &mut seq).expect("parse heartbeat"),
            ParaformerServerEvent::ResultGenerated {
                transcript: None,
                usage: Some(SttTokenUsage {
                    input_tokens: 50,
                    output_tokens: 0,
                }),
            }
        );

        let qwen_sent = r#"{
            "header": {"task_id": "t1", "event": "result-generated"},
            "payload": {
                "output": {"sentence": {
                    "sentence_id": 3,
                    "begin_time": 200,
                    "text": "测试句子。",
                    "heartbeat": false,
                    "sentence_end": true
                }},
                "usage": {
                    "input_tokens": 120,
                    "output_tokens": 18,
                    "total_tokens": 138
                }
            }
        }"#;
        assert_eq!(
            parse_server_event(qwen_sent, &mut seq).expect("parse qwen31 sentence"),
            ParaformerServerEvent::ResultGenerated {
                transcript: Some(SttEvent {
                    sentence_id: "sid:3".to_string(),
                    text: "测试句子。".to_string(),
                    is_final: true,
                }),
                usage: Some(SttTokenUsage {
                    input_tokens: 120,
                    output_tokens: 18,
                }),
            }
        );
    }

    #[tokio::test]
    async fn mock_server_full_duplex_buffers_prestart_and_finishes_cleanly() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.expect("accept");
            let mut saw_auth = false;
            let ws = accept_hdr_async(tcp, |req: &Request, resp: Response| {
                if let Some(val) = req.headers().get("authorization") {
                    saw_auth = val.to_str().unwrap_or("") == "Bearer sk-mock-key";
                }
                Ok(resp)
            })
            .await
            .expect("ws accept");
            assert!(saw_auth, "expected Authorization: Bearer sk-mock-key");

            let (mut write, mut read) = ws.split();
            // 1. Expect run-task
            let first = read.next().await.unwrap().unwrap();
            let v: Value = serde_json::from_str(first.to_text().unwrap()).unwrap();
            assert_eq!(v["header"]["action"], "run-task");
            let tid = v["header"]["task_id"].as_str().unwrap().to_string();

            // Simulate slight handshake delay while client buffers pre-roll audio
            tokio::time::sleep(Duration::from_millis(40)).await;
            write
                .send(Message::Text(
                    json!({"header": {"task_id": tid, "event": "task-started"}, "payload": {}})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();

            // 2. Receive buffered binary PCM + finish-task
            let mut total_pcm = 0usize;
            while let Some(Ok(msg)) = read.next().await {
                match msg {
                    Message::Binary(b) => {
                        total_pcm += b.len();
                        if total_pcm >= 1024 {
                            write
                                .send(Message::Text(
                                    json!({
                                        "header": {"task_id": tid, "event": "result-generated"},
                                        "payload": {
                                            "output": {"sentence": {
                                                "sentence_id": 1,
                                                "begin_time": 100,
                                                "text": "你好",
                                                "sentence_end": false
                                            }},
                                            "usage": {
                                                "input_tokens": 40,
                                                "output_tokens": 4,
                                                "total_tokens": 44
                                            }
                                        }
                                    })
                                    .to_string()
                                    .into(),
                                ))
                                .await
                                .unwrap();
                        }
                    }
                    Message::Text(t) => {
                        let fv: Value = serde_json::from_str(&t).unwrap();
                        if fv["header"]["action"] == "finish-task" {
                            write
                                .send(Message::Text(
                                    json!({
                                        "header": {"task_id": tid, "event": "result-generated"},
                                        "payload": {
                                            "output": {"sentence": {
                                                "sentence_id": 1,
                                                "begin_time": 100,
                                                "text": "你好，世界。",
                                                "sentence_end": true
                                            }},
                                            "usage": {
                                                "input_tokens": 100,
                                                "output_tokens": 12,
                                                "total_tokens": 112
                                            }
                                        }
                                    })
                                    .to_string()
                                    .into(),
                                ))
                                .await
                                .unwrap();
                            write
                                .send(Message::Text(
                                    json!({
                                        "header": {"task_id": tid, "event": "task-finished"},
                                        "payload": {
                                            "usage": {
                                                "input_tokens": 110,
                                                "output_tokens": 12,
                                                "total_tokens": 122
                                            }
                                        }
                                    })
                                        .to_string()
                                        .into(),
                                ))
                                .await
                                .unwrap();
                            break;
                        }
                    }
                    _ => {}
                }
            }
            assert_eq!(total_pcm, 2048);
        });

        let mut cfg = SpeakProviderConfig::default();
        cfg.base_url = format!("ws://{addr}");
        cfg.api_key = "sk-mock-key".to_string();

        let provider = DashScopeParaformerProvider::new(cfg);
        let (audio_tx, audio_rx) = mpsc::channel(16);
        let (event_tx, mut event_rx) = mpsc::channel(16);
        let (_cancel_tx, cancel_rx) = watch::channel(false);

        // Push audio immediately BEFORE task-started arrives (pre-roll buffering test!)
        audio_tx
            .send(SttAudioInput::PcmBytes(vec![1u8; 1024]))
            .await
            .unwrap();
        audio_tx
            .send(SttAudioInput::PcmBytes(vec![2u8; 1024]))
            .await
            .unwrap();
        audio_tx.send(SttAudioInput::Finish).await.unwrap();

        let res = provider.run_session(audio_rx, event_tx, cancel_rx).await;
        assert!(res.is_ok(), "session should finish cleanly: {res:?}");
        server.await.unwrap();

        let mut events = Vec::new();
        while let Ok(ev) = event_rx.try_recv() {
            events.push(ev);
        }
        assert!(matches!(events[0], SttProviderEvent::Connected));
        assert!(events.iter().any(|e| matches!(
            e,
            SttProviderEvent::Transcript(SttEvent { text, is_final: true, .. }) if text == "你好，世界。"
        )));
        // Sum all emitted TokenUsageDelta events: must equal final cumulative (110, 12), NEVER double-counted!
        let (sum_in, sum_out) = events.iter().fold((0u64, 0u64), |(acc_i, acc_o), e| match e {
            SttProviderEvent::TokenUsageDelta(u) => (acc_i + u.input_tokens, acc_o + u.output_tokens),
            _ => (acc_i, acc_o),
        });
        assert_eq!((sum_in, sum_out), (110, 12));
        assert!(matches!(events.last(), Some(SttProviderEvent::Finished)));
    }

    #[tokio::test]
    async fn mock_server_cancel_immediately_aborts_slow_server() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().unwrap();

        let _slow_server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.expect("accept");
            let ws = tokio_tungstenite::accept_async(tcp).await.expect("accept");
            let (mut write, mut read) = ws.split();
            let first = read.next().await.unwrap().unwrap();
            let v: Value = serde_json::from_str(first.to_text().unwrap()).unwrap();
            let tid = v["header"]["task_id"].as_str().unwrap().to_string();
            write
                .send(Message::Text(
                    json!({"header": {"task_id": tid, "event": "task-started"}, "payload": {}})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            // Intentionally stall forever (simulating very slow network / unresponsive server)
            tokio::time::sleep(Duration::from_secs(30)).await;
        });

        let mut cfg = SpeakProviderConfig::default();
        cfg.base_url = format!("ws://{addr}");
        cfg.api_key = "sk-mock-key".to_string();
        let provider = DashScopeParaformerProvider::new(cfg);

        let (audio_tx, audio_rx) = mpsc::channel(16);
        let (event_tx, mut event_rx) = mpsc::channel(16);
        let (cancel_tx, cancel_rx) = watch::channel(false);

        let handle = tokio::spawn(async move {
            provider.run_session(audio_rx, event_tx, cancel_rx).await
        });

        // Wait until Connected
        let first_ev = tokio::time::timeout(Duration::from_secs(2), event_rx.recv())
            .await
            .expect("connected timeout")
            .unwrap();
        assert!(matches!(first_ev, SttProviderEvent::Connected));

        audio_tx
            .send(SttAudioInput::PcmBytes(vec![0u8; 2048]))
            .await
            .unwrap();

        // Trigger hard cancel (simulating user clicking Clear) -> must exit almost instantly!
        let start = Instant::now();
        let _ = cancel_tx.send(true);
        let res = tokio::time::timeout(Duration::from_millis(500), handle)
            .await
            .expect("cancel must abort promptly without waiting for slow server")
            .unwrap();
        assert!(res.is_ok());
        assert!(
            start.elapsed() < Duration::from_millis(200),
            "hard cancel took too long: {:?}",
            start.elapsed()
        );
    }

    #[tokio::test]
    async fn mock_server_http_401_is_classified_as_fatal_auth_error() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().unwrap();

        let _server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.expect("accept");
            let _ = accept_hdr_async(tcp, |_req: &Request, _resp: Response| {
                let mut err_resp = ErrorResponse::new(Some("Unauthorized".to_string()));
                *err_resp.status_mut() =
                    tokio_tungstenite::tungstenite::http::StatusCode::UNAUTHORIZED;
                Err(err_resp)
            })
            .await;
        });

        let mut cfg = SpeakProviderConfig::default();
        cfg.base_url = format!("ws://{addr}");
        cfg.api_key = "sk-bad".to_string();
        let provider = DashScopeParaformerProvider::new(cfg);

        let (_audio_tx, audio_rx) = mpsc::channel(4);
        let (event_tx, mut event_rx) = mpsc::channel(4);
        let (_cancel_tx, cancel_rx) = watch::channel(false);

        let err = provider
            .run_session(audio_rx, event_tx, cancel_rx)
            .await
            .expect_err("expected HTTP 401 auth error");
        assert!(err.is_fatal(), "HTTP 401 must be classified fatal: {err:?}");
        assert!(matches!(err, SpeechError::AuthFailed { .. }));
        assert_eq!(err.hud_status_text(), "鉴权失败");
        assert!(matches!(
            event_rx.recv().await,
            Some(SttProviderEvent::Error(SpeechError::AuthFailed { .. }))
        ));
        assert!(event_rx.recv().await.is_none());
    }

    /// Standalone live diagnostic test for real Aliyun Bailian Paraformer API.
    ///
    /// Ignored by default so `cargo test --workspace` NEVER calls the paid API.
    /// Run manually only when diagnosing real speech recognition issues:
    /// `cargo test -p vrc-speech -- --ignored --nocapture live_paraformer_smoke`
    #[tokio::test]
    #[ignore = "calls live Bailian Paraformer API; run explicitly only to diagnose speech issues"]
    async fn live_paraformer_smoke() {
        let mut cfg = vrc_core::AppConfig::resolve_path()
            .ok()
            .and_then(|p| vrc_core::AppConfig::load(&p).ok())
            .map(|c| c.speak_provider)
            .unwrap_or_default();
        if let Ok(override_model) = std::env::var("VRC_TEST_MODEL") {
            let trimmed = override_model.trim();
            if !trimmed.is_empty() {
                cfg.model = trimmed.to_string();
            }
        }
        println!("[live_paraformer_smoke] testing model={}", cfg.model);
        assert!(
            cfg.resolve_api_key().is_some(),
            "Please configure Bailian API key in config.json"
        );
        let provider = DashScopeParaformerProvider::new(cfg);
        let (audio_tx, audio_rx) = mpsc::channel(32);
        let (event_tx, mut event_rx) = mpsc::channel(32);
        let (_cancel_tx, cancel_rx) = watch::channel(false);

        let sender = tokio::spawn(async move {
            // Send 1.0 second of 16 kHz PCM16 silence (cost < 0.0003 RMB) to verify live auth + lifecycle
            for _ in 0..16 {
                let _ = audio_tx
                    .send(SttAudioInput::PcmBytes(vec![0u8; 2048]))
                    .await;
                tokio::time::sleep(Duration::from_millis(64)).await;
            }
            let _ = audio_tx.send(SttAudioInput::Finish).await;
        });

        let session_res = provider.run_session(audio_rx, event_tx, cancel_rx).await;
        sender.await.unwrap();

        let mut saw_connected = false;
        let mut saw_finished = false;
        while let Ok(ev) = event_rx.try_recv() {
            println!("[live_paraformer_smoke] event: {ev:?}");
            match ev {
                SttProviderEvent::Connected => saw_connected = true,
                SttProviderEvent::Finished => saw_finished = true,
                _ => {}
            }
        }
        assert!(session_res.is_ok(), "live session failed: {session_res:?}");
        assert!(saw_connected, "expected Connected (task-started)");
        assert!(saw_finished, "expected Finished (task-finished)");
    }
}
