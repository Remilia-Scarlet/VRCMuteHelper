//! OpenAI-compatible HTTP `/audio/transcriptions` speech-to-text provider.
//!
//! Works with OpenAI, Groq, OneAPI/NewAPI third-party relays, and local OpenAI-compatible
//! Whisper / `sherpa-onnx` servers. Combines external VAD turn boundaries (`PcmBytes` -> `Finish`)
//! with [`UtteranceSegmenter`] energy-aware soft/hard segmentation so continuous noisy speech is
//! split and transcribed incrementally in chronological order without waiting indefinitely for
//! `Finish`.
//! A failed response body read is a connection error for 2xx responses. For other responses,
//! the HTTP status still determines the error category even if the error body is incomplete.

use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::{mpsc, watch};
use tracing::{debug, warn};
use uuid::Uuid;

use crate::transport::wait_cancelled;
use crate::utterance_segmenter::{UtteranceSegmenter, UtteranceSegmenterConfig};
use crate::{
    SpeechError, SpeechToTextProvider, SttAudioInput, SttEvent, SttProviderEvent, SttTokenUsage,
};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Bounded FIFO queue between PCM ingestion and sequential HTTP uploads so audio capture never
/// stalls during local ASR inference while preserving strict sentence ordering.
const SEGMENT_QUEUE_CAPACITY: usize = 4;

/// Configuration for [`OpenAiAudioHttpProvider`].
#[derive(Debug, Clone, PartialEq)]
pub struct OpenAiAudioHttpConfig {
    /// Concrete `/audio/transcriptions` endpoint URL.
    pub endpoint_url: String,
    /// Bearer API key (required for cloud/relay endpoints; may be blank when `allow_empty_api_key` is set).
    pub api_key: String,
    /// Permit blank API keys (used by the local loopback gateway).
    pub allow_empty_api_key: bool,
    /// Wire model ID (e.g. `"whisper-1"`, `"whisper-large-v3-turbo"`).
    pub model_name: String,
    /// Optional ISO-639-1 language hint (only sent when a single hint is configured).
    pub language_hint: Option<String>,
    /// Energy-aware soft/hard utterance segmentation policy for continuous PCM streams.
    pub segmenter: UtteranceSegmenterConfig,
}

/// Utterance-based HTTP ASR adapter implementing [`SpeechToTextProvider`].
pub struct OpenAiAudioHttpProvider {
    cfg: OpenAiAudioHttpConfig,
    client: Result<reqwest::Client, String>,
}

impl OpenAiAudioHttpProvider {
    /// Create a new OpenAI-compatible HTTP transcription provider.
    pub fn new(cfg: OpenAiAudioHttpConfig) -> Self {
        let client = crate::proxy::build_http_client_for_url(&cfg.endpoint_url, REQUEST_TIMEOUT)
            .map_err(|e| format!("HTTP client build failed: {e}"));
        Self { cfg, client }
    }
}

/// Wrap raw 16-bit signed Little-Endian PCM bytes into a standard 44-byte RIFF/WAVE file.
pub fn pcm16_to_wav(pcm_bytes: &[u8], sample_rate: u32, channels: u16) -> Vec<u8> {
    let bits_per_sample: u16 = 16;
    let byte_rate = sample_rate
        .saturating_mul(u32::from(channels))
        .saturating_mul(u32::from(bits_per_sample / 8));
    let block_align = channels.saturating_mul(bits_per_sample / 8);
    let data_len = u32::try_from(pcm_bytes.len()).unwrap_or(u32::MAX);
    let riff_size = data_len.saturating_add(36);

    let mut out = Vec::with_capacity(44 + pcm_bytes.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // PCM fmt chunk size
    out.extend_from_slice(&1u16.to_le_bytes()); // AudioFormat = 1 (PCM)
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits_per_sample.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(pcm_bytes);
    out
}

/// Build an RFC 7578 `multipart/form-data` payload for `POST /audio/transcriptions`.
pub fn build_multipart_transcription_body(
    boundary: &str,
    wav_bytes: &[u8],
    model: &str,
    language_hint: Option<&str>,
) -> Vec<u8> {
    let mut body = Vec::with_capacity(wav_bytes.len() + 512);

    // Part 1: model
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(b"Content-Disposition: form-data; name=\"model\"\r\n\r\n");
    body.extend_from_slice(model.as_bytes());
    body.extend_from_slice(b"\r\n");

    // Part 2: response_format = json
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(b"Content-Disposition: form-data; name=\"response_format\"\r\n\r\n");
    body.extend_from_slice(b"json\r\n");

    // Optional Part 3: language
    if let Some(lang) = language_hint.map(str::trim).filter(|s| !s.is_empty()) {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(b"Content-Disposition: form-data; name=\"language\"\r\n\r\n");
        body.extend_from_slice(lang.as_bytes());
        body.extend_from_slice(b"\r\n");
    }

    // Final Part: audio WAV file
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        b"Content-Disposition: form-data; name=\"file\"; filename=\"utterance.wav\"\r\n",
    );
    body.extend_from_slice(b"Content-Type: audio/wav\r\n\r\n");
    body.extend_from_slice(wav_bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

/// Parse transcript text and optional token usage from `/audio/transcriptions` response body.
pub fn parse_transcription_response(body: &str) -> Result<(String, Option<SttTokenUsage>), SpeechError> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return Ok((String::new(), None));
    }
    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        // Some third-party relays wrap API errors in HTTP 200 `{"error": {...}}` payloads.
        if let Some(err_obj) = val.get("error") {
            if !err_obj.is_null() {
                let code = err_obj
                    .get("code")
                    .or_else(|| err_obj.get("type"))
                    .and_then(Value::as_str)
                    .unwrap_or("API_ERROR")
                    .to_string();
                let message = err_obj
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| err_obj.to_string());
                return Err(SpeechError::TaskFailed { code, message });
            }
        }
        let text = val
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let usage = val.get("usage").and_then(Value::as_object).and_then(|u| {
            let input_tokens = u
                .get("input_tokens")
                .or_else(|| u.get("prompt_tokens"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let output_tokens = u
                .get("output_tokens")
                .or_else(|| u.get("completion_tokens"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if input_tokens > 0 || output_tokens > 0 {
                return Some(SttTokenUsage {
                    input_tokens,
                    output_tokens,
                });
            }
            let total = u.get("total_tokens").and_then(Value::as_u64).unwrap_or(0);
            (total > 0).then_some(SttTokenUsage {
                input_tokens: total,
                output_tokens: 0,
            })
        });
        return Ok((text, usage));
    }
    // Some lightweight relays return plain text directly.
    Ok((trimmed.to_string(), None))
}

/// Upload a single 16 kHz mono PCM16 utterance to `/audio/transcriptions` and emit its usage and
/// final transcript events.
async fn transcribe_segment(
    client: &reqwest::Client,
    cfg: &OpenAiAudioHttpConfig,
    pcm: &[u8],
    event_tx: &mpsc::Sender<SttProviderEvent>,
    cancel: &mut watch::Receiver<bool>,
) -> Result<(), SpeechError> {
    if *cancel.borrow() {
        return Err(SpeechError::Cancelled);
    }

    let wav = pcm16_to_wav(pcm, cfg.segmenter.sample_rate_hz.clamp(8_000, 192_000), 1);
    let boundary = format!("----VrcMuteHelper{}", Uuid::new_v4().simple());
    let body = build_multipart_transcription_body(
        &boundary,
        &wav,
        cfg.model_name.trim(),
        cfg.language_hint.as_deref(),
    );
    let content_type = format!("multipart/form-data; boundary={boundary}");

    debug!(
        endpoint = %cfg.endpoint_url,
        model = %cfg.model_name,
        pcm_bytes = pcm.len(),
        "Uploading utterance WAV to OpenAI-compatible Audio HTTP endpoint"
    );

    let mut req = client
        .post(cfg.endpoint_url.trim())
        .header(reqwest::header::CONTENT_TYPE, content_type);
    if !cfg.api_key.trim().is_empty() {
        req = req.bearer_auth(cfg.api_key.trim());
    }
    let send_fut = req.body(body).send();

    let resp = tokio::select! {
        biased;
        _ = wait_cancelled(cancel) => {
            return Err(SpeechError::Cancelled);
        }
        res = send_fut => {
            match res {
                Ok(r) => r,
                Err(e) => {
                    let err = SpeechError::Connection(format!("ASR HTTP request failed: {e}"));
                    let _ = event_tx.send(SttProviderEvent::Error(err.clone())).await;
                    return Err(err);
                }
            }
        }
    };

    let status = resp.status();
    let body_result = tokio::select! {
        biased;
        _ = wait_cancelled(cancel) => {
            return Err(SpeechError::Cancelled);
        }
        res = resp.text() => res,
    };
    let text_body = match body_result {
        Ok(text) => text,
        Err(e) => {
            let detail = format!("ASR HTTP response body read failed: {e}");
            if status.is_success() {
                let err = SpeechError::Connection(detail);
                warn!(%status, %err, "OpenAI Audio HTTP transcription failed");
                let _ = event_tx.send(SttProviderEvent::Error(err.clone())).await;
                return Err(err);
            }
            // Preserve the status-based classification below, using the read error as detail.
            detail
        }
    };

    if !status.is_success() {
        let err = if status.as_u16() == 401 || status.as_u16() == 403 {
            SpeechError::AuthFailed {
                code: status.as_u16().to_string(),
                message: text_body,
            }
        } else if status.as_u16() == 400 || status.as_u16() == 404 || status.as_u16() == 422 {
            SpeechError::TaskFailed {
                code: format!("InvalidParameter_{}", status.as_u16()),
                message: text_body,
            }
        } else {
            SpeechError::Connection(format!("HTTP {}: {}", status.as_u16(), text_body))
        };
        warn!(%err, "OpenAI Audio HTTP transcription failed");
        let _ = event_tx.send(SttProviderEvent::Error(err.clone())).await;
        return Err(err);
    }

    let (transcript, usage) = match parse_transcription_response(&text_body) {
        Ok(parsed) => parsed,
        Err(err) => {
            warn!(%err, "OpenAI Audio HTTP returned error payload");
            let _ = event_tx.send(SttProviderEvent::Error(err.clone())).await;
            return Err(err);
        }
    };
    if let Some(u) = usage {
        if !u.is_empty() {
            let _ = event_tx.send(SttProviderEvent::TokenUsageDelta(u)).await;
        }
    }
    if !transcript.is_empty() {
        let _ = event_tx
            .send(SttProviderEvent::Transcript(SttEvent {
                sentence_id: Uuid::new_v4().simple().to_string(),
                text: transcript,
                is_final: true,
            }))
            .await;
    }
    Ok(())
}

/// Convert a background upload worker `JoinHandle` result into a `SpeechError`, emitting
/// `SttProviderEvent::Error` on unexpected task panics so all callers observe a terminal event.
async fn resolve_worker_join(
    res: Result<Result<(), SpeechError>, tokio::task::JoinError>,
    event_tx: &mpsc::Sender<SttProviderEvent>,
) -> Result<(), SpeechError> {
    match res {
        Ok(r) => r,
        Err(e) => {
            let err = SpeechError::Connection(format!("ASR upload worker panicked: {e}"));
            let _ = event_tx.send(SttProviderEvent::Error(err.clone())).await;
            Err(err)
        }
    }
}

#[async_trait]
impl SpeechToTextProvider for OpenAiAudioHttpProvider {
    async fn run_session(
        &self,
        mut audio_rx: mpsc::Receiver<SttAudioInput>,
        event_tx: mpsc::Sender<SttProviderEvent>,
        mut cancel: watch::Receiver<bool>,
    ) -> Result<(), SpeechError> {
        if !self.cfg.allow_empty_api_key && self.cfg.api_key.trim().is_empty() {
            let err = SpeechError::MissingApiKey;
            let _ = event_tx.send(SttProviderEvent::Error(err.clone())).await;
            return Err(err);
        }
        if self.cfg.endpoint_url.trim().is_empty() || self.cfg.model_name.trim().is_empty() {
            let err = SpeechError::InvalidConfig(
                "OpenAI Audio HTTP endpoint or model name is empty".to_string(),
            );
            let _ = event_tx.send(SttProviderEvent::Error(err.clone())).await;
            return Err(err);
        }
        let client = match &self.client {
            Ok(c) => c.clone(),
            Err(msg) => {
                let err = SpeechError::InvalidConfig(msg.clone());
                let _ = event_tx.send(SttProviderEvent::Error(err.clone())).await;
                return Err(err);
            }
        };

        let _ = event_tx.send(SttProviderEvent::Connected).await;

        let (seg_tx, mut seg_rx) = mpsc::channel::<Vec<u8>>(SEGMENT_QUEUE_CAPACITY);
        let worker_cfg = self.cfg.clone();
        let worker_event_tx = event_tx.clone();
        let mut worker_cancel = cancel.clone();
        let mut worker = tokio::spawn(async move {
            while let Some(pcm) = seg_rx.recv().await {
                transcribe_segment(&client, &worker_cfg, &pcm, &worker_event_tx, &mut worker_cancel)
                    .await?;
            }
            Ok::<(), SpeechError>(())
        });

        let mut segmenter = UtteranceSegmenter::new(self.cfg.segmenter);
        let mut worker_done: Option<Result<(), SpeechError>> = None;

        'ingest: loop {
            tokio::select! {
                biased;
                _ = wait_cancelled(&mut cancel) => {
                    worker.abort();
                    return Err(SpeechError::Cancelled);
                }
                res = &mut worker => {
                    worker_done = Some(resolve_worker_join(res, &event_tx).await);
                    break 'ingest;
                }
                maybe_input = audio_rx.recv() => {
                    match maybe_input {
                        Some(SttAudioInput::PcmBytes(chunk)) => {
                            for seg in segmenter.push_pcm(&chunk) {
                                tokio::select! {
                                    biased;
                                    _ = wait_cancelled(&mut cancel) => {
                                        worker.abort();
                                        return Err(SpeechError::Cancelled);
                                    }
                                    res = &mut worker => {
                                        worker_done = Some(resolve_worker_join(res, &event_tx).await);
                                        break 'ingest;
                                    }
                                    send_res = seg_tx.send(seg) => {
                                        if send_res.is_err() {
                                            break 'ingest;
                                        }
                                    }
                                }
                            }
                        }
                        Some(SttAudioInput::Finish) | None => break 'ingest,
                    }
                }
            }
        }

        if worker_done.is_none() {
            if *cancel.borrow() {
                worker.abort();
                return Err(SpeechError::Cancelled);
            }
            if let Some(tail) = segmenter.finish() {
                tokio::select! {
                    biased;
                    _ = wait_cancelled(&mut cancel) => {
                        worker.abort();
                        return Err(SpeechError::Cancelled);
                    }
                    res = &mut worker => {
                        worker_done = Some(resolve_worker_join(res, &event_tx).await);
                    }
                    _ = seg_tx.send(tail) => {}
                }
            }
        }

        drop(seg_tx);

        let result = match worker_done {
            Some(res) => res,
            None => tokio::select! {
                biased;
                _ = wait_cancelled(&mut cancel) => {
                    worker.abort();
                    return Err(SpeechError::Cancelled);
                }
                res = &mut worker => resolve_worker_join(res, &event_tx).await,
            },
        };

        result?;
        let _ = event_tx.send(SttProviderEvent::Finished).await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcm16_to_wav_writes_valid_riff_header_and_payload() {
        let pcm = vec![1u8, 2, 3, 4, 5, 6];
        let wav = pcm16_to_wav(&pcm, 16_000, 1);
        assert_eq!(wav.len(), 44 + 6);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(wav[4..8].try_into().unwrap()), 42);
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[12..16], b"fmt ");
        assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 16_000);
        assert_eq!(u32::from_le_bytes(wav[28..32].try_into().unwrap()), 32_000);
        assert_eq!(&wav[36..40], b"data");
        assert_eq!(u32::from_le_bytes(wav[40..44].try_into().unwrap()), 6);
        assert_eq!(&wav[44..], &pcm[..]);
    }

    #[test]
    fn multipart_body_contains_model_format_optional_language_and_wav() {
        let body = build_multipart_transcription_body("BOUND", b"WAVDATA", "whisper-1", Some("zh"));
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("--BOUND\r\n"));
        assert!(text.contains("name=\"model\"\r\n\r\nwhisper-1\r\n"));
        assert!(text.contains("name=\"response_format\"\r\n\r\njson\r\n"));
        assert!(text.contains("name=\"language\"\r\n\r\nzh\r\n"));
        assert!(text.contains("filename=\"utterance.wav\""));
        assert!(text.contains("WAVDATA\r\n--BOUND--\r\n"));
    }

    #[test]
    fn parse_transcription_response_handles_json_usage_and_plain_text() {
        let (text, usage) = parse_transcription_response(
            r#"{"text":" 你好世界 ","usage":{"input_tokens":120,"output_tokens":15}}"#,
        )
        .unwrap();
        assert_eq!(text, "你好世界");
        assert_eq!(
            usage,
            Some(SttTokenUsage {
                input_tokens: 120,
                output_tokens: 15
            })
        );

        let (plain, usage2) = parse_transcription_response("hello world").unwrap();
        assert_eq!(plain, "hello world");
        assert_eq!(usage2, None);

        let (empty, usage3) = parse_transcription_response("   ").unwrap();
        assert!(empty.is_empty());
        assert_eq!(usage3, None);

        let err = parse_transcription_response(
            r#"{"error":{"code":"invalid_api_key","message":"bad key"}}"#,
        )
        .unwrap_err();
        assert!(matches!(err, SpeechError::TaskFailed { .. }));
        assert!(err.is_fatal());
    }

    #[tokio::test]
    async fn missing_api_key_emits_error_and_returns_err() {
        let provider = OpenAiAudioHttpProvider::new(OpenAiAudioHttpConfig {
            endpoint_url: "https://api.example.com/v1/audio/transcriptions".into(),
            api_key: String::new(),
            allow_empty_api_key: false,
            model_name: "whisper-1".into(),
            language_hint: None,
            segmenter: UtteranceSegmenterConfig::default(),
        });
        let (_audio_tx, audio_rx) = mpsc::channel(4);
        let (event_tx, mut event_rx) = mpsc::channel(4);
        let (_cancel_tx, cancel_rx) = watch::channel(false);

        let res = provider.run_session(audio_rx, event_tx, cancel_rx).await;
        assert!(matches!(res, Err(SpeechError::MissingApiKey)));
        assert!(matches!(
            event_rx.recv().await,
            Some(SttProviderEvent::Error(SpeechError::MissingApiKey))
        ));
    }

    #[tokio::test]
    async fn truncated_response_reports_error_and_preserves_http_status() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        for status in ["200 OK", "401 Unauthorized", "422 Unprocessable Entity"] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (socket, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(socket);
                // Drain the upload so the disconnect occurs during the response, not the request.
                let mut length = None;
                loop {
                    let mut line = String::new();
                    assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':') {
                        if name.eq_ignore_ascii_case("content-length") {
                            length = Some(value.trim().parse::<usize>().unwrap());
                        }
                    }
                }
                let mut upload = vec![0; length.unwrap()];
                stream.read_exact(&mut upload).await.unwrap();
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: 120\r\nConnection: close\r\n\r\n{{\"text\":"
                );
                stream.write_all(response.as_bytes()).await.unwrap();
                stream.shutdown().await.unwrap();
            });

            let provider = OpenAiAudioHttpProvider::new(OpenAiAudioHttpConfig {
                endpoint_url: format!("http://{addr}/audio/transcriptions"),
                api_key: "sk-test".into(),
                allow_empty_api_key: false,
                model_name: "whisper-1".into(),
                language_hint: None,
                segmenter: UtteranceSegmenterConfig::default(),
            });
            let (audio_tx, audio_rx) = mpsc::channel(1);
            let (event_tx, mut events) = mpsc::channel(4);
            let (_cancel_tx, cancel_rx) = watch::channel(false);
            audio_tx
                .send(SttAudioInput::PcmBytes(vec![0; 3200]))
                .await
                .unwrap();
            drop(audio_tx);

            let result = provider.run_session(audio_rx, event_tx, cancel_rx).await;
            server.await.unwrap();
            let err = result.unwrap_err();
            match (&err, status) {
                (SpeechError::Connection(_), "200 OK") => {}
                (SpeechError::AuthFailed { code, .. }, "401 Unauthorized") => {
                    assert_eq!(code, "401");
                }
                (SpeechError::TaskFailed { code, .. }, "422 Unprocessable Entity") => {
                    assert_eq!(code, "InvalidParameter_422");
                }
                _ => panic!("unexpected error for {status}: {err:?}"),
            }
            assert!(matches!(
                events.recv().await,
                Some(SttProviderEvent::Connected)
            ));
            assert!(matches!(
                events.recv().await,
                Some(SttProviderEvent::Error(e)) if e.to_string() == err.to_string()
            ));
            assert!(events.recv().await.is_none(), "unexpected event after error");
        }
    }

    #[tokio::test]
    async fn ultra_short_audio_finishes_cleanly_without_network_call() {
        let provider = OpenAiAudioHttpProvider::new(OpenAiAudioHttpConfig {
            endpoint_url: "http://127.0.0.1:9/audio/transcriptions".into(),
            api_key: "sk-test".into(),
            allow_empty_api_key: false,
            model_name: "whisper-1".into(),
            language_hint: None,
            segmenter: UtteranceSegmenterConfig::default(),
        });
        let (audio_tx, audio_rx) = mpsc::channel(4);
        let (event_tx, mut event_rx) = mpsc::channel(4);
        let (_cancel_tx, cancel_rx) = watch::channel(false);

        audio_tx.send(SttAudioInput::PcmBytes(vec![0u8; 320])).await.unwrap();
        audio_tx.send(SttAudioInput::Finish).await.unwrap();
        drop(audio_tx);

        let res = provider.run_session(audio_rx, event_tx, cancel_rx).await;
        assert!(res.is_ok());
        assert!(matches!(event_rx.recv().await, Some(SttProviderEvent::Connected)));
        assert!(matches!(event_rx.recv().await, Some(SttProviderEvent::Finished)));
    }

    #[tokio::test]
    async fn continuous_stream_emits_multiple_ordered_transcripts_via_soft_cut() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for idx in 1..=2 {
                let (socket, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(socket);
                let mut length = None;
                loop {
                    let mut line = String::new();
                    assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':') {
                        if name.eq_ignore_ascii_case("content-length") {
                            length = Some(value.trim().parse::<usize>().unwrap());
                        }
                    }
                }
                let mut upload = vec![0u8; length.unwrap()];
                stream.read_exact(&mut upload).await.unwrap();
                let body = format!(r#"{{"text":"segment {idx}"}}"#);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(resp.as_bytes()).await.unwrap();
                stream.shutdown().await.unwrap();
            }
        });

        let seg_cfg = UtteranceSegmenterConfig {
            soft_cut_ms: 200,
            hard_cut_ms: 600,
            dip_hold_ms: 60,
            ..UtteranceSegmenterConfig::translate_preset()
        };
        let provider = OpenAiAudioHttpProvider::new(OpenAiAudioHttpConfig {
            endpoint_url: format!("http://{addr}/audio/transcriptions"),
            api_key: String::new(),
            allow_empty_api_key: true,
            model_name: "local-test".into(),
            language_hint: None,
            segmenter: seg_cfg,
        });

        let (audio_tx, audio_rx) = mpsc::channel(8);
        let (event_tx, mut event_rx) = mpsc::channel(8);
        let (_cancel_tx, cancel_rx) = watch::channel(false);

        let loud_200ms: Vec<u8> = std::iter::repeat_n(10_000i16.to_le_bytes(), 3_200)
            .flatten()
            .collect();
        let dip_80ms: Vec<u8> = std::iter::repeat_n(1_000i16.to_le_bytes(), 1_280)
            .flatten()
            .collect();

        let session = tokio::spawn(async move {
            provider.run_session(audio_rx, event_tx, cancel_rx).await
        });

        // First segment triggers soft cut without Finish.
        audio_tx.send(SttAudioInput::PcmBytes(loud_200ms.clone())).await.unwrap();
        audio_tx.send(SttAudioInput::PcmBytes(dip_80ms)).await.unwrap();
        // Second segment flushes on Finish.
        audio_tx.send(SttAudioInput::PcmBytes(loud_200ms)).await.unwrap();
        audio_tx.send(SttAudioInput::Finish).await.unwrap();
        drop(audio_tx);

        assert!(matches!(event_rx.recv().await, Some(SttProviderEvent::Connected)));
        let t1 = match event_rx.recv().await {
            Some(SttProviderEvent::Transcript(e)) => e,
            other => panic!("expected first transcript, got {other:?}"),
        };
        let t2 = match event_rx.recv().await {
            Some(SttProviderEvent::Transcript(e)) => e,
            other => panic!("expected second transcript, got {other:?}"),
        };
        assert_eq!(t1.text, "segment 1");
        assert_eq!(t2.text, "segment 2");
        assert!(t1.is_final && t2.is_final);
        assert_ne!(t1.sentence_id, t2.sentence_id);
        assert!(matches!(event_rx.recv().await, Some(SttProviderEvent::Finished)));

        session.await.unwrap().unwrap();
        server.await.unwrap();
    }
}
