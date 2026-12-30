//! OpenAI-compatible HTTP `/audio/transcriptions` speech-to-text provider.
//!
//! Works with OpenAI, Groq, OneAPI/NewAPI third-party relays, and local OpenAI-compatible
//! Whisper / `sherpa-onnx` servers. Combines external VAD turn boundaries (`PcmBytes` -> `Finish`)
//! with [`UtteranceSegmenter`] energy-aware soft/hard segmentation so continuous noisy speech is
//! split and transcribed incrementally in chronological order without waiting indefinitely for
//! `Finish`.
//! A failed response body read is a connection error for 2xx responses. For other responses,
//! the HTTP status still determines the error category even if the error body is incomplete.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::{mpsc, watch};
use tracing::{debug, warn};
use uuid::Uuid;

use crate::pseudo_streaming::{PartialOutcome, PseudoStreamingConfig, PseudoStreamingScheduler};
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
    /// Optional single-flight pseudo-streaming configuration (enabled only for local offline ASR).
    /// Must remain `None` for cloud HTTP endpoints to avoid multiplying billed API requests.
    pub pseudo_streaming: Option<PseudoStreamingConfig>,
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

struct FinalJob {
    sentence_id: String,
    pcm: Vec<u8>,
}

struct PartialJob {
    segment_gen: u64,
    sentence_id: String,
    pcm: Vec<u8>,
    cancel_rx: watch::Receiver<bool>,
}

struct PartialDone {
    segment_gen: u64,
    elapsed: Duration,
    outcome: PartialOutcome,
}

/// Wait until either the session cancel signal or the per-partial preemption signal fires.
async fn wait_cancelled_or_preempted(
    cancel: &mut watch::Receiver<bool>,
    preempt: &mut watch::Receiver<bool>,
) {
    if *cancel.borrow() || *preempt.borrow() {
        return;
    }
    tokio::select! {
        biased;
        _ = wait_cancelled(cancel) => {}
        _ = wait_cancelled(preempt) => {}
    }
}

/// Upload a single 16 kHz mono PCM16 buffer to `/audio/transcriptions` and return parsed text and
/// optional usage without emitting session events directly.
///
/// When `preempt` is `Some`, the request is also aborted promptly if a segment cut or `Finish`
/// preempts this partial preview.
async fn request_transcription_text(
    client: &reqwest::Client,
    cfg: &OpenAiAudioHttpConfig,
    pcm: &[u8],
    cancel: &mut watch::Receiver<bool>,
    mut preempt: Option<&mut watch::Receiver<bool>>,
) -> Result<(String, Option<SttTokenUsage>), SpeechError> {
    if *cancel.borrow() || preempt.as_deref().is_some_and(|p| *p.borrow()) {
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
        is_partial = preempt.is_some(),
        "Uploading utterance WAV to OpenAI-compatible Audio HTTP endpoint"
    );

    let mut req = client
        .post(cfg.endpoint_url.trim())
        .header(reqwest::header::CONTENT_TYPE, content_type);
    if !cfg.api_key.trim().is_empty() {
        req = req.bearer_auth(cfg.api_key.trim());
    }
    let send_fut = req.body(body).send();

    let resp = match preempt.as_deref_mut() {
        Some(p) => tokio::select! {
            biased;
            _ = wait_cancelled_or_preempted(cancel, p) => return Err(SpeechError::Cancelled),
            res = send_fut => res.map_err(|e| SpeechError::Connection(format!("ASR HTTP request failed: {e}")))?,
        },
        None => tokio::select! {
            biased;
            _ = wait_cancelled(cancel) => return Err(SpeechError::Cancelled),
            res = send_fut => res.map_err(|e| SpeechError::Connection(format!("ASR HTTP request failed: {e}")))?,
        },
    };

    let status = resp.status();
    let body_result = match preempt.as_deref_mut() {
        Some(p) => tokio::select! {
            biased;
            _ = wait_cancelled_or_preempted(cancel, p) => return Err(SpeechError::Cancelled),
            res = resp.text() => res,
        },
        None => tokio::select! {
            biased;
            _ = wait_cancelled(cancel) => return Err(SpeechError::Cancelled),
            res = resp.text() => res,
        },
    };
    let text_body = match body_result {
        Ok(text) => text,
        Err(e) => {
            let detail = format!("ASR HTTP response body read failed: {e}");
            if status.is_success() {
                return Err(SpeechError::Connection(detail));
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
        return Err(err);
    }

    parse_transcription_response(&text_body)
}

async fn process_final_job(
    client: &reqwest::Client,
    cfg: &OpenAiAudioHttpConfig,
    job: FinalJob,
    emitted_partials: &mut HashSet<String>,
    event_tx: &mpsc::Sender<SttProviderEvent>,
    cancel: &mut watch::Receiver<bool>,
) -> Result<(), SpeechError> {
    let had_partial = emitted_partials.remove(&job.sentence_id);
    // An empty Final sentinel arrives on Finish when the trailing audio was too short or
    // discarded as post-soft-cut hangover; retract any earlier partial without hitting the network.
    if job.pcm.is_empty() {
        if had_partial {
            let _ = event_tx
                .send(SttProviderEvent::Transcript(SttEvent {
                    sentence_id: job.sentence_id,
                    text: String::new(),
                    is_final: true,
                }))
                .await;
        }
        return Ok(());
    }

    let (transcript, usage) = match request_transcription_text(client, cfg, &job.pcm, cancel, None).await {
        Ok(parsed) => parsed,
        Err(SpeechError::Cancelled) => return Err(SpeechError::Cancelled),
        Err(err) => {
            warn!(%err, "OpenAI Audio HTTP transcription failed");
            let _ = event_tx.send(SttProviderEvent::Error(err.clone())).await;
            return Err(err);
        }
    };

    if let Some(u) = usage {
        if !u.is_empty() {
            let _ = event_tx.send(SttProviderEvent::TokenUsageDelta(u)).await;
        }
    }
    if !transcript.is_empty() || had_partial {
        let _ = event_tx
            .send(SttProviderEvent::Transcript(SttEvent {
                sentence_id: job.sentence_id,
                text: transcript,
                is_final: true,
            }))
            .await;
    }
    Ok(())
}

async fn process_partial_job(
    client: &reqwest::Client,
    cfg: &OpenAiAudioHttpConfig,
    mut job: PartialJob,
    active_gen: &AtomicU64,
    pending_finals: &AtomicUsize,
    emitted_partials: &mut HashSet<String>,
    event_tx: &mpsc::Sender<SttProviderEvent>,
    cancel: &mut watch::Receiver<bool>,
    partial_done_tx: &mpsc::UnboundedSender<PartialDone>,
) {
    let stale_before_start = *cancel.borrow()
        || *job.cancel_rx.borrow()
        || active_gen.load(Ordering::Acquire) != job.segment_gen
        || pending_finals.load(Ordering::Acquire) > 0;
    if stale_before_start {
        let _ = partial_done_tx.send(PartialDone {
            segment_gen: job.segment_gen,
            elapsed: Duration::ZERO,
            outcome: PartialOutcome::Cancelled,
        });
        return;
    }

    let started_at = Instant::now();
    let result =
        request_transcription_text(client, cfg, &job.pcm, cancel, Some(&mut job.cancel_rx)).await;
    let elapsed = started_at.elapsed();

    let outcome = match result {
        Ok((transcript, _usage)) => {
            let stale_after = *cancel.borrow()
                || *job.cancel_rx.borrow()
                || active_gen.load(Ordering::Acquire) != job.segment_gen;
            if stale_after {
                PartialOutcome::Cancelled
            } else {
                if !transcript.is_empty() {
                    emitted_partials.insert(job.sentence_id.clone());
                    let _ = event_tx
                        .send(SttProviderEvent::Transcript(SttEvent {
                            sentence_id: job.sentence_id,
                            text: transcript,
                            is_final: false,
                        }))
                        .await;
                }
                PartialOutcome::Completed
            }
        }
        Err(SpeechError::Cancelled) => PartialOutcome::Cancelled,
        Err(err) => {
            warn!(
                %err,
                segment_gen = job.segment_gen,
                "Pseudo-streaming partial transcription failed; pausing partials for current segment"
            );
            PartialOutcome::Failed
        }
    };

    let _ = partial_done_tx.send(PartialDone {
        segment_gen: job.segment_gen,
        elapsed,
        outcome,
    });
}

/// Decrements `pending_finals` on drop so final-priority gating never gets stuck on early return.
struct PendingFinalGuard<'a>(&'a AtomicUsize);

impl Drop for PendingFinalGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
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

enum SendFinalOutcome {
    Sent,
    ChannelClosed,
    WorkerExited(Result<(), SpeechError>),
    Cancelled,
}

async fn send_final_job(
    final_tx: &mpsc::Sender<FinalJob>,
    pending_finals: &AtomicUsize,
    worker: &mut tokio::task::JoinHandle<Result<(), SpeechError>>,
    event_tx: &mpsc::Sender<SttProviderEvent>,
    cancel: &mut watch::Receiver<bool>,
    job: FinalJob,
) -> SendFinalOutcome {
    pending_finals.fetch_add(1, Ordering::AcqRel);
    tokio::select! {
        biased;
        _ = wait_cancelled(cancel) => {
            pending_finals.fetch_sub(1, Ordering::AcqRel);
            worker.abort();
            SendFinalOutcome::Cancelled
        }
        res = &mut *worker => {
            pending_finals.fetch_sub(1, Ordering::AcqRel);
            SendFinalOutcome::WorkerExited(resolve_worker_join(res, event_tx).await)
        }
        send_res = final_tx.send(job) => {
            if send_res.is_err() {
                pending_finals.fetch_sub(1, Ordering::AcqRel);
                SendFinalOutcome::ChannelClosed
            } else {
                SendFinalOutcome::Sent
            }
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

        let (final_tx, mut final_rx) = mpsc::channel::<FinalJob>(SEGMENT_QUEUE_CAPACITY);
        let (partial_tx, mut partial_rx) = mpsc::channel::<PartialJob>(1);
        let (partial_done_tx, mut partial_done_rx) = mpsc::unbounded_channel::<PartialDone>();

        let mut scheduler = self.cfg.pseudo_streaming.map(PseudoStreamingScheduler::new);
        let active_gen = Arc::new(AtomicU64::new(
            scheduler.as_ref().map_or(0, PseudoStreamingScheduler::segment_gen),
        ));
        let pending_finals = Arc::new(AtomicUsize::new(0));

        let worker_cfg = self.cfg.clone();
        let worker_event_tx = event_tx.clone();
        let mut worker_cancel = cancel.clone();
        let worker_active_gen = Arc::clone(&active_gen);
        let worker_pending_finals = Arc::clone(&pending_finals);
        let mut worker = tokio::spawn(async move {
            // Owned exclusively by the single worker task so empty-Final retraction never races.
            let mut emitted_partials: HashSet<String> = HashSet::new();
            let mut final_open = true;
            let mut partial_open = true;

            loop {
                // Finals always take strict priority over pending partial previews.
                if final_open {
                    match final_rx.try_recv() {
                        Ok(job) => {
                            let _guard = PendingFinalGuard(&worker_pending_finals);
                            process_final_job(
                                &client,
                                &worker_cfg,
                                job,
                                &mut emitted_partials,
                                &worker_event_tx,
                                &mut worker_cancel,
                            )
                            .await?;
                            continue;
                        }
                        Err(mpsc::error::TryRecvError::Disconnected) => {
                            final_open = false;
                        }
                        Err(mpsc::error::TryRecvError::Empty) => {}
                    }
                }

                if !final_open && !partial_open {
                    break;
                }

                tokio::select! {
                    biased;
                    maybe_final = final_rx.recv(), if final_open => {
                        match maybe_final {
                            Some(job) => {
                                let _guard = PendingFinalGuard(&worker_pending_finals);
                                process_final_job(
                                    &client,
                                    &worker_cfg,
                                    job,
                                    &mut emitted_partials,
                                    &worker_event_tx,
                                    &mut worker_cancel,
                                )
                                .await?;
                            }
                            None => final_open = false,
                        }
                    }
                    maybe_partial = partial_rx.recv(), if partial_open => {
                        match maybe_partial {
                            Some(job) => {
                                process_partial_job(
                                    &client,
                                    &worker_cfg,
                                    job,
                                    &worker_active_gen,
                                    &worker_pending_finals,
                                    &mut emitted_partials,
                                    &worker_event_tx,
                                    &mut worker_cancel,
                                    &partial_done_tx,
                                )
                                .await;
                            }
                            None => partial_open = false,
                        }
                    }
                }
            }
            Ok::<(), SpeechError>(())
        });

        let mut segmenter = UtteranceSegmenter::new(self.cfg.segmenter);
        let mut current_partial_cancel: Option<watch::Sender<bool>> = None;
        let mut worker_done: Option<Result<(), SpeechError>> = None;
        let pseudo_enabled = scheduler.is_some();

        'ingest: loop {
            tokio::select! {
                biased;
                _ = wait_cancelled(&mut cancel) => {
                    if let Some(tx) = current_partial_cancel.take() {
                        let _ = tx.send(true);
                    }
                    worker.abort();
                    return Err(SpeechError::Cancelled);
                }
                res = &mut worker => {
                    worker_done = Some(resolve_worker_join(res, &event_tx).await);
                    break 'ingest;
                }
                Some(done) = partial_done_rx.recv(), if pseudo_enabled => {
                    if let Some(sched) = scheduler.as_mut() {
                        sched.finish_partial(Instant::now(), done.segment_gen, done.elapsed, done.outcome);
                        if !sched.is_in_flight() {
                            current_partial_cancel = None;
                        }
                    }
                }
                maybe_input = audio_rx.recv() => {
                    match maybe_input {
                        Some(SttAudioInput::PcmBytes(chunk)) => {
                            for seg in segmenter.push_pcm(&chunk) {
                                let sentence_id = if let Some(sched) = scheduler.as_mut() {
                                    let (_old_gen, sid) = sched.advance_segment();
                                    active_gen.store(sched.segment_gen(), Ordering::Release);
                                    if let Some(tx) = current_partial_cancel.take() {
                                        let _ = tx.send(true);
                                    }
                                    sid
                                } else {
                                    Uuid::new_v4().simple().to_string()
                                };

                                match send_final_job(
                                    &final_tx,
                                    &pending_finals,
                                    &mut worker,
                                    &event_tx,
                                    &mut cancel,
                                    FinalJob { sentence_id, pcm: seg },
                                )
                                .await
                                {
                                    SendFinalOutcome::Cancelled => return Err(SpeechError::Cancelled),
                                    SendFinalOutcome::WorkerExited(res) => {
                                        worker_done = Some(res);
                                        break 'ingest;
                                    }
                                    // Keep worker_done as None so the tail await retrieves the real Err.
                                    SendFinalOutcome::ChannelClosed => break 'ingest,
                                    SendFinalOutcome::Sent => {}
                                }
                            }

                            // Drain any partial completions already ready before checking single-flight.
                            while let Ok(done) = partial_done_rx.try_recv() {
                                if let Some(sched) = scheduler.as_mut() {
                                    sched.finish_partial(
                                        Instant::now(),
                                        done.segment_gen,
                                        done.elapsed,
                                        done.outcome,
                                    );
                                    if !sched.is_in_flight() {
                                        current_partial_cancel = None;
                                    }
                                }
                            }

                            if let Some(sched) = scheduler.as_mut() {
                                let now = Instant::now();
                                if pending_finals.load(Ordering::Acquire) == 0
                                    && sched.can_dispatch_partial(now, segmenter.buffered_pcm())
                                {
                                    let pcm = segmenter.buffered_pcm().to_vec();
                                    let (p_cancel_tx, p_cancel_rx) = watch::channel(false);
                                    let segment_gen = sched.segment_gen();
                                    let sentence_id = sched.sentence_id().to_string();
                                    if partial_tx
                                        .try_send(PartialJob {
                                            segment_gen,
                                            sentence_id,
                                            pcm,
                                            cancel_rx: p_cancel_rx,
                                        })
                                        .is_ok()
                                    {
                                        let len = segmenter.buffered_pcm().len();
                                        sched.begin_partial(now, len);
                                        current_partial_cancel = Some(p_cancel_tx);
                                    }
                                }
                            }
                        }
                        Some(SttAudioInput::Finish) | None => break 'ingest,
                    }
                }
            }
        }

        drop(partial_tx);

        if worker_done.is_none() {
            if *cancel.borrow() {
                if let Some(tx) = current_partial_cancel.take() {
                    let _ = tx.send(true);
                }
                worker.abort();
                return Err(SpeechError::Cancelled);
            }
            let sentence_id = if let Some(sched) = scheduler.as_mut() {
                let (_old_gen, sid) = sched.advance_segment();
                active_gen.store(sched.segment_gen(), Ordering::Release);
                if let Some(tx) = current_partial_cancel.take() {
                    let _ = tx.send(true);
                }
                sid
            } else {
                Uuid::new_v4().simple().to_string()
            };

            let tail = segmenter.finish();
            let final_job = match tail {
                Some(pcm) => Some(FinalJob { sentence_id, pcm }),
                // In pseudo-streaming mode, send an empty sentinel so the worker can retract any
                // previously emitted partial without performing an HTTP call.
                None if pseudo_enabled => Some(FinalJob {
                    sentence_id,
                    pcm: Vec::new(),
                }),
                None => None,
            };

            if let Some(job) = final_job {
                match send_final_job(
                    &final_tx,
                    &pending_finals,
                    &mut worker,
                    &event_tx,
                    &mut cancel,
                    job,
                )
                .await
                {
                    SendFinalOutcome::Cancelled => return Err(SpeechError::Cancelled),
                    SendFinalOutcome::WorkerExited(res) => worker_done = Some(res),
                    // Keep worker_done as None so the tail await retrieves the worker's real Err.
                    SendFinalOutcome::ChannelClosed | SendFinalOutcome::Sent => {}
                }
            }
        }

        drop(final_tx);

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
            pseudo_streaming: None,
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
                pseudo_streaming: None,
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
            pseudo_streaming: None,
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
            pseudo_streaming: None,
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

    async fn read_http_upload_len(
        stream: &mut tokio::io::BufReader<tokio::net::TcpStream>,
    ) -> Option<usize> {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt};
        let mut length = None;
        loop {
            let mut line = String::new();
            let n = stream.read_line(&mut line).await.ok()?;
            if n == 0 {
                return None;
            }
            if line == "\r\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                if name.eq_ignore_ascii_case("content-length") {
                    length = Some(value.trim().parse::<usize>().ok()?);
                }
            }
        }
        let len = length?;
        let mut upload = vec![0u8; len];
        stream.read_exact(&mut upload).await.ok()?;
        Some(len)
    }

    async fn write_json_ok(
        stream: &mut tokio::io::BufReader<tokio::net::TcpStream>,
        text: &str,
    ) {
        use tokio::io::AsyncWriteExt;
        let body = serde_json::json!({ "text": text }).to_string();
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes()).await;
        let _ = stream.shutdown().await;
    }

    fn tone_pcm(ms: u64, amplitude: i16) -> Vec<u8> {
        let samples = ((16_000 * ms) / 1000) as usize;
        std::iter::repeat_n(amplitude.to_le_bytes(), samples)
            .flatten()
            .collect()
    }

    fn fast_ps_cfg() -> PseudoStreamingConfig {
        PseudoStreamingConfig {
            sample_rate_hz: 16_000,
            min_initial_ms: 200,
            base_interval_ms: 100,
            min_new_audio_ms: 60,
            duty_cycle_cooldown_multiplier: 0.5,
            max_interval_ms: 2_000,
            max_infer_ms: 1_500,
            max_partial_audio_ms: 8_000,
        }
    }

    #[tokio::test]
    async fn pseudo_streaming_emits_partial_then_final_with_same_sentence_id() {
        use tokio::io::BufReader;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut texts = vec!["你好", "你好世界"];
            for text in texts.drain(..) {
                let (socket, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(socket);
                assert!(read_http_upload_len(&mut stream).await.is_some());
                write_json_ok(&mut stream, text).await;
            }
        });

        let provider = OpenAiAudioHttpProvider::new(OpenAiAudioHttpConfig {
            endpoint_url: format!("http://{addr}/audio/transcriptions"),
            api_key: String::new(),
            allow_empty_api_key: true,
            model_name: "local-test".into(),
            language_hint: None,
            segmenter: UtteranceSegmenterConfig::speak_preset(),
            pseudo_streaming: Some(fast_ps_cfg()),
        });

        let (audio_tx, audio_rx) = mpsc::channel(8);
        let (event_tx, mut event_rx) = mpsc::channel(8);
        let (_cancel_tx, cancel_rx) = watch::channel(false);

        let session = tokio::spawn(async move {
            provider.run_session(audio_rx, event_tx, cancel_rx).await
        });

        assert!(matches!(event_rx.recv().await, Some(SttProviderEvent::Connected)));
        audio_tx.send(SttAudioInput::PcmBytes(tone_pcm(240, 8_000))).await.unwrap();
        let partial = match event_rx.recv().await {
            Some(SttProviderEvent::Transcript(e)) => e,
            other => panic!("expected partial transcript, got {other:?}"),
        };
        assert!(!partial.is_final);
        assert_eq!(partial.text, "你好");

        audio_tx.send(SttAudioInput::PcmBytes(tone_pcm(120, 8_000))).await.unwrap();
        audio_tx.send(SttAudioInput::Finish).await.unwrap();
        drop(audio_tx);

        let final_ev = match event_rx.recv().await {
            Some(SttProviderEvent::Transcript(e)) => e,
            other => panic!("expected final transcript, got {other:?}"),
        };
        assert!(final_ev.is_final);
        assert_eq!(final_ev.text, "你好世界");
        assert_eq!(final_ev.sentence_id, partial.sentence_id);
        assert!(matches!(event_rx.recv().await, Some(SttProviderEvent::Finished)));

        session.await.unwrap().unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn pseudo_streaming_soft_cut_separates_segments_and_prevents_stale_partial() {
        use tokio::io::BufReader;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for text in ["p1", "f1", "f2"] {
                let (socket, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(socket);
                assert!(read_http_upload_len(&mut stream).await.is_some());
                write_json_ok(&mut stream, text).await;
            }
        });

        let seg_cfg = UtteranceSegmenterConfig {
            soft_cut_ms: 400,
            hard_cut_ms: 1_000,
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
            pseudo_streaming: Some(fast_ps_cfg()),
        });

        let (audio_tx, audio_rx) = mpsc::channel(8);
        let (event_tx, mut event_rx) = mpsc::channel(8);
        let (_cancel_tx, cancel_rx) = watch::channel(false);

        let session = tokio::spawn(async move {
            provider.run_session(audio_rx, event_tx, cancel_rx).await
        });

        assert!(matches!(event_rx.recv().await, Some(SttProviderEvent::Connected)));
        // Segment 1 partial.
        audio_tx.send(SttAudioInput::PcmBytes(tone_pcm(240, 10_000))).await.unwrap();
        let p1 = match event_rx.recv().await {
            Some(SttProviderEvent::Transcript(e)) => e,
            other => panic!("expected p1, got {other:?}"),
        };
        assert!(!p1.is_final);
        assert_eq!(p1.text, "p1");

        // Trigger soft cut for segment 1 and start segment 2 (too short for a partial).
        audio_tx.send(SttAudioInput::PcmBytes(tone_pcm(180, 10_000))).await.unwrap();
        audio_tx.send(SttAudioInput::PcmBytes(tone_pcm(80, 1_000))).await.unwrap();
        let f1 = match event_rx.recv().await {
            Some(SttProviderEvent::Transcript(e)) => e,
            other => panic!("expected f1, got {other:?}"),
        };
        assert!(f1.is_final);
        assert_eq!(f1.text, "f1");
        assert_eq!(f1.sentence_id, p1.sentence_id);

        audio_tx.send(SttAudioInput::PcmBytes(tone_pcm(140, 10_000))).await.unwrap();
        audio_tx.send(SttAudioInput::Finish).await.unwrap();
        drop(audio_tx);

        let f2 = match event_rx.recv().await {
            Some(SttProviderEvent::Transcript(e)) => e,
            other => panic!("expected f2, got {other:?}"),
        };
        assert!(f2.is_final);
        assert_eq!(f2.text, "f2");
        assert_ne!(f2.sentence_id, f1.sentence_id);
        assert!(matches!(event_rx.recv().await, Some(SttProviderEvent::Finished)));

        session.await.unwrap().unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn pseudo_streaming_preempts_slow_inflight_partial_on_finish() {
        use tokio::io::BufReader;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (partial_started_tx, partial_started_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            // First request is the slow partial that will be preempted by Finish.
            let (sock1, _) = listener.accept().await.unwrap();
            let mut s1 = BufReader::new(sock1);
            assert!(read_http_upload_len(&mut s1).await.is_some());
            let _ = partial_started_tx.send(());
            tokio::time::sleep(Duration::from_millis(300)).await;
            write_json_ok(&mut s1, "stale-partial").await;

            // Second request is the Final utterance.
            let (sock2, _) = listener.accept().await.unwrap();
            let mut s2 = BufReader::new(sock2);
            assert!(read_http_upload_len(&mut s2).await.is_some());
            write_json_ok(&mut s2, "final-result").await;
        });

        let provider = OpenAiAudioHttpProvider::new(OpenAiAudioHttpConfig {
            endpoint_url: format!("http://{addr}/audio/transcriptions"),
            api_key: String::new(),
            allow_empty_api_key: true,
            model_name: "local-test".into(),
            language_hint: None,
            segmenter: UtteranceSegmenterConfig::speak_preset(),
            pseudo_streaming: Some(fast_ps_cfg()),
        });

        let (audio_tx, audio_rx) = mpsc::channel(8);
        let (event_tx, mut event_rx) = mpsc::channel(8);
        let (_cancel_tx, cancel_rx) = watch::channel(false);

        let session = tokio::spawn(async move {
            provider.run_session(audio_rx, event_tx, cancel_rx).await
        });

        assert!(matches!(event_rx.recv().await, Some(SttProviderEvent::Connected)));
        audio_tx.send(SttAudioInput::PcmBytes(tone_pcm(240, 8_000))).await.unwrap();
        // Wait until the slow partial HTTP upload is actually in flight on the server.
        partial_started_rx.await.unwrap();

        audio_tx.send(SttAudioInput::Finish).await.unwrap();
        drop(audio_tx);

        // Must never emit "stale-partial"; only the Final result arrives.
        let ev = match event_rx.recv().await {
            Some(SttProviderEvent::Transcript(e)) => e,
            other => panic!("expected final transcript, got {other:?}"),
        };
        assert!(ev.is_final);
        assert_eq!(ev.text, "final-result");
        assert!(matches!(event_rx.recv().await, Some(SttProviderEvent::Finished)));

        session.await.unwrap().unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn pseudo_streaming_retracts_partial_when_final_transcript_is_empty() {
        use tokio::io::BufReader;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for text in ["误识别噪音", ""] {
                let (socket, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(socket);
                assert!(read_http_upload_len(&mut stream).await.is_some());
                write_json_ok(&mut stream, text).await;
            }
        });

        let provider = OpenAiAudioHttpProvider::new(OpenAiAudioHttpConfig {
            endpoint_url: format!("http://{addr}/audio/transcriptions"),
            api_key: String::new(),
            allow_empty_api_key: true,
            model_name: "local-test".into(),
            language_hint: None,
            segmenter: UtteranceSegmenterConfig::speak_preset(),
            pseudo_streaming: Some(fast_ps_cfg()),
        });

        let (audio_tx, audio_rx) = mpsc::channel(8);
        let (event_tx, mut event_rx) = mpsc::channel(8);
        let (_cancel_tx, cancel_rx) = watch::channel(false);

        let session = tokio::spawn(async move {
            provider.run_session(audio_rx, event_tx, cancel_rx).await
        });

        assert!(matches!(event_rx.recv().await, Some(SttProviderEvent::Connected)));
        audio_tx.send(SttAudioInput::PcmBytes(tone_pcm(240, 8_000))).await.unwrap();
        let partial = match event_rx.recv().await {
            Some(SttProviderEvent::Transcript(e)) => e,
            other => panic!("expected partial transcript, got {other:?}"),
        };
        assert!(!partial.is_final);
        assert_eq!(partial.text, "误识别噪音");

        audio_tx.send(SttAudioInput::Finish).await.unwrap();
        drop(audio_tx);

        let retract = match event_rx.recv().await {
            Some(SttProviderEvent::Transcript(e)) => e,
            other => panic!("expected empty final retraction, got {other:?}"),
        };
        assert!(retract.is_final);
        assert_eq!(retract.text, "");
        assert_eq!(retract.sentence_id, partial.sentence_id);
        assert!(matches!(event_rx.recv().await, Some(SttProviderEvent::Finished)));

        session.await.unwrap().unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn pseudo_streaming_disabled_never_sends_partial_requests() {
        use std::sync::atomic::AtomicUsize;
        use tokio::io::BufReader;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let request_count = Arc::new(AtomicUsize::new(0));
        let req_count_bg = Arc::clone(&request_count);
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            req_count_bg.fetch_add(1, Ordering::AcqRel);
            let mut stream = BufReader::new(socket);
            assert!(read_http_upload_len(&mut stream).await.is_some());
            write_json_ok(&mut stream, "only-final").await;
        });

        let provider = OpenAiAudioHttpProvider::new(OpenAiAudioHttpConfig {
            endpoint_url: format!("http://{addr}/audio/transcriptions"),
            api_key: "sk-cloud".into(),
            allow_empty_api_key: false,
            model_name: "whisper-1".into(),
            language_hint: None,
            segmenter: UtteranceSegmenterConfig::speak_preset(),
            pseudo_streaming: None,
        });

        let (audio_tx, audio_rx) = mpsc::channel(8);
        let (event_tx, mut event_rx) = mpsc::channel(8);
        let (_cancel_tx, cancel_rx) = watch::channel(false);

        let session = tokio::spawn(async move {
            provider.run_session(audio_rx, event_tx, cancel_rx).await
        });

        assert!(matches!(event_rx.recv().await, Some(SttProviderEvent::Connected)));
        // Send plenty of speech and pause briefly: no partial request should ever be issued.
        audio_tx.send(SttAudioInput::PcmBytes(tone_pcm(1_500, 8_000))).await.unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(request_count.load(Ordering::Acquire), 0);

        audio_tx.send(SttAudioInput::Finish).await.unwrap();
        drop(audio_tx);

        let ev = match event_rx.recv().await {
            Some(SttProviderEvent::Transcript(e)) => e,
            other => panic!("expected final transcript, got {other:?}"),
        };
        assert!(ev.is_final);
        assert_eq!(ev.text, "only-final");
        assert!(matches!(event_rx.recv().await, Some(SttProviderEvent::Finished)));

        session.await.unwrap().unwrap();
        server.await.unwrap();
        assert_eq!(request_count.load(Ordering::Acquire), 1);
    }

    #[tokio::test]
    async fn worker_error_before_second_segment_send_propagates_err_without_finished() {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = tokio::io::BufReader::new(socket);
            assert!(read_http_upload_len(&mut stream).await.is_some());
            let body = r#"{"error":"boom"}"#;
            let resp = format!(
                "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.shutdown().await;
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
            pseudo_streaming: None,
        });

        let (audio_tx, audio_rx) = mpsc::channel(8);
        let (event_tx, mut event_rx) = mpsc::channel(8);
        let (_cancel_tx, cancel_rx) = watch::channel(false);

        let session = tokio::spawn(async move {
            provider.run_session(audio_rx, event_tx, cancel_rx).await
        });

        assert!(matches!(event_rx.recv().await, Some(SttProviderEvent::Connected)));
        // Segment 1 triggers HTTP 500 -> worker emits Error and exits, dropping final_rx.
        audio_tx.send(SttAudioInput::PcmBytes(tone_pcm(200, 10_000))).await.unwrap();
        audio_tx.send(SttAudioInput::PcmBytes(tone_pcm(80, 1_000))).await.unwrap();
        assert!(matches!(
            event_rx.recv().await,
            Some(SttProviderEvent::Error(SpeechError::Connection(_)))
        ));
        // Let the worker finish exiting before sending segment 2 so final_tx.send hits ChannelClosed.
        tokio::time::sleep(Duration::from_millis(30)).await;
        let _ = audio_tx.send(SttAudioInput::PcmBytes(tone_pcm(200, 10_000))).await;
        let _ = audio_tx.send(SttAudioInput::Finish).await;
        drop(audio_tx);

        let res = session.await.unwrap();
        assert!(matches!(res, Err(SpeechError::Connection(_))), "expected Err, got {res:?}");
        assert!(
            event_rx.recv().await.is_none(),
            "must never emit Finished after worker error"
        );
        server.await.unwrap();
    }
}
