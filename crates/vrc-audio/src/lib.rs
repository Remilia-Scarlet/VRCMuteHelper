//! Audio capture, resampling, and local VAD pipeline (implemented in Phase 3 & 4).

/// Standard audio format required by downstream speech/translation providers.
pub const TARGET_SAMPLE_RATE_HZ: u32 = 16_000;
pub const TARGET_CHANNELS: u16 = 1;

/// A single PCM16 mono frame at 16 kHz.
#[derive(Debug, Clone)]
pub struct AudioFrame {
    pub samples: Vec<i16>,
    pub has_speech: bool,
}
