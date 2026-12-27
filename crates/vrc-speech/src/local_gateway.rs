//! Lightweight loopback OpenAI-compatible HTTP gateway (`http://127.0.0.1:<port>/v1`) backed by
//! [`crate::LocalLlamaManager`].
//!
//! Exposes standard `/v1/models`, `/v1/chat/completions` (both SSE streaming and non-streaming),
//! and `/health` endpoints on `127.0.0.1` so both VRCMuteHelper's existing OpenAI-compatible
//! translator and any external local tool can call downloaded GGUF models with zero API keys,
//! while still enjoying lazy `llama-server` startup, automatic model switching, and idle unload.

use std::collections::HashSet;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::Handle as TokioHandle;
use tokio::sync::watch;
use tracing::{debug, info, warn};
use vrc_core::{builtin_local_models, find_local_model_spec, LocalModelsConfig, LocalRuntimeKind};

use crate::local_asr_runtime::{parse_wav_pcm16, LocalSherpaManager};
use crate::local_process::LocalRuntimeStatus;
use crate::local_runtime::LocalLlamaManager;
use crate::proxy::build_http_client_for_url;
use crate::transport::wait_cancelled;

/// Default preferred loopback port for the local OpenAI-compatible gateway.
/// Falls back to an OS-assigned ephemeral port if already occupied.
pub const DEFAULT_LOCAL_GATEWAY_PORT: u16 = 18432;

const MAX_REQUEST_HEADER_BYTES: usize = 32 * 1024;
const MAX_REQUEST_BODY_BYTES: usize = 16 * 1024 * 1024;
const REQUEST_READ_TIMEOUT: Duration = Duration::from_secs(15);
const FORWARD_TIMEOUT: Duration = Duration::from_secs(120);

/// Handle to the running in-process loopback OpenAI-compatible HTTP gateway.
#[derive(Clone)]
pub struct LocalGateway {
    base_url: String,
    port: u16,
    llama: Arc<LocalLlamaManager>,
    sherpa: Arc<LocalSherpaManager>,
    config: Arc<RwLock<LocalModelsConfig>>,
    shutdown_tx: Arc<watch::Sender<bool>>,
}

impl LocalGateway {
    /// Start the loopback HTTP gateway on `tokio_handle`, preferring
    /// [`DEFAULT_LOCAL_GATEWAY_PORT`] and falling back to an ephemeral port if occupied.
    pub fn start(
        tokio_handle: &TokioHandle,
        initial_cfg: LocalModelsConfig,
    ) -> std::io::Result<Self> {
        let std_listener = std::net::TcpListener::bind(("127.0.0.1", DEFAULT_LOCAL_GATEWAY_PORT))
            .or_else(|_| std::net::TcpListener::bind(("127.0.0.1", 0)))?;
        std_listener.set_nonblocking(true)?;
        let port = std_listener.local_addr()?.port();
        let base_url = format!("http://127.0.0.1:{port}/v1");

        let llama = Arc::new(LocalLlamaManager::new());
        let sherpa = Arc::new(LocalSherpaManager::new());
        let config = Arc::new(RwLock::new(initial_cfg));
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let llama_bg = Arc::clone(&llama);
        let sherpa_bg = Arc::clone(&sherpa);
        let config_bg = Arc::clone(&config);
        tokio_handle.spawn(async move {
            let listener = match TcpListener::from_std(std_listener) {
                Ok(l) => l,
                Err(err) => {
                    warn!(%err, "Failed to adopt std TcpListener for LocalGateway");
                    return;
                }
            };
            info!(port, "Started local OpenAI-compatible gateway on 127.0.0.1");

            loop {
                tokio::select! {
                    accept_res = listener.accept() => {
                        match accept_res {
                            Ok((stream, _addr)) => {
                                let llama_conn = Arc::clone(&llama_bg);
                                let sherpa_conn = Arc::clone(&sherpa_bg);
                                let config_conn = Arc::clone(&config_bg);
                                let cancel_conn = shutdown_rx.clone();
                                tokio::spawn(async move {
                                    if let Err(err) = handle_connection(
                                        stream,
                                        llama_conn,
                                        sherpa_conn,
                                        config_conn,
                                        cancel_conn,
                                    ).await {
                                        debug!(%err, "LocalGateway connection closed");
                                    }
                                });
                            }
                            Err(err) => {
                                warn!(%err, "LocalGateway accept error");
                            }
                        }
                    }
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                }
            }
            info!(port, "LocalGateway listener stopped");
        });

        Ok(Self {
            base_url,
            port,
            llama,
            sherpa,
            config,
            shutdown_tx: Arc::new(shutdown_tx),
        })
    }

    /// OpenAI-compatible base URL (e.g. `"http://127.0.0.1:18432/v1"`).
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Bound loopback port.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Update the live [`LocalModelsConfig`] used for future lazy startups and `/v1/models` queries.
    pub fn update_config(&self, next: LocalModelsConfig) {
        if let Ok(mut g) = self.config.write() {
            *g = next;
        }
    }

    /// Non-blocking snapshot of the underlying managed `llama-server` status.
    pub fn status_snapshot(&self) -> LocalRuntimeStatus {
        self.llama.status_snapshot()
    }

    /// Non-blocking snapshot of all active (`Starting` / `Running`) managed `sherpa-onnx` ASR servers.
    pub fn sherpa_statuses_snapshot(&self) -> Vec<LocalRuntimeStatus> {
        self.sherpa.statuses_snapshot()
    }

    /// Non-blocking status snapshot of a specific local ASR model ID.
    pub fn sherpa_model_status_snapshot(&self, model_id: &str) -> LocalRuntimeStatus {
        self.sherpa.model_status_snapshot(model_id)
    }

    /// Pin or unpin the managed `llama-server` process based on whether any HUD is open.
    pub fn set_llama_keep_alive(&self, active: bool) {
        self.llama.set_keep_alive(active);
    }

    /// Replace the set of local ASR model IDs currently pinned by open HUD windows.
    ///
    /// Pinned models are never auto-unloaded for inactivity; newly unpinned models begin their
    /// configured `idle_unload_secs` countdown immediately.
    pub fn set_pinned_sherpa_models(&self, model_ids: HashSet<String>) {
        self.sherpa.set_pinned_models(model_ids);
    }

    /// Preload the managed local inference server for `model_id` so it is ready before the first
    /// utterance or translation request arrives.
    pub async fn preload_model(
        &self,
        model_id: &str,
        cancel: watch::Receiver<bool>,
    ) -> Result<(), crate::SpeechError> {
        let Some(spec) = find_local_model_spec(model_id) else {
            return Err(crate::SpeechError::InvalidConfig(format!(
                "未找到内置本地模型 `{model_id}`"
            )));
        };
        let cfg_snap = self.config.read().map(|g| g.clone()).unwrap_or_default();
        match spec.runtime {
            LocalRuntimeKind::LlamaServer => self
                .llama
                .ensure_running(&cfg_snap, spec, cancel)
                .await
                .map(|_| ()),
            LocalRuntimeKind::SherpaOnnxAsr => self
                .sherpa
                .ensure_running(&cfg_snap, spec, cancel)
                .await
                .map(|_| ()),
        }
    }

    /// Immediately unload the managed `llama-server` process to free RAM/VRAM.
    pub async fn unload_llama_now(&self) {
        self.llama.unload_now().await;
    }

    /// Immediately unload the managed `sherpa-onnx` ASR server for a single `model_id` to free RAM.
    pub async fn unload_sherpa_model_now(&self, model_id: &str) {
        self.sherpa.unload_model_now(model_id).await;
    }

    /// Immediately unload all managed `sherpa-onnx` ASR server processes to free RAM.
    pub async fn unload_sherpa_now(&self) {
        self.sherpa.unload_now().await;
    }

    /// Immediately unload all managed local inference processes to free RAM/VRAM.
    pub async fn unload_now(&self) {
        self.llama.unload_now().await;
        self.sherpa.unload_now().await;
    }

    /// Stop the gateway listener and terminate all managed local child processes.
    pub async fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
        self.llama.unload_now().await;
        self.sherpa.unload_now().await;
    }

    /// Synchronous shutdown fallback for teardown paths.
    pub fn shutdown_blocking(&self) {
        let _ = self.shutdown_tx.send(true);
        self.llama.shutdown_blocking();
        self.sherpa.shutdown_blocking();
    }
}

struct RawHttpRequest {
    method: String,
    path: String,
    content_type: String,
    body: Vec<u8>,
}

async fn read_http_request(
    stream: &mut TcpStream,
    cancel: &mut watch::Receiver<bool>,
    timeout: Duration,
) -> Result<RawHttpRequest, String> {
    if *cancel.borrow() {
        return Err("gateway shutting down".to_string());
    }
    tokio::select! {
        biased;
        _ = wait_cancelled(cancel) => Err("gateway shutting down".to_string()),
        res = tokio::time::timeout(timeout, read_http_request_inner(stream)) => {
            res.map_err(|_| "request read timed out".to_string())?
        }
    }
}

async fn read_http_request_inner(stream: &mut TcpStream) -> Result<RawHttpRequest, String> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let header_end;

    loop {
        if buf.len() > MAX_REQUEST_HEADER_BYTES {
            return Err("request headers too large".to_string());
        }
        let n = stream
            .read(&mut tmp)
            .await
            .map_err(|e| format!("read header: {e}"))?;
        if n == 0 {
            return Err("eof before headers".to_string());
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_header_end(&buf) {
            header_end = pos;
            break;
        }
    }

    let header_str = std::str::from_utf8(&buf[..header_end])
        .map_err(|_| "invalid UTF-8 in HTTP headers".to_string())?;
    let mut lines = header_str.split("\r\n");
    let req_line = lines.next().ok_or("empty HTTP request line")?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next().ok_or("missing HTTP method")?.to_string();
    let raw_target = parts.next().ok_or("missing HTTP path")?;
    let path = raw_target
        .split_once('?')
        .map(|(p, _)| p)
        .unwrap_or(raw_target)
        .to_string();

    let mut content_length: usize = 0;
    let mut content_type = String::new();
    let mut is_chunked = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim();
            if key.eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse::<usize>().unwrap_or(0);
            } else if key.eq_ignore_ascii_case("content-type") {
                content_type = v.trim().to_string();
            } else if key.eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
            {
                is_chunked = true;
            }
        }
    }

    if is_chunked {
        return Err("chunked request body is not supported".to_string());
    }

    if content_length > MAX_REQUEST_BODY_BYTES {
        return Err("request body too large".to_string());
    }

    let body_start = header_end + 4;
    let mut body = Vec::with_capacity(content_length);
    if buf.len() > body_start {
        body.extend_from_slice(&buf[body_start..]);
    }
    while body.len() < content_length {
        let remaining = content_length - body.len();
        let to_read = remaining.min(tmp.len());
        let n = stream
            .read(&mut tmp[..to_read])
            .await
            .map_err(|e| format!("read body: {e}"))?;
        if n == 0 {
            return Err("eof while reading request body".to_string());
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(content_length);

    Ok(RawHttpRequest {
        method,
        path,
        content_type,
        body,
    })
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

async fn write_json_response(
    stream: &mut TcpStream,
    status_code: u16,
    reason: &str,
    payload: &Value,
) -> Result<(), String> {
    let body = serde_json::to_vec(payload).unwrap_or_else(|_| b"{}".to_vec());
    let header = format!(
        "HTTP/1.1 {status_code} {reason}\r\n\
         Content-Type: application/json; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Access-Control-Allow-Origin: *\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    stream
        .write_all(header.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    stream.write_all(&body).await.map_err(|e| e.to_string())?;
    stream.flush().await.map_err(|e| e.to_string())
}

async fn handle_connection(
    mut stream: TcpStream,
    llama: Arc<LocalLlamaManager>,
    sherpa: Arc<LocalSherpaManager>,
    config: Arc<RwLock<LocalModelsConfig>>,
    mut cancel: watch::Receiver<bool>,
) -> Result<(), String> {
    let req = read_http_request(&mut stream, &mut cancel, REQUEST_READ_TIMEOUT).await?;

    // CORS preflight support so browser-based local tools can also call the gateway.
    if req.method.eq_ignore_ascii_case("OPTIONS") {
        let resp = "HTTP/1.1 204 No Content\r\n\
            Access-Control-Allow-Origin: *\r\n\
            Access-Control-Allow-Methods: GET, POST, OPTIONS\r\n\
            Access-Control-Allow-Headers: Content-Type, Authorization\r\n\
            Connection: close\r\n\r\n";
        stream
            .write_all(resp.as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        return Ok(());
    }

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/health") | ("GET", "/v1/health") => {
            write_json_response(&mut stream, 200, "OK", &json!({ "status": "ok" })).await
        }
        ("GET", "/v1/models") | ("GET", "/models") => {
            let cfg_snap = config.read().map(|g| g.clone()).unwrap_or_default();
            let data: Vec<Value> = builtin_local_models()
                .iter()
                .filter(|spec| cfg_snap.is_model_installed(spec))
                .map(|spec| {
                    json!({
                        "id": spec.id,
                        "object": "model",
                        "owned_by": "local",
                        "display_name": spec.display_name,
                    })
                })
                .collect();
            write_json_response(
                &mut stream,
                200,
                "OK",
                &json!({ "object": "list", "data": data }),
            )
            .await
        }
        ("POST", "/v1/chat/completions") | ("POST", "/chat/completions") => {
            handle_chat_completions(&mut stream, &req.body, llama, config, cancel).await
        }
        ("POST", "/v1/audio/transcriptions") | ("POST", "/audio/transcriptions") => {
            handle_audio_transcriptions(
                &mut stream,
                &req.content_type,
                &req.body,
                sherpa,
                config,
                cancel,
            )
            .await
        }
        _ => {
            write_json_response(
                &mut stream,
                404,
                "Not Found",
                &json!({
                    "error": {
                        "message": format!("Unsupported endpoint: {} {}", req.method, req.path),
                        "type": "invalid_request_error"
                    }
                }),
            )
            .await
        }
    }
}

async fn handle_chat_completions(
    stream: &mut TcpStream,
    body: &[u8],
    llama: Arc<LocalLlamaManager>,
    config: Arc<RwLock<LocalModelsConfig>>,
    cancel: watch::Receiver<bool>,
) -> Result<(), String> {
    let parsed: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(err) => {
            return write_json_response(
                stream,
                400,
                "Bad Request",
                &json!({
                    "error": {
                        "message": format!("Invalid JSON body: {err}"),
                        "type": "invalid_request_error"
                    }
                }),
            )
            .await;
        }
    };

    let cfg_snap = config.read().map(|g| g.clone()).unwrap_or_default();
    let requested_model = parsed
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();

    // Resolve requested model ID or fall back to the first installed local translation model.
    let spec = if !requested_model.is_empty() {
        find_local_model_spec(requested_model)
    } else {
        builtin_local_models()
            .iter()
            .find(|m| m.runtime == LocalRuntimeKind::LlamaServer && cfg_snap.is_model_installed(m))
    };

    let Some(spec) = spec else {
        return write_json_response(
            stream,
            404,
            "Not Found",
            &json!({
                "error": {
                    "message": format!("Local model `{requested_model}` is not installed"),
                    "type": "model_not_found"
                }
            }),
        )
        .await;
    };

    if spec.runtime != LocalRuntimeKind::LlamaServer {
        return write_json_response(
            stream,
            400,
            "Bad Request",
            &json!({
                "error": {
                    "message": format!("Local model `{}` is not a chat/translation model", spec.id),
                    "type": "invalid_request_error"
                }
            }),
        )
        .await;
    }

    let endpoint = match llama.ensure_running(&cfg_snap, spec, cancel).await {
        Ok(ep) => ep,
        Err(err) => {
            return write_json_response(
                stream,
                503,
                "Service Unavailable",
                &json!({
                    "error": {
                        "message": err.to_string(),
                        "type": "local_runtime_error"
                    }
                }),
            )
            .await;
        }
    };

    let client = build_http_client_for_url(&endpoint.chat_completions_url, FORWARD_TIMEOUT)
        .map_err(|e| format!("build forward client: {e}"))?;

    let upstream = match client
        .post(&endpoint.chat_completions_url)
        .header("Content-Type", "application/json")
        .bearer_auth(&endpoint.api_key)
        .body(body.to_vec())
        .send()
        .await
    {
        Ok(resp) => resp,
        Err(err) => {
            return write_json_response(
                stream,
                502,
                "Bad Gateway",
                &json!({
                    "error": {
                        "message": format!("Upstream llama-server error: {err}"),
                        "type": "upstream_error"
                    }
                }),
            )
            .await;
        }
    };

    let status = upstream.status();
    let content_type = upstream
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/json")
        .to_string();

    let header = format!(
        "HTTP/1.1 {} {}\r\n\
         Content-Type: {content_type}\r\n\
         Transfer-Encoding: chunked\r\n\
         Cache-Control: no-cache\r\n\
         Access-Control-Allow-Origin: *\r\n\
         Connection: close\r\n\r\n",
        status.as_u16(),
        status.canonical_reason().unwrap_or("OK"),
    );
    stream
        .write_all(header.as_bytes())
        .await
        .map_err(|e| e.to_string())?;

    let mut byte_stream = upstream.bytes_stream();
    while let Some(chunk_res) = byte_stream.next().await {
        let chunk = chunk_res.map_err(|e| format!("upstream stream: {e}"))?;
        if chunk.is_empty() {
            continue;
        }
        let prefix = format!("{:X}\r\n", chunk.len());
        stream
            .write_all(prefix.as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        stream.write_all(&chunk).await.map_err(|e| e.to_string())?;
        stream.write_all(b"\r\n").await.map_err(|e| e.to_string())?;
        stream.flush().await.map_err(|e| e.to_string())?;
    }

    stream
        .write_all(b"0\r\n\r\n")
        .await
        .map_err(|e| e.to_string())?;
    stream.flush().await.map_err(|e| e.to_string())?;

    llama.touch().await;
    Ok(())
}

async fn handle_audio_transcriptions(
    stream: &mut TcpStream,
    content_type: &str,
    body: &[u8],
    sherpa: Arc<LocalSherpaManager>,
    config: Arc<RwLock<LocalModelsConfig>>,
    cancel: watch::Receiver<bool>,
) -> Result<(), String> {
    let Some(boundary) = extract_multipart_boundary(content_type) else {
        return write_json_response(
            stream,
            400,
            "Bad Request",
            &json!({
                "error": {
                    "message": "Expected multipart/form-data with boundary",
                    "type": "invalid_request_error"
                }
            }),
        )
        .await;
    };

    let (requested_model, file_bytes) = parse_multipart_transcription(body, &boundary);
    let Some(wav_bytes) = file_bytes else {
        return write_json_response(
            stream,
            400,
            "Bad Request",
            &json!({
                "error": {
                    "message": "Missing audio `file` part in multipart form",
                    "type": "invalid_request_error"
                }
            }),
        )
        .await;
    };

    let (sample_rate, pcm16) = match parse_wav_pcm16(&wav_bytes) {
        Ok(v) => v,
        Err(msg) => {
            return write_json_response(
                stream,
                400,
                "Bad Request",
                &json!({
                    "error": {
                        "message": msg,
                        "type": "invalid_request_error"
                    }
                }),
            )
            .await;
        }
    };

    let cfg_snap = config.read().map(|g| g.clone()).unwrap_or_default();
    let model_key = requested_model.trim();
    let spec = if !model_key.is_empty() {
        find_local_model_spec(model_key)
    } else {
        builtin_local_models()
            .iter()
            .find(|m| m.runtime == LocalRuntimeKind::SherpaOnnxAsr && cfg_snap.is_model_installed(m))
    };

    let Some(spec) = spec else {
        return write_json_response(
            stream,
            404,
            "Not Found",
            &json!({
                "error": {
                    "message": format!("Local ASR model `{model_key}` is not installed"),
                    "type": "model_not_found"
                }
            }),
        )
        .await;
    };

    if spec.runtime != LocalRuntimeKind::SherpaOnnxAsr {
        return write_json_response(
            stream,
            400,
            "Bad Request",
            &json!({
                "error": {
                    "message": format!("Local model `{}` is not an audio transcription model", spec.id),
                    "type": "invalid_request_error"
                }
            }),
        )
        .await;
    }

    match sherpa
        .transcribe_pcm16(&cfg_snap, spec, sample_rate, &pcm16, cancel)
        .await
    {
        Ok(text) => write_json_response(stream, 200, "OK", &json!({ "text": text })).await,
        Err(err) => {
            write_json_response(
                stream,
                503,
                "Service Unavailable",
                &json!({
                    "error": {
                        "message": err.to_string(),
                        "type": "local_runtime_error"
                    }
                }),
            )
            .await
        }
    }
}

fn extract_multipart_boundary(content_type: &str) -> Option<String> {
    for part in content_type.split(';') {
        let trimmed = part.trim();
        if let Some((k, v)) = trimmed.split_once('=') {
            if k.trim().eq_ignore_ascii_case("boundary") {
                let b = v.trim().trim_matches('"');
                if !b.is_empty() {
                    return Some(b.to_string());
                }
            }
        }
    }
    None
}

fn parse_multipart_transcription(body: &[u8], boundary: &str) -> (String, Option<Vec<u8>>) {
    let delimiter = format!("--{boundary}");
    let delim_bytes = delimiter.as_bytes();
    let mut model = String::new();
    let mut file_bytes: Option<Vec<u8>> = None;

    let mut pos = 0usize;
    while let Some(rel) = find_subslice(&body[pos..], delim_bytes) {
        let start = pos + rel + delim_bytes.len();
        if body[start..].starts_with(b"--") {
            break;
        }
        let part_start = if body[start..].starts_with(b"\r\n") {
            start + 2
        } else if body[start..].starts_with(b"\n") {
            start + 1
        } else {
            start
        };
        let next_rel = match find_subslice(&body[part_start..], delim_bytes) {
            Some(r) => r,
            None => break,
        };
        let mut part_end = part_start + next_rel;
        if part_end >= 2 && &body[part_end - 2..part_end] == b"\r\n" {
            part_end -= 2;
        } else if part_end >= 1 && body[part_end - 1] == b'\n' {
            part_end -= 1;
        }
        let part = &body[part_start..part_end];
        if let Some(hdr_end) = find_header_end(part) {
            let headers = String::from_utf8_lossy(&part[..hdr_end]);
            let payload = &part[hdr_end + 4..];
            if headers.contains("name=\"model\"") {
                model = String::from_utf8_lossy(payload).trim().to_string();
            } else if headers.contains("name=\"file\"") {
                file_bytes = Some(payload.to_vec());
            }
        }
        pos = part_start + next_rel;
    }

    (model, file_bytes)
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::openai_audio_http::{build_multipart_transcription_body, pcm16_to_wav};

    #[test]
    fn multipart_parser_extracts_model_and_wav_payload() {
        let wav = pcm16_to_wav(&[0x10, 0x20, 0x30, 0x40], 16_000, 1);
        let boundary = "----TestBoundary123";
        let body = build_multipart_transcription_body(
            boundary,
            &wav,
            "sherpa-sensevoice-small-int8",
            Some("zh"),
        );
        let ct = format!("multipart/form-data; boundary={boundary}");
        assert_eq!(extract_multipart_boundary(&ct).as_deref(), Some(boundary));
        let (model, extracted) = parse_multipart_transcription(&body, boundary);
        assert_eq!(model, "sherpa-sensevoice-small-int8");
        assert_eq!(extracted.as_deref(), Some(wav.as_slice()));
    }

    #[tokio::test]
    async fn gateway_serves_health_and_models_list_on_loopback() {
        let cfg = LocalModelsConfig {
            storage_dir: std::env::temp_dir()
                .join(format!("vrc-gw-test-{}", std::process::id()))
                .to_string_lossy()
                .into_owned(),
            ..Default::default()
        };
        let gw = LocalGateway::start(&tokio::runtime::Handle::current(), cfg)
            .expect("start local gateway");

        let client = build_http_client_for_url(gw.base_url(), Duration::from_secs(5)).unwrap();

        let health_url = format!("http://127.0.0.1:{}/health", gw.port());
        let resp = client.get(&health_url).send().await.expect("GET /health");
        assert!(resp.status().is_success());

        let models_url = format!("{}/models", gw.base_url());
        let resp = client.get(&models_url).send().await.expect("GET /v1/models");
        assert!(resp.status().is_success());
        let body: Value = resp.json().await.expect("parse models json");
        assert_eq!(body.get("object").and_then(Value::as_str), Some("list"));
        assert!(body.get("data").and_then(Value::as_array).is_some());

        gw.shutdown().await;
    }

    #[tokio::test]
    async fn gateway_rejects_wrong_runtime_kind_for_chat_and_audio_endpoints() {
        let cfg = LocalModelsConfig {
            storage_dir: std::env::temp_dir()
                .join(format!("vrc-gw-kind-test-{}", std::process::id()))
                .to_string_lossy()
                .into_owned(),
            ..Default::default()
        };
        let gw = LocalGateway::start(&tokio::runtime::Handle::current(), cfg)
            .expect("start local gateway");
        let client = build_http_client_for_url(gw.base_url(), Duration::from_secs(5)).unwrap();

        // Passing an ASR model ID to /v1/chat/completions must return HTTP 400.
        let chat_url = format!("{}/chat/completions", gw.base_url());
        let chat_resp = client
            .post(&chat_url)
            .json(&json!({
                "model": "sherpa-funasr-nano-int8",
                "messages": [{ "role": "user", "content": "hi" }]
            }))
            .send()
            .await
            .expect("POST /v1/chat/completions");
        assert_eq!(chat_resp.status(), reqwest::StatusCode::BAD_REQUEST);

        // Passing a chat/MT model ID to /v1/audio/transcriptions must return HTTP 400.
        let wav = pcm16_to_wav(&[0u8; 32], 16_000, 1);
        let boundary = "----WrongKindBoundary";
        let body = build_multipart_transcription_body(boundary, &wav, "qwen3-1.7b-q4", None);
        let audio_url = format!("{}/audio/transcriptions", gw.base_url());
        let audio_resp = client
            .post(&audio_url)
            .header(
                "Content-Type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(body)
            .send()
            .await
            .expect("POST /v1/audio/transcriptions");
        assert_eq!(audio_resp.status(), reqwest::StatusCode::BAD_REQUEST);

        gw.shutdown().await;
    }

    #[tokio::test]
    async fn read_http_request_honors_timeout_and_cancel() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();

        // 1) Idle client without sending headers hits read timeout.
        let _client1 = TcpStream::connect(addr).await.unwrap();
        let (mut server1, _) = listener.accept().await.unwrap();
        let (_tx1, mut rx1) = watch::channel(false);
        let err = read_http_request(&mut server1, &mut rx1, Duration::from_millis(50))
            .await
            .err()
            .expect("expected read timeout");
        assert!(err.contains("timed out"), "unexpected error: {err}");

        // 2) Shutdown cancel interrupts waiting read promptly before long timeout.
        let _client2 = TcpStream::connect(addr).await.unwrap();
        let (mut server2, _) = listener.accept().await.unwrap();
        let (tx2, mut rx2) = watch::channel(false);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            let _ = tx2.send(true);
        });
        let start = std::time::Instant::now();
        let err = read_http_request(&mut server2, &mut rx2, Duration::from_secs(5))
            .await
            .err()
            .expect("expected cancellation");
        assert!(err.contains("shutting down"), "unexpected error: {err}");
        assert!(start.elapsed() < Duration::from_secs(2));
    }
}
