//! Shared VRChat OSC Chatbox bubble pool coordinating Speak and Translate output.
//!
//! Splits responsibilities into two focused submodules:
//! - [`state`]: Pure bubble pool state machine, 10-second retention window, 144-char / 9-line
//!   budgeting, language-grouped Speak formatting, and Speak-over-Translate preemption rules.
//! - [`runner`]: Async rate-limited OSC UDP delivery loop, cooldown coalescing, `/chatbox/typing`
//!   deduplication, and Speak local history recording on successful dispatch.

mod runner;
mod state;

use tokio::runtime::Handle as TokioHandle;
use tokio::sync::mpsc;
use vrc_core::{OscConfig, SharedHistoryStore};

pub use runner::{ChatboxPoolEvent, ChatboxPoolMsg, QueuedSpeakText, run_chatbox_pool};
#[cfg(test)]
pub use state::{CHATBOX_RETENTION, ChatboxHistoryMerger};
pub use state::{
    ChatboxUtterance, fit_single_utterance, format_grouped_orig_only,
    format_grouped_translations_only, format_grouped_utterances, truncate_chars,
};

/// Main-thread handle owning the background shared OSC Chatbox pool task and its event stream.
pub struct ChatboxPoolHandle {
    task: tokio::task::JoinHandle<()>,
    tx: mpsc::UnboundedSender<ChatboxPoolMsg>,
    event_rx: Option<mpsc::UnboundedReceiver<ChatboxPoolEvent>>,
    pending_sent: Option<String>,
    pending_typing: Option<bool>,
}

impl ChatboxPoolHandle {
    /// Spawn the shared OSC Chatbox pool worker on `runtime`.
    ///
    /// Pass `emit_events = true` only when a consumer polls [`Self::poll_events`] (e.g.
    /// `--preview`) so VR and Desktop modes never accumulate unread events.
    pub fn spawn(
        osc_cfg: OscConfig,
        runtime: &TokioHandle,
        history_store: Option<SharedHistoryStore>,
        emit_events: bool,
    ) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let (event_tx, event_rx) = if emit_events {
            let (etx, erx) = mpsc::unbounded_channel();
            (Some(etx), Some(erx))
        } else {
            (None, None)
        };
        let task = runtime.spawn(run_chatbox_pool(osc_cfg, rx, event_tx, history_store));
        Self {
            task,
            tx,
            event_rx,
            pending_sent: None,
            pending_typing: None,
        }
    }

    /// Clone a lightweight sender handle for Speak, Translate, or preview hosts.
    pub fn sender(&self) -> mpsc::UnboundedSender<ChatboxPoolMsg> {
        self.tx.clone()
    }

    /// Drain pending non-blocking events from the pool worker.
    ///
    /// Returns `true` if a new chatbox message or typing indicator change arrived.
    pub fn poll_events(&mut self) -> bool {
        let Some(event_rx) = &mut self.event_rx else {
            return false;
        };
        let mut changed = false;
        while let Ok(ev) = event_rx.try_recv() {
            match ev {
                ChatboxPoolEvent::Sent(text) => {
                    self.pending_sent = Some(text);
                    changed = true;
                }
                ChatboxPoolEvent::Typing(typing) => {
                    self.pending_typing = Some(typing);
                    changed = true;
                }
            }
        }
        changed
    }

    /// Take the latest sent chatbox payload (empty string indicates explicit bubble clear).
    #[cfg(windows)]
    pub fn take_sent(&mut self) -> Option<String> {
        self.pending_sent.take()
    }

    /// Take the latest `/chatbox/typing` state reported by the pool worker.
    #[cfg(windows)]
    pub fn take_typing(&mut self) -> Option<bool> {
        self.pending_typing.take()
    }

    /// Gracefully stop the background pool task without waiting on rate-limit cooldowns.
    pub async fn shutdown(self) -> Result<(), tokio::task::JoinError> {
        let _ = self.tx.send(ChatboxPoolMsg::Shutdown);
        self.task.await
    }
}
