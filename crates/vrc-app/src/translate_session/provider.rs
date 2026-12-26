//! Unified Translate provider construction, hot-reload resolution, and stream event normalization.

use std::future::Future;
use std::sync::Arc;

use tokio::sync::{mpsc, watch};
use vrc_core::{ResolvedModel, SpeakProviderConfig, TranslateProviderConfig};
#[cfg(test)]
use vrc_speech::{DashScopeLiveTranslateProvider, DashScopeParaformerProvider};
use vrc_speech::{
    build_live_translate_provider, build_stt_provider, build_text_translator,
    DashScopeTextTranslator, LiveTranslateProvider, SpeechError, SpeechToTextProvider, SttEvent,
    SttProviderEvent, SttTokenUsage, TranslateEvent, TranslateProviderEvent, TranslateTokenUsage,
};

use super::{TranslateSessionManager, PCM_AGGREGATE_BYTES};
use crate::provider_audio::{InputKind, ProviderAudioTx};

pub(super) struct Providers {
    pub live: Arc<dyn LiveTranslateProvider>,
    pub asr: Arc<dyn SpeechToTextProvider>,
    pub translator: Option<Arc<DashScopeTextTranslator>>,
}

impl Providers {
    #[cfg(test)]
    pub fn build(cfg: &TranslateProviderConfig, fallback_key: &str) -> Self {
        Self {
            live: Arc::new(DashScopeLiveTranslateProvider::new(
                cfg.clone(),
                fallback_key.to_owned(),
            )),
            asr: Arc::new(DashScopeParaformerProvider::new(build_cascade_asr_cfg(
                cfg,
                fallback_key,
            ))),
            translator: DashScopeTextTranslator::from_config(cfg, fallback_key)
                .ok()
                .map(Arc::new),
        }
    }

    pub fn build_from_models(
        cfg: &TranslateProviderConfig,
        live: Option<&ResolvedModel>,
        cascade_asr: Option<&ResolvedModel>,
        cascade_translate: Option<&ResolvedModel>,
    ) -> Self {
        let mut speak_prefs = SpeakProviderConfig::default();
        speak_prefs.language_hints.clear();
        Self {
            live: build_live_translate_provider(live, cfg),
            asr: build_stt_provider(cascade_asr, &speak_prefs),
            translator: build_text_translator(cascade_translate, &cfg.target_language),
        }
    }
}

pub(super) fn asr_model(cfg: &TranslateProviderConfig) -> String {
    match cfg.cascade_asr_model.trim() {
        "" => SpeakProviderConfig::default().model,
        model => model.to_owned(),
    }
}

#[cfg(test)]
fn build_cascade_asr_cfg(
    tr: &TranslateProviderConfig,
    fallback_speak_api_key: &str,
) -> SpeakProviderConfig {
    let mut cfg = SpeakProviderConfig::default();
    if !tr.cascade_asr_base_url.trim().is_empty() {
        cfg.base_url = tr.cascade_asr_base_url.trim().to_string();
    }
    cfg.model = asr_model(tr);
    cfg.api_key = tr
        .resolve_api_key(fallback_speak_api_key)
        .unwrap_or_default();
    cfg
}

/// Only provider data crosses the task boundary. In particular, billing must not consult
/// the manager's (possibly already replaced) model or active session.
pub(super) struct Envelope {
    pub generation: u64,
    pub session_id: u64,
    pub model: Arc<str>,
    pub event: Event,
}

pub(super) enum Event {
    Connected,
    Update(TranslateEvent),
    Transcript(SttEvent),
    LiveUsage(TranslateTokenUsage),
    AsrUsage(SttTokenUsage),
    Finished,
    Error(SpeechError),
}

impl From<TranslateProviderEvent> for Event {
    fn from(event: TranslateProviderEvent) -> Self {
        match event {
            TranslateProviderEvent::Connected => Self::Connected,
            TranslateProviderEvent::Update(tr) => Self::Update(tr),
            TranslateProviderEvent::TokenUsageDelta(u) => Self::LiveUsage(u),
            TranslateProviderEvent::Finished => Self::Finished,
            TranslateProviderEvent::Error(err) => Self::Error(err),
        }
    }
}

impl From<SttProviderEvent> for Event {
    fn from(event: SttProviderEvent) -> Self {
        match event {
            SttProviderEvent::Connected => Self::Connected,
            SttProviderEvent::Transcript(stt) => Self::Transcript(stt),
            SttProviderEvent::TokenUsageDelta(u) => Self::AsrUsage(u),
            SttProviderEvent::Finished => Self::Finished,
            SttProviderEvent::Error(err) => Self::Error(err),
        }
    }
}

pub(super) struct Stream<I> {
    pub session_id: u64,
    pub audio_tx: ProviderAudioTx<I>,
    pub cancel_tx: watch::Sender<bool>,
    pub connected: bool,
    pub connected_since: Option<tokio::time::Instant>,
    pcm_accum: Vec<u8>,
}

impl<I: Send + 'static> Stream<I> {
    pub fn spawn<E, F>(
        manager: &mut TranslateSessionManager,
        model: Arc<str>,
        run: impl FnOnce(mpsc::Receiver<I>, mpsc::Sender<E>, watch::Receiver<bool>) -> F,
    ) -> Self
    where
        E: Into<Event> + Send + 'static,
        F: Future<Output = Result<(), SpeechError>> + Send + 'static,
    {
        manager.next_session_id = manager.next_session_id.wrapping_add(1);
        let session_id = manager.next_session_id;
        let generation = manager.generation;
        let tx = manager.event_tx.clone();
        let (audio_tx, audio_rx) = mpsc::channel(128);
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (raw_tx, mut raw_rx) = mpsc::channel(128);
        let provider = run(audio_rx, raw_tx, cancel_rx);
        manager.emit_status("连接中", 2);

        tokio::spawn(async move {
            let wrap = |event| Envelope {
                generation,
                session_id,
                model: Arc::clone(&model),
                event,
            };
            // ASR emits Error and returns Err; Live may only return Err. Drain the
            // ordered stream before synthesizing a missing terminal from the result.
            let forward = async {
                let mut terminal = false;
                while let Some(raw) = raw_rx.recv().await {
                    let event = raw.into();
                    if matches!(event, Event::Finished | Event::Error(_)) {
                        if terminal {
                            continue;
                        }
                        terminal = true;
                    }
                    if tx.send(wrap(event)).await.is_err() {
                        break;
                    }
                }
                terminal
            };
            let (result, terminal) = tokio::join!(provider, forward);
            if !terminal {
                let event = match result {
                    Ok(()) => Event::Finished,
                    Err(SpeechError::Cancelled) => return,
                    Err(err) => Event::Error(err),
                };
                let _ = tx.send(wrap(event)).await;
            }
        });
        Self {
            session_id,
            audio_tx: ProviderAudioTx::new(audio_tx, "Translate", session_id),
            cancel_tx,
            connected: false,
            connected_since: None,
            pcm_accum: Vec::with_capacity(PCM_AGGREGATE_BYTES),
        }
    }

    pub fn push_pcm(&mut self, bytes: &[u8], pcm: fn(Vec<u8>) -> I) {
        self.pcm_accum.extend_from_slice(bytes);
        if self.pcm_accum.len() >= PCM_AGGREGATE_BYTES {
            self.flush(pcm);
        }
    }

    pub fn flush(&mut self, pcm: fn(Vec<u8>) -> I) {
        if !self.pcm_accum.is_empty() {
            let chunk = std::mem::take(&mut self.pcm_accum);
            self.audio_tx.try_send(pcm(chunk), InputKind::Pcm);
        }
    }

    pub fn finish(mut self, manager: &mut TranslateSessionManager, finish: I) {
        self.audio_tx.try_send(finish, InputKind::Finish);
        // Dropping audio_tx also requests finish on a full queue. Keep cancel alive
        // through the final server reply, including when a new stream starts.
        manager.finishing.insert(self.session_id, self.cancel_tx);
    }
}
