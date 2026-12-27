//! Managed lifecycle controller for local `llama-server.exe` inference processes.
//!
//! Starts `llama-server` lazily on first translation request, binds it to a Windows Job Object
//! ([`vrc_platform::process::ChildJobGuard`]) so no orphan process can ever outlive the app,
//! exposes an authenticated loopback endpoint, and automatically unloads the process after
//! `idle_unload_secs` of inactivity to return RAM/VRAM to VRChat.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use tokio::sync::{watch, Mutex};
use tracing::{debug, info, warn};
use uuid::Uuid;
use vrc_core::{
    LocalHardwareProfile, LocalModelSpec, LocalModelsConfig, LocalRuntimeCheck, LocalRuntimeKind,
};

use crate::local_process::{pick_free_loopback_port, LocalRuntimeStatus, ManagedChild};
use crate::proxy::build_http_client_for_url;
use crate::transport::wait_cancelled;
use crate::SpeechError;

const HEALTH_POLL_INTERVAL: Duration = Duration::from_millis(150);
const HEALTH_STARTUP_TIMEOUT: Duration = Duration::from_secs(45);
const HEALTH_HTTP_TIMEOUT: Duration = Duration::from_secs(2);
const WATCHDOG_INTERVAL: Duration = Duration::from_secs(2);
const LLAMA_CONTEXT_SIZE: &str = "2048";

/// Active authenticated loopback endpoint returned by [`LocalLlamaManager::ensure_running`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalLlamaEndpoint {
    pub chat_completions_url: String,
    pub api_key: String,
    pub port: u16,
}

/// Resets the manager's status back to [`LocalRuntimeStatus::Stopped`] on drop unless disarmed
/// after the spawned server reaches [`LocalRuntimeStatus::Running`].
struct StartingGuard<'a> {
    mgr: &'a LocalLlamaManager,
    armed: bool,
}

impl<'a> StartingGuard<'a> {
    fn new(mgr: &'a LocalLlamaManager, model_id: &str) -> Self {
        mgr.set_status(LocalRuntimeStatus::Starting {
            model_id: model_id.to_string(),
        });
        Self { mgr, armed: true }
    }

    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for StartingGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.mgr.set_status(LocalRuntimeStatus::Stopped);
        }
    }
}

struct RunningServer {
    model_id: String,
    model_path: PathBuf,
    hardware_profile: LocalHardwareProfile,
    port: u16,
    api_key: String,
    idle_unload_secs: u64,
    proc: ManagedChild,
}

impl RunningServer {
    fn is_alive(&mut self) -> bool {
        self.proc.is_alive()
    }

    fn endpoint(&self) -> LocalLlamaEndpoint {
        LocalLlamaEndpoint {
            chat_completions_url: format!("http://127.0.0.1:{}/v1/chat/completions", self.port),
            api_key: self.api_key.clone(),
            port: self.port,
        }
    }

    fn stop_sync(&mut self) {
        self.proc.stop_sync();
    }

    async fn stop_and_wait(&mut self) {
        self.proc.stop_and_wait().await;
    }
}

/// Shared coordinator managing a single lazily-started `llama-server` instance.
pub struct LocalLlamaManager {
    state: Mutex<Option<RunningServer>>,
    status: Arc<StdMutex<LocalRuntimeStatus>>,
    keep_alive: Arc<AtomicBool>,
    last_activity: Arc<StdMutex<Instant>>,
    watchdog_started: AtomicBool,
}

impl Default for LocalLlamaManager {
    fn default() -> Self {
        Self::new()
    }
}

impl LocalLlamaManager {
    /// Create a new idle [`LocalLlamaManager`] without spawning any child process.
    pub fn new() -> Self {
        Self {
            state: Mutex::new(None),
            status: Arc::new(StdMutex::new(LocalRuntimeStatus::Stopped)),
            keep_alive: Arc::new(AtomicBool::new(false)),
            last_activity: Arc::new(StdMutex::new(Instant::now())),
            watchdog_started: AtomicBool::new(false),
        }
    }

    /// Read the latest runtime status without awaiting the async mutex (safe for UI ticks).
    pub fn status_snapshot(&self) -> LocalRuntimeStatus {
        self.status
            .lock()
            .map(|g| g.clone())
            .unwrap_or(LocalRuntimeStatus::Stopped)
    }

    /// Pin or unpin the managed server against idle unloading.
    ///
    /// While `active` is `true` (at least one Speak or Translate HUD is open), the watchdog will
    /// never unload the running server for inactivity. When `active` transitions from `true` to
    /// `false` (both HUDs are closed), the inactivity timestamp is reset immediately so the
    /// configured `idle_unload_secs` countdown (default 50s) starts from that moment.
    pub fn set_keep_alive(&self, active: bool) {
        let prev = self.keep_alive.swap(active, Ordering::AcqRel);
        if active || prev {
            self.mark_activity();
        }
    }

    /// Refresh the last-used timestamp if a server is currently running.
    pub async fn touch(&self) {
        self.mark_activity();
    }

    fn mark_activity(&self) {
        if let Ok(mut g) = self.last_activity.lock() {
            *g = Instant::now();
        }
    }

    /// Ensure `llama-server` is running with `spec` and `local_cfg`, starting or restarting it as
    /// needed, and wait until `GET /health` reports ready.
    pub async fn ensure_running(
        self: &Arc<Self>,
        local_cfg: &LocalModelsConfig,
        spec: &LocalModelSpec,
        mut cancel: watch::Receiver<bool>,
    ) -> Result<LocalLlamaEndpoint, SpeechError> {
        if spec.runtime != LocalRuntimeKind::LlamaServer {
            return Err(SpeechError::InvalidConfig(format!(
                "模型「{}」不是本地翻译/对话模型",
                spec.display_name
            )));
        }

        let exe_path = local_cfg.llama_server_exe_path();
        match local_cfg.inspect_llama_runtime() {
            LocalRuntimeCheck::Ready => {}
            LocalRuntimeCheck::Missing => {
                return Err(SpeechError::InvalidConfig(format!(
                    "尚未安装本地推理引擎 llama-server.exe，请前往「管理服务商 -> 本地模型」自动下载，或手动解压放入 {}",
                    local_cfg.llama_runtime_dir().display()
                )));
            }
            LocalRuntimeCheck::Invalid(reason) => {
                return Err(SpeechError::InvalidConfig(format!(
                    "本地推理引擎 llama-server.exe 无效（{reason}），请重新下载或手动替换 {}",
                    exe_path.display()
                )));
            }
        }

        let model_path = local_cfg.model_file_path(spec);
        if !model_path.is_file() {
            return Err(SpeechError::InvalidConfig(format!(
                "本地模型「{}」尚未下载，请前往「设置 -> 模型设置 -> 本地模型」下载",
                spec.display_name
            )));
        }

        let mut guard = self.state.lock().await;

        // Reuse existing healthy server if model path and hardware profile match.
        if let Some(running) = guard.as_mut() {
            if running.model_id == spec.id
                && running.model_path == model_path
                && running.hardware_profile == local_cfg.hardware_profile
                && running.is_alive()
            {
                running.idle_unload_secs = local_cfg.effective_idle_unload_secs();
                self.mark_activity();
                return Ok(running.endpoint());
            }
        }
        if let Some(mut old) = guard.take() {
            info!(
                old_model = %old.model_id,
                new_model = %spec.id,
                "Restarting managed llama-server for new model or hardware profile"
            );
            old.stop_and_wait().await;
        }

        let starting_guard = StartingGuard::new(self, spec.id);

        let port = pick_free_loopback_port()
            .map_err(|e| SpeechError::Connection(format!("无法分配本地空闲端口: {e}")))?;
        let api_key = format!("vrc-local-{}", Uuid::new_v4().simple());
        let logical_cpus = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        let threads = local_cfg
            .hardware_profile
            .recommended_threads(logical_cpus);
        let gpu_layers = local_cfg.hardware_profile.gpu_layers();

        let args = vec![
            "-m".to_string(),
            model_path.to_string_lossy().into_owned(),
            "--host".to_string(),
            "127.0.0.1".to_string(),
            "--port".to_string(),
            port.to_string(),
            "--api-key".to_string(),
            api_key.clone(),
            "--n-gpu-layers".to_string(),
            gpu_layers.to_string(),
            "--threads".to_string(),
            threads.to_string(),
            "--ctx-size".to_string(),
            LLAMA_CONTEXT_SIZE.to_string(),
            "--no-webui".to_string(),
        ];

        let mut proc = ManagedChild::spawn(&exe_path, &args, "llama-server")
            .map_err(|e| SpeechError::Connection(format!("启动本地 llama-server 失败: {e}")))?;

        info!(
            model = %spec.id,
            port,
            gpu_layers,
            threads,
            "Spawned managed llama-server; waiting for /health"
        );

        let health_url = format!("http://127.0.0.1:{port}/health");
        wait_for_health(&health_url, &mut proc, &mut cancel).await?;

        let running = RunningServer {
            model_id: spec.id.to_string(),
            model_path,
            hardware_profile: local_cfg.hardware_profile,
            port,
            api_key,
            idle_unload_secs: local_cfg.effective_idle_unload_secs(),
            proc,
        };
        let endpoint = running.endpoint();
        *guard = Some(running);
        self.mark_activity();
        self.set_status(LocalRuntimeStatus::Running {
            model_id: spec.id.to_string(),
            port,
        });
        starting_guard.disarm();
        drop(guard);

        self.ensure_watchdog();
        Ok(endpoint)
    }

    /// Immediately terminate the running `llama-server` process to free RAM and VRAM.
    pub async fn unload_now(&self) {
        let mut guard = self.state.lock().await;
        if let Some(mut running) = guard.take() {
            info!(
                model = %running.model_id,
                port = running.port,
                "Unloading managed llama-server"
            );
            running.stop_and_wait().await;
        }
        self.set_status(LocalRuntimeStatus::Stopped);
    }

    /// Synchronous shutdown helper suitable for application teardown paths.
    pub fn shutdown_blocking(&self) {
        if let Ok(mut guard) = self.state.try_lock() {
            if let Some(mut running) = guard.take() {
                info!(model = %running.model_id, "Shutting down managed llama-server");
                running.stop_sync();
            }
        }
        self.set_status(LocalRuntimeStatus::Stopped);
    }

    fn set_status(&self, next: LocalRuntimeStatus) {
        if let Ok(mut g) = self.status.lock() {
            *g = next;
        }
    }

    fn ensure_watchdog(self: &Arc<Self>) {
        if self.watchdog_started.swap(true, Ordering::AcqRel) {
            return;
        }
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(WATCHDOG_INTERVAL).await;
                let Some(mgr) = weak.upgrade() else {
                    break;
                };
                let mut guard = mgr.state.lock().await;
                let Some(running) = guard.as_mut() else {
                    continue;
                };
                if !running.is_alive() {
                    warn!(model = %running.model_id, "Managed llama-server exited unexpectedly");
                    *guard = None;
                    mgr.set_status(LocalRuntimeStatus::Stopped);
                    continue;
                }
                if mgr.keep_alive.load(Ordering::Acquire) {
                    continue;
                }
                let elapsed = mgr
                    .last_activity
                    .lock()
                    .map(|t| t.elapsed())
                    .unwrap_or_default();
                let timeout = Duration::from_secs(running.idle_unload_secs);
                if elapsed >= timeout {
                    info!(
                        model = %running.model_id,
                        idle_secs = timeout.as_secs(),
                        "Auto-unloading idle llama-server to free RAM/VRAM"
                    );
                    running.stop_sync();
                    *guard = None;
                    mgr.set_status(LocalRuntimeStatus::Stopped);
                }
            }
        });
    }
}

async fn wait_for_health(
    health_url: &str,
    child: &mut ManagedChild,
    cancel: &mut watch::Receiver<bool>,
) -> Result<(), SpeechError> {
    let client = build_http_client_for_url(health_url, HEALTH_HTTP_TIMEOUT)
        .map_err(|e| SpeechError::Connection(format!("创建健康检查客户端失败: {e}")))?;

    let deadline = Instant::now() + HEALTH_STARTUP_TIMEOUT;
    loop {
        if *cancel.borrow() {
            return Err(SpeechError::Cancelled);
        }
        if let Ok(Some(status)) = child.try_wait() {
            return Err(SpeechError::Connection(format!(
                "本地 llama-server 启动后提前退出（exit {:?}），请尝试切换为「纯 CPU」档位或重新下载模型",
                status.code()
            )));
        }
        if Instant::now() >= deadline {
            return Err(SpeechError::Connection(
                "本地 llama-server 启动超时（模型加载过慢或硬件不兼容）".to_string(),
            ));
        }

        let probe = tokio::select! {
            biased;
            _ = wait_cancelled(cancel) => return Err(SpeechError::Cancelled),
            res = client.get(health_url).send() => res,
        };
        if let Ok(resp) = probe {
            if resp.status().is_success() {
                debug!("Managed llama-server /health ready");
                return Ok(());
            }
        }

        tokio::select! {
            biased;
            _ = wait_cancelled(cancel) => return Err(SpeechError::Cancelled),
            _ = tokio::time::sleep(HEALTH_POLL_INTERVAL) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn ensure_watchdog_is_singleton() {
        let mgr = Arc::new(LocalLlamaManager::new());
        assert!(!mgr.watchdog_started.load(Ordering::Acquire));
        mgr.ensure_watchdog();
        assert!(mgr.watchdog_started.load(Ordering::Acquire));
        mgr.ensure_watchdog();
        assert!(mgr.watchdog_started.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn ensure_running_rejects_non_llama_model_spec() {
        let mgr = Arc::new(LocalLlamaManager::new());
        let cfg = LocalModelsConfig::default();
        let spec = vrc_core::find_local_model_spec("sherpa-funasr-nano-int8").unwrap();
        let (_tx, rx) = watch::channel(false);
        let err = mgr.ensure_running(&cfg, spec, rx).await.unwrap_err();
        assert!(matches!(err, SpeechError::InvalidConfig(_)));
        assert_eq!(mgr.status_snapshot(), LocalRuntimeStatus::Stopped);
    }

    #[tokio::test]
    async fn ensure_running_reports_clear_error_when_runtime_missing() {
        let mgr = Arc::new(LocalLlamaManager::new());
        let cfg = LocalModelsConfig {
            storage_dir: std::env::temp_dir()
                .join("vrc-nonexistent-local-models-test")
                .to_string_lossy()
                .into_owned(),
            ..Default::default()
        };
        let spec = vrc_core::find_local_model_spec("qwen3-1.7b-q4").unwrap();
        let (_tx, rx) = watch::channel(false);
        let err = mgr.ensure_running(&cfg, spec, rx).await.unwrap_err();
        assert!(matches!(err, SpeechError::InvalidConfig(_)));
        assert_eq!(mgr.status_snapshot(), LocalRuntimeStatus::Stopped);
    }

    #[test]
    fn starting_guard_resets_status_on_drop_unless_disarmed() {
        let mgr = LocalLlamaManager::new();
        {
            let _guard = StartingGuard::new(&mgr, "qwen3-1.7b-q4");
            assert_eq!(
                mgr.status_snapshot(),
                LocalRuntimeStatus::Starting {
                    model_id: "qwen3-1.7b-q4".to_string()
                }
            );
        }
        assert_eq!(mgr.status_snapshot(), LocalRuntimeStatus::Stopped);

        {
            let guard = StartingGuard::new(&mgr, "qwen3-1.7b-q4");
            mgr.set_status(LocalRuntimeStatus::Running {
                model_id: "qwen3-1.7b-q4".to_string(),
                port: 12345,
            });
            guard.disarm();
        }
        assert_eq!(
            mgr.status_snapshot(),
            LocalRuntimeStatus::Running {
                model_id: "qwen3-1.7b-q4".to_string(),
                port: 12345,
            }
        );
    }

    #[test]
    fn keep_alive_blocks_unload_and_close_resets_activity_timer() {
        let mgr = LocalLlamaManager::new();
        assert!(!mgr.keep_alive.load(Ordering::Acquire));
        assert_eq!(vrc_core::DEFAULT_IDLE_UNLOAD_SECS, 50);

        // Opening any HUD pins the runtime against idle unloading.
        mgr.set_keep_alive(true);
        assert!(mgr.keep_alive.load(Ordering::Acquire));

        // Simulate elapsed time while HUD was open; closing both HUDs must reset last_activity
        // so the configured idle_unload_secs countdown starts fresh from close time.
        if let Ok(mut g) = mgr.last_activity.lock() {
            *g = Instant::now() - Duration::from_secs(30);
        }
        mgr.set_keep_alive(false);
        assert!(!mgr.keep_alive.load(Ordering::Acquire));
        let elapsed = mgr.last_activity.lock().unwrap().elapsed();
        assert!(elapsed < Duration::from_secs(5));

        // Re-opening a HUD pins the runtime again.
        mgr.set_keep_alive(true);
        assert!(mgr.keep_alive.load(Ordering::Acquire));
    }
}
