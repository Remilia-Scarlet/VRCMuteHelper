//! Per-utterance retry budget. A successful handshake alone is not progress.

use super::MAX_RECONNECT_ATTEMPTS;
use std::time::Duration;
use tokio::time::Instant;
use vrc_speech::SttProviderEvent;

#[derive(Default)]
pub(super) struct ReconnectState {
    attempts: u32,
    deadline: Option<Instant>,
    fatal: bool,
}

impl ReconnectState {
    pub(super) fn attempts(&self) -> u32 {
        self.attempts
    }
    pub(super) fn deadline(&self) -> Option<Instant> {
        self.deadline
    }
    pub(super) fn is_fatal(&self) -> bool {
        self.fatal
    }
    pub(super) fn take_deadline(&mut self) -> Option<Instant> {
        self.deadline.take()
    }

    pub(super) fn onset(&mut self) {
        self.attempts = 0;
        self.deadline = None;
    }

    pub(super) fn latch_fatal(&mut self) {
        self.fatal = true;
        self.deadline = None;
    }

    /// Reserve one retry (1, 2, 4, 8 seconds) or refuse if blocked, pending or exhausted.
    pub(super) fn schedule(&mut self, now: Instant) -> Option<u32> {
        if self.fatal || self.attempts >= MAX_RECONNECT_ATTEMPTS || self.deadline.is_some() {
            return None;
        }
        self.deadline = Some(now + Duration::from_secs(1 << self.attempts));
        self.attempts += 1;
        Some(self.attempts)
    }

    pub(super) fn observe(&mut self, event: &SttProviderEvent, connected_since: Option<Instant>) {
        if matches!(event, SttProviderEvent::Transcript(t) if !t.text.trim().is_empty())
            || connected_since.is_some_and(|t| t.elapsed() >= Duration::from_secs(30))
        {
            self.attempts = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fatal_survives_onset_and_cancels_backoff() {
        let mut retry = ReconnectState::default();
        let now = Instant::now();
        assert_eq!(retry.schedule(now), Some(1));
        assert_eq!(retry.schedule(now), None);
        retry.latch_fatal();
        assert!(retry.deadline.is_none());
        retry.onset();
        assert_eq!(retry.schedule(now), None);
    }
}
