//! Microphone capture worker (`cpal` WASAPI) and input device enumeration for the Speak channel.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use cpal::traits::{DeviceTrait, HostTrait};
use cpal::Device;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use vrc_core::AudioConfig;

use crate::{cpal_input, AudioError, AudioEvent, RawPcmTap};

/// Active microphone capture handle (`Send + Sync`).
///
/// The underlying `cpal::Stream` lives on a dedicated OS thread so it is always created and
/// dropped on the same thread (COM/WASAPI safe) while allowing async tasks to hold the handle.
/// Dropping this handle immediately stops hardware capture.
pub struct MicCaptureHandle {
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    device_name: String,
    generation: Arc<AtomicUsize>,
}

impl MicCaptureHandle {
    /// Human-readable friendly name of the currently active microphone device.
    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    /// Ask the capture worker to reset VAD state and clear its Pre-roll buffer.
    pub fn request_vad_reset(&self) {
        self.reset_generation();
    }

    /// Events already in flight may arrive after the reset. Consumers of the tagged
    /// stream must reject speech older than this value, but accept later capture gaps.
    pub fn reset_generation(&self) -> usize {
        self.generation
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1)
    }
}

impl Drop for MicCaptureHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

/// Enumerate available input (microphone) device names on the current host.
pub fn list_input_devices() -> Vec<String> {
    let host = cpal::default_host();
    let Ok(devices) = host.input_devices() else {
        return Vec::new();
    };
    devices.filter_map(|d| d.name().ok()).collect()
}

fn select_input_device(requested: &str) -> Result<(Device, String), AudioError> {
    let host = cpal::default_host();
    let trimmed = requested.trim();

    if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("default") {
        if let Some((dev, name)) = host
            .input_devices()
            .ok()
            .and_then(|devices| cpal_input::select_device(devices, trimmed))
        {
            info!(device = %name, requested = %trimmed, "Matched configured microphone device");
            return Ok((dev, name));
        }
        warn!(requested = %trimmed, "Configured microphone device not found; falling back to default input device");
    }

    let device = host
        .default_input_device()
        .ok_or(AudioError::NoInputDevice)?;
    let name = device.name().unwrap_or_else(|_| "默认麦克风".to_string());
    Ok((device, name))
}

/// Start capturing from the preferred/configured microphone, resampling to 16 kHz mono PCM16,
/// emitting ~20 Hz raw input waveform levels, and gating audio through the local `earshot` VAD.
pub fn start_mic_capture(
    audio_cfg: &AudioConfig,
    event_tx: mpsc::Sender<AudioEvent>,
) -> Result<MicCaptureHandle, AudioError> {
    start_capture(audio_cfg, event_tx, None)
}

/// Like `start_mic_capture`, retaining the capture epoch through the async queue.
pub fn start_tagged_mic_capture(
    audio_cfg: &AudioConfig,
    event_tx: mpsc::Sender<(usize, AudioEvent)>,
) -> Result<MicCaptureHandle, AudioError> {
    start_capture(audio_cfg, event_tx, None)
}

/// Like [`start_tagged_mic_capture`], with an optional pre-VAD raw 16 kHz mono PCM16 frame tap
/// (used in `--debug` mode to record `_origin.wav` alongside `_vad.wav`).
pub fn start_tagged_mic_capture_with_tap(
    audio_cfg: &AudioConfig,
    event_tx: mpsc::Sender<(usize, AudioEvent)>,
    raw_tap: Option<RawPcmTap>,
) -> Result<MicCaptureHandle, AudioError> {
    start_capture(audio_cfg, event_tx, raw_tap)
}

fn start_capture<T: crate::output::CaptureEvent>(
    audio_cfg: &AudioConfig,
    event_tx: mpsc::Sender<T>,
    raw_tap: Option<RawPcmTap>,
) -> Result<MicCaptureHandle, AudioError> {
    let audio_cfg = audio_cfg.clone();
    let generation = Arc::new(AtomicUsize::new(0));
    let worker_generation = Arc::clone(&generation);

    let (ready_tx, ready_rx) = std_mpsc::sync_channel::<Result<String, AudioError>>(1);
    let stop = Arc::new(AtomicBool::new(false));
    let worker_stop = Arc::clone(&stop);
    let worker = thread::Builder::new()
        .name("vrc-mic-capture".to_string())
        .spawn(move || {
            let init = || -> Result<(cpal_input::Input<T>, String), AudioError> {
                let (device, device_name) = select_input_device(&audio_cfg.microphone_device)?;
                let supported = device
                    .default_input_config()
                    .map_err(|e| AudioError::StreamBuild(e.to_string()))?;
                let sample_rate = supported.sample_rate().0;
                let channels = supported.channels();
                let sample_format = supported.sample_format();

                let input = cpal_input::open(
                    device,
                    supported,
                    &audio_cfg,
                    worker_generation,
                    event_tx,
                    raw_tap,
                )?;
                info!(
                    device = %device_name,
                    sample_rate,
                    channels,
                    ?sample_format,
                    "Microphone capture started"
                );
                Ok((input, device_name))
            };

            match init() {
                Ok((input, name)) => {
                    let _ = ready_tx.send(Ok(name));
                    input.run(&worker_stop, false);
                    debug!("Microphone capture stream stopped and released");
                }
                Err(err) => {
                    let _ = ready_tx.send(Err(err));
                }
            }
        })
        .map_err(|e| AudioError::StreamBuild(format!("failed to spawn mic thread: {e}")))?;

    match ready_rx.recv() {
        Ok(Ok(device_name)) => Ok(MicCaptureHandle {
            stop,
            worker: Some(worker),
            device_name,
            generation,
        }),
        Ok(Err(err)) => {
            let _ = worker.join();
            Err(err)
        }
        Err(_) => {
            let _ = worker.join();
            Err(AudioError::StreamBuild(
                "microphone capture thread exited unexpectedly".to_string(),
            ))
        }
    }
}
