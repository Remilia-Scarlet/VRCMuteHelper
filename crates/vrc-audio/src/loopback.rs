//! Loopback audio capture entry points, status reporting, and capture handles.
//!
//! Splits backend responsibilities across three internal submodules:
//! - `supervisor`: Selects process-tree loopback vs. explicit playback loopback without ever
//!   silently broadening process loopback into full system mix on error.
//! - `process_wasapi`: Windows Build 20348+ `VRChat.exe` process-tree capture + 50 ms silence pump.
//! - `playback`: Explicit `cpal` playback device loopback + silence pump.

mod playback;
#[cfg(windows)]
mod process_wasapi;
mod supervisor;

pub use playback::list_output_devices;
pub use supervisor::{start_loopback_capture, start_tagged_loopback_capture};

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;

/// Current attachment state of the Translate loopback audio source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoopbackStatus {
    /// Searching for target process (e.g. `VRChat.exe`) to start.
    WaitingForProcess(String),
    /// Actively capturing process tree audio for `(process_name, pid)`.
    ProcessAttached { process_name: String, pid: u32 },
    /// Actively capturing system playback device loopback.
    PlaybackAttached { device_name: String, fallback: bool },
}

impl LoopbackStatus {
    /// Concise Chinese label for the Translate HUD header.
    pub fn hud_label(&self) -> String {
        match self {
            LoopbackStatus::WaitingForProcess(name) => format!("等待 {name}"),
            LoopbackStatus::ProcessAttached { process_name, .. } => process_name.clone(),
            LoopbackStatus::PlaybackAttached {
                device_name,
                fallback,
            } => {
                let short = shorten_device_name(device_name);
                if *fallback {
                    format!("回退设备 · {short}")
                } else {
                    format!("设备环回 · {short}")
                }
            }
        }
    }
}

fn shorten_device_name(name: &str) -> String {
    let trimmed = name.trim();
    if trimmed.chars().count() <= 18 {
        return trimmed.to_string();
    }
    let prefix: String = trimmed.chars().take(17).collect();
    format!("{prefix}…")
}

/// Active loopback capture handle (`Send + Sync`).
///
/// Dropping this handle immediately stops the background capture thread and releases WASAPI/cpal
/// resources.
pub struct LoopbackCaptureHandle {
    stop_flag: Arc<AtomicBool>,
    generation: Arc<AtomicUsize>,
    worker: Option<JoinHandle<()>>,
}

impl LoopbackCaptureHandle {
    /// Signal the background capture thread to exit immediately without blocking the caller.
    ///
    /// Callers running on an async runtime (e.g. Tokio) can call `signal_stop()` and then move
    /// the handle into `tokio::task::spawn_blocking(move || drop(handle))` so a stalled WASAPI
    /// activation never blocks an async worker thread.
    pub fn signal_stop(&self) {
        self.stop_flag.store(true, Ordering::Release);
    }

    /// Ask the loopback pipeline to reset its local VAD state and Pre-roll buffer immediately.
    pub fn request_vad_reset(&self) {
        self.reset_generation();
    }

    /// Request a reset and return the minimum acceptable speech generation.
    /// Capture gaps can advance this counter independently of user resets.
    pub fn reset_generation(&self) -> usize {
        self.generation
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1)
    }
}

impl Drop for LoopbackCaptureHandle {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

/// Find the first live running process ID matching `exe_name` (case-insensitive, e.g. `"VRChat.exe"`).
pub fn find_process_id_by_name(exe_name: &str) -> Option<u32> {
    #[cfg(windows)]
    {
        process_wasapi::find_process_id_by_name(exe_name)
    }
    #[cfg(not(windows))]
    {
        let _ = exe_name;
        None
    }
}

/// Find all live running process IDs matching `exe_name` (case-insensitive, e.g. `"VRChat.exe"`).
pub fn find_process_ids_by_name(exe_name: &str) -> Vec<u32> {
    #[cfg(windows)]
    {
        process_wasapi::find_process_ids_by_name(exe_name)
    }
    #[cfg(not(windows))]
    {
        let _ = exe_name;
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_lookup_finds_self_or_missing_cleanly() {
        assert!(find_process_id_by_name("__nonexistent_vrcmutehelper_proc__.exe").is_none());
        #[cfg(windows)]
        {
            if let Ok(exe) = std::env::current_exe() {
                if let Some(name) = exe.file_name().and_then(|n| n.to_str()) {
                    assert!(
                        find_process_id_by_name(name).is_some(),
                        "expected to find current test process {name}"
                    );
                }
            }
        }
    }

    #[test]
    fn loopback_status_labels_are_concise() {
        assert_eq!(
            LoopbackStatus::WaitingForProcess("VRChat.exe".into()).hud_label(),
            "等待 VRChat.exe"
        );
        assert_eq!(
            LoopbackStatus::ProcessAttached {
                process_name: "VRChat.exe".into(),
                pid: 42
            }
            .hud_label(),
            "VRChat.exe"
        );
        assert!(LoopbackStatus::PlaybackAttached {
            device_name: "Headphones (Oculus Virtual Audio Device)".into(),
            fallback: true
        }
        .hud_label()
        .starts_with("回退设备 · "));
    }
}
