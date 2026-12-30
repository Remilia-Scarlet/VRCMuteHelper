//! Local pure-Rust neural voice activity detector (`earshot`) and Pre-roll/Hangover gate.

use std::collections::VecDeque;

use vrc_core::AudioConfig;

use crate::resampler::pcm16_rms;
use crate::{AudioEvent, VAD_FRAME_MS, VAD_FRAME_SAMPLES};

/// Minimum RMS floor (~ -54 dBFS) to suppress pure digital silence / micro-hum.
const DEFAULT_NOISE_FLOOR_RMS: f32 = 0.002;
/// Require 2 consecutive voiced frames (32ms) before opening the gate to filter brief clicks.
const ONSET_CONFIRM_FRAMES: usize = 2;

/// Trait abstracting a streaming 16 kHz / 16 ms voice activity detector.
pub trait VadEngine: Send {
    /// Returns speech probability in `[0.0, 1.0]` for a 256-sample (16 ms) 16 kHz mono PCM16 frame.
    fn speech_probability(&mut self, frame_256: &[i16]) -> f32;

    /// Resets any internal recurrent/temporal state.
    fn reset(&mut self);
}

/// Pure-Rust neural VAD backed by `earshot` (~40 KiB model, zero GPU / zero ONNX Runtime DLL).
pub struct EarshotVad {
    detector: earshot::Detector,
}

impl EarshotVad {
    /// Create a fresh `earshot` neural VAD detector instance.
    pub fn new() -> Self {
        Self {
            detector: earshot::Detector::default(),
        }
    }
}

impl Default for EarshotVad {
    fn default() -> Self {
        Self::new()
    }
}

impl VadEngine for EarshotVad {
    fn speech_probability(&mut self, frame_256: &[i16]) -> f32 {
        if frame_256.len() != VAD_FRAME_SAMPLES {
            return 0.0;
        }
        self.detector.predict_i16(frame_256)
    }

    fn reset(&mut self) {
        self.detector = earshot::Detector::default();
    }
}

#[derive(Debug)]
enum GateState {
    Silence {
        pre_roll: VecDeque<Vec<i16>>,
        onset_streak: usize,
    },
    Speech,
    Hangover {
        silence_frames: usize,
        reopen_streak: usize,
    },
}

/// Pre-roll + Hangover VAD gate sitting between the resampler and cloud STT transport.
pub struct VadGate<E: VadEngine> {
    engine: E,
    #[cfg(test)]
    passthrough: bool,
    threshold: f32,
    noise_floor_rms: f32,
    pre_roll_frames: usize,
    hangover_frames: usize,
    #[cfg(test)]
    passthrough_started: bool,
    state: GateState,
}

impl<E: VadEngine> VadGate<E> {
    /// Construct a VAD gate, rounding capped millisecond timings up to whole frames.
    /// Pre-roll always retains at least the frames required to confirm speech onset.
    pub fn new(engine: E, cfg: &AudioConfig) -> Self {
        let threshold = (1.0 - cfg.vad_sensitivity).clamp(0.15, 0.85);
        // Callers can construct AudioConfig directly, bypassing config-file validation.
        let pre_roll_frames = cfg
            .pre_roll_ms
            .min(AudioConfig::MAX_PRE_ROLL_MS)
            .div_ceil(VAD_FRAME_MS)
            .max(ONSET_CONFIRM_FRAMES as u64) as usize;
        let hangover_frames = cfg
            .vad_silence_threshold_ms
            .min(AudioConfig::MAX_VAD_SILENCE_MS)
            .div_ceil(VAD_FRAME_MS) as usize;

        Self {
            engine,
            #[cfg(test)]
            passthrough: false,
            threshold,
            noise_floor_rms: DEFAULT_NOISE_FLOOR_RMS,
            pre_roll_frames,
            hangover_frames,
            #[cfg(test)]
            passthrough_started: false,
            state: GateState::Silence {
                pre_roll: VecDeque::with_capacity(pre_roll_frames + 1),
                onset_streak: 0,
            },
        }
    }

    /// Construct a test-only passthrough gate that forwards every frame immediately without VAD
    /// gating so low-level epoch/reset pipeline tests can run deterministically on synthetic PCM.
    #[cfg(test)]
    pub(crate) fn new_passthrough_for_test(engine: E, cfg: &AudioConfig) -> Self {
        let mut gate = Self::new(engine, cfg);
        gate.passthrough = true;
        gate
    }

    /// Returns whether speech is currently open (actively forwarding audio).
    pub fn is_speech_active(&self) -> bool {
        #[cfg(test)]
        if self.passthrough {
            return self.passthrough_started;
        }
        matches!(self.state, GateState::Speech | GateState::Hangover { .. })
    }

    /// Immediately reset VAD recurrent state, discard Pre-roll buffer, and return to `Silence`.
    pub fn reset(&mut self) {
        self.engine.reset();
        #[cfg(test)]
        {
            self.passthrough_started = false;
        }
        self.state = GateState::Silence {
            pre_roll: VecDeque::with_capacity(self.pre_roll_frames + 1),
            onset_streak: 0,
        };
    }

    /// Process a single 256-sample (16 ms) PCM16 frame and append resulting `AudioEvent`s to `out`.
    pub fn process_frame(&mut self, frame: Vec<i16>, out: &mut Vec<AudioEvent>) {
        #[cfg(test)]
        if self.passthrough {
            if !self.passthrough_started {
                self.passthrough_started = true;
                out.push(AudioEvent::SpeechStart);
            }
            out.push(AudioEvent::PcmFrame(frame));
            return;
        }

        let rms = pcm16_rms(&frame);
        let prob = self.engine.speech_probability(&frame);
        let is_voice = rms >= self.noise_floor_rms && prob >= self.threshold;

        match &mut self.state {
            GateState::Silence {
                pre_roll,
                onset_streak,
            } => {
                pre_roll.push_back(frame);
                while pre_roll.len() > self.pre_roll_frames {
                    pre_roll.pop_front();
                }

                if is_voice {
                    *onset_streak += 1;
                    if *onset_streak >= ONSET_CONFIRM_FRAMES {
                        let buffered = std::mem::take(pre_roll);
                        self.state = GateState::Speech;
                        out.push(AudioEvent::SpeechStart);
                        for f in buffered {
                            out.push(AudioEvent::PcmFrame(f));
                        }
                    }
                } else {
                    *onset_streak = 0;
                }
            }
            GateState::Speech => {
                out.push(AudioEvent::PcmFrame(frame));
                if !is_voice {
                    if self.hangover_frames <= 1 {
                        self.state = GateState::Silence {
                            pre_roll: VecDeque::with_capacity(self.pre_roll_frames + 1),
                            onset_streak: 0,
                        };
                        out.push(AudioEvent::SpeechEnd);
                    } else {
                        self.state = GateState::Hangover {
                            silence_frames: 1,
                            reopen_streak: 0,
                        };
                    }
                }
            }
            GateState::Hangover {
                silence_frames,
                reopen_streak,
            } => {
                out.push(AudioEvent::PcmFrame(frame));
                if is_voice {
                    // Require consecutive voiced frames (symmetric with onset confirmation) so
                    // isolated 16 ms noise spikes in noisy rooms do not reset the hangover timer.
                    *reopen_streak += 1;
                    if *reopen_streak >= ONSET_CONFIRM_FRAMES {
                        self.state = GateState::Speech;
                    }
                } else {
                    *reopen_streak = 0;
                    *silence_frames += 1;
                    if *silence_frames >= self.hangover_frames {
                        self.state = GateState::Silence {
                            pre_roll: VecDeque::with_capacity(self.pre_roll_frames + 1),
                            onset_streak: 0,
                        };
                        out.push(AudioEvent::SpeechEnd);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct SequenceVad {
        probs: VecDeque<f32>,
        reset_count: usize,
    }

    impl SequenceVad {
        fn new(probs: &[f32]) -> Self {
            Self {
                probs: probs.iter().copied().collect(),
                reset_count: 0,
            }
        }
    }

    impl VadEngine for SequenceVad {
        fn speech_probability(&mut self, _frame_256: &[i16]) -> f32 {
            self.probs.pop_front().unwrap_or(0.0)
        }

        fn reset(&mut self) {
            self.reset_count += 1;
        }
    }

    fn tagged_frame(tag: i16) -> Vec<i16> {
        // Non-zero amplitude above noise floor so RMS check passes
        vec![tag.saturating_mul(200).max(500); VAD_FRAME_SAMPLES]
    }

    fn test_cfg(pre_roll_ms: u64, hangover_ms: u64) -> AudioConfig {
        AudioConfig {
            vad_sensitivity: 0.5, // threshold = 0.5
            pre_roll_ms,
            vad_silence_threshold_ms: hangover_ms,
            ..AudioConfig::default()
        }
    }

    #[test]
    fn extreme_timings_bound_preroll_and_still_end_speech() {
        let mut probs = vec![0.0; 40];
        probs.extend([0.9, 0.9]);
        let mut gate = VadGate::new(SequenceVad::new(&probs), &test_cfg(u64::MAX, u64::MAX));
        let mut events = Vec::new();
        for i in 1..=42 {
            gate.process_frame(tagged_frame(i), &mut events);
        }
        // 500 ms rounds up to 32 frames, including the two onset frames.
        assert!(matches!(events.first(), Some(AudioEvent::SpeechStart)));
        assert_eq!(events.len(), 33);
        assert!(matches!(&events[1], AudioEvent::PcmFrame(f) if f == &tagged_frame(11)));

        // 93 silent frames are 1488 ms; the next one crosses the 1500 ms cap.
        for _ in 0..93 {
            gate.process_frame(tagged_frame(1), &mut events);
        }
        assert!(gate.is_speech_active());
        gate.process_frame(tagged_frame(1), &mut events);
        assert!(matches!(events.last(), Some(AudioEvent::SpeechEnd)));
    }

    #[test]
    fn silence_and_single_spike_do_not_open_gate() {
        let vad = SequenceVad::new(&[0.1, 0.9, 0.1, 0.2]);
        let mut gate = VadGate::new(vad, &test_cfg(64, 48));
        let mut events = Vec::new();
        for i in 1..=4 {
            gate.process_frame(tagged_frame(i), &mut events);
        }
        assert!(events.is_empty());
        assert!(!gate.is_speech_active());
    }

    #[test]
    fn onset_flushes_preroll_and_hangover_closes_cleanly() {
        // 3 silence frames (tags 1,2,3), 2 voice onset frames (4,5), 1 voice frame (6), 3 silence frames (7,8,9)
        // pre_roll_ms = 64 => 4 frames capacity => should keep frames 2,3,4,5 on onset!
        // hangover_ms = 48 => 3 frames => frame 7 (1), frame 8 (2), frame 9 (3 -> SpeechEnd)
        let vad = SequenceVad::new(&[0.0, 0.0, 0.0, 0.8, 0.9, 0.85, 0.1, 0.1, 0.1]);
        let mut gate = VadGate::new(vad, &test_cfg(64, 48));
        let mut events = Vec::new();
        for i in 1..=9 {
            gate.process_frame(tagged_frame(i), &mut events);
        }

        assert!(matches!(events.first(), Some(AudioEvent::SpeechStart)));
        assert!(matches!(events.last(), Some(AudioEvent::SpeechEnd)));

        let tags: Vec<i16> = events
            .iter()
            .filter_map(|e| match e {
                AudioEvent::PcmFrame(f) => Some(f[0]),
                _ => None,
            })
            .collect();
        let expected: Vec<i16> = (2..=9).map(|i| tagged_frame(i)[0]).collect();
        assert_eq!(tags, expected);
        assert!(!gate.is_speech_active());
    }

    #[test]
    fn reset_clears_preroll_and_active_state() {
        let vad = SequenceVad::new(&[0.0, 0.9, 0.9, 0.9, 0.9]);
        let mut gate = VadGate::new(vad, &test_cfg(64, 64));
        let mut events = Vec::new();
        gate.process_frame(tagged_frame(1), &mut events);
        gate.process_frame(tagged_frame(2), &mut events);
        gate.process_frame(tagged_frame(3), &mut events);
        assert!(gate.is_speech_active());

        gate.reset();
        assert!(!gate.is_speech_active());
        assert_eq!(gate.engine.reset_count, 1);

        events.clear();
        // After reset, needs 2 fresh onset frames and must NOT emit old frames 1..3
        gate.process_frame(tagged_frame(10), &mut events);
        assert!(events.is_empty());
        gate.process_frame(tagged_frame(11), &mut events);
        assert!(matches!(events.first(), Some(AudioEvent::SpeechStart)));
        let tags: Vec<i16> = events
            .iter()
            .filter_map(|e| match e {
                AudioEvent::PcmFrame(f) => Some(f[0]),
                _ => None,
            })
            .collect();
        assert_eq!(tags, vec![tagged_frame(10)[0], tagged_frame(11)[0]]);
    }

    #[test]
    fn single_noise_spike_during_hangover_does_not_reset_silence_countdown() {
        // Onset (2 frames), silence (1), isolated spike (1), silence (2) -> reaches 3 silent frames.
        let vad = SequenceVad::new(&[0.9, 0.9, 0.1, 0.95, 0.1, 0.1]);
        let mut gate = VadGate::new(vad, &test_cfg(32, 48)); // hangover = 3 frames
        let mut events = Vec::new();
        for i in 1..=6 {
            gate.process_frame(tagged_frame(i), &mut events);
        }
        assert!(matches!(events.first(), Some(AudioEvent::SpeechStart)));
        assert!(matches!(events.last(), Some(AudioEvent::SpeechEnd)));
        assert!(!gate.is_speech_active());
    }

    #[test]
    fn consecutive_voiced_frames_during_hangover_reopen_speech() {
        // Onset (2), silence (2), two voiced frames (reopens Speech), then 2 silences (not yet 3).
        let vad = SequenceVad::new(&[0.9, 0.9, 0.1, 0.1, 0.9, 0.9, 0.1, 0.1]);
        let mut gate = VadGate::new(vad, &test_cfg(32, 48)); // hangover = 3 frames
        let mut events = Vec::new();
        for i in 1..=8 {
            gate.process_frame(tagged_frame(i), &mut events);
        }
        assert!(gate.is_speech_active());
        assert!(!events.iter().any(|e| matches!(e, AudioEvent::SpeechEnd)));

        // Third silence frame after reopening closes the gate.
        gate.process_frame(tagged_frame(9), &mut events);
        assert!(matches!(events.last(), Some(AudioEvent::SpeechEnd)));
        assert!(!gate.is_speech_active());
    }

    #[test]
    fn earshot_neural_vad_runs_on_silence_and_resets() {
        let mut vad = EarshotVad::new();
        let silence = vec![0i16; VAD_FRAME_SAMPLES];
        let p = vad.speech_probability(&silence);
        assert!(
            (0.0..=1.0).contains(&p),
            "earshot probability out of range: {p}"
        );
        assert!(p < 0.5, "silence should yield low speech probability: {p}");
        vad.reset();
    }
}
