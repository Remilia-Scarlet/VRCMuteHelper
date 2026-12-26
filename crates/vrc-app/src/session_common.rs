//! Independent Speak and Translate retry budgets and optional event-loop timers.

use std::time::Duration;
use tokio::time::Instant;

/// Maximum retries for one speech segment before waiting for a new onset.
pub(crate) const MAX_RECONNECT_ATTEMPTS: u32 = 4;

/// Disable the select branch without spinning when no timer is armed.
pub(crate) async fn wait_deadline(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// Both HUDs display the same retry count, preserving the provider's error detail.
pub(crate) fn retry_detail(attempt: u32, detail: &str) -> String {
    if detail.is_empty() {
        format!("连接中断，正在尝试第 {attempt}/{MAX_RECONNECT_ATTEMPTS} 次重连…")
    } else {
        format!("正在重连（第 {attempt}/{MAX_RECONNECT_ATTEMPTS} 次）：{detail}")
    }
}

/// A fatal failure blocks new onsets until the owner explicitly clears the latch.
#[derive(Default)]
pub(crate) struct ReconnectState {
    attempts: u32,
    deadline: Option<Instant>,
    fatal: bool,
}

impl ReconnectState {
    /// Number of retries already reserved for the current utterance.
    pub(crate) fn attempts(&self) -> u32 {
        self.attempts
    }
    /// Next retry time, if scheduled.
    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.deadline
    }
    /// Whether a persistent failure prevents automatic retries.
    pub(crate) fn is_fatal(&self) -> bool {
        self.fatal
    }
    /// Disarm a fired timer or cancel it on speech end.
    pub(crate) fn take_deadline(&mut self) -> Option<Instant> {
        self.deadline.take()
    }

    /// Reset the transient budget without clearing an authentication failure.
    pub(crate) fn onset(&mut self) {
        self.attempts = 0;
        self.deadline = None;
    }

    /// A fatal error also cancels any pending retry.
    pub(crate) fn latch_fatal(&mut self) {
        self.fatal = true;
        self.deadline = None;
    }

    /// A newer successful stream can supersede an older finishing stream's error.
    pub(crate) fn clear_fatal(&mut self) {
        self.fatal = false;
    }

    /// Reserve one retry (1, 2, 4, 8 seconds) or refuse if blocked, pending or exhausted.
    pub(crate) fn schedule(&mut self, now: Instant) -> Option<u32> {
        if self.fatal || self.attempts >= MAX_RECONNECT_ATTEMPTS || self.deadline.is_some() {
            return None;
        }
        self.deadline = Some(now + Duration::from_secs(1 << self.attempts));
        self.attempts += 1;
        Some(self.attempts)
    }

    /// In bypass mode, only real text or 30 seconds of stability earns a fresh budget.
    pub(crate) fn observe(&mut self, has_text: bool, connected_since: Option<Instant>) {
        if has_text || connected_since.is_some_and(|t| t.elapsed() >= Duration::from_secs(30)) {
            self.attempts = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test(start_paused = true)]
    async fn retries_are_bounded_until_text_or_a_stable_connection() {
        let mut retry = ReconnectState::default();
        for seconds in [1, 2, 4, 8] {
            let now = Instant::now();
            retry.schedule(now).unwrap();
            wait_deadline(retry.take_deadline()).await;
            assert_eq!(now.elapsed(), Duration::from_secs(seconds));
            retry.observe(false, Some(Instant::now()));
        }
        assert_eq!(retry.schedule(Instant::now()), None);
        let start = Instant::now();
        tokio::time::advance(Duration::from_secs(30)).await;
        retry.observe(false, Some(start));
        assert_eq!(retry.schedule(Instant::now()), Some(1));
        retry.take_deadline();
        retry.observe(true, None);
        assert_eq!(retry.attempts(), 0);
    }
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
