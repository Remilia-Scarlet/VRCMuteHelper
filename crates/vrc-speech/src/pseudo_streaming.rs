//! Single-flight, duty-cycle adaptive scheduler for local offline ASR pseudo-streaming.
//!
//! Offline utterance-based ASR backends (such as local `sherpa-onnx` SenseVoice, Fun-ASR-Nano, and
//! Qwen3-ASR) normally produce text only after a VAD `SpeechEnd` or a soft/hard segment cut.
//! [`PseudoStreamingScheduler`] enables low-latency interim previews (`is_final = false`) by
//! periodically re-decoding the growing buffer of the current utterance while protecting VRChat
//! CPU headroom and finalization responsiveness:
//!
//! 1. **Initial threshold (`min_initial_ms`)**: waits until enough audio accumulates before
//!    sending the first partial, reducing language-guessing errors and hallucinations on short clips.
//! 2. **Single-flight**: permits at most one partial inference request in flight at a time so slow
//!    models can never build up a backlog queue.
//! 3. **Duty-cycle adaptive throttling**: schedules the next partial no earlier than
//!    `max(last_start + base_interval_ms, last_finish + infer_ms * duty_cycle_cooldown_multiplier)`,
//!    keeping partial CPU duty cycle bounded (at most ~33% under the default `2.0` multiplier).
//! 4. **Per-segment fuse (`max_infer_ms` / failure)**: stops further partials for the current
//!    segment when inference grows too slow or fails; automatically resets on the next segment.
//!
//! Because local neural VAD is always enabled upstream, energy-based silence skipping is
//! intentionally omitted here so quieter speakers in noisy rooms are never dropped.

use std::time::{Duration, Instant};

use uuid::Uuid;

const MIN_SAMPLE_RATE_HZ: u32 = 8_000;
const MAX_SAMPLE_RATE_HZ: u32 = 192_000;
const MAX_DURATION_MS: u64 = 60_000;

/// Configuration governing [`PseudoStreamingScheduler`] timing and safety bounds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PseudoStreamingConfig {
    /// Input PCM16 mono sample rate in Hz (default `16_000`).
    pub sample_rate_hz: u32,
    /// Minimum buffered utterance duration (ms) required before dispatching the first partial.
    pub min_initial_ms: u64,
    /// Minimum target interval (ms) between consecutive partial start timestamps.
    pub base_interval_ms: u64,
    /// Minimum newly accumulated audio duration (ms) required since the previous partial snapshot.
    pub min_new_audio_ms: u64,
    /// Multiplier applied to the measured partial inference duration to compute post-finish rest
    /// time (`2.0` caps partial CPU duty cycle at `1 / (1 + 2) = 33%`).
    pub duty_cycle_cooldown_multiplier: f32,
    /// Hard ceiling (ms) on the adaptive cooldown interval after a partial finishes.
    pub max_interval_ms: u64,
    /// Single-partial inference duration threshold (ms) above which partials fuse for the rest of
    /// the current segment so finalization is not starved.
    pub max_infer_ms: u64,
    /// Maximum utterance duration (ms) eligible for partial previews; beyond this limit the
    /// scheduler pauses partials and waits for soft/hard cut or VAD `SpeechEnd`.
    pub max_partial_audio_ms: u64,
}

impl Default for PseudoStreamingConfig {
    fn default() -> Self {
        Self {
            sample_rate_hz: 16_000,
            min_initial_ms: 1_000,
            base_interval_ms: 1_200,
            min_new_audio_ms: 300,
            duty_cycle_cooldown_multiplier: 2.0,
            max_interval_ms: 4_000,
            max_infer_ms: 1_800,
            max_partial_audio_ms: 8_000,
        }
    }
}

impl PseudoStreamingConfig {
    /// Clamp degenerate configuration values (`0`, `NaN`, `Infinity`, extreme durations) into
    /// safe operating bounds so scheduling arithmetic can never panic or overflow.
    pub fn sanitized(self) -> Self {
        let sample_rate_hz = self
            .sample_rate_hz
            .clamp(MIN_SAMPLE_RATE_HZ, MAX_SAMPLE_RATE_HZ);
        let max_interval_ms = self.max_interval_ms.clamp(100, MAX_DURATION_MS);
        let base_interval_ms = self.base_interval_ms.min(max_interval_ms);
        let min_initial_ms = self.min_initial_ms.min(MAX_DURATION_MS);
        let max_partial_audio_ms = self
            .max_partial_audio_ms
            .min(MAX_DURATION_MS)
            .max(min_initial_ms);
        let min_new_audio_ms = self.min_new_audio_ms.min(MAX_DURATION_MS);
        let max_infer_ms = self.max_infer_ms.clamp(1, MAX_DURATION_MS);
        let duty_cycle_cooldown_multiplier = if self.duty_cycle_cooldown_multiplier.is_finite() {
            self.duty_cycle_cooldown_multiplier.clamp(0.0, 20.0)
        } else {
            2.0
        };

        Self {
            sample_rate_hz,
            min_initial_ms,
            base_interval_ms,
            min_new_audio_ms,
            duty_cycle_cooldown_multiplier,
            max_interval_ms,
            max_infer_ms,
            max_partial_audio_ms,
        }
    }
}

/// Terminal status reported back to [`PseudoStreamingScheduler::finish_partial`] when an
/// in-flight partial request exits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartialOutcome {
    /// Partial inference returned normally (whether text was empty or non-empty).
    Completed,
    /// Partial was preempted/aborted by a segment cut, `Finish`, or session cancellation.
    Cancelled,
    /// Partial failed due to a transient error or timeout; fuses partials for the current segment.
    Failed,
}

/// Pure-CPU state machine coordinating single-flight interim ASR previews across segments.
pub struct PseudoStreamingScheduler {
    cfg: PseudoStreamingConfig,
    segment_gen: u64,
    sentence_id: String,
    in_flight: bool,
    segment_fused: bool,
    last_partial_bytes: usize,
    last_start: Option<Instant>,
    next_allowed: Option<Instant>,
    last_infer_ms: Option<u64>,
}

impl PseudoStreamingScheduler {
    /// Create a new scheduler starting at segment generation `1`.
    pub fn new(cfg: PseudoStreamingConfig) -> Self {
        Self {
            cfg: cfg.sanitized(),
            segment_gen: 1,
            sentence_id: new_sentence_id(),
            in_flight: false,
            segment_fused: false,
            last_partial_bytes: 0,
            last_start: None,
            next_allowed: None,
            last_infer_ms: None,
        }
    }

    /// Current monotonically increasing segment generation identifier.
    pub fn segment_gen(&self) -> u64 {
        self.segment_gen
    }

    /// Stable `sentence_id` shared by all partials and the final transcript of the current segment.
    pub fn sentence_id(&self) -> &str {
        &self.sentence_id
    }

    /// Returns `true` while a partial inference request is currently executing.
    pub fn is_in_flight(&self) -> bool {
        self.in_flight
    }

    /// Returns `true` if partials have been paused for the remainder of the current segment.
    pub fn is_segment_fused(&self) -> bool {
        self.segment_fused
    }

    /// Last measured partial inference duration (ms) for the current segment, if any completed.
    pub fn last_infer_ms(&self) -> Option<u64> {
        self.last_infer_ms
    }

    /// Decide whether a new partial preview should be dispatched at `now` for `buffered_pcm`.
    pub fn can_dispatch_partial(&self, now: Instant, buffered_pcm: &[u8]) -> bool {
        if self.in_flight || self.segment_fused {
            return false;
        }
        let buffered_ms = pcm16_bytes_to_ms(buffered_pcm.len(), self.cfg.sample_rate_hz);
        if buffered_ms < self.cfg.min_initial_ms || buffered_ms > self.cfg.max_partial_audio_ms {
            return false;
        }
        if self.next_allowed.is_some_and(|t| now < t) {
            return false;
        }

        let prev = self.last_partial_bytes.min(buffered_pcm.len());
        let delta = &buffered_pcm[prev..];
        pcm16_bytes_to_ms(delta.len(), self.cfg.sample_rate_hz) >= self.cfg.min_new_audio_ms
    }

    /// Transition the scheduler into the in-flight state and return `(segment_gen, sentence_id)`
    /// to stamp onto the partial request.
    pub fn begin_partial(&mut self, now: Instant, pcm_len: usize) -> (u64, String) {
        self.in_flight = true;
        self.last_start = Some(now);
        self.last_partial_bytes = pcm_len;
        (self.segment_gen, self.sentence_id.clone())
    }

    /// Record completion of an in-flight partial request and update adaptive throttling state.
    ///
    /// Always clears `in_flight`. Stale completions belonging to an earlier `segment_gen` are
    /// ignored for fuse and cooldown updates so they never perturb the active segment.
    pub fn finish_partial(
        &mut self,
        now: Instant,
        segment_gen: u64,
        infer_duration: Duration,
        outcome: PartialOutcome,
    ) {
        self.in_flight = false;
        if segment_gen != self.segment_gen {
            return;
        }

        match outcome {
            PartialOutcome::Cancelled => {}
            PartialOutcome::Failed => {
                self.segment_fused = true;
            }
            PartialOutcome::Completed => {
                let infer_ms = infer_duration.as_millis().min(u64::MAX as u128) as u64;
                self.last_infer_ms = Some(infer_ms);
                if infer_ms > self.cfg.max_infer_ms {
                    self.segment_fused = true;
                }

                // Cap CPU duty cycle by enforcing rest time proportional to measured inference cost
                // while also respecting the minimum cadence between consecutive starts.
                let cooldown_ms = (infer_ms as f64
                    * f64::from(self.cfg.duty_cycle_cooldown_multiplier))
                .round()
                .clamp(0.0, self.cfg.max_interval_ms as f64)
                    as u64;
                let from_finish = now + Duration::from_millis(cooldown_ms);
                let from_start = self.last_start.unwrap_or(now)
                    + Duration::from_millis(self.cfg.base_interval_ms);
                let cap = now + Duration::from_millis(self.cfg.max_interval_ms);
                self.next_allowed = Some(from_finish.max(from_start).min(cap));
            }
        }
    }

    /// Close the current segment, advance to a fresh generation and `sentence_id`, and return the
    /// closed segment's `(old_gen, old_sentence_id)` for binding to the Final job.
    ///
    /// Note: `in_flight` is intentionally preserved until the worker reports `finish_partial` for
    /// the preempted request so single-flight remains strictly accurate.
    pub fn advance_segment(&mut self) -> (u64, String) {
        let finished_gen = self.segment_gen;
        let finished_id = std::mem::replace(&mut self.sentence_id, new_sentence_id());
        self.segment_gen = self.segment_gen.saturating_add(1);
        self.segment_fused = false;
        self.last_partial_bytes = 0;
        self.last_start = None;
        self.next_allowed = None;
        self.last_infer_ms = None;
        (finished_gen, finished_id)
    }
}

fn new_sentence_id() -> String {
    Uuid::new_v4().simple().to_string()
}

fn pcm16_bytes_to_ms(byte_len: usize, sample_rate_hz: u32) -> u64 {
    let samples = (byte_len / 2) as u64;
    let rate = u64::from(sample_rate_hz.max(1));
    samples.saturating_mul(1_000) / rate
}

#[cfg(test)]
mod tests {
    use super::*;

    fn const_pcm(ms: u64, amplitude: i16) -> Vec<u8> {
        let samples = ((16_000 * ms) / 1000) as usize;
        let bytes = amplitude.to_le_bytes();
        let mut out = Vec::with_capacity(samples * 2);
        for _ in 0..samples {
            out.extend_from_slice(&bytes);
        }
        out
    }

    #[test]
    fn enforces_initial_threshold_and_single_flight_lock() {
        let mut sched = PseudoStreamingScheduler::new(PseudoStreamingConfig::default());
        let t0 = Instant::now();

        assert!(!sched.can_dispatch_partial(t0, &const_pcm(999, 2_000)));
        assert!(sched.can_dispatch_partial(t0, &const_pcm(1_000, 2_000)));

        let (segment_gen, sid) = sched.begin_partial(t0, const_pcm(1_000, 2_000).len());
        assert_eq!(segment_gen, 1);
        assert!(!sid.is_empty());
        assert!(sched.is_in_flight());

        // Single-flight blocks overlapping dispatch even with much more audio and elapsed time.
        assert!(!sched.can_dispatch_partial(
            t0 + Duration::from_secs(5),
            &const_pcm(3_000, 2_000),
        ));

        sched.finish_partial(
            t0 + Duration::from_millis(80),
            segment_gen,
            Duration::from_millis(80),
            PartialOutcome::Completed,
        );
        assert!(!sched.is_in_flight());
    }

    #[test]
    fn duty_cycle_adaptive_cooldown_scales_and_caps_interval() {
        // Fast inference (80ms): next = max(t0 + 1200ms, t0 + 80ms + 160ms) = t0 + 1200ms.
        let mut fast = PseudoStreamingScheduler::new(PseudoStreamingConfig::default());
        let t0 = Instant::now();
        let pcm_1s = const_pcm(1_000, 2_000);
        let pcm_2s = const_pcm(2_000, 2_000);
        let (g, _) = fast.begin_partial(t0, pcm_1s.len());
        fast.finish_partial(
            t0 + Duration::from_millis(80),
            g,
            Duration::from_millis(80),
            PartialOutcome::Completed,
        );
        assert!(!fast.can_dispatch_partial(t0 + Duration::from_millis(1_199), &pcm_2s));
        assert!(fast.can_dispatch_partial(t0 + Duration::from_millis(1_200), &pcm_2s));

        // Medium inference (500ms): next = max(t0 + 1200ms, finish + 1000ms) = t0 + 1500ms.
        let mut med = PseudoStreamingScheduler::new(PseudoStreamingConfig::default());
        let (g, _) = med.begin_partial(t0, pcm_1s.len());
        med.finish_partial(
            t0 + Duration::from_millis(500),
            g,
            Duration::from_millis(500),
            PartialOutcome::Completed,
        );
        assert!(!med.can_dispatch_partial(t0 + Duration::from_millis(1_499), &pcm_2s));
        assert!(med.can_dispatch_partial(t0 + Duration::from_millis(1_500), &pcm_2s));

        // Slow inference (1500ms): next = finish + 3000ms = t0 + 4500ms (still below max_infer_ms).
        let mut slow = PseudoStreamingScheduler::new(PseudoStreamingConfig::default());
        let (g, _) = slow.begin_partial(t0, pcm_1s.len());
        slow.finish_partial(
            t0 + Duration::from_millis(1_500),
            g,
            Duration::from_millis(1_500),
            PartialOutcome::Completed,
        );
        assert!(!slow.is_segment_fused());
        assert!(!slow.can_dispatch_partial(t0 + Duration::from_millis(4_499), &pcm_2s));
        assert!(slow.can_dispatch_partial(t0 + Duration::from_millis(4_500), &pcm_2s));

        // Multiplier exceeding max_interval_ms clamps cooldown to max_interval_ms from finish.
        let cfg = PseudoStreamingConfig {
            duty_cycle_cooldown_multiplier: 10.0,
            max_interval_ms: 2_500,
            max_infer_ms: 5_000,
            ..Default::default()
        };
        let mut capped = PseudoStreamingScheduler::new(cfg);
        let (g, _) = capped.begin_partial(t0, pcm_1s.len());
        let finish_at = t0 + Duration::from_millis(1_000);
        capped.finish_partial(
            finish_at,
            g,
            Duration::from_millis(1_000),
            PartialOutcome::Completed,
        );
        assert!(!capped.can_dispatch_partial(finish_at + Duration::from_millis(2_499), &pcm_2s));
        assert!(capped.can_dispatch_partial(finish_at + Duration::from_millis(2_500), &pcm_2s));
    }

    #[test]
    fn fuse_trips_on_slow_or_failed_partial_and_resets_on_new_segment() {
        let mut sched = PseudoStreamingScheduler::new(PseudoStreamingConfig::default());
        let t0 = Instant::now();
        let pcm_1s = const_pcm(1_000, 2_000);
        let pcm_2s = const_pcm(2_000, 2_000);

        // Exceeding max_infer_ms fuses the current segment.
        let (g1, id1) = sched.begin_partial(t0, pcm_1s.len());
        sched.finish_partial(
            t0 + Duration::from_millis(1_801),
            g1,
            Duration::from_millis(1_801),
            PartialOutcome::Completed,
        );
        assert!(sched.is_segment_fused());
        assert!(!sched.can_dispatch_partial(t0 + Duration::from_secs(10), &pcm_2s));

        // Advancing segment restores probing with a new generation and sentence_id.
        let (old_gen, old_id) = sched.advance_segment();
        assert_eq!((old_gen, old_id), (g1, id1.clone()));
        assert!(!sched.is_segment_fused());
        assert_ne!(sched.sentence_id(), id1);
        assert!(sched.can_dispatch_partial(t0 + Duration::from_secs(10), &pcm_1s));

        // Failed outcome also fuses the segment.
        let (g2, _) = sched.begin_partial(t0 + Duration::from_secs(10), pcm_1s.len());
        sched.finish_partial(
            t0 + Duration::from_secs(11),
            g2,
            Duration::from_millis(100),
            PartialOutcome::Failed,
        );
        assert!(sched.is_segment_fused());
        assert!(!sched.can_dispatch_partial(t0 + Duration::from_secs(20), &pcm_2s));
    }

    #[test]
    fn stops_partials_beyond_max_partial_audio_ms_and_requires_min_new_audio() {
        let mut sched = PseudoStreamingScheduler::new(PseudoStreamingConfig::default());
        let t0 = Instant::now();
        assert!(sched.can_dispatch_partial(t0, &const_pcm(8_000, 2_000)));
        assert!(!sched.can_dispatch_partial(t0, &const_pcm(8_020, 2_000)));

        let pcm_1s = const_pcm(1_000, 2_000);
        let (g, _) = sched.begin_partial(t0, pcm_1s.len());
        sched.finish_partial(
            t0 + Duration::from_millis(50),
            g,
            Duration::from_millis(50),
            PartialOutcome::Completed,
        );
        let ready = t0 + Duration::from_millis(1_500);
        assert!(!sched.can_dispatch_partial(ready, &const_pcm(1_299, 2_000)));
        assert!(sched.can_dispatch_partial(ready, &const_pcm(1_300, 2_000)));
    }

    #[test]
    fn never_skips_quiet_speech_based_on_energy() {
        let mut sched = PseudoStreamingScheduler::new(PseudoStreamingConfig::default());
        let t0 = Instant::now();

        // Even very low-amplitude audio inside a VAD-gated speech segment must not be dropped.
        let mut pcm = const_pcm(1_000, 328);
        assert!(sched.can_dispatch_partial(t0, &pcm));

        let (g, _) = sched.begin_partial(t0, pcm.len());
        sched.finish_partial(
            t0 + Duration::from_millis(50),
            g,
            Duration::from_millis(50),
            PartialOutcome::Completed,
        );
        // Low-amplitude continuation after loud speech must also dispatch once duration met.
        pcm.extend_from_slice(&const_pcm(400, 328));
        assert!(sched.can_dispatch_partial(t0 + Duration::from_secs(2), &pcm));

        let mut loud_then_quiet = const_pcm(1_000, 15_000);
        let mut s2 = PseudoStreamingScheduler::new(PseudoStreamingConfig::default());
        let (g2, _) = s2.begin_partial(t0, loud_then_quiet.len());
        s2.finish_partial(
            t0 + Duration::from_millis(50),
            g2,
            Duration::from_millis(50),
            PartialOutcome::Completed,
        );
        loud_then_quiet.extend_from_slice(&const_pcm(400, 100));
        assert!(s2.can_dispatch_partial(t0 + Duration::from_secs(2), &loud_then_quiet));
    }

    #[test]
    fn stale_partial_completion_clears_inflight_without_affecting_new_segment() {
        let mut sched = PseudoStreamingScheduler::new(PseudoStreamingConfig::default());
        let t0 = Instant::now();
        let pcm_1s = const_pcm(1_000, 2_000);

        let (old_gen, _) = sched.begin_partial(t0, pcm_1s.len());
        let _ = sched.advance_segment();
        assert!(sched.is_in_flight());

        // Stale failure arrives after segment advance -> releases single-flight without fusing.
        sched.finish_partial(
            t0 + Duration::from_secs(2),
            old_gen,
            Duration::from_secs(5),
            PartialOutcome::Failed,
        );
        assert!(!sched.is_in_flight());
        assert!(!sched.is_segment_fused());
        assert!(sched.last_infer_ms().is_none());
        assert!(sched.can_dispatch_partial(t0 + Duration::from_secs(2), &pcm_1s));
    }

    #[test]
    fn degenerate_config_values_do_not_panic_or_overflow() {
        let cfg = PseudoStreamingConfig {
            sample_rate_hz: 0,
            min_initial_ms: u64::MAX,
            base_interval_ms: u64::MAX,
            min_new_audio_ms: u64::MAX,
            duty_cycle_cooldown_multiplier: f32::NAN,
            max_interval_ms: 0,
            max_infer_ms: 0,
            max_partial_audio_ms: u64::MAX,
        };
        let mut sched = PseudoStreamingScheduler::new(cfg);
        let t0 = Instant::now();
        assert!(!sched.can_dispatch_partial(t0, &[]));
        let (g, _) = sched.begin_partial(t0, 0);
        sched.finish_partial(t0, g, Duration::MAX, PartialOutcome::Completed);
        assert!(sched.is_segment_fused());
    }
}
