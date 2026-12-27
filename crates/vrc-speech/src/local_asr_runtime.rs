//! Managed lifecycle and WebSocket client for local `sherpa-onnx` offline ASR models.
//!
//! Starts `sherpa-onnx-offline-websocket-server.exe` lazily on a random loopback port when local
//! speech recognition is invoked, attaches it to a Windows Job Object via
//! [`vrc_platform::process::ChildJobGuard`], swaps models automatically on model change, and
//! unloads after [`LocalModelsConfig::effective_idle_unload_secs`] of inactivity to return RAM
//! to VRChat.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::net::TcpStream;
use tokio::sync::{watch, Mutex};
use tokio_tungstenite::tungstenite::Message;
use tracing::{info, warn};
use vrc_core::{LocalModelSpec, LocalModelsConfig, LocalRuntimeKind, SherpaAsrLayout};

use crate::local_process::{pick_free_loopback_port, LocalRuntimeStatus, ManagedChild};
use crate::transport::wait_cancelled;
use crate::SpeechError;

/// Maximum number of concurrent `sherpa-onnx-offline-websocket-server` processes kept alive
/// (supports running distinct local ASR models simultaneously for Speak and Translate HUDs).
pub const MAX_CONCURRENT_SHERPA_INSTANCES: usize = 2;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(90);
const READY_POLL_INTERVAL: Duration = Duration::from_millis(250);
const WATCHDOG_INTERVAL: Duration = Duration::from_secs(2);
const WS_CHUNK_BYTES: usize = 16 * 1024;
const TRANSCRIBE_TIMEOUT: Duration = Duration::from_secs(60);

struct RunningSherpa {
    model_id: String,
    model_dir: PathBuf,
    port: u16,
    proc: ManagedChild,
    idle_unload_secs: u64,
}

impl RunningSherpa {
    fn is_alive(&mut self) -> bool {
        self.proc.is_alive()
    }

    fn stop_sync(&mut self) {
        self.proc.stop_sync();
    }

    async fn stop_and_wait(&mut self) {
        self.proc.stop_and_wait().await;
    }
}

/// Resets a slot's status back to [`LocalRuntimeStatus::Stopped`] on drop unless disarmed after
/// the process transitions to [`LocalRuntimeStatus::Running`].
struct StartingGuard<'a> {
    slot: &'a SherpaSlot,
    armed: bool,
}

impl<'a> StartingGuard<'a> {
    fn new(slot: &'a SherpaSlot, model_id: &str) -> Self {
        slot.set_status(LocalRuntimeStatus::Starting {
            model_id: model_id.to_string(),
        });
        Self { slot, armed: true }
    }

    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for StartingGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.slot.set_status(LocalRuntimeStatus::Stopped);
        }
    }
}

struct SherpaSlot {
    model_id: String,
    process: Mutex<Option<RunningSherpa>>,
    status: StdRwLock<LocalRuntimeStatus>,
    last_activity: StdMutex<Instant>,
}

impl SherpaSlot {
    fn new(model_id: String) -> Self {
        Self {
            model_id,
            process: Mutex::new(None),
            status: StdRwLock::new(LocalRuntimeStatus::Stopped),
            last_activity: StdMutex::new(Instant::now()),
        }
    }

    fn status_snapshot(&self) -> LocalRuntimeStatus {
        self.status
            .read()
            .map(|g| g.clone())
            .unwrap_or(LocalRuntimeStatus::Stopped)
    }

    fn set_status(&self, next: LocalRuntimeStatus) {
        if let Ok(mut g) = self.status.write() {
            *g = next;
        }
    }

    fn mark_activity(&self) {
        if let Ok(mut g) = self.last_activity.lock() {
            *g = Instant::now();
        }
    }

    fn last_activity_instant(&self) -> Instant {
        self.last_activity
            .lock()
            .map(|t| *t)
            .unwrap_or_else(|_| Instant::now())
    }

    fn last_activity_elapsed(&self) -> Duration {
        self.last_activity
            .lock()
            .map(|t| t.elapsed())
            .unwrap_or_default()
    }
}

/// Process manager supervising up to [`MAX_CONCURRENT_SHERPA_INSTANCES`] on-demand
/// `sherpa-onnx-offline-websocket-server` instances keyed by model ID.
///
/// Each model ID gets its own slot mutex, status, and idle timer so loading a large ASR model
/// (e.g. Qwen3-ASR) never blocks or kills a fast ASR model (e.g. SenseVoice) used by the other HUD.
/// Cold-start admission is serialized via `admission` strictly ahead of `slot.process` so
/// concurrent starts never exceed [`MAX_CONCURRENT_SHERPA_INSTANCES`] and cannot deadlock.
pub struct LocalSherpaManager {
    /// Serializes eviction + marking a slot `Starting`. Lock ordering: `admission -> slot.process`.
    admission: Mutex<()>,
    slots: Arc<StdMutex<HashMap<String, Arc<SherpaSlot>>>>,
    pinned_models: Arc<StdRwLock<HashSet<String>>>,
    watchdog_started: AtomicBool,
}

impl Default for LocalSherpaManager {
    fn default() -> Self {
        Self::new()
    }
}

impl LocalSherpaManager {
    /// Create a new idle manager (no child process is spawned until the first ASR request).
    pub fn new() -> Self {
        Self {
            admission: Mutex::new(()),
            slots: Arc::new(StdMutex::new(HashMap::new())),
            pinned_models: Arc::new(StdRwLock::new(HashSet::new())),
            watchdog_started: AtomicBool::new(false),
        }
    }

    fn get_or_create_slot(&self, model_id: &str) -> Arc<SherpaSlot> {
        let mut map = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(model_id.to_string())
            .or_insert_with(|| Arc::new(SherpaSlot::new(model_id.to_string())))
            .clone()
    }

    fn get_slot(&self, model_id: &str) -> Option<Arc<SherpaSlot>> {
        self.slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(model_id)
            .cloned()
    }

    fn snapshot_all_slots(&self) -> Vec<Arc<SherpaSlot>> {
        self.slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect()
    }

    fn mark_model_activity(&self, model_id: &str) {
        if let Some(slot) = self.get_slot(model_id) {
            slot.mark_activity();
        }
    }

    /// Return a deterministic non-blocking list of all active (`Starting` / `Running`) instances
    /// sorted by `model_id` for UI display.
    pub fn statuses_snapshot(&self) -> Vec<LocalRuntimeStatus> {
        let mut out: Vec<(String, LocalRuntimeStatus)> = self
            .snapshot_all_slots()
            .into_iter()
            .filter_map(|slot| {
                let st = slot.status_snapshot();
                match st {
                    LocalRuntimeStatus::Stopped => None,
                    other => Some((slot.model_id.clone(), other)),
                }
            })
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out.into_iter().map(|(_, st)| st).collect()
    }

    /// Return a non-blocking status snapshot for a single model ID (`Stopped` if not tracked).
    pub fn model_status_snapshot(&self, model_id: &str) -> LocalRuntimeStatus {
        self.get_slot(model_id)
            .map(|slot| slot.status_snapshot())
            .unwrap_or(LocalRuntimeStatus::Stopped)
    }

    /// Replace the set of local ASR model IDs currently pinned by open HUD windows.
    ///
    /// Models in `next` will never be auto-unloaded for inactivity. Models newly added or just
    /// removed from the pinned set have their `last_activity` timestamp reset so unpinned models
    /// receive the full `idle_unload_secs` countdown from the moment their HUD closed.
    pub fn set_pinned_models(&self, next: HashSet<String>) {
        let prev = if let Ok(mut g) = self.pinned_models.write() {
            let old = g.clone();
            *g = next.clone();
            old
        } else {
            return;
        };

        for id in prev.symmetric_difference(&next) {
            self.mark_model_activity(id);
        }
    }

    fn ensure_watchdog(&self) {
        if self.watchdog_started.swap(true, Ordering::AcqRel) {
            return;
        }
        let slots = Arc::clone(&self.slots);
        let pinned_models = Arc::clone(&self.pinned_models);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(WATCHDOG_INTERVAL);
            loop {
                interval.tick().await;
                // Exit once the owning LocalSherpaManager has been dropped.
                if Arc::strong_count(&slots) == 1 {
                    break;
                }
                let snapshot: Vec<Arc<SherpaSlot>> = slots
                    .lock()
                    .map(|m| m.values().cloned().collect())
                    .unwrap_or_default();
                let pinned = pinned_models
                    .read()
                    .map(|g| g.clone())
                    .unwrap_or_default();

                for slot in snapshot {
                    // Use try_lock so a cold-starting slot never stalls idle reaping of another slot.
                    let Ok(mut guard) = slot.process.try_lock() else {
                        continue;
                    };
                    if let Some(running) = guard.as_mut() {
                        if !running.is_alive() {
                            warn!(model = %running.model_id, "Managed sherpa-onnx exited unexpectedly");
                            *guard = None;
                            slot.set_status(LocalRuntimeStatus::Stopped);
                            continue;
                        }
                        if pinned.contains(&slot.model_id) {
                            continue;
                        }
                        let elapsed = slot.last_activity_elapsed();
                        let timeout = Duration::from_secs(running.idle_unload_secs);
                        if elapsed >= timeout {
                            info!(
                                model = %running.model_id,
                                idle_secs = timeout.as_secs(),
                                "Unloading idle sherpa-onnx server to free RAM"
                            );
                            running.stop_sync();
                            *guard = None;
                            slot.set_status(LocalRuntimeStatus::Stopped);
                        }
                    }
                }
            }
        });
    }

    /// Evict excess active instances (other than `incoming_model_id`) so starting a new process
    /// never exceeds [`MAX_CONCURRENT_SHERPA_INSTANCES`]. Must be called with `self.admission`
    /// held and no `slot.process` lock held.
    async fn evict_excess_instances_excluding(&self, incoming_model_id: &str) {
        loop {
            let pinned = self
                .pinned_models
                .read()
                .map(|g| g.clone())
                .unwrap_or_default();
            let candidates: Vec<(String, bool, Instant)> = self
                .snapshot_all_slots()
                .into_iter()
                .filter(|slot| {
                    slot.model_id != incoming_model_id
                        && slot.status_snapshot() != LocalRuntimeStatus::Stopped
                })
                .map(|slot| {
                    let is_pinned = pinned.contains(&slot.model_id);
                    (slot.model_id.clone(), is_pinned, slot.last_activity_instant())
                })
                .collect();

            if candidates.len() < MAX_CONCURRENT_SHERPA_INSTANCES {
                break;
            }
            let Some(victim_id) = pick_eviction_victim_id(&candidates) else {
                break;
            };
            let Some(victim_slot) = self.get_slot(&victim_id) else {
                break;
            };
            info!(
                victim_model = %victim_id,
                incoming_model = %incoming_model_id,
                max_instances = MAX_CONCURRENT_SHERPA_INSTANCES,
                "Evicting sherpa-onnx instance to stay within concurrency limit"
            );
            let mut guard = victim_slot.process.lock().await;
            if let Some(mut running) = guard.take() {
                running.stop_and_wait().await;
            }
            victim_slot.set_status(LocalRuntimeStatus::Stopped);
        }
    }

    /// Ensure a `sherpa-onnx-offline-websocket-server` instance is running with `spec` loaded.
    pub async fn ensure_running(
        &self,
        local_cfg: &LocalModelsConfig,
        spec: &LocalModelSpec,
        mut cancel: watch::Receiver<bool>,
    ) -> Result<u16, SpeechError> {
        if spec.runtime != LocalRuntimeKind::SherpaOnnxAsr {
            return Err(SpeechError::InvalidConfig(format!(
                "模型「{}」不是本地语音识别模型",
                spec.display_name
            )));
        }
        let Some(layout) = spec.asr_layout else {
            return Err(SpeechError::InvalidConfig(format!(
                "模型「{}」缺少 ONNX 目录布局定义",
                spec.display_name
            )));
        };

        self.ensure_watchdog();

        let exe_path = local_cfg.sherpa_server_exe_path();
        if !local_cfg.is_sherpa_runtime_installed() {
            return Err(SpeechError::InvalidConfig(
                "本地语音引擎 (sherpa-onnx) 未安装，请在「模型设置 → 本地模型」中下载".to_string(),
            ));
        }

        let model_dir = local_cfg.model_dir(spec.id);
        if !local_cfg.is_model_installed(spec) {
            return Err(SpeechError::InvalidConfig(format!(
                "本地语音模型「{}」尚未下载，请在「模型设置 → 本地模型」中下载",
                spec.display_name
            )));
        }

        let slot = self.get_or_create_slot(spec.id);

        // Fast reuse check on this model's slot only (never blocks other ASR models).
        {
            let mut guard = slot.process.lock().await;
            if let Some(running) = guard.as_mut() {
                if running.model_dir == model_dir && running.is_alive() {
                    running.idle_unload_secs = local_cfg.effective_idle_unload_secs();
                    slot.mark_activity();
                    return Ok(running.port);
                }
            }
        }

        // Serialize cold-start admission (eviction + marking `Starting`) strictly ahead of
        // `slot.process` so concurrent cold starts can never overshoot MAX_CONCURRENT_SHERPA_INSTANCES.
        let admission_guard = tokio::select! {
            biased;
            _ = wait_cancelled(&mut cancel) => return Err(SpeechError::Cancelled),
            g = self.admission.lock() => g,
        };
        self.evict_excess_instances_excluding(spec.id).await;

        let mut guard = slot.process.lock().await;
        // Re-check after reacquiring slot lock in case a concurrent caller finished starting it.
        if let Some(running) = guard.as_mut() {
            if running.model_dir == model_dir && running.is_alive() {
                running.idle_unload_secs = local_cfg.effective_idle_unload_secs();
                slot.mark_activity();
                return Ok(running.port);
            }
        }
        if let Some(mut old) = guard.take() {
            info!(
                model = %old.model_id,
                "Restarting managed sherpa-onnx server for updated model directory"
            );
            old.stop_and_wait().await;
        }

        let other_active = self
            .snapshot_all_slots()
            .into_iter()
            .filter(|s| {
                s.model_id != spec.id && s.status_snapshot() != LocalRuntimeStatus::Stopped
            })
            .count();
        // Transition to `Starting` and arm rollback guard BEFORE releasing `admission` so other
        // callers observe this slot immediately while slow weight loading runs without holding `admission`.
        let starting_guard = StartingGuard::new(&slot, spec.id);
        drop(admission_guard);

        let port = pick_free_loopback_port()
            .map_err(|e| SpeechError::Connection(format!("无法分配本地语音引擎端口: {e}")))?;
        let logical_cpus = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        // Throttle per-instance threads when a second ASR server is already active so concurrent
        // inference leaves CPU headroom for VRChat and SteamVR frame pacing.
        let threads = if other_active > 0 {
            (logical_cpus.max(2) / 3).clamp(2, 4)
        } else {
            local_cfg
                .hardware_profile
                .recommended_asr_threads(logical_cpus)
        };
        let mut args = build_sherpa_args(layout, &model_dir, port, threads);
        // Separate log file per model ID so concurrent processes in the same runtime directory
        // never collide on `./log.txt` under Windows file locking.
        args.push(format!("--log-file=log-{}.txt", spec.id));

        let mut proc = ManagedChild::spawn(&exe_path, &args, "sherpa-onnx")
            .map_err(|e| SpeechError::Connection(format!("启动本地 sherpa-onnx 语音引擎失败: {e}")))?;

        info!(
            model = %spec.id,
            port,
            threads,
            other_active,
            "Spawned managed sherpa-onnx server; waiting for loopback port"
        );

        let deadline = Instant::now() + STARTUP_TIMEOUT;
        loop {
            if *cancel.borrow() {
                return Err(SpeechError::Cancelled);
            }
            if let Ok(Some(exit)) = proc.try_wait() {
                return Err(SpeechError::Connection(format!(
                    "本地语音引擎启动后异常退出（状态码 {exit}），请检查模型文件是否完整"
                )));
            }
            if Instant::now() >= deadline {
                return Err(SpeechError::Connection(
                    "本地语音引擎加载模型超时（90s），请检查内存是否充足".to_string(),
                ));
            }

            if TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
                break;
            }

            tokio::select! {
                biased;
                _ = wait_cancelled(&mut cancel) => return Err(SpeechError::Cancelled),
                _ = tokio::time::sleep(READY_POLL_INTERVAL) => {}
            }
        }

        let running = RunningSherpa {
            model_id: spec.id.to_string(),
            model_dir,
            port,
            proc,
            idle_unload_secs: local_cfg.effective_idle_unload_secs(),
        };
        *guard = Some(running);
        slot.mark_activity();
        slot.set_status(LocalRuntimeStatus::Running {
            model_id: spec.id.to_string(),
            port,
        });
        starting_guard.disarm();
        info!(model = %spec.id, port, "Managed sherpa-onnx server is ready");
        Ok(port)
    }

    /// Transcribe a single 16-bit signed LE PCM utterance via the managed `sherpa-onnx` server.
    pub async fn transcribe_pcm16(
        &self,
        local_cfg: &LocalModelsConfig,
        spec: &LocalModelSpec,
        sample_rate: u32,
        pcm16_le: &[u8],
        mut cancel: watch::Receiver<bool>,
    ) -> Result<String, SpeechError> {
        let port = self.ensure_running(local_cfg, spec, cancel.clone()).await?;
        let url = format!("ws://127.0.0.1:{port}");

        let payload = encode_sherpa_ws_payload(sample_rate, pcm16_le);
        let text = transcribe_ws_cancellable(&url, payload, &mut cancel, TRANSCRIBE_TIMEOUT).await?;

        self.mark_model_activity(spec.id);
        Ok(text)
    }

    /// Immediately terminate the managed `sherpa-onnx` process for a single `model_id` (if running).
    pub async fn unload_model_now(&self, model_id: &str) {
        let Some(slot) = self.get_slot(model_id) else {
            return;
        };
        let mut guard = slot.process.lock().await;
        if let Some(mut running) = guard.take() {
            info!(model = %running.model_id, "Unloading managed sherpa-onnx server");
            running.stop_and_wait().await;
        }
        slot.set_status(LocalRuntimeStatus::Stopped);
    }

    /// Immediately terminate all managed `sherpa-onnx` child processes to free RAM.
    pub async fn unload_now(&self) {
        for slot in self.snapshot_all_slots() {
            let mut guard = slot.process.lock().await;
            if let Some(mut running) = guard.take() {
                info!(model = %running.model_id, "Unloading managed sherpa-onnx server");
                running.stop_and_wait().await;
            }
            slot.set_status(LocalRuntimeStatus::Stopped);
        }
    }

    /// Synchronous teardown helper called on application exit.
    pub fn shutdown_blocking(&self) {
        for slot in self.snapshot_all_slots() {
            if let Ok(mut guard) = slot.process.try_lock() {
                if let Some(mut running) = guard.take() {
                    running.stop_sync();
                }
            }
            slot.set_status(LocalRuntimeStatus::Stopped);
        }
    }
}

/// Select the victim model ID to evict from active slots `(model_id, is_pinned, last_activity)`.
/// Always prefers the oldest unpinned slot; falls back to the oldest pinned slot only if all are pinned.
fn pick_eviction_victim_id(candidates: &[(String, bool, Instant)]) -> Option<String> {
    candidates
        .iter()
        .min_by_key(|(_, is_pinned, last_activity)| (*is_pinned, *last_activity))
        .map(|(id, _, _)| id.clone())
}

/// Build CLI arguments for `sherpa-onnx-offline-websocket-server` matching `layout`.
pub fn build_sherpa_args(
    layout: SherpaAsrLayout,
    model_dir: &std::path::Path,
    port: u16,
    num_threads: usize,
) -> Vec<String> {
    let mut args = vec![
        format!("--port={port}"),
        format!("--num-threads={}", num_threads.max(1)),
        "--num-work-threads=2".to_string(),
    ];
    let p = |rel: &str| model_dir.join(rel).to_string_lossy().into_owned();
    match layout {
        SherpaAsrLayout::SenseVoice => {
            args.push(format!("--sense-voice-model={}", p("model.int8.onnx")));
            args.push(format!("--tokens={}", p("tokens.txt")));
            args.push("--sense-voice-use-itn=true".to_string());
        }
        SherpaAsrLayout::FunAsrNano => {
            args.push(format!(
                "--funasr-nano-encoder-adaptor={}",
                p("encoder_adaptor.int8.onnx")
            ));
            args.push(format!("--funasr-nano-llm={}", p("llm.int8.onnx")));
            args.push(format!(
                "--funasr-nano-embedding={}",
                p("embedding.int8.onnx")
            ));
            args.push(format!("--funasr-nano-tokenizer={}", p("Qwen3-0.6B")));
        }
        SherpaAsrLayout::Qwen3Asr => {
            args.push(format!(
                "--qwen3-asr-conv-frontend={}",
                p("conv_frontend.onnx")
            ));
            args.push(format!("--qwen3-asr-encoder={}", p("encoder.int8.onnx")));
            args.push(format!("--qwen3-asr-decoder={}", p("decoder.int8.onnx")));
            args.push(format!("--qwen3-asr-tokenizer={}", p("tokenizer")));
        }
    }
    args
}

/// Encode 16-bit signed LE PCM bytes into the `sherpa-onnx-offline-websocket-server` binary frame
/// layout: `[sample_rate: i32 LE][num_audio_bytes: i32 LE][float32 LE samples...]`.
pub fn encode_sherpa_ws_payload(sample_rate: u32, pcm16_le: &[u8]) -> Vec<u8> {
    let sample_count = pcm16_le.len() / 2;
    let audio_bytes = sample_count.saturating_mul(4);
    let mut out = Vec::with_capacity(8 + audio_bytes);
    out.extend_from_slice(&(sample_rate as i32).to_le_bytes());
    out.extend_from_slice(&(audio_bytes as i32).to_le_bytes());
    for pair in pcm16_le.chunks_exact(2) {
        let s = i16::from_le_bytes([pair[0], pair[1]]);
        let f = (s as f32) / 32768.0;
        out.extend_from_slice(&f.to_le_bytes());
    }
    out
}

/// Extract clean transcript text from a `sherpa-onnx-offline-websocket-server` JSON response.
pub fn parse_sherpa_ws_text(raw: &str) -> String {
    let trimmed = raw.trim();
    let text = serde_json::from_str::<Value>(trimmed)
        .ok()
        .and_then(|v| v.get("text").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_else(|| trimmed.to_string());
    strip_sensevoice_tags(&text)
}

/// Strip SenseVoice special metadata tags such as `<|zh|><|NEUTRAL|><|Speech|><|woitn|>`.
pub fn strip_sensevoice_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("<|") {
        out.push_str(&rest[..start]);
        if let Some(end_rel) = rest[start + 2..].find("|>") {
            rest = &rest[start + 2 + end_rel + 2..];
        } else {
            out.push_str(&rest[start..]);
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    out.trim().to_string()
}

/// Parse a standard RIFF/WAVE PCM16 buffer into `(sample_rate, mono_pcm16_le_bytes)`.
pub fn parse_wav_pcm16(wav: &[u8]) -> Result<(u32, Vec<u8>), String> {
    if wav.len() < 44 || &wav[0..4] != b"RIFF" || &wav[8..12] != b"WAVE" {
        return Err("无效的 WAV 文件头（需要 RIFF/WAVE PCM16 格式）".to_string());
    }

    let mut offset = 12usize;
    let mut sample_rate: Option<u32> = None;
    let mut channels: Option<u16> = None;
    let mut bits_per_sample: Option<u16> = None;
    let mut audio_format: Option<u16> = None;
    let mut data_slice: Option<&[u8]> = None;

    while offset + 8 <= wav.len() {
        let chunk_id = &wav[offset..offset + 4];
        let chunk_size = u32::from_le_bytes([
            wav[offset + 4],
            wav[offset + 5],
            wav[offset + 6],
            wav[offset + 7],
        ]) as usize;
        offset += 8;
        let end = offset.saturating_add(chunk_size).min(wav.len());
        let chunk = &wav[offset..end];

        if chunk_id == b"fmt " && chunk.len() >= 16 {
            audio_format = Some(u16::from_le_bytes([chunk[0], chunk[1]]));
            channels = Some(u16::from_le_bytes([chunk[2], chunk[3]]));
            sample_rate = Some(u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]));
            bits_per_sample = Some(u16::from_le_bytes([chunk[14], chunk[15]]));
        } else if chunk_id == b"data" {
            data_slice = Some(chunk);
            break;
        }

        // RIFF chunks are word-aligned (2 bytes).
        offset = end + (chunk_size % 2);
    }

    let sr = sample_rate.ok_or("WAV 缺少 fmt 采样率信息")?;
    let ch = channels.ok_or("WAV 缺少声道数信息")?;
    let bps = bits_per_sample.ok_or("WAV 缺少位深信息")?;
    let fmt = audio_format.unwrap_or(0);
    if fmt != 1 || bps != 16 || sr == 0 || ch == 0 {
        return Err(format!(
            "仅支持 PCM16 WAV（当前格式={fmt}, 位深={bps}, 声道={ch}, 采样率={sr}）"
        ));
    }
    let data = data_slice.ok_or("WAV 缺少 data 音频块")?;

    if ch == 1 {
        return Ok((sr, data.to_vec()));
    }

    // Downmix multi-channel PCM16 to mono by averaging each frame.
    let frame_bytes = usize::from(ch) * 2;
    let mut mono = Vec::with_capacity(data.len() / usize::from(ch));
    for frame in data.chunks_exact(frame_bytes) {
        let mut sum: i32 = 0;
        for c in 0..usize::from(ch) {
            sum += i32::from(i16::from_le_bytes([frame[c * 2], frame[c * 2 + 1]]));
        }
        let avg = (sum / i32::from(ch)).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        mono.extend_from_slice(&avg.to_le_bytes());
    }
    Ok((sr, mono))
}

async fn transcribe_ws_cancellable(
    url: &str,
    payload: Vec<u8>,
    cancel: &mut watch::Receiver<bool>,
    timeout: Duration,
) -> Result<String, SpeechError> {
    if *cancel.borrow() {
        return Err(SpeechError::Cancelled);
    }

    let url = url.to_string();
    tokio::select! {
        biased;
        _ = wait_cancelled(cancel) => Err(SpeechError::Cancelled),
        res = tokio::time::timeout(timeout, async move {
            let (mut ws, _) = tokio_tungstenite::connect_async(&url)
                .await
                .map_err(|e| SpeechError::Connection(format!("连接本地语音引擎失败: {e}")))?;

            for chunk in payload.chunks(WS_CHUNK_BYTES) {
                ws.send(Message::Binary(chunk.to_vec().into()))
                    .await
                    .map_err(|e| SpeechError::Connection(format!("发送音频数据失败: {e}")))?;
            }

            let mut recognized = String::new();
            while let Some(msg_res) = ws.next().await {
                let msg = msg_res
                    .map_err(|e| SpeechError::Connection(format!("读取本地语音识别结果失败: {e}")))?;
                match msg {
                    Message::Text(s) => {
                        recognized = parse_sherpa_ws_text(&s);
                        break;
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }

            let _ = ws.send(Message::Text("Done".into())).await;
            let _ = ws.close(None).await;
            Ok::<String, SpeechError>(recognized)
        }) => {
            res.map_err(|_| SpeechError::Connection("本地语音识别超时（60s）".to_string()))?
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::openai_audio_http::pcm16_to_wav;

    #[test]
    fn strip_sensevoice_tags_removes_metadata_prefixes() {
        assert_eq!(
            strip_sensevoice_tags("<|zh|><|NEUTRAL|><|Speech|><|woitn|>你好世界"),
            "你好世界"
        );
        assert_eq!(strip_sensevoice_tags("  hello world  "), "hello world");
    }

    #[test]
    fn parse_sherpa_ws_text_handles_json_and_plain_text() {
        assert_eq!(
            parse_sherpa_ws_text(r#"{"text": "<|en|><|Speech|>hello vrchat"}"#),
            "hello vrchat"
        );
        assert_eq!(parse_sherpa_ws_text("plain text"), "plain text");
    }

    #[test]
    fn encode_sherpa_ws_payload_writes_header_and_normalized_f32() {
        let pcm = [0x00, 0x40, 0x00, 0x80]; // +16384 (0.5), -32768 (-1.0)
        let buf = encode_sherpa_ws_payload(16_000, &pcm);
        assert_eq!(buf.len(), 8 + 8);
        assert_eq!(i32::from_le_bytes(buf[0..4].try_into().unwrap()), 16_000);
        assert_eq!(i32::from_le_bytes(buf[4..8].try_into().unwrap()), 8);
        let s0 = f32::from_le_bytes(buf[8..12].try_into().unwrap());
        let s1 = f32::from_le_bytes(buf[12..16].try_into().unwrap());
        assert!((s0 - 0.5).abs() < 1e-5);
        assert!((s1 - (-1.0)).abs() < 1e-5);
    }

    #[test]
    fn parse_wav_pcm16_round_trips_mono_and_downmixes_stereo() {
        let mono_pcm = vec![0x01, 0x02, 0xFF, 0x7F];
        let wav = pcm16_to_wav(&mono_pcm, 16_000, 1);
        let (sr, out) = parse_wav_pcm16(&wav).unwrap();
        assert_eq!(sr, 16_000);
        assert_eq!(out, mono_pcm);

        // Stereo frame: (1000, 3000) -> average 2000
        let mut stereo = Vec::new();
        stereo.extend_from_slice(&1000i16.to_le_bytes());
        stereo.extend_from_slice(&3000i16.to_le_bytes());
        let stereo_wav = pcm16_to_wav(&stereo, 16_000, 2);
        let (sr2, mono_out) = parse_wav_pcm16(&stereo_wav).unwrap();
        assert_eq!(sr2, 16_000);
        assert_eq!(i16::from_le_bytes(mono_out[0..2].try_into().unwrap()), 2000);

        assert!(parse_wav_pcm16(b"not a wav").is_err());
    }

    #[test]
    fn build_sherpa_args_generates_expected_flags_per_layout() {
        let dir = PathBuf::from("D:\\models\\test");
        let sv = build_sherpa_args(SherpaAsrLayout::SenseVoice, &dir, 12345, 4);
        assert!(sv.iter().any(|a| a.starts_with("--sense-voice-model=")));
        assert!(sv.iter().any(|a| a == "--sense-voice-use-itn=true"));

        let fnano = build_sherpa_args(SherpaAsrLayout::FunAsrNano, &dir, 12345, 4);
        assert!(fnano
            .iter()
            .any(|a| a.starts_with("--funasr-nano-encoder-adaptor=")));
        assert!(fnano.iter().any(|a| a.starts_with("--funasr-nano-llm=")));

        let qwen = build_sherpa_args(SherpaAsrLayout::Qwen3Asr, &dir, 12345, 4);
        assert!(qwen
            .iter()
            .any(|a| a.starts_with("--qwen3-asr-conv-frontend=")));
        assert!(qwen.iter().any(|a| a.starts_with("--qwen3-asr-decoder=")));
    }

    #[tokio::test]
    async fn ensure_running_reports_clear_error_when_runtime_missing() {
        let mgr = LocalSherpaManager::new();
        let cfg = LocalModelsConfig {
            storage_dir: std::env::temp_dir()
                .join("vrc-nonexistent-sherpa-dir")
                .to_string_lossy()
                .into_owned(),
            ..Default::default()
        };
        let spec = vrc_core::find_local_model_spec("sherpa-sensevoice-small-int8").unwrap();
        let (_tx, rx) = watch::channel(false);
        let err = mgr.ensure_running(&cfg, spec, rx).await.unwrap_err();
        assert!(err.to_string().contains("sherpa-onnx"));
    }

    #[test]
    fn pinned_models_tracks_independent_models_and_resets_activity_on_unpin() {
        let mgr = LocalSherpaManager::new();
        let slot_a = mgr.get_or_create_slot("model-a");
        let slot_b = mgr.get_or_create_slot("model-b");

        let mut pinned = HashSet::new();
        pinned.insert("model-a".to_string());
        pinned.insert("model-b".to_string());
        mgr.set_pinned_models(pinned);

        if let Ok(mut g) = slot_a.last_activity.lock() {
            *g = Instant::now() - Duration::from_secs(30);
        }
        if let Ok(mut g) = slot_b.last_activity.lock() {
            *g = Instant::now() - Duration::from_secs(30);
        }

        // Unpin only model-a: its timer must reset while model-b remains pinned and untouched.
        let mut next = HashSet::new();
        next.insert("model-b".to_string());
        mgr.set_pinned_models(next);

        let guard = mgr.pinned_models.read().unwrap();
        assert!(!guard.contains("model-a"));
        assert!(guard.contains("model-b"));
        drop(guard);

        assert!(slot_a.last_activity_elapsed() < Duration::from_secs(5));
        assert!(slot_b.last_activity_elapsed() >= Duration::from_secs(25));
    }

    #[test]
    fn statuses_snapshot_returns_sorted_active_models_and_omits_stopped() {
        let mgr = LocalSherpaManager::new();
        let slot_z = mgr.get_or_create_slot("z-model");
        let slot_a = mgr.get_or_create_slot("a-model");
        let slot_s = mgr.get_or_create_slot("s-stopped");

        slot_z.set_status(LocalRuntimeStatus::Running {
            model_id: "z-model".to_string(),
            port: 1002,
        });
        slot_a.set_status(LocalRuntimeStatus::Starting {
            model_id: "a-model".to_string(),
        });
        slot_s.set_status(LocalRuntimeStatus::Stopped);

        assert_eq!(
            mgr.statuses_snapshot(),
            vec![
                LocalRuntimeStatus::Starting {
                    model_id: "a-model".to_string(),
                },
                LocalRuntimeStatus::Running {
                    model_id: "z-model".to_string(),
                    port: 1002,
                },
            ]
        );
        assert_eq!(
            mgr.model_status_snapshot("z-model"),
            LocalRuntimeStatus::Running {
                model_id: "z-model".to_string(),
                port: 1002,
            }
        );
        assert_eq!(
            mgr.model_status_snapshot("missing-model"),
            LocalRuntimeStatus::Stopped
        );
    }

    #[tokio::test]
    async fn evict_excess_instances_keeps_active_count_below_cap() {
        let mgr = LocalSherpaManager::new();
        let slot_a = mgr.get_or_create_slot("model-a");
        let slot_b = mgr.get_or_create_slot("model-b");
        let _ = mgr.get_or_create_slot("model-c");

        let now = Instant::now();
        slot_a.set_status(LocalRuntimeStatus::Running {
            model_id: "model-a".to_string(),
            port: 11001,
        });
        *slot_a.last_activity.lock().unwrap() = now - Duration::from_secs(60);

        slot_b.set_status(LocalRuntimeStatus::Starting {
            model_id: "model-b".to_string(),
        });
        *slot_b.last_activity.lock().unwrap() = now - Duration::from_secs(10);

        // Pin model-a so eviction must target the unpinned model-b instead.
        let mut pinned = HashSet::new();
        pinned.insert("model-a".to_string());
        mgr.set_pinned_models(pinned);

        let _admission = mgr.admission.lock().await;
        mgr.evict_excess_instances_excluding("model-c").await;

        assert_eq!(
            mgr.model_status_snapshot("model-a"),
            LocalRuntimeStatus::Running {
                model_id: "model-a".to_string(),
                port: 11001,
            }
        );
        assert_eq!(
            mgr.model_status_snapshot("model-b"),
            LocalRuntimeStatus::Stopped
        );
        assert!(mgr.statuses_snapshot().len() < MAX_CONCURRENT_SHERPA_INSTANCES);
    }

    #[test]
    fn starting_guard_resets_slot_on_drop_unless_disarmed() {
        let slot = SherpaSlot::new("model-x".to_string());
        {
            let _guard = StartingGuard::new(&slot, "model-x");
            assert_eq!(
                slot.status_snapshot(),
                LocalRuntimeStatus::Starting {
                    model_id: "model-x".to_string(),
                }
            );
        }
        assert_eq!(slot.status_snapshot(), LocalRuntimeStatus::Stopped);

        {
            let guard = StartingGuard::new(&slot, "model-x");
            slot.set_status(LocalRuntimeStatus::Running {
                model_id: "model-x".to_string(),
                port: 12000,
            });
            guard.disarm();
        }
        assert_eq!(
            slot.status_snapshot(),
            LocalRuntimeStatus::Running {
                model_id: "model-x".to_string(),
                port: 12000,
            }
        );
    }

    #[test]
    fn pick_eviction_victim_prefers_unpinned_oldest_slot() {
        let now = Instant::now();
        let t_old = now - Duration::from_secs(60);
        let t_mid = now - Duration::from_secs(30);
        let t_new = now - Duration::from_secs(5);

        // Even though pinned_old is older, unpinned_mid must be evicted first.
        let candidates = vec![
            ("pinned_old".to_string(), true, t_old),
            ("unpinned_mid".to_string(), false, t_mid),
            ("unpinned_new".to_string(), false, t_new),
        ];
        assert_eq!(
            pick_eviction_victim_id(&candidates).as_deref(),
            Some("unpinned_mid")
        );

        // When all slots are pinned, fall back to the oldest pinned slot.
        let all_pinned = vec![
            ("pinned_new".to_string(), true, t_new),
            ("pinned_old".to_string(), true, t_old),
        ];
        assert_eq!(
            pick_eviction_victim_id(&all_pinned).as_deref(),
            Some("pinned_old")
        );
    }

    #[tokio::test]
    async fn transcribe_ws_cancellable_aborts_promptly_on_cancel() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();

        // Mock WS server that accepts the connection and stalls without sending a transcript.
        let server = tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                return;
            };
            while let Some(Ok(_)) = ws.next().await {}
        });

        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            let _ = cancel_tx.send(true);
        });

        let url = format!("ws://{addr}");
        let payload = encode_sherpa_ws_payload(16_000, &[0u8; 64]);
        let start = Instant::now();
        let err = transcribe_ws_cancellable(&url, payload, &mut cancel_rx, Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(matches!(err, SpeechError::Cancelled), "unexpected error: {err}");
        assert!(start.elapsed() < Duration::from_secs(2));

        server.abort();
    }
}
