use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, SampleFormat, StreamConfig};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use vrc_core::AudioConfig;

use crate::resampler::{frame_level_normalized, MonoResampler};
use crate::vad::{EarshotVad, VadGate};
use crate::{AudioError, AudioEvent};

/// Emit a normalized waveform bar sample every 3 frames (48 ms ≈ 20.8 Hz).
const LEVEL_EMIT_INTERVAL_FRAMES: u32 = 3;

/// Active microphone capture handle (`Send + Sync`).
///
/// The underlying `cpal::Stream` lives on a dedicated OS thread so it is always created and
/// dropped on the same thread (COM/WASAPI safe) while allowing async tasks to hold the handle.
/// Dropping this handle immediately stops hardware capture.
pub struct MicCaptureHandle {
    stop_tx: Option<std_mpsc::SyncSender<()>>,
    worker: Option<JoinHandle<()>>,
    device_name: String,
    reset_flag: Arc<AtomicBool>,
}

impl MicCaptureHandle {
    /// Human-readable friendly name of the currently active microphone device.
    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    /// Ask the audio callback thread to reset VAD state and clear its Pre-roll buffer immediately.
    pub fn request_vad_reset(&self) {
        self.reset_flag.store(true, Ordering::Release);
    }
}

impl Drop for MicCaptureHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.try_send(());
        }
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
    devices
        .filter_map(|d| d.name().ok())
        .collect()
}

fn select_input_device(requested: &str) -> Result<(Device, String), AudioError> {
    let host = cpal::default_host();
    let trimmed = requested.trim();

    if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("default") {
        let lower = trimmed.to_lowercase();
        if let Ok(devices) = host.input_devices() {
            for dev in devices {
                if let Ok(name) = dev.name() {
                    if name.to_lowercase().contains(&lower) {
                        info!(device = %name, requested = %trimmed, "Matched configured microphone device");
                        return Ok((dev, name));
                    }
                }
            }
        }
        warn!(requested = %trimmed, "Configured microphone device not found; falling back to default input device");
    }

    let device = host
        .default_input_device()
        .ok_or(AudioError::NoInputDevice)?;
    let name = device
        .name()
        .unwrap_or_else(|_| "默认麦克风".to_string());
    Ok((device, name))
}

struct CapturePipeline {
    resampler: MonoResampler,
    vad_gate: VadGate<EarshotVad>,
    reset_flag: Arc<AtomicBool>,
    tx: mpsc::Sender<AudioEvent>,
    frame_events_scratch: Vec<AudioEvent>,
    level_accum_frames: u32,
    level_peak: f32,
}

impl CapturePipeline {
    fn new(
        sample_rate: u32,
        channels: u16,
        audio_cfg: &AudioConfig,
        reset_flag: Arc<AtomicBool>,
        tx: mpsc::Sender<AudioEvent>,
    ) -> Result<Self, AudioError> {
        Ok(Self {
            resampler: MonoResampler::new(sample_rate, channels)?,
            vad_gate: VadGate::new(EarshotVad::new(), audio_cfg),
            reset_flag,
            tx,
            frame_events_scratch: Vec::with_capacity(32),
            level_accum_frames: 0,
            level_peak: 0.0,
        })
    }

    fn process_f32(&mut self, data: &[f32]) {
        if self.reset_flag.swap(false, Ordering::AcqRel) {
            self.resampler.reset();
            self.vad_gate.reset();
            self.level_accum_frames = 0;
            self.level_peak = 0.0;
        }

        let vad_gate = &mut self.vad_gate;
        let scratch = &mut self.frame_events_scratch;
        let tx = &self.tx;
        let level_accum_frames = &mut self.level_accum_frames;
        let level_peak = &mut self.level_peak;

        self.resampler.push_interleaved_f32(data, |frame_256| {
            let level = frame_level_normalized(&frame_256);
            if level > *level_peak {
                *level_peak = level;
            }
            *level_accum_frames += 1;
            if *level_accum_frames >= LEVEL_EMIT_INTERVAL_FRAMES {
                let _ = tx.try_send(AudioEvent::InputLevel(*level_peak));
                *level_accum_frames = 0;
                *level_peak = 0.0;
            }

            scratch.clear();
            vad_gate.process_frame(frame_256, scratch);
            for ev in scratch.drain(..) {
                let _ = tx.try_send(ev);
            }
        });
    }
}

/// Start capturing from the preferred/configured microphone, resampling to 16 kHz mono PCM16,
/// emitting ~20 Hz raw input waveform levels, and gating audio through the local `earshot` VAD.
pub fn start_mic_capture(
    audio_cfg: &AudioConfig,
    event_tx: mpsc::Sender<AudioEvent>,
) -> Result<MicCaptureHandle, AudioError> {
    let audio_cfg = audio_cfg.clone();
    let reset_flag = Arc::new(AtomicBool::new(false));
    let worker_reset = Arc::clone(&reset_flag);

    let (ready_tx, ready_rx) = std_mpsc::sync_channel::<Result<String, AudioError>>(1);
    let (stop_tx, stop_rx) = std_mpsc::sync_channel::<()>(1);

    let worker = thread::Builder::new()
        .name("vrc-mic-capture".to_string())
        .spawn(move || {
            let init = || -> Result<(cpal::Stream, String), AudioError> {
                let (device, device_name) = select_input_device(&audio_cfg.microphone_device)?;
                let supported = device
                    .default_input_config()
                    .map_err(|e| AudioError::StreamBuild(e.to_string()))?;

                let sample_format = supported.sample_format();
                let stream_cfg: StreamConfig = supported.into();
                let sample_rate = stream_cfg.sample_rate.0;
                let channels = stream_cfg.channels;

                debug!(
                    device = %device_name,
                    sample_rate,
                    channels,
                    ?sample_format,
                    local_vad = audio_cfg.local_vad_enabled,
                    "Opening microphone capture stream"
                );

                let mut pipeline = CapturePipeline::new(
                    sample_rate,
                    channels,
                    &audio_cfg,
                    worker_reset,
                    event_tx.clone(),
                )?;

                let err_tx = event_tx;
                let err_fn = move |err: cpal::StreamError| {
                    warn!(%err, "Microphone input stream error");
                    let _ = err_tx.try_send(AudioEvent::DeviceError(err.to_string()));
                };

                let stream = match sample_format {
                    SampleFormat::F32 => device.build_input_stream(
                        &stream_cfg,
                        move |data: &[f32], _| pipeline.process_f32(data),
                        err_fn,
                        None,
                    ),
                    SampleFormat::I16 => {
                        let mut scratch = Vec::new();
                        device.build_input_stream(
                            &stream_cfg,
                            move |data: &[i16], _| {
                                scratch.clear();
                                scratch.extend(data.iter().map(|&s| s as f32 / 32768.0));
                                pipeline.process_f32(&scratch);
                            },
                            err_fn,
                            None,
                        )
                    }
                    SampleFormat::U16 => {
                        let mut scratch = Vec::new();
                        device.build_input_stream(
                            &stream_cfg,
                            move |data: &[u16], _| {
                                scratch.clear();
                                scratch
                                    .extend(data.iter().map(|&s| (s as f32 - 32768.0) / 32768.0));
                                pipeline.process_f32(&scratch);
                            },
                            err_fn,
                            None,
                        )
                    }
                    other => {
                        return Err(AudioError::InvalidFormat(format!(
                            "unsupported microphone sample format: {other:?}"
                        )));
                    }
                }
                .map_err(|e| AudioError::StreamBuild(e.to_string()))?;

                stream
                    .play()
                    .map_err(|e| AudioError::StreamPlay(e.to_string()))?;

                info!(
                    device = %device_name,
                    sample_rate,
                    channels,
                    "Microphone capture started"
                );
                Ok((stream, device_name))
            };

            match init() {
                Ok((stream, name)) => {
                    let _ = ready_tx.send(Ok(name));
                    // Keep `stream` alive on this thread until handle is dropped.
                    let _ = stop_rx.recv();
                    drop(stream);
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
            stop_tx: Some(stop_tx),
            worker: Some(worker),
            device_name,
            reset_flag,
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
