//! Unified Translate provider construction, hot-reload resolution, and stream event normalization.

use std::future::Future;
use std::sync::Arc;

use tokio::sync::{mpsc, watch};
use vrc_core::{ResolvedModel, SpeakProviderConfig, TranslateMode, TranslateProviderConfig};
use vrc_speech::{
    LiveTranslateProvider, SpeechError, SpeechToTextProvider, SttEvent, SttProviderEvent,
    SttTokenUsage, TextTranslationProvider, TranslateEvent, TranslateProviderEvent,
    TranslateTokenUsage, build_live_translate_provider, build_text_translator,
    build_translate_stt_provider,
};

use super::TranslateSessionManager;
use crate::provider_audio::{InputKind, ProviderAudioTx};

#[derive(Clone, Copy)]
enum Availability {
    Unset,
    Disabled,
    MissingKey,
    Ready,
}

impl Availability {
    fn of(model: Option<&ResolvedModel>) -> Self {
        match model {
            None => Self::Unset,
            Some(m) if !m.provider_enabled => Self::Disabled,
            Some(m) if !m.is_ready => Self::MissingKey,
            Some(_) => Self::Ready,
        }
    }
}

/// Clients, readiness and billing labels always come from the same registry snapshot.
pub(super) struct Providers {
    pub live: Arc<dyn LiveTranslateProvider>,
    pub asr: Arc<dyn SpeechToTextProvider>,
    pub translator: Option<Arc<dyn TextTranslationProvider>>,
    pub live_label: Arc<str>,
    pub asr_label: Arc<str>,
    live_state: Availability,
    asr_state: Availability,
    mt_state: Availability,
}

impl Providers {
    /// Only the selected pipeline can block capture. Unset cascade MT means ASR-only.
    pub(super) fn unavailable(&self, mode: TranslateMode) -> Option<(&'static str, &'static str)> {
        use Availability::*;
        match mode {
            TranslateMode::LiveTranslate => match self.live_state {
                Unset => Some((
                    "未配同传模型",
                    "尚未配置实时同传模型，请前往「设置 -> 模型设置」选择",
                )),
                Disabled => Some((
                    "服务商已禁用",
                    "当前同传模型所属服务商已禁用，请前往「设置 -> 模型设置」启用或切换模型",
                )),
                MissingKey => Some((
                    "未配置 Key",
                    "当前同传模型尚未配置 API Key，请前往「设置 -> 模型设置」填写",
                )),
                Ready => None,
            },
            TranslateMode::CascadeAsrMt => match (self.asr_state, self.mt_state) {
                (Unset, _) => Some((
                    "未配识别模型",
                    "尚未配置语音识别模型，请前往「设置 -> 模型设置」选择",
                )),
                (Disabled, _) => Some((
                    "服务商已禁用",
                    "当前语音识别模型所属服务商已禁用，请前往「设置 -> 模型设置」启用或切换模型",
                )),
                (MissingKey, _) => Some((
                    "未配置 Key",
                    "当前语音识别模型尚未配置 API Key，请前往「设置 -> 模型设置」填写",
                )),
                (Ready, Disabled) => Some((
                    "翻译服务商已禁用",
                    "当前文本翻译模型所属服务商已禁用，请前往「设置 -> 模型设置」启用或切换模型",
                )),
                (Ready, MissingKey) => Some((
                    "未配翻译 Key",
                    "当前文本翻译模型尚未配置 API Key，请前往「设置 -> 模型设置」填写",
                )),
                (Ready, Ready | Unset) => None,
            },
        }
    }

    /// Resolve both pipelines together. Cascade ASR must not inherit the user's mic language hints.
    pub(super) fn build_from_models(
        cfg: &TranslateProviderConfig,
        live: Option<&ResolvedModel>,
        cascade_asr: Option<&ResolvedModel>,
        cascade_translate: Option<&ResolvedModel>,
        local_asr_pseudo_streaming: bool,
    ) -> Self {
        let mut speak_prefs = SpeakProviderConfig::default();
        speak_prefs.language_hints.clear();
        Self {
            live: build_live_translate_provider(live, cfg),
            asr: build_translate_stt_provider(
                cascade_asr,
                &speak_prefs,
                local_asr_pseudo_streaming,
            ),
            translator: build_text_translator(cascade_translate, &cfg.target_language)
                .map(|mt| mt as Arc<dyn TextTranslationProvider>),
            live_label: live
                .map(ResolvedModel::billing_key)
                .unwrap_or_else(|| cfg.model.trim().to_owned())
                .into(),
            asr_label: cascade_asr
                .map(ResolvedModel::billing_key)
                .unwrap_or_else(|| asr_model(cfg))
                .into(),
            live_state: Availability::of(live),
            asr_state: Availability::of(cascade_asr),
            mt_state: Availability::of(cascade_translate),
        }
    }
}

fn asr_model(cfg: &TranslateProviderConfig) -> String {
    match cfg.cascade_asr_model.trim() {
        "" => SpeakProviderConfig::default().model,
        model => model.to_owned(),
    }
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
    pub connected_since: Option<tokio::time::Instant>,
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
            connected_since: None,
        }
    }

    pub fn finish(mut self, manager: &mut TranslateSessionManager, finish: I) {
        self.audio_tx.try_send(finish, InputKind::Finish);
        // Dropping audio_tx also requests finish on a full queue. Keep cancel alive
        // through the final server reply, including when a new stream starts.
        manager.finishing.insert(self.session_id, self.cancel_tx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vrc_core::{ModelCapability, ModelProtocol, ProviderPreset};

    fn resolved(provider_enabled: bool, is_ready: bool) -> ResolvedModel {
        ResolvedModel {
            ref_id: "p/m".into(),
            provider_id: "p".into(),
            provider_name: "P".into(),
            provider_preset: ProviderPreset::from_id("bailian"),
            provider_enabled,
            model_id: "m".into(),
            model_name: "m".into(),
            display_name: "M".into(),
            description: String::new(),
            capability: ModelCapability::LiveTranslate,
            protocol: ModelProtocol::DashScopeLiveTranslate,
            endpoint_url: "wss://example.invalid".into(),
            api_key: if is_ready {
                "sk-test".into()
            } else {
                String::new()
            },
            disable_thinking: false,
            is_ready,
        }
    }

    #[test]
    fn unavailability_checks_only_active_mode_and_allows_asr_only_cascade() {
        let cfg = TranslateProviderConfig::default();
        let ready = resolved(true, true);
        let disabled = resolved(false, false);
        let missing_key = resolved(true, false);

        // Cascade allows unset MT (ASR-only), while live remains blocked when unset.
        let p = Providers::build_from_models(&cfg, None, Some(&ready), None, true);
        assert_eq!(
            p.unavailable(TranslateMode::LiveTranslate).map(|(s, _)| s),
            Some("未配同传模型")
        );
        assert!(p.unavailable(TranslateMode::CascadeAsrMt).is_none());

        // Cascade blocks when MT is configured but disabled or missing its key.
        let p = Providers::build_from_models(&cfg, Some(&ready), Some(&ready), Some(&disabled), true);
        assert!(p.unavailable(TranslateMode::LiveTranslate).is_none());
        assert_eq!(
            p.unavailable(TranslateMode::CascadeAsrMt).map(|(s, _)| s),
            Some("翻译服务商已禁用")
        );

        let p = Providers::build_from_models(
            &cfg,
            Some(&missing_key),
            Some(&ready),
            Some(&missing_key),
            true,
        );
        assert_eq!(
            p.unavailable(TranslateMode::LiveTranslate).map(|(s, _)| s),
            Some("未配置 Key")
        );
        assert_eq!(
            p.unavailable(TranslateMode::CascadeAsrMt).map(|(s, _)| s),
            Some("未配翻译 Key")
        );
    }
}
