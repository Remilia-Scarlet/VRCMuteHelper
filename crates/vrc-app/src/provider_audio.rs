//! PCM16 aggregation and nonblocking delivery shared by Speak and Translate provider sessions.

use std::time::Duration;

use tokio::sync::mpsc::{Sender, error::TrySendError};
use tokio::time::Instant;
use tracing::warn;

use crate::debug_audio::DebugAudioRecorder;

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
    debug_recorder: Option<DebugAudioRecorder>,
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
            debug_recorder: DebugAudioRecorder::for_session(channel, session_id),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_debug_dir(
        tx: Sender<I>,
        channel: &'static str,
        session_id: u64,
        debug_dir: std::path::PathBuf,
    ) -> Self {
        Self {
            tx,
            channel,
            session_id,
            last_pcm_warning: None,
            pcm: Vec::with_capacity(PCM_AGGREGATE_BYTES),
            debug_recorder: Some(DebugAudioRecorder::new(debug_dir, channel, session_id)),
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
            self.try_send_pcm(bytes, wrap, InputKind::Pcm);
        }
        len
    }

    /// Offer raw 16 kHz mono PCM16 bytes to the provider queue, mirroring accepted chunks to the
    /// `--debug` WAV recorder when enabled.
    pub(crate) fn try_send_pcm(
        &mut self,
        bytes: Vec<u8>,
        wrap: fn(Vec<u8>) -> I,
        kind: InputKind,
    ) {
        // Only clone when `--debug` audio dumping is active; normal runs pay zero allocation.
        let debug_copy = self.debug_recorder.as_ref().map(|_| bytes.clone());
        if self.try_send(wrap(bytes), kind) {
            if let (Some(recorder), Some(pcm)) = (self.debug_recorder.as_mut(), debug_copy) {
                recorder.write_pcm(&pcm);
            }
        }
    }

    #[cfg(test)]
    /// Bytes retained for the next packet or tail flush.
    pub(crate) fn buffered_bytes(&self) -> usize {
        self.pcm.len()
    }

    /// Warn at most once per five seconds for PCM (including silence), always for control
    /// events. A closed receiver is normal during teardown and does not indicate congestion.
    ///
    /// Returns `true` when the item was successfully enqueued.
    pub(crate) fn try_send(&mut self, input: I, kind: InputKind) -> bool {
        if matches!(kind, InputKind::Finish) {
            if let Some(recorder) = self.debug_recorder.as_mut() {
                recorder.finish();
            }
        }
        match self.tx.try_send(input) {
            Ok(()) => return true,
            Err(TrySendError::Closed(_)) => return false,
            Err(TrySendError::Full(_)) => {}
        }
        if matches!(kind, InputKind::Pcm | InputKind::TrailingSilence) {
            let now = Instant::now();
            if self
                .last_pcm_warning
                .is_some_and(|last| now - last < Duration::from_secs(5))
            {
                return false;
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
        false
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

    #[test]
    fn debug_recorder_saves_only_enqueued_pcm_and_finalizes_on_finish() {
        let out_dir = std::env::temp_dir().join(format!(
            "vrc-provider-audio-wavs-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&out_dir);
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let mut audio = ProviderAudioTx::with_debug_dir(tx, "Speak", 3, out_dir.clone());

        // First chunk fits in the capacity-1 queue and must be recorded.
        audio.try_send_pcm(vec![1, 2, 3, 4], std::convert::identity, InputKind::Pcm);
        // Second chunk overflows the full queue and must NOT be recorded.
        audio.try_send_pcm(vec![9, 9, 9, 9], std::convert::identity, InputKind::Pcm);
        // Drain one item, then flush a tail and finish.
        assert_eq!(rx.try_recv().unwrap(), vec![1, 2, 3, 4]);
        audio.push_pcm(&[0x0506i16], std::convert::identity);
        assert_eq!(audio.flush_pcm(std::convert::identity), 2);
        audio.try_send(Vec::new(), InputKind::Finish);

        let wav_path = std::fs::read_dir(&out_dir)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let bytes = std::fs::read(wav_path).unwrap();
        let _ = std::fs::remove_dir_all(&out_dir);
        assert_eq!(bytes.len(), 44 + 6);
        assert_eq!(&bytes[44..], &[1, 2, 3, 4, 0x06, 0x05]);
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
