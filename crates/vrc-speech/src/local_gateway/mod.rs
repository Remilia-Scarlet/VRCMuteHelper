//! Lightweight loopback OpenAI-compatible HTTP gateway (`http://127.0.0.1:<port>/v1`) backed by
//! [`crate::LocalLlamaManager`] and [`crate::LocalSherpaManager`].
//!
//! Module layout:
//! - `mod.rs`: [`LocalGateway`] lifecycle control plane, `/health`, `/v1/models`,
//!   `/v1/chat/completions`, and `/v1/audio/transcriptions` routing, plus loopback integration tests.
//! - `http.rs`: HTTP/1.1 request parsing, OpenAI-compatible JSON/error/CORS responses, cancellable
//!   chunked upstream forwarding, `multipart/form-data` extraction, and WAV PCM16 decoding.

mod http;

use std::collections::HashSet;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::Handle as TokioHandle;
use tokio::sync::watch;
use tracing::{debug, info, warn};
use vrc_core::{builtin_local_models, find_local_model_spec, LocalModelsConfig, LocalRuntimeKind};

use crate::local_asr_runtime::LocalSherpaManager;
use crate::local_process::LocalRuntimeStatus;
use crate::local_runtime::LocalLlamaManager;
use crate::SpeechError;

/// Default preferred loopback port for the local OpenAI-compatible gateway.
/// Falls back to an OS-assigned ephemeral port if already occupied.
pub const DEFAULT_LOCAL_GATEWAY_PORT: u16 = 18432;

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
    ) -> Result<(), SpeechError> {
        let Some(spec) = find_local_model_spec(model_id) else {
            return Err(SpeechError::InvalidConfig(format!(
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

async fn handle_connection(
    mut stream: TcpStream,
    llama: Arc<LocalLlamaManager>,
    sherpa: Arc<LocalSherpaManager>,
    config: Arc<RwLock<LocalModelsConfig>>,
    mut cancel: watch::Receiver<bool>,
) -> Result<(), String> {
    let req = http::read_http_request(&mut stream, &mut cancel, REQUEST_READ_TIMEOUT).await?;

    if req.method.eq_ignore_ascii_case("OPTIONS") {
        return http::write_cors_preflight(&mut stream).await;
    }

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/health") | ("GET", "/v1/health") => {
            http::write_json_response(&mut stream, 200, "OK", &json!({ "status": "ok" })).await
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
            http::write_json_response(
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
            http::write_error_json(
                &mut stream,
                404,
                "invalid_request_error",
                format!("Unsupported endpoint: {} {}", req.method, req.path),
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
    mut cancel: watch::Receiver<bool>,
) -> Result<(), String> {
    let parsed: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(err) => {
            return http::write_error_json(
                stream,
                400,
                "invalid_request_error",
                format!("Invalid JSON body: {err}"),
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
        return http::write_error_json(
            stream,
            404,
            "model_not_found",
            format!("Local model `{requested_model}` is not installed"),
        )
        .await;
    };

    if spec.runtime != LocalRuntimeKind::LlamaServer {
        return http::write_error_json(
            stream,
            400,
            "invalid_request_error",
            format!("Local model `{}` is not a chat/translation model", spec.id),
        )
        .await;
    }

    let endpoint = match llama.ensure_running(&cfg_snap, spec, cancel.clone()).await {
        Ok(ep) => ep,
        Err(SpeechError::Cancelled) => return Err("gateway shutting down".to_string()),
        Err(err) => {
            if *cancel.borrow() {
                return Err("gateway shutting down".to_string());
            }
            return http::write_error_json(stream, 503, "local_runtime_error", err.to_string())
                .await;
        }
    };

    let completed = http::forward_chat_upstream_cancellable(
        stream,
        &endpoint.chat_completions_url,
        &endpoint.api_key,
        body.to_vec(),
        FORWARD_TIMEOUT,
        &mut cancel,
    )
    .await?;

    if completed {
        llama.touch().await;
    }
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
    let Some(boundary) = http::extract_multipart_boundary(content_type) else {
        return http::write_error_json(
            stream,
            400,
            "invalid_request_error",
            "Expected multipart/form-data with boundary",
        )
        .await;
    };

    let (requested_model, file_bytes) = http::parse_multipart_transcription(body, &boundary);
    let Some(wav_bytes) = file_bytes else {
        return http::write_error_json(
            stream,
            400,
            "invalid_request_error",
            "Missing audio `file` part in multipart form",
        )
        .await;
    };

    let (sample_rate, pcm16) = match http::parse_wav_pcm16(&wav_bytes) {
        Ok(v) => v,
        Err(msg) => {
            return http::write_error_json(stream, 400, "invalid_request_error", msg).await;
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
        return http::write_error_json(
            stream,
            404,
            "model_not_found",
            format!("Local ASR model `{model_key}` is not installed"),
        )
        .await;
    };

    if spec.runtime != LocalRuntimeKind::SherpaOnnxAsr {
        return http::write_error_json(
            stream,
            400,
            "invalid_request_error",
            format!(
                "Local model `{}` is not an audio transcription model",
                spec.id
            ),
        )
        .await;
    }

    match sherpa
        .transcribe_pcm16(&cfg_snap, spec, sample_rate, &pcm16, cancel.clone())
        .await
    {
        Ok(text) => http::write_json_response(stream, 200, "OK", &json!({ "text": text })).await,
        Err(SpeechError::Cancelled) => Err("gateway shutting down".to_string()),
        Err(err) => {
            if *cancel.borrow() {
                return Err("gateway shutting down".to_string());
            }
            http::write_error_json(stream, 503, "local_runtime_error", err.to_string()).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::openai_audio_http::{build_multipart_transcription_body, pcm16_to_wav};
    use crate::proxy::build_http_client_for_url;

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
}
