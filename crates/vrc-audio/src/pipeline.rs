//! Unified per-stream frame processing pipeline (resampling, local VAD gating, and ~20 Hz level metering).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use vrc_core::AudioConfig;

use crate::output::{AudioOutput, CaptureEvent};
use crate::{
    frame_level_normalized, AudioError, AudioEvent, EarshotVad, MonoResampler, RawPcmTap, VadGate,
};

/// Three 16 ms frames per meter update (~20.8 Hz).
const LEVEL_INTERVAL: u32 = 3;

/// Owned by exactly one capture stream. No resampler, gate or meter state is shared.
pub(crate) struct CapturePipeline {
    resampler: MonoResampler,
    gate: VadGate<EarshotVad>,
    generation: Arc<AtomicUsize>,
    applied_generation: usize,
    events: Vec<AudioEvent>,
    level_frames: u32,
    peak: f32,
    sample_rate: u32,
    channels: u16,
    silence: Vec<f32>,
    raw_tap: Option<RawPcmTap>,
}

impl CapturePipeline {
    pub(crate) fn new(
        sample_rate: u32,
        channels: u16,
        cfg: &AudioConfig,
        generation: Arc<AtomicUsize>,
    ) -> Result<Self, AudioError> {
        Ok(Self {
            resampler: MonoResampler::new(sample_rate, channels)?,
            gate: VadGate::new(EarshotVad::new(), cfg),
            applied_generation: generation.load(Ordering::Acquire),
            generation,
            events: Vec::with_capacity(32),
            level_frames: 0,
            peak: 0.0,
            sample_rate,
            channels,
            silence: Vec::new(),
            raw_tap: None,
        })
    }

    pub(crate) fn with_raw_tap(mut self, raw_tap: Option<RawPcmTap>) -> Self {
        self.raw_tap = raw_tap;
        self
    }

    #[cfg(test)]
    pub(crate) fn new_passthrough_for_test(
        sample_rate: u32,
        channels: u16,
        cfg: &AudioConfig,
        generation: Arc<AtomicUsize>,
    ) -> Result<Self, AudioError> {
        Ok(Self {
            resampler: MonoResampler::new(sample_rate, channels)?,
            gate: VadGate::new_passthrough_for_test(EarshotVad::new(), cfg),
            applied_generation: generation.load(Ordering::Acquire),
            generation,
            events: Vec::with_capacity(32),
            level_frames: 0,
            peak: 0.0,
            sample_rate,
            channels,
            silence: Vec::new(),
            raw_tap: None,
        })
    }

    fn reset(&mut self) {
        self.resampler.reset();
        self.gate.reset();
        self.level_frames = 0;
        self.peak = 0.0;
    }

    pub(crate) fn applied_generation(&self) -> usize {
        self.applied_generation
    }

    pub(crate) fn check_reset(&mut self, output: &mut AudioOutput<impl CaptureEvent>) {
        let current = self.generation.load(Ordering::Acquire);
        if current != self.applied_generation {
            self.reset();
            self.applied_generation = current;
        }
        // A newly attached PID can inherit an output from a previous pipeline.
        output.set_generation(current);
    }

    pub(crate) fn device_error(
        &mut self,
        message: String,
        output: &mut AudioOutput<impl CaptureEvent>,
    ) {
        // Invalidate both the dequeued packet and the callback backlog before
        // publishing an error. Only fresh packets may reopen speech after it.
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.check_reset(output);
        output.emit(AudioEvent::DeviceError(message));
    }

    pub(crate) fn process_packet(
        &mut self,
        generation: usize,
        data: &[f32],
        output: &mut AudioOutput<impl CaptureEvent>,
    ) -> bool {
        self.check_reset(output);
        if generation != self.applied_generation {
            return false;
        }
        self.resampler.push_interleaved_f32(data, |frame| {
            if self.generation.load(Ordering::Acquire) != generation {
                return;
            }
            self.peak = self.peak.max(frame_level_normalized(&frame));
            self.level_frames += 1;
            if self.level_frames == LEVEL_INTERVAL {
                output.emit(AudioEvent::InputLevel(self.peak));
                self.level_frames = 0;
                self.peak = 0.0;
            }

            if let Some(tap) = &self.raw_tap {
                tap(&frame);
            }

            self.gate.process_frame(frame, &mut self.events);
            for event in self.events.drain(..) {
                if self.generation.load(Ordering::Acquire) != generation {
                    break;
                }
                output.emit(event);
            }
        });
        true
    }

    /// WASAPI can stop delivering packets during silence, before hangover has expired.
    pub(crate) fn pump_silence_ms(&mut self, ms: u32, output: &mut AudioOutput<impl CaptureEvent>) {
        self.check_reset(output);
        if !self.gate.is_speech_active() {
            return;
        }
        let frames = ((self.sample_rate as u64 * ms as u64) / 1000).max(1) as usize;
        let mut silence = std::mem::take(&mut self.silence);
        silence.resize(frames * self.channels as usize, 0.0);
        self.process_packet(self.applied_generation, &silence, output);
        self.silence = silence;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{resampler::f32_to_i16, TARGET_SAMPLE_RATE_HZ, VAD_FRAME_SAMPLES};
    use tokio::sync::mpsc;
    use AudioEvent::*;

    fn bypass(reset: Arc<AtomicUsize>) -> CapturePipeline {
        CapturePipeline::new_passthrough_for_test(
            TARGET_SAMPLE_RATE_HZ,
            1,
            &AudioConfig::default(),
            reset,
        )
        .unwrap()
    }

    #[test]
    fn device_error_invalidates_callback_backlog_before_reopening_bypass() {
        let mut pipeline = bypass(Arc::default());
        let (tx, mut rx) = mpsc::channel(2);
        let mut output = AudioOutput::new(tx);
        let old = [0.5; VAD_FRAME_SAMPLES];
        pipeline.process_packet(0, &old, &mut output);
        pipeline.device_error("device lost".into(), &mut output);
        assert!(!pipeline.process_packet(0, &old, &mut output));
        assert!(matches!(rx.try_recv(), Ok((0, SpeechStart))));
        assert!(matches!(rx.try_recv(), Ok((0, PcmFrame(_)))));
        output.retry_boundaries();
        assert!(matches!(rx.try_recv(), Ok((_, SpeechEnd))));
        assert!(matches!(rx.try_recv(), Ok((1, DeviceError(_)))));
        assert!(rx.is_empty());
        pipeline.process_packet(1, &[0.0; VAD_FRAME_SAMPLES], &mut output);
        assert!(matches!(rx.try_recv(), Ok((1, SpeechStart))));
        assert!(
            matches!(rx.try_recv(), Ok((1, PcmFrame(frame))) if frame == [0; VAD_FRAME_SAMPLES])
        );
    }

    #[test]
    fn independent_resets_clear_partial_samples_and_peak_but_not_other_streams() {
        let reset = Arc::new(AtomicUsize::new(0));
        let mut a = bypass(reset.clone());
        let mut b = bypass(Arc::default());
        let (ta, mut ra) = mpsc::channel(16);
        let (tb, mut rb) = mpsc::channel(16);
        let mut oa = AudioOutput::new(ta);
        let mut ob = AudioOutput::new(tb);
        let loud = [0.5; VAD_FRAME_SAMPLES + 1];
        let quiet = [0.0; VAD_FRAME_SAMPLES * 2];
        a.process_packet(0, &loud, &mut oa);
        b.process_packet(0, &loud, &mut ob);
        reset.store(1, Ordering::Release);
        a.process_packet(1, &quiet, &mut oa);
        b.process_packet(0, &quiet, &mut ob);
        for rx in [&mut ra, &mut rb] {
            assert!(matches!(rx.try_recv(), Ok(SpeechStart)));
            assert!(matches!(rx.try_recv(), Ok(PcmFrame(frame))
                if frame == [f32_to_i16(0.5); VAD_FRAME_SAMPLES]));
        }
        assert!(matches!(ra.try_recv(), Ok(SpeechEnd)));
        assert!(matches!(ra.try_recv(), Ok(SpeechStart)));
        for _ in 0..2 {
            assert!(
                matches!(ra.try_recv(), Ok(PcmFrame(frame)) if frame == [0; VAD_FRAME_SAMPLES])
            );
        }
        assert!(ra.try_recv().is_err());
        assert!(matches!(rb.try_recv(), Ok(PcmFrame(frame)) if frame[0] == f32_to_i16(0.5)));
        assert!(matches!(rb.try_recv(), Ok(InputLevel(peak)) if peak > 0.99));
        assert!(matches!(rb.try_recv(), Ok(PcmFrame(_))));
        a.process_packet(1, &quiet[..VAD_FRAME_SAMPLES], &mut oa);
        assert!(matches!(ra.try_recv(), Ok(InputLevel(0.0))));
    }

    #[test]
    fn silence_pump_advances_only_an_open_gate_and_observes_reset() {
        let reset = Arc::new(AtomicUsize::new(0));
        let mut pipeline = bypass(reset.clone());
        let (tx, mut rx) = mpsc::channel(8);
        let mut output = AudioOutput::new(tx);
        pipeline.pump_silence_ms(50, &mut output);
        assert!(rx.try_recv().is_err());
        pipeline.process_packet(0, &[0.5; VAD_FRAME_SAMPLES], &mut output);
        pipeline.pump_silence_ms(16, &mut output);
        assert!(matches!(rx.try_recv(), Ok(SpeechStart)));
        assert!(matches!(rx.try_recv(), Ok(PcmFrame(_))));
        assert!(matches!(rx.try_recv(), Ok(PcmFrame(v)) if v == [0; VAD_FRAME_SAMPLES]));
        reset.store(1, Ordering::Release);
        pipeline.pump_silence_ms(50, &mut output);
        assert!(matches!(rx.try_recv(), Ok(SpeechEnd)));
        assert!(rx.try_recv().is_err());
    }
}
