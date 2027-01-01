//! Ordered Speak confirmation outbox forwarding ready messages into the shared `chatbox_pool`.

use std::collections::VecDeque;

use tokio::sync::{mpsc, watch};

use crate::chatbox_pool::{ChatboxPoolMsg, ChatboxUtterance, QueuedSpeakText};

enum Pending {
    Translating {
        id: super::JobId,
        only: bool,
        cancel: watch::Sender<bool>,
    },
    Ready {
        text: ChatboxUtterance,
        history_orig: String,
        translation_only: bool,
    },
}

/// Confirmation order is independent of both translation completion order and STT generation.
pub(super) struct Outbox {
    tx: mpsc::UnboundedSender<ChatboxPoolMsg>,
    cancel: watch::Sender<bool>,
    pending: VecDeque<Pending>,
}

impl Outbox {
    pub(super) fn new(tx: mpsc::UnboundedSender<ChatboxPoolMsg>) -> Self {
        Self {
            tx,
            cancel: watch::channel(false).0,
            pending: VecDeque::new(),
        }
    }

    pub(super) fn typing(&self, typing: bool) {
        let _ = self.tx.send(ChatboxPoolMsg::Typing(typing));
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

    pub(super) fn finish(
        &mut self,
        job: Option<super::JobId>,
        text: Option<ChatboxUtterance>,
        history_orig: String,
        translation_only: bool,
    ) {
        if let Some(job) = job {
            let Some(index) = self
                .pending
                .iter()
                .position(|item| matches!(item, Pending::Translating { id, .. } if *id == job))
            else {
                return;
            };
            if let Some(text) = text {
                self.pending[index] = Pending::Ready {
                    text,
                    history_orig,
                    translation_only,
                };
            } else {
                self.pending.remove(index);
            }
        } else if let Some(text) = text {
            self.pending.push_back(Pending::Ready {
                text,
                history_orig,
                translation_only,
            });
        }
        while matches!(self.pending.front(), Some(Pending::Ready { .. })) {
            if let Some(Pending::Ready {
                text,
                history_orig,
                translation_only,
            }) = self.pending.pop_front()
            {
                let _ = self.tx.send(ChatboxPoolMsg::SpeakSend(QueuedSpeakText::new(
                    text,
                    history_orig,
                    translation_only,
                    self.cancel.subscribe(),
                )));
            }
        }
    }

    fn invalidate_queue(&mut self) {
        self.cancel.send_replace(true);
        self.cancel = watch::channel(false).0;
        let _ = self.tx.send(ChatboxPoolMsg::SpeakReset);
    }

    pub(super) fn require_translations(&mut self) {
        self.invalidate_queue();
        self.pending.retain_mut(|item| match item {
            Pending::Translating { only, .. } => {
                *only = true;
                true
            }
            Pending::Ready {
                text,
                translation_only,
                ..
            } => {
                text.orig.clear();
                *translation_only = true;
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
