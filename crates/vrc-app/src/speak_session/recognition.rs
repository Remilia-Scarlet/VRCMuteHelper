//! One active STT stream can overlap multiple finishing streams. Only hard resets cancel both.

use super::{PCM_AGGREGATE_BYTES, reconnect::ReconnectState};
use crate::provider_audio::{InputKind, ProviderAudioTx};
use std::sync::Arc;
use tokio::{
    sync::{mpsc, watch},
    time::Instant,
};
use tracing::debug;
#[cfg(test)]
use vrc_speech::DashScopeParaformerProvider;
use vrc_speech::{SpeechToTextProvider, SttAudioInput, SttProviderEvent, pcm16_to_le_bytes};

pub(super) struct ActiveSttSession {
    pub(super) generation: u64,
    pub(super) session_id: u64,
    pub(super) audio_tx: ProviderAudioTx<SttAudioInput>,
    pub(super) cancel_tx: watch::Sender<bool>,
    pub(super) connected_since: Option<Instant>,
    pub(super) pcm_accum: Vec<u8>,
}

pub(super) struct SessionEvent {
    pub(super) generation: u64,
    pub(super) session_id: u64,
    pub(super) model: Arc<str>,
    pub(super) event: SttProviderEvent,
}

/// Role before consuming the event. Unknown includes duplicate terminals and post-final data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SessionRole {
    Active,
    Finishing,
    Unknown,
}

pub(super) struct Recognition {
    provider: Arc<dyn SpeechToTextProvider>,
    billing_model: String,
    next_session_id: u64,
    active: Option<ActiveSttSession>,
    finishing: std::collections::HashMap<u64, watch::Sender<bool>>,
    stt_event_tx: mpsc::Sender<SessionEvent>,
    pub(super) events: mpsc::Receiver<SessionEvent>,
    speech_open: bool,
    retry: ReconnectState,
}

impl Recognition {
    pub(super) fn new(provider: Arc<dyn SpeechToTextProvider>, billing_model: String) -> Self {
        let (stt_event_tx, events) = mpsc::channel(64);
        Self {
            provider,
            billing_model,
            stt_event_tx,
            events,
            next_session_id: 1,
            active: None,
            finishing: Default::default(),
            speech_open: false,
            retry: Default::default(),
        }
    }

    /// Replace both parts of the next stream's identity. Existing streams retain their label.
    pub(super) fn replace_provider(
        &mut self,
        provider: Arc<dyn SpeechToTextProvider>,
        billing_model: String,
    ) {
        self.provider = provider;
        self.billing_model = billing_model;
    }

    pub(super) fn speech_open(&self) -> bool {
        self.speech_open
    }
    pub(super) fn active(&self) -> Option<&ActiveSttSession> {
        self.active.as_ref()
    }
    pub(super) fn retry(&self) -> &ReconnectState {
        &self.retry
    }
    pub(super) fn schedule_retry(&mut self) -> Option<u32> {
        self.retry.schedule(Instant::now())
    }

    #[cfg(test)]
    pub(super) fn attach(&mut self, stream: ActiveSttSession) {
        self.active = Some(stream);
    }
    #[cfg(test)]
    pub(super) fn simulate_finishing(&mut self, id: u64) {
        self.finishing.insert(id, watch::channel(false).0);
    }
    #[cfg(test)]
    pub(super) fn simulate_connected_since(&mut self, at: Instant) {
        self.active.as_mut().unwrap().connected_since = Some(at);
    }

    /// Consume a due timer once. Audio frames alone must never bypass backoff.
    pub(super) fn take_retry(&mut self) -> bool {
        self.retry.take_deadline().is_some()
            && self.speech_open
            && self.active.is_none()
            && !self.retry.is_fatal()
    }

    /// Stamp every event with the starting model, even if a reload races a late usage report.
    pub(super) fn spawn(&mut self, generation: u64) {
        let session_id = self.next_session_id;
        self.next_session_id = self.next_session_id.saturating_add(1);
        let (audio_tx, audio_rx) = mpsc::channel(128);
        let (raw_ev_tx, mut raw_ev_rx) = mpsc::channel(64);
        let (cancel_tx, cancel_rx) = watch::channel(false);

        let provider = Arc::clone(&self.provider);
        let model: Arc<str> = Arc::from(self.billing_model.as_str());
        let fwd_tx = self.stt_event_tx.clone();

        tokio::spawn(async move {
            let fwd = tokio::spawn(async move {
                while let Some(ev) = raw_ev_rx.recv().await {
                    let stamped = SessionEvent {
                        generation,
                        session_id,
                        model: Arc::clone(&model),
                        event: ev,
                    };
                    if fwd_tx.send(stamped).await.is_err() {
                        break;
                    }
                }
            });
            let _ = provider.run_session(audio_rx, raw_ev_tx, cancel_rx).await;
            let _ = fwd.await;
        });

        self.active = Some(ActiveSttSession {
            generation,
            session_id,
            audio_tx: ProviderAudioTx::new(audio_tx, "Speak", session_id),
            cancel_tx,
            connected_since: None,
            pcm_accum: Vec::with_capacity(PCM_AGGREGATE_BYTES),
        });
    }

    pub(super) fn cancel_all(&mut self) {
        if let Some(session) = self.active.take() {
            let _ = session.cancel_tx.send(true);
        }
        for (_, cancel) in self.finishing.drain() {
            let _ = cancel.send(true);
        }
        self.speech_open = false;
        self.retry = Default::default();
    }

    pub(super) fn begin_speech(&mut self) -> bool {
        if self.speech_open || self.retry.is_fatal() {
            return false;
        }
        self.retry.onset();
        self.speech_open = true;
        true
    }

    /// Aggregate PCM16 frames; report bytes offered to the bounded input queue.
    pub(super) fn push_pcm(&mut self, samples: &[i16]) -> usize {
        if !self.speech_open || self.retry.is_fatal() {
            return 0;
        }
        let Some(session) = self.active.as_mut() else {
            return 0;
        };
        session
            .pcm_accum
            .extend_from_slice(&pcm16_to_le_bytes(samples));
        if session.pcm_accum.len() >= PCM_AGGREGATE_BYTES {
            session.flush()
        } else {
            0
        }
    }

    /// Flush the PCM tail before Finish. None means a duplicate end after reset.
    pub(super) fn end_speech(&mut self) -> Option<usize> {
        if !self.speech_open {
            return None;
        }
        self.speech_open = false;
        self.retry.take_deadline();
        let Some(mut session) = self.active.take() else {
            return Some(0);
        };
        let tail = session.flush();
        session
            .audio_tx
            .try_send(SttAudioInput::Finish, InputKind::Finish);
        // Dropping audio_tx also finishes a saturated queue; retain cancellation until the reply.
        self.finishing.insert(session.session_id, session.cancel_tx);
        debug!(
            generation = session.generation,
            session_id = session.session_id,
            "Requested graceful STT finish"
        );
        Some(tail)
    }

    /// Only registered streams can affect the draft or retry budget.
    pub(super) fn observe(
        &mut self,
        id: u64,
        event: &SttProviderEvent,
        bypass: bool,
    ) -> SessionRole {
        let terminal = matches!(
            event,
            SttProviderEvent::Finished | SttProviderEvent::Error(_)
        );
        let Some(active) = self.active.as_mut().filter(|s| s.session_id == id) else {
            if !self.finishing.contains_key(&id) {
                return SessionRole::Unknown;
            }
            if terminal {
                self.finishing.remove(&id);
            }
            return SessionRole::Finishing;
        };
        if bypass {
            self.retry.observe(event, active.connected_since);
        }
        if matches!(event, SttProviderEvent::Connected) {
            active.connected_since = Some(Instant::now());
        }
        if terminal {
            self.active = None;
        }
        SessionRole::Active
    }

    pub(super) fn fail(&mut self) {
        self.retry.latch_fatal();
        self.speech_open = false;
    }
}

impl ActiveSttSession {
    fn flush(&mut self) -> usize {
        let n = self.pcm_accum.len();
        if n != 0 {
            let bytes =
                std::mem::replace(&mut self.pcm_accum, Vec::with_capacity(PCM_AGGREGATE_BYTES));
            self.audio_tx
                .try_send(SttAudioInput::PcmBytes(bytes), InputKind::Pcm);
        }
        n
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graceful_end_delivers_tail_and_hard_reset_cancels_both_streams() {
        let mut recognition = Recognition::new(
            Arc::new(DashScopeParaformerProvider::new(Default::default())),
            "mock".into(),
        );
        let attach = |recognition: &mut Recognition, id| {
            let (tx, rx) = mpsc::channel(2);
            let (cancel_tx, cancel) = watch::channel(false);
            assert!(recognition.begin_speech());
            recognition.active = Some(ActiveSttSession {
                generation: 0,
                session_id: id,
                audio_tx: ProviderAudioTx::new(tx, "Speak", id),
                cancel_tx,
                connected_since: None,
                pcm_accum: Vec::new(),
            });
            (rx, cancel)
        };
        let (mut audio, first) = attach(&mut recognition, 1);
        assert_eq!(recognition.push_pcm(&[1, -1]), 0);
        assert_eq!(recognition.end_speech(), Some(4));
        assert_eq!(recognition.end_speech(), None);
        assert!(
            matches!(audio.try_recv(),Ok(SttAudioInput::PcmBytes(bytes)) if bytes==[1,0,255,255])
        );
        assert!(matches!(audio.try_recv(), Ok(SttAudioInput::Finish)));
        let (_, second) = attach(&mut recognition, 2);
        assert!(!*first.borrow());
        recognition.cancel_all();
        assert!(*first.borrow() && *second.borrow());
        assert!(!recognition.speech_open() && recognition.active.is_none());
    }
}
