//! Rate-limited async OSC UDP delivery queue and `/chatbox/typing` indicator management.

use std::collections::VecDeque;

use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use tracing::{info, warn};
use vrc_core::{OscClient, OscConfig};

use super::{
    CHATBOX_PREV_RETENTION, ChatboxHistoryMerger, SpeakUiUpdate, chatbox::ChatboxUtterance,
};

pub(super) enum OscTaskMsg {
    SendText(QueuedText),
    Reset,
    Typing(bool),
}

pub(super) struct QueuedText {
    text: ChatboxUtterance,
    cancelled: watch::Receiver<bool>,
}

impl QueuedText {
    #[cfg(test)]
    pub(super) fn for_test(text: ChatboxUtterance, cancelled: watch::Receiver<bool>) -> Self {
        Self { text, cancelled }
    }

    /// Compose against only successful writes, after cooldown. The cancellation read lock
    /// orders the synchronous UDP write against Clear/Close; never hold it across an await.
    pub(super) fn write_to<E>(
        self,
        history: &mut ChatboxHistoryMerger,
        write: impl FnOnce(&str) -> Result<(), E>,
    ) -> Result<Option<String>, E> {
        let mut next = history.clone();
        let Some(payload) = next.compose_with_translations_at(
            &self.text.orig,
            &self.text.translations,
            Instant::now(),
        ) else {
            return Ok(None);
        };
        let cancelled = self.cancelled.borrow();
        if *cancelled {
            return Ok(None);
        }
        write(&payload)?;
        *history = next;
        Ok(Some(payload))
    }
}

enum Pending {
    Translating {
        id: super::JobId,
        only: bool,
        cancel: watch::Sender<bool>,
    },
    Ready(ChatboxUtterance),
}

/// Confirmation order is independent of both translation completion order and STT generation.
pub(super) struct Outbox {
    tx: mpsc::UnboundedSender<OscTaskMsg>,
    cancel: watch::Sender<bool>,
    pending: VecDeque<Pending>,
}

impl Outbox {
    pub(super) fn new(tx: mpsc::UnboundedSender<OscTaskMsg>) -> Self {
        Self {
            tx,
            cancel: watch::channel(false).0,
            pending: VecDeque::new(),
        }
    }

    pub(super) fn typing(&self, typing: bool) {
        let _ = self.tx.send(OscTaskMsg::Typing(typing));
    }

    pub(super) fn reserve(&mut self, id: super::JobId, only: bool, cancel: watch::Sender<bool>) {
        self.pending
            .push_back(Pending::Translating { id, only, cancel });
    }

    pub(super) fn translating(&self) -> bool {
        self.pending
            .iter()
            .any(|item| matches!(item, Pending::Translating { .. }))
    }

    pub(super) fn translation_only(&self, job: super::JobId) -> Option<bool> {
        self.pending.iter().find_map(|item| match item {
            Pending::Translating { id, only, .. } if *id == job => Some(*only),
            _ => None,
        })
    }

    pub(super) fn finish(&mut self, job: Option<super::JobId>, text: Option<ChatboxUtterance>) {
        if let Some(job) = job {
            let Some(index) = self
                .pending
                .iter()
                .position(|item| matches!(item, Pending::Translating { id, .. } if *id == job))
            else {
                return;
            };
            if let Some(text) = text {
                self.pending[index] = Pending::Ready(text);
            } else {
                self.pending.remove(index);
            }
        } else if let Some(text) = text {
            self.pending.push_back(Pending::Ready(text));
        }
        while matches!(self.pending.front(), Some(Pending::Ready(_))) {
            if let Some(Pending::Ready(text)) = self.pending.pop_front() {
                let _ = self.tx.send(OscTaskMsg::SendText(QueuedText {
                    text,
                    cancelled: self.cancel.subscribe(),
                }));
            }
        }
    }

    fn invalidate_queue(&mut self) {
        self.cancel.send_replace(true);
        self.cancel = watch::channel(false).0;
        let _ = self.tx.send(OscTaskMsg::Reset);
    }

    pub(super) fn require_translations(&mut self) {
        self.invalidate_queue();
        self.pending.retain_mut(|item| match item {
            Pending::Translating { only, .. } => {
                *only = true;
                true
            }
            Pending::Ready(text) => {
                text.orig.clear();
                !text.translations.is_empty()
            }
        });
    }

    pub(super) fn clear(&mut self) {
        self.invalidate_queue();
        for item in self.pending.drain(..) {
            if let Pending::Translating { cancel, .. } = item {
                let _ = cancel.send(true);
            }
        }
    }
}

/// Paced OSC sender loop running on the background tokio runtime.
///
/// Control messages (`Reset` and `Typing`) are processed immediately even while a queued
/// `/chatbox/input` message is waiting for the 1.5s VRChat rate-limit cooldown, preventing
/// stale typing bubbles from flashing after the message has already been sent.
pub(super) async fn run_osc_sender(
    osc_cfg: OscConfig,
    mut rx: mpsc::UnboundedReceiver<OscTaskMsg>,
    ui_tx: mpsc::UnboundedSender<SpeakUiUpdate>,
) {
    let mut history =
        ChatboxHistoryMerger::new(osc_cfg.max_chars_per_message, CHATBOX_PREV_RETENTION);
    let mut client = match OscClient::new(osc_cfg) {
        Ok(c) => c,
        Err(err) => {
            warn!(%err, "Failed to create background OscClient");
            return;
        }
    };
    let mut last_typing: Option<bool> = None;
    let mut pending_sends: VecDeque<QueuedText> = VecDeque::new();
    let mut rx_closed = false;

    loop {
        // Drop any cancelled head items immediately so we don't arm a cooldown timer for nothing.
        while pending_sends.front().is_some_and(|t| *t.cancelled.borrow()) {
            pending_sends.pop_front();
        }

        // If a send is queued and the rate-limit cooldown has already elapsed, dispatch it now.
        if !pending_sends.is_empty() && client.remaining_cooldown().is_zero() {
            if let Some(text) = pending_sends.pop_front() {
                dispatch_queued_text(text, &mut history, &mut client, &mut last_typing, &ui_tx);
            }
            continue;
        }

        if rx_closed && pending_sends.is_empty() {
            break;
        }

        let cooldown_fut = async {
            if !pending_sends.is_empty() {
                let wait = client.remaining_cooldown();
                if !wait.is_zero() {
                    tokio::time::sleep(wait).await;
                }
            } else {
                std::future::pending::<()>().await;
            }
        };

        tokio::select! {
            biased;
            maybe_msg = rx.recv(), if !rx_closed => {
                match maybe_msg {
                    Some(OscTaskMsg::Reset) => {
                        history.clear();
                        pending_sends.retain(|t| !*t.cancelled.borrow());
                    }
                    Some(OscTaskMsg::Typing(typing)) => {
                        if last_typing == Some(typing) {
                            continue;
                        }
                        if let Err(err) = client.send_typing(typing) {
                            warn!(%err, "Failed to send OSC /chatbox/typing");
                        } else {
                            last_typing = Some(typing);
                            let _ = ui_tx.send(SpeakUiUpdate::ChatboxTyping(typing));
                        }
                    }
                    Some(OscTaskMsg::SendText(text)) => {
                        if !*text.cancelled.borrow() {
                            pending_sends.push_back(text);
                        }
                    }
                    None => {
                        rx_closed = true;
                    }
                }
            }
            _ = cooldown_fut => {
                if let Some(text) = pending_sends.pop_front() {
                    dispatch_queued_text(text, &mut history, &mut client, &mut last_typing, &ui_tx);
                }
            }
        }
    }
}

fn dispatch_queued_text(
    text: QueuedText,
    history: &mut ChatboxHistoryMerger,
    client: &mut OscClient,
    last_typing: &mut Option<bool>,
    ui_tx: &mpsc::UnboundedSender<SpeakUiUpdate>,
) {
    if *text.cancelled.borrow() {
        return;
    }
    // The merger already fits one packet to max_chars_per_message.
    match text.write_to(history, |payload| client.send_chatbox_input(payload, true)) {
        Ok(Some(payload)) => {
            info!(
                chars = payload.chars().count(),
                "Sent Speak text to VRChat OSC"
            );
            let _ = ui_tx.send(SpeakUiUpdate::ChatboxSent(payload));
            if *last_typing != Some(false) && client.send_typing(false).is_ok() {
                *last_typing = Some(false);
                let _ = ui_tx.send(SpeakUiUpdate::ChatboxTyping(false));
            }
        }
        Ok(None) => {}
        Err(err) => warn!(%err, "Failed to send OSC /chatbox/input"),
    }
}
