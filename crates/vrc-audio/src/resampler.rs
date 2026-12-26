//! Multi-channel to mono downmixing, `rubato` 16 kHz FFT resampling, and audio level metering.

use rubato::{FftFixedIn, Resampler};

use crate::{AudioError, TARGET_SAMPLE_RATE_HZ, VAD_FRAME_SAMPLES};

/// Downmixes interleaved multi-channel f32 audio to mono and resamples to 16 kHz PCM16 frames
/// of exactly `VAD_FRAME_SAMPLES` (256 samples = 16 ms).
pub struct MonoResampler {
    input_channels: usize,
    resampler: Option<FftFixedIn<f32>>,
    input_chunk_size: usize,
    mono_in_buf: Vec<f32>,
    out_i16_buf: Vec<i16>,
    resample_out_scratch: Vec<Vec<f32>>,
}

impl MonoResampler {
    /// Create a resampler converting `input_sample_rate` Hz / `input_channels` audio into 16 kHz mono PCM16 frames.
    ///
    /// Clamps `input_channels == 0` to `1`. Returns [`AudioError::InvalidFormat`] if
    /// `input_sample_rate == 0`, or [`AudioError::Resampler`] if FFT resampler setup fails.
    pub fn new(input_sample_rate: u32, input_channels: u16) -> Result<Self, AudioError> {
        if input_sample_rate == 0 {
            return Err(AudioError::InvalidFormat(
                "input sample rate cannot be 0".to_string(),
            ));
        }
        let channels = (input_channels as usize).max(1);

        if input_sample_rate == TARGET_SAMPLE_RATE_HZ {
            return Ok(Self {
                input_channels: channels,
                resampler: None,
                input_chunk_size: VAD_FRAME_SAMPLES,
                mono_in_buf: Vec::with_capacity(VAD_FRAME_SAMPLES * 2),
                out_i16_buf: Vec::with_capacity(VAD_FRAME_SAMPLES * 4),
                resample_out_scratch: Vec::new(),
            });
        }

        // Choose a chunk size close to ~20ms at the device sample rate (rounded to an even number >= 128).
        let approx_chunk = ((input_sample_rate as usize) / 50).max(128);
        let chunk_size = (approx_chunk + 1) & !1;
        let resampler = FftFixedIn::<f32>::new(
            input_sample_rate as usize,
            TARGET_SAMPLE_RATE_HZ as usize,
            chunk_size,
            2,
            1,
        )
        .map_err(|e| AudioError::Resampler(e.to_string()))?;

        let out_max = resampler.output_frames_max();
        Ok(Self {
            input_channels: channels,
            resampler: Some(resampler),
            input_chunk_size: chunk_size,
            mono_in_buf: Vec::with_capacity(chunk_size * 2),
            out_i16_buf: Vec::with_capacity(out_max + VAD_FRAME_SAMPLES * 2),
            resample_out_scratch: vec![vec![0.0f32; out_max]],
        })
    }

    /// Push interleaved f32 samples (range `-1.0..=1.0`) and invoke `on_frame` for every
    /// completed 16 kHz mono PCM16 frame of `VAD_FRAME_SAMPLES` (256 samples).
    pub fn push_interleaved_f32<F>(&mut self, interleaved: &[f32], mut on_frame: F)
    where
        F: FnMut(Vec<i16>),
    {
        let ch = self.input_channels;
        if ch == 1 {
            self.mono_in_buf.extend_from_slice(interleaved);
        } else {
            let inv = 1.0 / (ch as f32);
            for frame in interleaved.chunks_exact(ch) {
                let sum: f32 = frame.iter().copied().sum();
                self.mono_in_buf.push(sum * inv);
            }
        }

        if let Some(ref mut resampler) = self.resampler {
            while self.mono_in_buf.len() >= self.input_chunk_size {
                let chunk: Vec<f32> = self.mono_in_buf.drain(..self.input_chunk_size).collect();
                let in_slice = [&chunk[..]];
                if let Ok((_, out_frames)) =
                    resampler.process_into_buffer(&in_slice, &mut self.resample_out_scratch, None)
                {
                    let out_mono = &self.resample_out_scratch[0][..out_frames];
                    self.out_i16_buf
                        .extend(out_mono.iter().copied().map(f32_to_i16));
                }
            }
        } else {
            self.out_i16_buf
                .extend(self.mono_in_buf.drain(..).map(f32_to_i16));
        }

        while self.out_i16_buf.len() >= VAD_FRAME_SAMPLES {
            let frame: Vec<i16> = self.out_i16_buf.drain(..VAD_FRAME_SAMPLES).collect();
            on_frame(frame);
        }
    }

    /// Clear buffered partial samples when resetting capture state.
    pub fn reset(&mut self) {
        self.mono_in_buf.clear();
        self.out_i16_buf.clear();
        if let Some(ref mut resampler) = self.resampler {
            resampler.reset();
        }
    }
}

/// Clamp a normalized `f32` sample (`-1.0..=1.0`) and quantize it to signed 16-bit PCM.
#[inline]
pub fn f32_to_i16(sample: f32) -> i16 {
    let clamped = sample.clamp(-1.0, 1.0);
    (clamped * i16::MAX as f32).round() as i16
}

/// Compute RMS amplitude of PCM16 samples normalized to `0.0..=1.0`.
pub fn pcm16_rms(samples: &[i16]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f64 = samples
        .iter()
        .map(|&s| {
            let v = s as f64 / 32768.0;
            v * v
        })
        .sum();
    (sum_sq / samples.len() as f64).sqrt() as f32
}

/// Map a PCM16 frame to a visually responsive waveform level in `0.0..=1.0`
/// (log-like dB scaling from -54 dBFS to -6 dBFS so quiet mic pickup is clearly visible).
pub fn frame_level_normalized(samples: &[i16]) -> f32 {
    let rms = pcm16_rms(samples);
    if rms < 1e-5 {
        return 0.0;
    }
    let db = 20.0 * rms.log10();
    // -54 dB -> 0.0, -6 dB -> 1.0
    ((db + 54.0) / 48.0).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resamples_48khz_stereo_to_16khz_mono_frames() {
        let mut r = MonoResampler::new(48_000, 2).expect("create 48kHz resampler");
        // 0.25s of 440Hz stereo sine wave at 48kHz = 12,000 stereo frames = 24,000 samples
        let total_frames = 12_000usize;
        let mut stereo = Vec::with_capacity(total_frames * 2);
        for i in 0..total_frames {
            let t = i as f32 / 48_000.0;
            let s = (2.0 * std::f32::consts::PI * 440.0 * t).sin() * 0.5;
            stereo.push(s);
            stereo.push(s);
        }

        let mut out_frames = Vec::new();
        r.push_interleaved_f32(&stereo, |frame| {
            assert_eq!(frame.len(), VAD_FRAME_SAMPLES);
            out_frames.push(frame);
        });

        // 0.25s @ 16kHz = 4000 samples -> ~15 frames of 256 samples (minus FFT delay)
        assert!(
            out_frames.len() >= 12 && out_frames.len() <= 16,
            "unexpected frame count: {}",
            out_frames.len()
        );
        // Signal amplitude should be preserved (around 0.5 / sqrt(2) ~= 0.35 RMS)
        let last_rms = pcm16_rms(out_frames.last().unwrap());
        assert!(
            last_rms > 0.25 && last_rms < 0.45,
            "unexpected resampled RMS: {last_rms}"
        );
    }

    #[test]
    fn passthrough_16khz_mono_preserves_samples() {
        let mut r = MonoResampler::new(16_000, 1).expect("create 16kHz passthrough");
        let input = vec![0.25f32; VAD_FRAME_SAMPLES * 2];
        let mut frames = Vec::new();
        r.push_interleaved_f32(&input, |f| frames.push(f));
        assert_eq!(frames.len(), 2);
        assert!((frames[0][0] - f32_to_i16(0.25)).abs() <= 1);
    }

    #[test]
    fn frame_level_distinguishes_silence_and_speech() {
        let silence = vec![0i16; VAD_FRAME_SAMPLES];
        let loud = vec![12_000i16; VAD_FRAME_SAMPLES];
        assert_eq!(frame_level_normalized(&silence), 0.0);
        assert!(frame_level_normalized(&loud) > 0.8);
    }
}
