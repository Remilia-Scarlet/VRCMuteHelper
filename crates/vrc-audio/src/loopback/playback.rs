//! Explicit playback-device system-mix loopback capture via `cpal` + silence pump.

use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::Arc;

use cpal::traits::{DeviceTrait, HostTrait};
use cpal::Device;
use tokio::sync::mpsc;
use tracing::{info, warn};
use vrc_core::AudioConfig;

use super::LoopbackStatus;
use crate::{cpal_input, output::CaptureEvent, AudioError, AudioEvent};

/// Enumerate available playback (output) device names on the current host.
pub fn list_output_devices() -> Vec<String> {
    let host = cpal::default_host();
    let Ok(devices) = host.output_devices() else {
        return Vec::new();
    };
    devices.filter_map(|d| d.name().ok()).collect()
}

fn select_output_device(requested: &str) -> Result<(Device, String), AudioError> {
    let host = cpal::default_host();
    let trimmed = requested.trim();

    if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("default") {
        if let Some((dev, name)) = host
            .output_devices()
            .ok()
            .and_then(|devices| cpal_input::select_device(devices, trimmed))
        {
            info!(device = %name, requested = %trimmed, "Matched configured playback device for loopback");
            return Ok((dev, name));
        }
        warn!(
            requested = %trimmed,
            "Configured playback device not found; falling back to default output device"
        );
    }

    let device = host
        .default_output_device()
        .ok_or(AudioError::NoOutputDevice)?;
    let name = device.name().unwrap_or_else(|_| "默认播放设备".to_string());
    Ok((device, name))
}

pub(super) fn capture(
    cfg: &AudioConfig,
    stop: &AtomicBool,
    generation: Arc<AtomicUsize>,
    tx: mpsc::Sender<impl CaptureEvent>,
) -> Result<(), AudioError> {
    let (device, device_name) = select_output_device(&cfg.fallback_playback_device)?;
    let supported = device
        .default_output_config()
        .map_err(|e| AudioError::StreamBuild(e.to_string()))?;
    // On WASAPI cpal enables LOOPBACK for an input stream on an output device.
    let mut input = cpal_input::open(device, supported, cfg, generation, tx, None)?;
    info!(device = %device_name, "Playback loopback capture started");
    input
        .output
        .emit(AudioEvent::SourceStatus(LoopbackStatus::PlaybackAttached {
            device_name,
            fallback: false,
        }));
    input.run(stop, true);
    Ok(())
}
