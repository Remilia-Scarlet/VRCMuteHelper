//! Audio capture, resampling, waveform metering, and local neural VAD pipeline.
//!
//! Isolates non-`Send` WASAPI/`cpal` capture streams onto dedicated OS threads and feeds
//! downstream async speech sessions with uniform 16 kHz / 16-bit / Mono PCM frames:
//! - [`mic`]: Microphone capture handle (`cpal`) and device enumeration.
//! - [`loopback`]: Target process-tree WASAPI loopback (default `VRChat.exe`) and explicit
//!   playback device loopback supervisor.
//! - [`resampler`]: Multi-channel to mono downmixing, `rubato` FFT resampling, and dB metering.
//! - [`vad`]: Pure-Rust `earshot` neural VAD with Pre-roll and Hangover gating.

mod cpal_input;
pub mod loopback;
pub mod mic;
mod output;
mod pipeline;
pub mod resampler;
pub mod vad;

use thiserror::Error;

pub use cpal_input::matching_device_index;
pub use loopback::{
    find_process_id_by_name, list_output_devices, start_loopback_capture,
    start_tagged_loopback_capture, LoopbackCaptureHandle, LoopbackStatus,
};
pub use mic::{
    list_input_devices, start_mic_capture, start_tagged_mic_capture,
    start_tagged_mic_capture_with_tap, MicCaptureHandle,
};
pub use resampler::{frame_level_normalized, pcm16_rms, MonoResampler};
pub use vad::{EarshotVad, VadEngine, VadGate};

/// Optional pre-VAD 16 kHz mono PCM16 frame tap invoked on the capture worker thread.
pub type RawPcmTap = std::sync::Arc<dyn Fn(&[i16]) + Send + Sync>;

/// Standard target sample rate (`16 kHz`) required by downstream speech/translation providers.
pub const TARGET_SAMPLE_RATE_HZ: u32 = 16_000;
/// Standard target channel count (`1`, mono).
pub const TARGET_CHANNELS: u16 = 1;
/// Native frame size for `earshot` neural VAD: 256 samples = 16 ms @ 16 kHz.
pub const VAD_FRAME_SAMPLES: usize = 256;
/// Duration of one [`VAD_FRAME_SAMPLES`] frame in milliseconds (`16 ms`).
pub const VAD_FRAME_MS: u64 = 16;

/// Errors returned while locating audio devices, initializing resamplers, or starting capture streams.
#[derive(Debug, Error)]
pub enum AudioError {
    #[error("no available microphone input device found")]
    NoInputDevice,
    #[error("no available playback output device found for loopback")]
    NoOutputDevice,
    #[error("invalid audio format: {0}")]
    InvalidFormat(String),
    #[error("failed to initialize resampler: {0}")]
    Resampler(String),
    #[error("failed to build audio input stream: {0}")]
    StreamBuild(String),
    #[error("failed to start audio input stream: {0}")]
    StreamPlay(String),
    #[error("process loopback capture failed: {0}")]
    Loopback(String),
}

/// Events produced by the audio capture + VAD pipeline.
#[derive(Debug, Clone)]
pub enum AudioEvent {
    /// Start of a speech segment (including bypass or resumption after a capture gap).
    SpeechStart,
    /// A single 16 kHz / 16-bit / Mono PCM frame (256 samples = 16 ms).
    PcmFrame(Vec<i16>),
    /// End of a speech segment (hangover elapsed, reset, detach or capture gap).
    SpeechEnd,
    /// Pre-VAD normalized input level (`0.0..=1.0`) sampled at ~20 Hz for HUD waveform.
    InputLevel(f32),
    /// Loopback capture source state changed (e.g. waiting for `VRChat.exe` or attached to PID).
    SourceStatus(LoopbackStatus),
    /// Non-fatal or fatal audio stream callback error.
    DeviceError(String),
}
