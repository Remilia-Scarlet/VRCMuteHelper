//! PCM16 aggregation and nonblocking delivery shared by Speak and Translate provider sessions.

use std::time::Duration;

use tokio::sync::mpsc::{Sender, error::TrySendError};
use tokio::time::Instant;
use tracing::warn;

/// Four 16 ms mono frames at 16 kHz, also used for Live's trailing silence.
pub(crate) const PCM_AGGREGATE_BYTES: usize = 2048;

/// Labels for queue warnings; never log the audio payload itself.
#[derive(Clone, Copy, Debug)]
pub(crate) enum InputKind {
    Pcm,
    TrailingSilence,
    Commit,
    Finish,
}

/// A single provider session's sender and PCM warning cooldown.
pub(crate) struct ProviderAudioTx<I> {
    tx: Sender<I>,
    channel: &'static str,
    session_id: u64,
    last_pcm_warning: Option<Instant>,
    pcm: Vec<u8>,
}

impl<I> ProviderAudioTx<I> {
    /// Wrap the existing bounded sender without retaining an extra sender during shutdown.
    pub(crate) fn new(tx: Sender<I>, channel: &'static str, session_id: u64) -> Self {
        Self {
            tx,
            channel,
            session_id,
            last_pcm_warning: None,
            pcm: Vec::with_capacity(PCM_AGGREGATE_BYTES),
        }
    }

    /// Append a complete frame directly in wire order. Returns bytes offered to the
    /// queue, including dropped chunks, matching Speak's local usage counter.
    pub(crate) fn push_pcm(&mut self, samples: &[i16], wrap: fn(Vec<u8>) -> I) -> usize {
        if self.pcm.is_empty() {
            self.pcm.reserve(PCM_AGGREGATE_BYTES);
        }
        self.pcm
            .extend(samples.iter().flat_map(|s| s.to_le_bytes()));
        if self.pcm.len() >= PCM_AGGREGATE_BYTES {
            self.flush_pcm(wrap)
        } else {
            0
        }
    }

    /// Offer the remaining tail before Commit, Finish or trailing silence, exactly once.
    pub(crate) fn flush_pcm(&mut self, wrap: fn(Vec<u8>) -> I) -> usize {
        let len = self.pcm.len();
        if len != 0 {
            let bytes = std::mem::take(&mut self.pcm);
            self.try_send(wrap(bytes), InputKind::Pcm);
        }
        len
    }

    #[cfg(test)]
    /// Bytes retained for the next packet or tail flush.
    pub(crate) fn buffered_bytes(&self) -> usize {
        self.pcm.len()
    }

    /// Warn at most once per five seconds for PCM (including silence), always for control
    /// events. A closed receiver is normal during teardown and does not indicate congestion.
    pub(crate) fn try_send(&mut self, input: I, kind: InputKind) {
        if !matches!(self.tx.try_send(input), Err(TrySendError::Full(_))) {
            return;
        }
        if matches!(kind, InputKind::Pcm | InputKind::TrailingSilence) {
            let now = Instant::now();
            if self
                .last_pcm_warning
                .is_some_and(|last| now - last < Duration::from_secs(5))
            {
                return;
            }
            self.last_pcm_warning = Some(now);
        }
        warn!(
            channel = self.channel,
            session_id = self.session_id,
            ?kind,
            capacity = self.tx.max_capacity(),
            "Provider audio queue full; input not enqueued"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aggregate_frames_and_flush_short_tail_once() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(2);
        let mut audio = ProviderAudioTx::new(tx, "test", 1);
        for _ in 0..3 {
            assert_eq!(audio.push_pcm(&[1; 256], std::convert::identity), 0);
        }
        assert!(rx.is_empty());
        assert_eq!(audio.push_pcm(&[-2; 256], std::convert::identity), 2048);
        let chunk = rx.try_recv().unwrap();
        assert_eq!(&chunk[1534..1538], &[1, 0, 254, 255]);
        audio.push_pcm(&[i16::MIN], std::convert::identity);
        assert_eq!(audio.flush_pcm(std::convert::identity), 2);
        assert_eq!(audio.flush_pcm(std::convert::identity), 0);
        assert_eq!(rx.try_recv().unwrap(), [0, 128]);
        assert!(rx.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn full_queue_throttles_pcm_warnings_without_replacing_queued_audio() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let mut audio = ProviderAudioTx::new(tx, "Translate", 1);
        audio.try_send(1, InputKind::Pcm);
        assert!(audio.last_pcm_warning.is_none());
        audio.try_send(2, InputKind::Pcm);
        let first = audio.last_pcm_warning.unwrap();
        tokio::time::advance(Duration::from_secs(4)).await;
        audio.try_send(3, InputKind::TrailingSilence);
        assert_eq!(audio.last_pcm_warning, Some(first));
        tokio::time::advance(Duration::from_secs(1)).await;
        audio.try_send(4, InputKind::Pcm);
        assert_eq!(audio.last_pcm_warning, Some(Instant::now()));
        assert_eq!(rx.try_recv().unwrap(), 1);
        drop(rx);
        let last = audio.last_pcm_warning;
        tokio::time::advance(Duration::from_secs(5)).await;
        audio.try_send(5, InputKind::Pcm);
        assert_eq!(audio.last_pcm_warning, last);
    }
}
