//! Bounded async event delivery and segment-boundary resynchronization (`SpeechStart`/`SpeechEnd`).

use std::collections::VecDeque;

use tokio::sync::mpsc::{self, error::TrySendError};
use tracing::warn;

use crate::AudioEvent;

#[derive(Clone, Copy, PartialEq, Eq)]
enum MetaKind {
    Source,
    Error,
}

/// The legacy capture APIs emit bare events. Speak and Translate retain the
/// capture epoch so resets can also invalidate events in the async queue.
pub(crate) trait CaptureEvent: Send + 'static {
    fn wrap(generation: usize, event: AudioEvent) -> Self;
}

impl CaptureEvent for AudioEvent {
    fn wrap(_: usize, event: AudioEvent) -> Self {
        event
    }
}

impl CaptureEvent for (usize, AudioEvent) {
    fn wrap(generation: usize, event: AudioEvent) -> Self {
        (generation, event)
    }
}

/// What the receiver has actually been sent, independently of the local VAD.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Delivered {
    Idle,
    Streaming,
    EndPending,
}

/// A bounded, nonblocking event writer. Remember boundaries, never accumulate stale PCM.
pub(crate) struct AudioOutput<T = AudioEvent> {
    tx: mpsc::Sender<T>,
    generation: usize,
    delivered: Delivered,
    // A one-slot channel cannot reserve Start and PCM together. Hold at most its first frame.
    first_pcm: Option<T>,
    // Keep at most one pending SourceStatus and one pending DeviceError in arrival order so
    // backpressure coalesces repeated updates of the same kind without dropping the other.
    pending_meta: VecDeque<(MetaKind, T)>,
    speaking: bool,
    congested: bool,
}

impl<T: CaptureEvent> AudioOutput<T> {
    pub(crate) fn new(tx: mpsc::Sender<T>) -> Self {
        Self {
            tx,
            generation: 0,
            delivered: Delivered::Idle,
            first_pcm: None,
            pending_meta: VecDeque::with_capacity(2),
            speaking: false,
            congested: false,
        }
    }

    pub(crate) fn set_generation(&mut self, generation: usize) {
        if self.generation != generation {
            // Never retry an old one-slot frame under a new generation.
            self.first_pcm = None;
            self.end();
            self.generation = generation;
        }
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }

    fn warn_congestion(&mut self, kind: &str) {
        if !self.congested {
            warn!(kind, "Audio queue full; resynchronizing speech boundaries");
            self.congested = true;
        }
    }

    fn send_speech(&mut self, event: AudioEvent) -> bool {
        let kind = match event {
            AudioEvent::SpeechStart => "SpeechStart",
            AudioEvent::SpeechEnd => "SpeechEnd",
            _ => "PcmFrame",
        };
        match self.tx.try_send(T::wrap(self.generation, event)) {
            Ok(()) => true,
            Err(TrySendError::Closed(_)) => false,
            Err(TrySendError::Full(_)) => {
                self.warn_congestion(kind);
                false
            }
        }
    }

    /// Called on idle ticks too: the packet containing SpeechEnd may be the last one.
    pub(crate) fn retry_boundaries(&mut self) {
        if let Some(frame) = self.first_pcm.take() {
            if let Err(err) = self.tx.try_send(frame) {
                self.first_pcm = Some(err.into_inner());
                return;
            }
        }
        if self.delivered == Delivered::EndPending {
            if !self.send_speech(AudioEvent::SpeechEnd) {
                return;
            }
            self.delivered = Delivered::Idle;
        }
        while let Some((kind, meta)) = self.pending_meta.pop_front() {
            if let Err(TrySendError::Full(meta)) = self.tx.try_send(meta) {
                self.pending_meta.push_front((kind, meta));
                break;
            }
        }
    }

    fn start_with_pcm(&mut self, frame: AudioEvent) {
        if self.tx.max_capacity() == 1 {
            if !self.send_speech(AudioEvent::SpeechStart) {
                return;
            }
            self.first_pcm = Some(T::wrap(self.generation, frame));
        } else {
            let Ok(mut slots) = self.tx.try_reserve_many(2) else {
                if !self.tx.is_closed() {
                    self.warn_congestion("SpeechStart");
                }
                return;
            };
            slots
                .next()
                .unwrap()
                .send(T::wrap(self.generation, AudioEvent::SpeechStart));
            slots.next().unwrap().send(T::wrap(self.generation, frame));
        }
        self.delivered = Delivered::Streaming;
        self.congested = false;
    }

    pub(crate) fn end(&mut self) {
        self.speaking = false;
        if self.delivered != Delivered::Idle {
            self.delivered = Delivered::EndPending;
        }
        self.retry_boundaries();
    }

    pub(crate) fn emit(&mut self, event: AudioEvent) {
        match event {
            AudioEvent::SpeechStart => {
                self.speaking = true;
                self.retry_boundaries();
            }
            AudioEvent::SpeechEnd => self.end(),
            AudioEvent::PcmFrame(_) => {
                if self.first_pcm.is_some() && self.delivered == Delivered::Streaming {
                    self.first_pcm = Some(T::wrap(self.generation, event));
                    self.retry_boundaries();
                    return;
                }
                self.retry_boundaries();
                if !self.speaking
                    || self.delivered == Delivered::EndPending
                    || !self.pending_meta.is_empty()
                {
                    return;
                }
                if self.delivered == Delivered::Idle {
                    self.start_with_pcm(event);
                } else if self.send_speech(event) {
                    self.congested = false;
                } else {
                    self.delivered = Delivered::EndPending;
                }
            }
            AudioEvent::SourceStatus(_) | AudioEvent::DeviceError(_) => {
                // Coalesce repeated updates of the same kind while preserving order between
                // DeviceError and SourceStatus so neither drops the other under backpressure.
                let kind = match event {
                    AudioEvent::SourceStatus(_) => MetaKind::Source,
                    _ => MetaKind::Error,
                };
                self.pending_meta.retain(|(existing, _)| *existing != kind);
                self.pending_meta
                    .push_back((kind, T::wrap(self.generation, event)));
                self.retry_boundaries();
            }
            AudioEvent::InputLevel(_) => {
                if self.pending_meta.is_empty()
                    && self.first_pcm.is_none()
                    && self.delivered != Delivered::EndPending
                    && (!self.speaking || self.delivered == Delivered::Streaming)
                    && self.tx.capacity() > 2.min(self.tx.max_capacity() - 1)
                {
                    let _ = self.tx.try_send(T::wrap(self.generation, event));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use AudioEvent::*;

    #[test]
    fn idle_meter_works_even_on_tiny_channels() {
        for capacity in [1, 2] {
            let (tx, mut rx) = mpsc::channel(capacity);
            let mut output = AudioOutput::new(tx);
            output.emit(InputLevel(0.7));
            assert!(matches!(rx.try_recv(), Ok(InputLevel(level)) if level == 0.7));
        }
    }

    #[test]
    fn reset_discards_one_slot_pcm_before_the_next_onset() {
        let (tx, mut rx) = mpsc::channel(1);
        let mut output = AudioOutput::new(tx);
        output.emit(SpeechStart);
        output.emit(PcmFrame(vec![1]));
        output.set_generation(1);
        assert!(matches!(rx.try_recv(), Ok((0, SpeechStart))));
        output.retry_boundaries();
        assert!(matches!(rx.try_recv(), Ok((_, SpeechEnd))));
        output.emit(SpeechStart);
        output.emit(PcmFrame(vec![2]));
        assert!(matches!(rx.try_recv(), Ok((1, SpeechStart))));
        output.retry_boundaries();
        assert!(matches!(rx.try_recv(), Ok((1, PcmFrame(v))) if v == [2]));
    }

    #[test]
    fn saturated_onset_is_retried_before_pcm_even_in_bypass() {
        let (tx, mut rx) = mpsc::channel(1);
        tx.try_send(InputLevel(0.0)).unwrap();
        let mut output = AudioOutput::new(tx);
        output.emit(SpeechStart);
        output.emit(PcmFrame(vec![1]));
        assert!(matches!(rx.try_recv(), Ok(InputLevel(_))));
        output.emit(PcmFrame(vec![2]));
        assert!(matches!(rx.try_recv(), Ok(SpeechStart)));
        output.emit(PcmFrame(vec![3]));
        assert!(matches!(rx.try_recv(), Ok(PcmFrame(v)) if v == [3]));
        output.emit(SpeechEnd);
        assert!(matches!(rx.try_recv(), Ok(SpeechEnd)));
    }

    #[test]
    fn fully_missed_segment_cannot_create_a_late_start_or_orphan_end() {
        let (tx, mut rx) = mpsc::channel(2);
        tx.try_send(InputLevel(0.0)).unwrap();
        tx.try_send(InputLevel(0.0)).unwrap();
        let mut output = AudioOutput::new(tx);
        output.emit(SpeechStart);
        output.emit(PcmFrame(vec![1]));
        output.emit(SpeechEnd);
        assert!(output.congested);
        assert!(matches!(rx.try_recv(), Ok(InputLevel(_))));
        assert!(matches!(rx.try_recv(), Ok(InputLevel(_))));
        output.retry_boundaries();
        assert!(rx.try_recv().is_err());
        output.emit(SpeechStart);
        output.emit(PcmFrame(vec![2]));
        assert!(matches!(rx.try_recv(), Ok(SpeechStart)));
        assert!(matches!(rx.try_recv(), Ok(PcmFrame(v)) if v == [2]));
        assert!(!output.congested);
    }

    #[test]
    fn pending_end_survives_silence_and_is_delivered_exactly_once() {
        let (tx, mut rx) = mpsc::channel(2);
        let mut output = AudioOutput::new(tx);
        output.emit(SpeechStart);
        output.emit(PcmFrame(vec![1]));
        output.emit(SpeechEnd);
        assert!(matches!(rx.try_recv(), Ok(SpeechStart)));
        output.retry_boundaries();
        output.retry_boundaries();
        assert!(matches!(rx.try_recv(), Ok(PcmFrame(_))));
        assert!(matches!(rx.try_recv(), Ok(SpeechEnd)));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn new_utterance_cannot_overtake_blocked_end() {
        let (tx, mut rx) = mpsc::channel(2);
        let mut output = AudioOutput::new(tx);
        output.emit(SpeechStart);
        output.emit(PcmFrame(vec![1]));
        output.emit(SpeechEnd);
        output.emit(SpeechStart);
        output.emit(PcmFrame(vec![2]));
        assert!(matches!(rx.try_recv(), Ok(SpeechStart)));
        assert!(matches!(rx.try_recv(), Ok(PcmFrame(v)) if v == [1]));
        output.retry_boundaries();
        assert!(matches!(rx.try_recv(), Ok(SpeechEnd)));
        assert!(rx.try_recv().is_err());
        output.emit(PcmFrame(vec![3]));
        assert!(matches!(rx.try_recv(), Ok(SpeechStart)));
        assert!(matches!(rx.try_recv(), Ok(PcmFrame(v)) if v == [3]));
    }

    #[test]
    fn last_frame_after_gap_cannot_open_an_empty_stream() {
        let (tx, mut rx) = mpsc::channel(2);
        let mut output = AudioOutput::new(tx);
        output.emit(SpeechStart);
        output.emit(PcmFrame(vec![1]));
        output.emit(PcmFrame(vec![2]));
        assert!(matches!(rx.try_recv(), Ok(SpeechStart)));
        assert!(matches!(rx.try_recv(), Ok(PcmFrame(_))));
        output.retry_boundaries();
        output.emit(PcmFrame(vec![3])); // only one slot remains after the old End
        output.emit(SpeechEnd);
        assert!(matches!(rx.try_recv(), Ok(SpeechEnd)));
        output.retry_boundaries();
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn one_slot_channel_delivers_a_frame_before_ending() {
        let (tx, mut rx) = mpsc::channel(1);
        let mut output = AudioOutput::new(tx);
        output.emit(SpeechStart);
        output.emit(PcmFrame(vec![1]));
        output.emit(SpeechEnd);
        assert!(matches!(rx.try_recv(), Ok(SpeechStart)));
        output.retry_boundaries();
        assert!(matches!(rx.try_recv(), Ok(PcmFrame(v)) if v == [1]));
        output.retry_boundaries();
        assert!(matches!(rx.try_recv(), Ok(SpeechEnd)));
    }

    #[test]
    fn mid_segment_loss_closes_and_reopens_before_fresh_audio() {
        let (tx, mut rx) = mpsc::channel(3);
        let mut output = AudioOutput::new(tx);
        output.emit(SpeechStart);
        output.emit(InputLevel(0.7));
        for tag in 1..=3 {
            output.emit(PcmFrame(vec![tag]));
        }
        assert!(matches!(rx.try_recv(), Ok(SpeechStart)));
        assert!(matches!(rx.try_recv(), Ok(PcmFrame(v)) if v == [1]));
        assert!(matches!(rx.try_recv(), Ok(PcmFrame(v)) if v == [2]));
        output.emit(PcmFrame(vec![4]));
        assert!(matches!(rx.try_recv(), Ok(SpeechEnd)));
        assert!(matches!(rx.try_recv(), Ok(SpeechStart)));
        assert!(matches!(rx.try_recv(), Ok(PcmFrame(v)) if v == [4]));
    }

    #[test]
    fn source_status_and_device_error_do_not_overwrite_each_other_under_backpressure() {
        use crate::LoopbackStatus;

        let (tx, mut rx) = mpsc::channel(1);
        tx.try_send(InputLevel(0.0)).unwrap();
        let mut output = AudioOutput::new(tx);
        output.emit(DeviceError("activation failed".into()));
        output.emit(SourceStatus(LoopbackStatus::WaitingForProcess(
            "VRChat.exe".into(),
        )));

        assert!(matches!(rx.try_recv(), Ok(InputLevel(_))));
        let mut delivered = Vec::new();
        for _ in 0..4 {
            output.retry_boundaries();
            while let Ok(ev) = rx.try_recv() {
                delivered.push(ev);
            }
        }
        assert!(
            delivered.iter().any(|e| matches!(e, DeviceError(_))),
            "DeviceError was overwritten by SourceStatus under backpressure: {delivered:?}"
        );
        assert!(
            delivered.iter().any(|e| matches!(e, SourceStatus(_))),
            "SourceStatus was lost under backpressure: {delivered:?}"
        );
    }
}
