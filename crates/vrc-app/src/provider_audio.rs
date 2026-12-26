//! Nonblocking audio delivery diagnostics shared by Speak and Translate provider sessions.

use std::time::Duration;

use tokio::sync::mpsc::{Sender, error::TrySendError};
use tokio::time::Instant;
use tracing::warn;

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
}

impl<I> ProviderAudioTx<I> {
    /// Wrap the existing bounded sender without retaining an extra sender during shutdown.
    pub(crate) fn new(tx: Sender<I>, channel: &'static str, session_id: u64) -> Self {
        Self {
            tx,
            channel,
            session_id,
            last_pcm_warning: None,
        }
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
