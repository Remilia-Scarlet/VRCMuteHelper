//! Protocol-dispatching factories building runtime STT, text translation, and live translation
//! providers from [`vrc_core::ResolvedModel`].

use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::{mpsc, watch};
use vrc_core::{ModelProtocol, ResolvedModel, SpeakProviderConfig, TranslateProviderConfig};

use crate::{
    DashScopeLiveTranslateProvider, DashScopeParaformerProvider, DashScopeTextTranslator,
    DeepgramAsrConfig, DeepgramAsrProvider, LiveTranslateProvider, OpenAiAudioHttpConfig,
    OpenAiAudioHttpProvider, PseudoStreamingConfig, SpeechError, SpeechToTextProvider,
    SttAudioInput, SttProviderEvent, TranslateAudioInput, TranslateProviderEvent,
    UtteranceSegmenterConfig,
};

/// Placeholder STT provider emitted when no usable ASR model or API key is configured.
struct UnconfiguredSttProvider {
    error: SpeechError,
}

#[async_trait]
impl SpeechToTextProvider for UnconfiguredSttProvider {
    async fn run_session(
        &self,
        _audio_rx: mpsc::Receiver<SttAudioInput>,
        event_tx: mpsc::Sender<SttProviderEvent>,
        _cancel: watch::Receiver<bool>,
    ) -> Result<(), SpeechError> {
        let _ = event_tx.send(SttProviderEvent::Error(self.error.clone())).await;
        Err(self.error.clone())
    }
}

/// Placeholder LiveTranslate provider emitted when no usable LiveTranslate model is configured.
struct UnconfiguredLiveProvider {
    error: SpeechError,
}

#[async_trait]
impl LiveTranslateProvider for UnconfiguredLiveProvider {
    async fn run_session(
        &self,
        _audio_rx: mpsc::Receiver<TranslateAudioInput>,
        event_tx: mpsc::Sender<TranslateProviderEvent>,
        _cancel: watch::Receiver<bool>,
    ) -> Result<(), SpeechError> {
        let _ = event_tx
            .send(TranslateProviderEvent::Error(self.error.clone()))
            .await;
        Err(self.error.clone())
    }
}

/// Derive an optional explicit Deepgram language parameter from `speak_prefs.language_hints`.
///
/// `nova-3` uses `language=multi` by default, whereas `nova-2` does not support `multi` for
/// Chinese; forwarding a single explicit hint to `nova-2` lets non-Chinese single-language
/// setups work without manually editing endpoint query parameters.
fn resolve_deepgram_language_hint(
    model: &ResolvedModel,
    speak_prefs: &SpeakProviderConfig,
) -> Option<String> {
    if model.model_name.to_lowercase().starts_with("nova-2")
        && speak_prefs.language_hints.len() == 1
    {
        Some(speak_prefs.language_hints[0].trim().to_string()).filter(|s| !s.is_empty())
    } else {
        None
    }
}

/// Build a [`SpeechToTextProvider`] for the Speak channel (uses the relaxed Speak segmentation
/// preset for utterance-based HTTP/local ASR models).
///
/// `local_pseudo_streaming` enables single-flight interim previews exclusively when `resolved`
/// uses the built-in local provider; cloud HTTP endpoints always remain utterance-only.
pub fn build_stt_provider(
    resolved: Option<&ResolvedModel>,
    speak_prefs: &SpeakProviderConfig,
    local_pseudo_streaming: bool,
) -> Arc<dyn SpeechToTextProvider> {
    build_stt_provider_with_segmenter(
        resolved,
        speak_prefs,
        UtteranceSegmenterConfig::speak_preset(),
        local_pseudo_streaming,
    )
}

/// Build a [`SpeechToTextProvider`] for the Translate cascade channel (uses the responsive
/// Translate soft/hard segmentation preset so noisy multi-speaker rooms never glue sentences).
///
/// `local_pseudo_streaming` enables single-flight interim previews exclusively when `resolved`
/// uses the built-in local provider; cloud HTTP endpoints always remain utterance-only.
pub fn build_translate_stt_provider(
    resolved: Option<&ResolvedModel>,
    speak_prefs: &SpeakProviderConfig,
    local_pseudo_streaming: bool,
) -> Arc<dyn SpeechToTextProvider> {
    build_stt_provider_with_segmenter(
        resolved,
        speak_prefs,
        UtteranceSegmenterConfig::translate_preset(),
        local_pseudo_streaming,
    )
}

fn build_stt_provider_with_segmenter(
    resolved: Option<&ResolvedModel>,
    speak_prefs: &SpeakProviderConfig,
    segmenter: UtteranceSegmenterConfig,
    local_pseudo_streaming: bool,
) -> Arc<dyn SpeechToTextProvider> {
    let Some(model) = resolved else {
        return Arc::new(UnconfiguredSttProvider {
            error: SpeechError::ModelNotConfigured("语音识别".to_string()),
        });
    };
    if !model.provider_enabled {
        return Arc::new(UnconfiguredSttProvider {
            error: SpeechError::ProviderDisabled(model.provider_name.clone()),
        });
    }
    let is_local = model.provider_preset == vrc_core::ProviderPreset::Local;
    if !is_local && model.api_key.trim().is_empty() {
        return Arc::new(UnconfiguredSttProvider {
            error: SpeechError::MissingApiKey,
        });
    }

    match model.protocol {
        ModelProtocol::DashScopeAsrWs => {
            let mut cfg = speak_prefs.clone();
            cfg.base_url = model.endpoint_url.clone();
            cfg.api_key = model.api_key.clone();
            cfg.model = model.model_name.clone();
            Arc::new(DashScopeParaformerProvider::new(cfg))
        }
        ModelProtocol::OpenAiAudioHttp => {
            let language_hint = (speak_prefs.language_hints.len() == 1)
                .then(|| speak_prefs.language_hints[0].trim().to_string())
                .filter(|s| !s.is_empty());
            let pseudo_streaming = resolve_pseudo_streaming(is_local, local_pseudo_streaming, segmenter);
            Arc::new(OpenAiAudioHttpProvider::new(OpenAiAudioHttpConfig {
                endpoint_url: model.endpoint_url.clone(),
                api_key: model.api_key.clone(),
                allow_empty_api_key: is_local,
                model_name: model.model_name.clone(),
                language_hint,
                segmenter,
                pseudo_streaming,
            }))
        }
        ModelProtocol::DeepgramAsrWs => Arc::new(DeepgramAsrProvider::new(DeepgramAsrConfig {
            endpoint_url: model.endpoint_url.clone(),
            api_key: model.api_key.clone(),
            model_name: model.model_name.clone(),
            language: resolve_deepgram_language_hint(model, speak_prefs),
        })),
        other => Arc::new(UnconfiguredSttProvider {
            error: SpeechError::InvalidConfig(format!(
                "协议 {} 不支持作为语音识别模型",
                other.display_label()
            )),
        }),
    }
}

/// Enable pseudo-streaming strictly for the built-in local ASR provider so cloud HTTP APIs
/// never incur multiplied per-request billing or rate-limit penalties.
fn resolve_pseudo_streaming(
    is_local: bool,
    local_pseudo_streaming: bool,
    segmenter: UtteranceSegmenterConfig,
) -> Option<PseudoStreamingConfig> {
    (is_local && local_pseudo_streaming).then(|| PseudoStreamingConfig {
        sample_rate_hz: segmenter.sample_rate_hz,
        ..PseudoStreamingConfig::default()
    })
}

/// Build a streaming [`DashScopeTextTranslator`] for any resolved OpenAI Chat or DashScope MT model
/// (including local models routed through the loopback OpenAI-compatible gateway).
pub fn build_text_translator(
    resolved: Option<&ResolvedModel>,
    target_language: &str,
) -> Option<Arc<DashScopeTextTranslator>> {
    let model = resolved?;
    if !model.is_ready {
        return None;
    }
    DashScopeTextTranslator::from_resolved(model, target_language)
        .ok()
        .map(Arc::new)
}

/// Build a [`LiveTranslateProvider`] for the resolved simultaneous translation model.
pub fn build_live_translate_provider(
    resolved: Option<&ResolvedModel>,
    translate_prefs: &TranslateProviderConfig,
) -> Arc<dyn LiveTranslateProvider> {
    let Some(model) = resolved else {
        return Arc::new(UnconfiguredLiveProvider {
            error: SpeechError::ModelNotConfigured("同传".to_string()),
        });
    };
    if !model.provider_enabled {
        return Arc::new(UnconfiguredLiveProvider {
            error: SpeechError::ProviderDisabled(model.provider_name.clone()),
        });
    }
    if model.api_key.trim().is_empty() {
        return Arc::new(UnconfiguredLiveProvider {
            error: SpeechError::MissingApiKey,
        });
    }

    match model.protocol {
        ModelProtocol::DashScopeLiveTranslate => {
            let mut cfg = translate_prefs.clone();
            cfg.base_url = model.endpoint_url.clone();
            cfg.api_key = model.api_key.clone();
            cfg.model = model.model_name.clone();
            Arc::new(DashScopeLiveTranslateProvider::new(cfg, String::new()))
        }
        other => Arc::new(UnconfiguredLiveProvider {
            error: SpeechError::InvalidConfig(format!(
                "协议 {} 不支持作为端到端同传模型",
                other.display_label()
            )),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vrc_core::{ModelRegistry, ProviderConfig, ProviderPreset};

    #[tokio::test]
    async fn unconfigured_stt_and_live_providers_return_fatal_errors() {
        let stt = build_stt_provider(None, &SpeakProviderConfig::default(), true);
        let (_atx, arx) = mpsc::channel(2);
        let (etx, mut erx) = mpsc::channel(2);
        let (_ctx, crx) = watch::channel(false);
        let err = stt.run_session(arx, etx, crx).await.unwrap_err();
        assert!(err.is_fatal());
        assert_eq!(err.hud_status_text(), "未配模型");
        assert!(matches!(
            erx.recv().await,
            Some(SttProviderEvent::Error(SpeechError::ModelNotConfigured(_)))
        ));

        let live = build_live_translate_provider(None, &TranslateProviderConfig::default());
        let (_ltx, lrx) = mpsc::channel(2);
        let (letx, _lerx) = mpsc::channel(2);
        let (_lctx, lcrx) = watch::channel(false);
        let lerr = live.run_session(lrx, letx, lcrx).await.unwrap_err();
        assert!(lerr.is_fatal());
        assert_eq!(lerr.hud_status_text(), "未配模型");
    }

    #[test]
    fn factory_builds_third_party_translator_with_prefixed_billing_key() {
        let mut reg = ModelRegistry::default();
        let mut p = ProviderConfig::new_from_preset(
            "relay-1".into(),
            ProviderPreset::OpenAiCompatible,
            Some("我的中转".into()),
        );
        p.api_key = "sk-relay".into();
        p.models.push(vrc_core::ModelConfig {
            id: "gpt-4o-mini".into(),
            capability: vrc_core::ModelCapability::Translate,
            model_name: "gpt-4o-mini".into(),
            display_name: String::new(),
            protocol: vrc_core::ModelProtocol::OpenAiChat,
            endpoint_override: String::new(),
            disable_thinking: false,
            description: String::new(),
            builtin: false,
        });
        reg.providers.push(p);

        let resolved = reg.resolve("relay-1::gpt-4o-mini").unwrap();
        let tr = build_text_translator(Some(&resolved), "zh").expect("translator");
        assert_eq!(tr.model(), "[我的中转] gpt-4o-mini");
    }

    #[tokio::test]
    async fn disabled_provider_with_key_is_blocked_with_fatal_disabled_error() {
        let mut reg = ModelRegistry::default();
        let mut p = ProviderConfig::new_from_preset(
            "relay-1".into(),
            ProviderPreset::OpenAiCompatible,
            Some("已禁用中转".into()),
        );
        p.api_key = "sk-has-key".into();
        p.enabled = false;
        p.models.push(vrc_core::ModelConfig {
            id: "whisper-1".into(),
            capability: vrc_core::ModelCapability::Asr,
            model_name: "whisper-1".into(),
            display_name: String::new(),
            protocol: vrc_core::ModelProtocol::OpenAiAudioHttp,
            endpoint_override: String::new(),
            disable_thinking: false,
            description: String::new(),
            builtin: false,
        });
        reg.providers.push(p);

        let asr_model = reg.resolve("relay-1::whisper-1").unwrap();
        assert!(!asr_model.provider_enabled);
        assert!(!asr_model.is_ready);

        let stt = build_stt_provider(Some(&asr_model), &SpeakProviderConfig::default(), true);
        let (_atx, arx) = mpsc::channel(2);
        let (etx, mut erx) = mpsc::channel(2);
        let (_ctx, crx) = watch::channel(false);
        let err = stt.run_session(arx, etx, crx).await.unwrap_err();
        assert!(matches!(err, SpeechError::ProviderDisabled(_)));
        assert!(err.is_fatal());
        assert_eq!(err.hud_status_text(), "服务商已禁用");
        assert!(matches!(
            erx.recv().await,
            Some(SttProviderEvent::Error(SpeechError::ProviderDisabled(_)))
        ));
    }

    #[test]
    fn deepgram_factory_resolves_language_hint_only_for_single_hint_nova2() {
        let mut reg = ModelRegistry::default();
        let mut dg = ProviderConfig::new_from_preset(
            "dg-1".into(),
            ProviderPreset::Deepgram,
            None,
        );
        dg.api_key = "dg-key".into();
        reg.providers.push(dg);

        let nova2 = reg.resolve("dg-1::nova-2").unwrap();
        let nova3 = reg.resolve("dg-1::nova-3").unwrap();
        let mut prefs = SpeakProviderConfig::default();
        assert_eq!(resolve_deepgram_language_hint(&nova2, &prefs), None);

        prefs.language_hints = vec!["en".into()];
        assert_eq!(
            resolve_deepgram_language_hint(&nova2, &prefs).as_deref(),
            Some("en")
        );
        assert_eq!(resolve_deepgram_language_hint(&nova3, &prefs), None);
    }

    #[test]
    fn pseudo_streaming_only_enables_for_local_provider_when_flag_is_true() {
        let seg = UtteranceSegmenterConfig::speak_preset();
        assert!(resolve_pseudo_streaming(false, true, seg).is_none());
        assert!(resolve_pseudo_streaming(false, false, seg).is_none());
        assert!(resolve_pseudo_streaming(true, false, seg).is_none());
        let enabled = resolve_pseudo_streaming(true, true, seg).expect("local enabled");
        assert_eq!(enabled.sample_rate_hz, seg.sample_rate_hz);
    }
}
