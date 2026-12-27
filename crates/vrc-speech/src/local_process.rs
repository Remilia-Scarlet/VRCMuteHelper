//! Shared child-process lifecycle helpers for managed local inference engines.
//!
//! Provides a unified [`LocalRuntimeStatus`] snapshot enum, loopback port selection, and
//! [`ManagedChild`] wrapping `tokio::process::Child` together with a Windows Job Object
//! ([`vrc_platform::process::ChildJobGuard`]) so no orphan inference process can outlive the app.

use std::net::TcpListener;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use tokio::process::{Child, Command};
use tracing::warn;
use vrc_platform::process::ChildJobGuard;

/// Grace period to wait after issuing `start_kill()` before giving up on process exit.
pub(crate) const STOP_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

/// Non-blocking snapshot of a managed local inference server (`llama-server` or `sherpa-onnx`)
/// exposed for UI status display and lifecycle decisions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalRuntimeStatus {
    /// No server process is running for this engine/slot (0 RAM / 0 VRAM used).
    Stopped,
    /// Spawning the process and loading model weights into memory.
    Starting { model_id: String },
    /// Healthy and serving requests on loopback.
    Running { model_id: String, port: u16 },
}

/// Managed child process paired with an optional OS lifetime guard (`ChildJobGuard`).
///
/// Automatically requests termination when dropped, complementing the kernel Job Object that
/// guarantees cleanup even on abrupt parent crashes.
pub(crate) struct ManagedChild {
    child: Child,
    _job_guard: Option<ChildJobGuard>,
}

impl ManagedChild {
    /// Spawn `exe_path` with `args` detached from console/stdio and attached to a
    /// [`ChildJobGuard`] when available. `label` identifies the engine in diagnostic logs.
    pub(crate) fn spawn(exe_path: &Path, args: &[String], label: &str) -> std::io::Result<Self> {
        let mut cmd = Command::new(exe_path);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        if let Some(runtime_dir) = exe_path.parent() {
            cmd.current_dir(runtime_dir);
        }

        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let child = cmd.spawn()?;
        let job_guard = match ChildJobGuard::new() {
            Ok(jg) => {
                if let Some(pid) = child.id() {
                    if let Err(err) = jg.assign_pid(pid) {
                        warn!(%err, pid, engine = label, "Failed to assign child process to ChildJobGuard");
                    }
                }
                Some(jg)
            }
            Err(err) => {
                warn!(%err, engine = label, "Failed to create ChildJobGuard for child process");
                None
            }
        };

        Ok(Self {
            child,
            _job_guard: job_guard,
        })
    }

    /// Poll whether the child process has exited without blocking.
    pub(crate) fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    /// Return `true` if the child process is still running.
    pub(crate) fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// Initiate asynchronous termination without waiting for exit.
    pub(crate) fn stop_sync(&mut self) {
        let _ = self.child.start_kill();
    }

    /// Terminate the child process and wait up to [`STOP_WAIT_TIMEOUT`] for it to exit.
    pub(crate) async fn stop_and_wait(&mut self) {
        self.stop_sync();
        let _ = tokio::time::timeout(STOP_WAIT_TIMEOUT, self.child.wait()).await;
    }
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        self.stop_sync();
    }
}

/// Bind an ephemeral port on `127.0.0.1` and return its port number.
pub(crate) fn pick_free_loopback_port() -> std::io::Result<u16> {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    Ok(listener.local_addr()?.port())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pick_free_loopback_port_returns_nonzero() {
        let port = pick_free_loopback_port().expect("free port");
        assert!(port > 0);
    }
}
