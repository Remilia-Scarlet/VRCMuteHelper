//! Energy-aware soft/hard utterance segmenter for continuous 16 kHz mono PCM16 audio streams.
//!
//! Offline / utterance-based ASR backends (such as local `sherpa-onnx` SenseVoice, Fun-ASR-Nano,
//! Qwen3-ASR, or OpenAI-compatible `/audio/transcriptions` servers) normally wait for an external
//! VAD `SpeechEnd` before transcribing. In noisy multi-speaker VRChat rooms, background chatter or
//! music can prevent the VAD gate from closing for tens of seconds, gluing multiple sentences into
//! a single delayed utterance.
//!
//! [`UtteranceSegmenter`] solves this without affecting streaming cloud ASR providers:
//! 1. **Normal window (`0 .. soft_cut_ms`)**: accumulates audio and lets external VAD end turns
//!    naturally in quiet environments.
//! 2. **Soft-cut window (`soft_cut_ms .. hard_cut_ms`)**: tracks an adaptive reference RMS for the
//!    current utterance and cuts immediately once a relative energy dip (breath / inter-sentence
//!    pause) lasts at least `dip_hold_ms`.
//! 3. **Hard-cut ceiling (`hard_cut_ms`)**: if no dip occurs (continuous cross-talk or loud BGM),
//!    backtracks over the most recent `hard_cut_lookback_ms` window, cuts at the lowest-RMS local
//!    valley, and retains the trailing audio intact as the head of the next segment so zero audio
//!    samples are lost.

/// Analysis frame duration in milliseconds (20 ms = 320 samples / 640 bytes at 16 kHz PCM16).
const ANALYSIS_FRAME_MS: u64 = 20;
/// Hard ceiling for any segment duration configuration (60 seconds).
const MAX_SEGMENT_MS: u64 = 60_000;
/// Maximum trailing duration (ms) eligible for post-soft-cut hangover noise suppression.
/// Longer tails are always preserved so a quieter next speaker is never discarded.
const MAX_HANGOVER_TAIL_MS: u64 = 1_000;
/// Supported sample rate bounds in Hz.
const MIN_SAMPLE_RATE_HZ: u32 = 8_000;
const MAX_SAMPLE_RATE_HZ: u32 = 192_000;
/// Fast attack EMA weight when frame RMS rises above the current reference level.
const REF_RMS_ATTACK_ALPHA: f32 = 0.30;
/// Slow release EMA weight when frame RMS falls below the current reference level (~2.5 s decay).
const REF_RMS_RELEASE_ALPHA: f32 = 0.008;

/// Configuration for [`UtteranceSegmenter`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UtteranceSegmenterConfig {
    /// Input PCM16 mono sample rate in Hz (default `16_000`).
    pub sample_rate_hz: u32,
    /// Soft-cut threshold in milliseconds: once buffered audio reaches this duration, a sustained
    /// relative energy dip triggers a clean segment boundary.
    pub soft_cut_ms: u64,
    /// Hard-cut ceiling in milliseconds: forces a cut at the quietest local valley within
    /// `hard_cut_lookback_ms` if no soft-cut dip occurs before this limit.
    pub hard_cut_ms: u64,
    /// Consecutive low-energy duration in milliseconds required to confirm a soft-cut dip.
    pub dip_hold_ms: u64,
    /// Relative RMS ratio (`frame_rms <= ref_rms * dip_ratio`) classifying a frame as a dip.
    pub dip_ratio: f32,
    /// Absolute RMS floor below which a frame always counts as a dip regardless of `ref_rms`.
    pub absolute_silence_rms: f32,
    /// Lookback window in milliseconds searched for the quietest frame when hitting `hard_cut_ms`.
    pub hard_cut_lookback_ms: u64,
    /// Minimum trailing utterance duration in milliseconds emitted by [`UtteranceSegmenter::finish`]
    /// (filters ultra-short clicks/pops).
    pub min_utterance_ms: u64,
}

impl UtteranceSegmenterConfig {
    /// Responsive preset for the Translate channel (noisy multi-speaker VRChat loopback).
    ///
    /// Soft-cuts on a 140 ms relative dip after 5 s, and hard-cuts at the quietest valley in the
    /// last 1.8 s upon reaching 10 s.
    pub const fn translate_preset() -> Self {
        Self {
            sample_rate_hz: 16_000,
            soft_cut_ms: 5_000,
            hard_cut_ms: 10_000,
            dip_hold_ms: 140,
            dip_ratio: 0.30,
            absolute_silence_rms: 0.008,
            hard_cut_lookback_ms: 1_800,
            min_utterance_ms: 80,
        }
    }

    /// Relaxed preset for the Speak channel (single-speaker near-field microphone).
    ///
    /// Preserves longer dictated sentences (10 s soft / 20 s hard) while still preventing
    /// unbounded buffering if VAD fails to close.
    pub const fn speak_preset() -> Self {
        Self {
            sample_rate_hz: 16_000,
            soft_cut_ms: 10_000,
            hard_cut_ms: 20_000,
            dip_hold_ms: 180,
            dip_ratio: 0.30,
            absolute_silence_rms: 0.008,
            hard_cut_lookback_ms: 2_000,
            min_utterance_ms: 80,
        }
    }
}

impl Default for UtteranceSegmenterConfig {
    fn default() -> Self {
        Self::speak_preset()
    }
}

/// Stateful, pure-CPU PCM16 utterance segmenter with relative-dip soft cuts and valley hard cuts.
pub struct UtteranceSegmenter {
    frame_bytes: usize,
    soft_cut_frames: usize,
    hard_cut_frames: usize,
    dip_hold_frames: usize,
    lookback_frames: usize,
    min_utterance_bytes: usize,
    max_hangover_tail_bytes: usize,
    dip_ratio: f32,
    absolute_silence_rms: f32,

    pcm: Vec<u8>,
    frame_rms: Vec<f32>,
    dip_streak_frames: usize,
    ref_rms: f32,
    /// If set, a soft cut just ended on a pause and the current tail has not yet exceeded this
    /// dip ceiling; a `finish()` arriving before speech resumes discards the leftover hangover tail.
    post_soft_cut_dip_ceiling: Option<f32>,
}

impl UtteranceSegmenter {
    /// Construct a new segmenter, clamping degenerate configuration values into safe bounds.
    pub fn new(cfg: UtteranceSegmenterConfig) -> Self {
        let sample_rate = cfg
            .sample_rate_hz
            .clamp(MIN_SAMPLE_RATE_HZ, MAX_SAMPLE_RATE_HZ) as u64;
        let samples_per_frame = ((sample_rate * ANALYSIS_FRAME_MS) / 1000).max(1) as usize;
        let frame_bytes = samples_per_frame.saturating_mul(2);

        let soft_cut_frames =
            ms_to_frames_ceil(cfg.soft_cut_ms.clamp(ANALYSIS_FRAME_MS, MAX_SEGMENT_MS));
        let hard_cut_frames =
            ms_to_frames_ceil(cfg.hard_cut_ms.min(MAX_SEGMENT_MS)).max(soft_cut_frames);
        let dip_hold_frames = ms_to_frames_ceil(cfg.dip_hold_ms.min(MAX_SEGMENT_MS)).max(1);
        let lookback_frames =
            ms_to_frames_ceil(cfg.hard_cut_lookback_ms.min(MAX_SEGMENT_MS)).max(1);
        let min_utterance_ms = cfg.min_utterance_ms.min(MAX_SEGMENT_MS);
        let min_utterance_bytes = (((sample_rate * min_utterance_ms) / 1000) * 2) as usize;
        let max_hangover_tail_bytes = (((sample_rate * MAX_HANGOVER_TAIL_MS) / 1000) * 2) as usize;
        let dip_ratio = if cfg.dip_ratio.is_finite() {
            cfg.dip_ratio.clamp(0.05, 0.90)
        } else {
            0.30
        };
        let absolute_silence_rms = if cfg.absolute_silence_rms.is_finite() {
            cfg.absolute_silence_rms.clamp(0.0, 0.5)
        } else {
            0.008
        };

        Self {
            frame_bytes,
            soft_cut_frames,
            hard_cut_frames,
            dip_hold_frames,
            lookback_frames,
            min_utterance_bytes,
            max_hangover_tail_bytes,
            dip_ratio,
            absolute_silence_rms,
            pcm: Vec::with_capacity(hard_cut_frames.saturating_mul(frame_bytes)),
            frame_rms: Vec::with_capacity(hard_cut_frames + 1),
            dip_streak_frames: 0,
            ref_rms: 0.0,
            post_soft_cut_dip_ceiling: None,
        }
    }

    /// Append 16-bit signed Little-Endian mono PCM bytes and return zero or more completed
    /// utterances ready for transcription.
    pub fn push_pcm(&mut self, bytes: &[u8]) -> Vec<Vec<u8>> {
        if bytes.is_empty() {
            return Vec::new();
        }
        self.pcm.extend_from_slice(bytes);

        let mut emitted = Vec::new();
        while self.analyzed_bytes() + self.frame_bytes <= self.pcm.len() {
            let start = self.analyzed_bytes();
            let end = start + self.frame_bytes;
            let rms = pcm16_le_rms(&self.pcm[start..end]);
            self.frame_rms.push(rms);

            if let Some(ceiling) = self.post_soft_cut_dip_ceiling {
                if rms > ceiling {
                    self.post_soft_cut_dip_ceiling = None;
                }
            }

            // Classify dips against the reference level BEFORE updating ref_rms so a sudden
            // drop into silence is measured against the preceding speech energy.
            let is_dip = self.is_dip_frame(rms);
            advance_ref_rms(&mut self.ref_rms, rms);

            // Track dip streaks continuously even before soft_cut_frames so a natural pause
            // straddling the soft_cut_ms boundary triggers immediately once the threshold is crossed.
            if is_dip {
                self.dip_streak_frames += 1;
            } else {
                self.dip_streak_frames = 0;
            }

            if self.frame_rms.len() >= self.soft_cut_frames
                && self.dip_streak_frames >= self.dip_hold_frames
            {
                let dip_ceiling = self
                    .absolute_silence_rms
                    .max(self.ref_rms * self.dip_ratio);
                let cut_frames = self.frame_rms.len();
                if let Some(seg) = self.split_at_frame(cut_frames) {
                    self.post_soft_cut_dip_ceiling = Some(dip_ceiling);
                    emitted.push(seg);
                }
                continue;
            }

            if self.frame_rms.len() >= self.hard_cut_frames {
                let cut_frames = self.find_hard_cut_valley();
                if let Some(seg) = self.split_at_frame(cut_frames) {
                    self.post_soft_cut_dip_ceiling = None;
                    emitted.push(seg);
                }
            }
        }

        emitted
    }

    /// Flush any remaining buffered audio at the end of a VAD speech turn.
    ///
    /// Returns `None` if the remaining audio is shorter than `min_utterance_ms` (after discarding
    /// any trailing incomplete sample byte) or consists solely of a leftover silence/noise tail
    /// immediately following a soft cut.
    pub fn finish(&mut self) -> Option<Vec<u8>> {
        let mut remaining = std::mem::take(&mut self.pcm);
        // Ensure even byte length for valid 16-bit PCM samples.
        if remaining.len() % 2 == 1 {
            remaining.pop();
        }
        let trailing_dip_ceiling = self.post_soft_cut_dip_ceiling.take();
        self.frame_rms.clear();
        self.dip_streak_frames = 0;
        self.ref_rms = 0.0;

        if remaining.len() < self.min_utterance_bytes {
            return None;
        }
        // Discard short leftover VAD hangover noise after a soft cut when speech never resumed.
        if let Some(ceiling) = trailing_dip_ceiling {
            if remaining.len() <= self.max_hangover_tail_bytes
                && pcm16_le_rms(&remaining) <= ceiling
            {
                return None;
            }
        }
        Some(remaining)
    }

    /// Discard all buffered audio and reset adaptive energy state.
    pub fn reset(&mut self) {
        self.pcm.clear();
        self.frame_rms.clear();
        self.dip_streak_frames = 0;
        self.ref_rms = 0.0;
        self.post_soft_cut_dip_ceiling = None;
    }

    /// Currently buffered unemitted audio duration in milliseconds (rounded down to whole frames).
    pub fn buffered_ms(&self) -> u64 {
        (self.frame_rms.len() as u64).saturating_mul(ANALYSIS_FRAME_MS)
    }

    /// Read-only view of currently buffered, unemitted PCM16 bytes for the in-progress segment.
    pub fn buffered_pcm(&self) -> &[u8] {
        &self.pcm
    }

    fn analyzed_bytes(&self) -> usize {
        self.frame_rms.len().saturating_mul(self.frame_bytes)
    }

    fn is_dip_frame(&self, rms: f32) -> bool {
        rms <= self.absolute_silence_rms || (self.ref_rms > 0.0 && rms <= self.ref_rms * self.dip_ratio)
    }

    /// Search backward over the last `lookback_frames` for the quietest frame boundary.
    ///
    /// Returns the number of frames (`1..=frame_rms.len()`) to include in the emitted segment.
    /// On ties, prefers the later frame so the stream advances as far as possible.
    fn find_hard_cut_valley(&self) -> usize {
        let total = self.frame_rms.len();
        if total <= 1 {
            return total;
        }
        // Always emit at least half of soft_cut_frames so we never stall on tiny slices.
        let min_emit = (self.soft_cut_frames / 2).max(1).min(total);
        let search_start = total.saturating_sub(self.lookback_frames).max(min_emit - 1);

        let mut best_idx = total - 1;
        let mut best_rms = self.frame_rms[best_idx];
        for idx in (search_start..total).rev() {
            let rms = self.frame_rms[idx];
            if rms < best_rms {
                best_rms = rms;
                best_idx = idx;
            }
        }
        best_idx + 1
    }

    /// Split the internal buffer at `cut_frames`, returning the prefix segment and retaining any
    /// trailing frames intact for the next utterance.
    fn split_at_frame(&mut self, cut_frames: usize) -> Option<Vec<u8>> {
        let cut_frames = cut_frames.min(self.frame_rms.len());
        let cut_bytes = cut_frames.saturating_mul(self.frame_bytes).min(self.pcm.len());
        if cut_bytes == 0 {
            return None;
        }

        let tail_pcm = self.pcm.split_off(cut_bytes);
        let emitted = std::mem::replace(&mut self.pcm, tail_pcm);

        let tail_rms = self.frame_rms.split_off(cut_frames);
        self.frame_rms = tail_rms;
        self.dip_streak_frames = 0;

        // Re-seed reference RMS solely from the retained tail so a loud previous speaker never
        // biases the threshold for a quieter next speaker.
        self.ref_rms = 0.0;
        for &rms in &self.frame_rms {
            advance_ref_rms(&mut self.ref_rms, rms);
        }

        (emitted.len() >= self.min_utterance_bytes).then_some(emitted)
    }
}

fn advance_ref_rms(ref_rms: &mut f32, rms: f32) {
    if *ref_rms == 0.0 {
        *ref_rms = rms;
    } else if rms > *ref_rms {
        *ref_rms = *ref_rms * (1.0 - REF_RMS_ATTACK_ALPHA) + rms * REF_RMS_ATTACK_ALPHA;
    } else {
        *ref_rms = *ref_rms * (1.0 - REF_RMS_RELEASE_ALPHA) + rms * REF_RMS_RELEASE_ALPHA;
    }
}

fn ms_to_frames_ceil(ms: u64) -> usize {
    ms.div_ceil(ANALYSIS_FRAME_MS) as usize
}

/// Compute normalized RMS in `[0.0, 1.0]` for a 16-bit signed Little-Endian PCM byte slice.
fn pcm16_le_rms(pcm16_le: &[u8]) -> f32 {
    let count = pcm16_le.len() / 2;
    if count == 0 {
        return 0.0;
    }
    let mut sum_sq = 0.0f64;
    for pair in pcm16_le.chunks_exact(2) {
        let s = i16::from_le_bytes([pair[0], pair[1]]) as f64 / 32768.0;
        sum_sq += s * s;
    }
    (sum_sq / count as f64).sqrt() as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Generate `ms` milliseconds of constant-amplitude 16 kHz mono PCM16 LE bytes.
    fn const_pcm(ms: u64, amplitude: i16) -> Vec<u8> {
        let samples = ((16_000 * ms) / 1000) as usize;
        let mut out = Vec::with_capacity(samples * 2);
        let bytes = amplitude.to_le_bytes();
        for _ in 0..samples {
            out.extend_from_slice(&bytes);
        }
        out
    }

    #[test]
    fn short_utterance_waits_for_finish_without_premature_cut() {
        let mut seg = UtteranceSegmenter::new(UtteranceSegmenterConfig::translate_preset());
        let speech = const_pcm(3_000, 6_000);
        let emitted = seg.push_pcm(&speech);
        assert!(emitted.is_empty());
        assert_eq!(seg.buffered_ms(), 3_000);

        let flushed = seg.finish().expect("3s utterance should flush");
        assert_eq!(flushed.len(), speech.len());
        assert_eq!(seg.buffered_ms(), 0);
        assert!(seg.finish().is_none());
    }

    #[test]
    fn ultra_short_click_is_discarded_on_finish() {
        let mut seg = UtteranceSegmenter::new(UtteranceSegmenterConfig::translate_preset());
        assert!(seg.push_pcm(&const_pcm(40, 8_000)).is_empty());
        assert!(seg.finish().is_none());
    }

    #[test]
    fn soft_cut_triggers_on_relative_energy_dip_in_noisy_room() {
        // Primary speaker at amplitude 10_000 (RMS ~0.305), background noise at 1_500 (RMS ~0.046).
        // Background noise is well above absolute_silence_rms (0.008), so only relative dip logic
        // can detect the 160 ms pause after 5 s of speech.
        let mut seg = UtteranceSegmenter::new(UtteranceSegmenterConfig::translate_preset());

        assert!(seg.push_pcm(&const_pcm(5_000, 10_000)).is_empty());
        // 100 ms dip (< 140 ms dip_hold_ms) should NOT cut yet.
        assert!(seg.push_pcm(&const_pcm(100, 1_500)).is_empty());
        // 40 ms more reaches 140 ms -> triggers soft cut!
        let emitted = seg.push_pcm(&const_pcm(40, 1_500));
        assert_eq!(emitted.len(), 1);
        assert_eq!(emitted[0].len(), const_pcm(5_140, 0).len());
        assert_eq!(seg.buffered_ms(), 0);
    }

    #[test]
    fn brief_dip_interrupted_by_speech_does_not_soft_cut() {
        let mut seg = UtteranceSegmenter::new(UtteranceSegmenterConfig::translate_preset());
        assert!(seg.push_pcm(&const_pcm(5_000, 10_000)).is_empty());
        // 100 ms dip, then speech resumes -> streak resets.
        assert!(seg.push_pcm(&const_pcm(100, 1_000)).is_empty());
        assert!(seg.push_pcm(&const_pcm(200, 10_000)).is_empty());
        assert!(seg.push_pcm(&const_pcm(100, 1_000)).is_empty());
        assert_eq!(seg.buffered_ms(), 5_400);
    }

    #[test]
    fn hard_cut_backtracks_to_quietest_valley_and_preserves_zero_sample_loss() {
        let cfg = UtteranceSegmenterConfig {
            soft_cut_ms: 5_000,
            hard_cut_ms: 10_000,
            dip_hold_ms: 140,
            dip_ratio: 0.30,
            hard_cut_lookback_ms: 2_000,
            ..UtteranceSegmenterConfig::translate_preset()
        };
        let mut seg = UtteranceSegmenter::new(cfg);

        // 8.8 s loud speech (10_000) + 100 ms valley (4_500, > 30% so not a soft dip, but quieter)
        // + 1.1 s loud speech (10_000) = 10.0 s total.
        let mut all = Vec::new();
        all.extend_from_slice(&const_pcm(8_800, 10_000));
        all.extend_from_slice(&const_pcm(100, 4_500));
        all.extend_from_slice(&const_pcm(1_100, 10_000));

        let emitted = seg.push_pcm(&all);
        assert_eq!(emitted.len(), 1);
        // Valley spans [8800ms, 8900ms); on ties it picks the last valley frame -> 8900 ms.
        assert_eq!(emitted[0].len(), const_pcm(8_900, 0).len());
        // Remaining 1.1 s must be preserved intact in the buffer.
        assert_eq!(seg.buffered_ms(), 1_100);

        let tail = seg.finish().expect("remaining tail should flush");
        assert_eq!(emitted[0].len() + tail.len(), all.len());
        assert_eq!(&emitted[0][..], &all[..emitted[0].len()]);
        assert_eq!(&tail[..], &all[emitted[0].len()..]);
    }

    #[test]
    fn arbitrary_small_and_odd_byte_chunks_produce_identical_segmentation() {
        let mut stream = Vec::new();
        stream.extend_from_slice(&const_pcm(5_000, 9_000));
        stream.extend_from_slice(&const_pcm(200, 500));
        stream.extend_from_slice(&const_pcm(1_000, 9_000));

        let mut seg = UtteranceSegmenter::new(UtteranceSegmenterConfig::translate_preset());
        let mut emitted = Vec::new();
        // Feed in awkward 37-byte chunks (not aligned to 2-byte samples or 640-byte frames).
        for chunk in stream.chunks(37) {
            emitted.extend(seg.push_pcm(chunk));
        }
        if let Some(tail) = seg.finish() {
            emitted.push(tail);
        }

        assert_eq!(emitted.len(), 2);
        let reassembled: Vec<u8> = emitted.into_iter().flatten().collect();
        assert_eq!(reassembled, stream);
    }

    #[test]
    fn dip_straddling_soft_cut_boundary_triggers_cleanly() {
        // 4.92 s speech + 140 ms dip straddling the 5.0 s boundary (80 ms before + 60 ms after).
        let mut seg = UtteranceSegmenter::new(UtteranceSegmenterConfig::translate_preset());
        assert!(seg.push_pcm(&const_pcm(4_920, 10_000)).is_empty());
        assert!(seg.push_pcm(&const_pcm(80, 1_000)).is_empty());
        let emitted = seg.push_pcm(&const_pcm(60, 1_000));
        assert_eq!(emitted.len(), 1);
        assert_eq!(emitted[0].len(), const_pcm(5_060, 0).len());
    }

    #[test]
    fn leftover_hangover_noise_tail_after_soft_cut_is_discarded_on_finish() {
        let mut seg = UtteranceSegmenter::new(UtteranceSegmenterConfig::translate_preset());
        // 5 s speech + 140 ms dip triggers soft cut.
        assert!(seg.push_pcm(&const_pcm(5_000, 10_000)).is_empty());
        let emitted = seg.push_pcm(&const_pcm(140, 1_500));
        assert_eq!(emitted.len(), 1);

        // Another 200 ms of the same background noise before VAD SpeechEnd arrives -> discarded.
        assert!(seg.push_pcm(&const_pcm(200, 1_500)).is_empty());
        assert!(seg.finish().is_none());
    }

    #[test]
    fn quieter_next_speaker_after_loud_soft_cut_is_not_discarded() {
        let mut seg = UtteranceSegmenter::new(UtteranceSegmenterConfig::translate_preset());
        // Loud speaker A triggers soft cut (dip ceiling ~ 0.09).
        assert!(seg.push_pcm(&const_pcm(5_000, 10_000)).is_empty());
        assert_eq!(seg.push_pcm(&const_pcm(140, 1_500)).len(), 1);

        // Quieter speaker B (amplitude 2_000, RMS ~0.061 < 0.09) speaks for 2 s before SpeechEnd.
        assert!(seg.push_pcm(&const_pcm(2_000, 2_000)).is_empty());
        let tail = seg
            .finish()
            .expect("sustained quieter speaker tail > 1s must not be discarded");
        assert_eq!(tail.len(), const_pcm(2_000, 0).len());
    }

    #[test]
    fn extreme_config_values_do_not_overflow_or_panic() {
        let cfg = UtteranceSegmenterConfig {
            sample_rate_hz: u32::MAX,
            soft_cut_ms: u64::MAX,
            hard_cut_ms: u64::MAX,
            dip_hold_ms: u64::MAX,
            dip_ratio: f32::NAN,
            absolute_silence_rms: f32::INFINITY,
            hard_cut_lookback_ms: u64::MAX,
            min_utterance_ms: u64::MAX,
        };
        let mut seg = UtteranceSegmenter::new(cfg);
        assert!(seg.push_pcm(&const_pcm(100, 5_000)).is_empty());
        assert!(seg.finish().is_none());
    }

    #[test]
    fn degenerate_config_values_do_not_panic_or_divide_by_zero() {
        let cfg = UtteranceSegmenterConfig {
            sample_rate_hz: 0,
            soft_cut_ms: 0,
            hard_cut_ms: 0,
            dip_hold_ms: 0,
            dip_ratio: f32::NAN,
            absolute_silence_rms: f32::INFINITY,
            hard_cut_lookback_ms: 0,
            min_utterance_ms: 0,
        };
        let mut seg = UtteranceSegmenter::new(cfg);
        let emitted = seg.push_pcm(&const_pcm(100, 5_000));
        assert!(!emitted.is_empty());
        seg.reset();
        assert_eq!(seg.buffered_ms(), 0);
        assert!(seg.buffered_pcm().is_empty());
    }

    #[test]
    fn buffered_pcm_tracks_accumulation_cuts_and_finish() {
        let mut seg = UtteranceSegmenter::new(UtteranceSegmenterConfig::translate_preset());
        assert!(seg.buffered_pcm().is_empty());

        let speech = const_pcm(5_000, 10_000);
        assert!(seg.push_pcm(&speech).is_empty());
        assert_eq!(seg.buffered_pcm(), &speech[..]);

        // Soft cut flushes the segment and clears buffered_pcm.
        let dip = const_pcm(140, 1_500);
        assert_eq!(seg.push_pcm(&dip).len(), 1);
        assert!(seg.buffered_pcm().is_empty());

        // Partial audio after cut is visible and clears on finish.
        let tail = const_pcm(300, 6_000);
        assert!(seg.push_pcm(&tail).is_empty());
        assert_eq!(seg.buffered_pcm(), &tail[..]);
        assert!(seg.finish().is_some());
        assert!(seg.buffered_pcm().is_empty());
    }
}
