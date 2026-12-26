//! Session-local audio metering and throttled HUD snapshots; the shared store owns persistence.

use super::SpeakUiUpdate;
use std::time::Duration;
use tokio::{sync::mpsc, time::Instant};
use tracing::{info, warn};
use vrc_core::{SharedUsageStore, UsageSnapshot};
use vrc_speech::{AudioUsageTracker, SttTokenUsage};

pub(super) struct UsageReporter {
    audio: AudioUsageTracker,
    pub(super) store: Option<SharedUsageStore>,
    last_usage_emit: Instant,
    last_usage_unsaved: bool,
    ui_tx: mpsc::UnboundedSender<SpeakUiUpdate>,
}

impl UsageReporter {
    pub(super) fn new(
        store: Option<SharedUsageStore>,
        ui_tx: mpsc::UnboundedSender<SpeakUiUpdate>,
    ) -> Self {
        Self {
            store,
            ui_tx,
            audio: AudioUsageTracker::default(),
            last_usage_emit: Instant::now() - Duration::from_secs(1),
            last_usage_unsaved: false,
        }
    }

    pub(super) fn total_seconds(&self) -> f64 {
        self.audio.total_seconds()
    }

    /// Coalesce snapshots for 250 ms, except when a write fails or recovers.
    pub(super) fn emit_usage(&mut self, snap: UsageSnapshot, force: bool) {
        if !force
            && self.last_usage_unsaved == snap.unsaved
            && self.last_usage_emit.elapsed() < Duration::from_millis(250)
        {
            return;
        }
        self.last_usage_emit = Instant::now();
        self.last_usage_unsaved = snap.unsaved;
        let _ = self.ui_tx.send(SpeakUiUpdate::UsageUpdated(snap));
    }

    pub(super) fn record_streamed_bytes(&mut self, byte_len: usize) {
        if byte_len == 0 {
            return;
        }
        self.audio.record_bytes(byte_len);
    }

    pub(super) fn record_token_usage_for_model(&mut self, delta: SttTokenUsage, model: &str) {
        if delta.is_empty() {
            return;
        }
        if let Some(ref store) = self.store {
            match store.record_tokens(delta.input_tokens, delta.output_tokens, model) {
                Ok(snap) => self.emit_usage(snap, false),
                Err(err) => {
                    warn!(%err, "Failed to persist usage.json");
                    self.emit_usage(store.snapshot(), false);
                }
            }
        }
    }

    pub(super) fn publish_snapshot(&mut self, force_emit: bool) {
        if let Some(store) = &self.store {
            self.emit_usage(store.snapshot(), force_emit);
        }
    }

    pub(super) fn reset(&mut self) {
        if let Some(ref store) = self.store {
            match store.reset_all() {
                Ok(snap) => self.emit_usage(snap, true),
                Err(err) => {
                    warn!(%err, "Failed to reset usage.json");
                    self.emit_usage(store.snapshot(), true);
                    return;
                }
            }
        }
        info!("Reset local speech usage statistics");
    }
}
