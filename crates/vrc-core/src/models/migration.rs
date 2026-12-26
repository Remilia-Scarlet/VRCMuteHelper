//! Conversion between scenario bindings and legacy flat provider settings.
use super::*;
use crate::{SpeakProviderConfig, TranslateProviderConfig};

impl ModelRegistry {
    /// Build a migrated [`ModelRegistry`] from legacy Bailian-only `speak_provider` and
    /// `translate_provider` blocks (used when loading pre-multi-provider `config.json`).
    pub fn migrate_from_legacy(
        speak: &SpeakProviderConfig,
        translate: &TranslateProviderConfig,
    ) -> Self {
        let mut reg = Self::default();
        let unified_key = if !speak.api_key.trim().is_empty() {
            speak.api_key.trim().to_string()
        } else {
            translate.api_key.trim().to_string()
        };

        if let Some(bailian) = reg.bailian_mut() {
            bailian.api_key = unified_key;
            if !speak.translate_base_url.trim().is_empty() {
                bailian.base_url = speak.translate_base_url.trim().to_string();
            }
            if !speak.base_url.trim().is_empty() {
                for m in &mut bailian.models {
                    if m.protocol == ModelProtocol::DashScopeAsrWs {
                        m.endpoint_override = speak.base_url.trim().to_string();
                    }
                }
            }
            if !translate.base_url.trim().is_empty() {
                for m in &mut bailian.models {
                    if m.protocol == ModelProtocol::DashScopeLiveTranslate {
                        m.endpoint_override = translate.base_url.trim().to_string();
                    }
                }
            }
        }

        reg.speak_asr_ref = reg.ensure_bailian_model_ref(
            &speak.model,
            ModelCapability::Asr,
            ModelProtocol::DashScopeAsrWs,
            &speak.base_url,
        );
        reg.speak_translate_ref = reg.ensure_bailian_model_ref(
            &speak.translate_model,
            ModelCapability::Translate,
            if speak
                .translate_model
                .trim()
                .to_lowercase()
                .starts_with("qwen-mt")
            {
                ModelProtocol::DashScopeMt
            } else {
                ModelProtocol::OpenAiChat
            },
            &speak.translate_base_url,
        );
        reg.translate_live_ref = reg.ensure_bailian_model_ref(
            &translate.model,
            ModelCapability::LiveTranslate,
            ModelProtocol::DashScopeLiveTranslate,
            &translate.base_url,
        );
        reg.translate_cascade_asr_ref = reg.ensure_bailian_model_ref(
            &translate.cascade_asr_model,
            ModelCapability::Asr,
            ModelProtocol::DashScopeAsrWs,
            &translate.cascade_asr_base_url,
        );
        reg.translate_cascade_translate_ref = reg.ensure_bailian_model_ref(
            &translate.cascade_translate_model,
            ModelCapability::Translate,
            if translate
                .cascade_translate_model
                .trim()
                .to_lowercase()
                .starts_with("qwen-mt")
            {
                ModelProtocol::DashScopeMt
            } else {
                ModelProtocol::OpenAiChat
            },
            &translate.cascade_translate_base_url,
        );

        reg.ensure_invariants();
        reg
    }

    fn ensure_bailian_model_ref(
        &mut self,
        model_name: &str,
        capability: ModelCapability,
        protocol: ModelProtocol,
        endpoint: &str,
    ) -> Option<String> {
        let trimmed = model_name.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(bailian) = self.bailian_mut() {
            if let Some(existing) = bailian.models.iter().find(|m| {
                m.capability == capability && (m.id == trimmed || m.model_name == trimmed)
            }) {
                return Some(make_model_ref(BAILIAN_PROVIDER_ID, &existing.id));
            }
            // Preserve custom model IDs configured in legacy config.json.
            let id = trimmed.to_string();
            bailian.models.push(ModelConfig {
                id: id.clone(),
                capability,
                model_name: trimmed.to_string(),
                display_name: String::new(),
                protocol,
                endpoint_override: if endpoint.trim().is_empty()
                    || endpoint.trim() == bailian.base_url.trim()
                {
                    String::new()
                } else {
                    endpoint.trim().to_string()
                },
                disable_thinking: protocol == ModelProtocol::OpenAiChat,
                description: "从旧配置迁移".to_string(),
                builtin: false,
            });
            return Some(make_model_ref(BAILIAN_PROVIDER_ID, &id));
        }
        None
    }

    /// Synchronize legacy flat fields on [`SpeakProviderConfig`] and [`TranslateProviderConfig`]
    /// from the currently selected models so older code paths and tests stay coherent.
    pub fn sync_legacy_configs(
        &self,
        speak: &mut SpeakProviderConfig,
        translate: &mut TranslateProviderConfig,
    ) {
        if let Some(asr) = self.active_speak_asr() {
            speak.model = asr.model_name.clone();
            speak.base_url = asr.endpoint_url.clone();
            speak.api_key = asr.api_key.clone();
            speak.provider = asr.protocol.as_id().to_string();
        } else if let Some(bailian) = self.bailian() {
            speak.api_key = bailian.api_key.trim().to_string();
        }

        if let Some(mt) = self.active_speak_translate() {
            speak.translate_model = mt.model_name.clone();
            speak.translate_base_url = mt.endpoint_url.clone();
        } else {
            speak.translate_model.clear();
        }

        if let Some(live) = self.active_translate_live() {
            translate.model = live.model_name.clone();
            translate.base_url = live.endpoint_url.clone();
            translate.provider = live.protocol.as_id().to_string();
        } else {
            translate.model.clear();
        }

        if let Some(cas_asr) = self.active_translate_cascade_asr() {
            translate.cascade_asr_model = cas_asr.model_name.clone();
            translate.cascade_asr_base_url = cas_asr.endpoint_url.clone();
        } else {
            translate.cascade_asr_model.clear();
        }

        if let Some(cas_mt) = self.active_translate_cascade_translate() {
            translate.cascade_translate_model = cas_mt.model_name.clone();
            translate.cascade_translate_base_url = cas_mt.endpoint_url.clone();
        } else {
            translate.cascade_translate_model.clear();
        }

        // Legacy separate translate key is superseded by per-provider keys.
        translate.api_key.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrate_from_legacy_preserves_key_endpoints_and_custom_models() {
        let speak = SpeakProviderConfig {
            api_key: "sk-legacy-123".into(),
            model: "qwen-audio-3.1-asr-flash-message".into(),
            translate_model: "qwen-mt-lite".into(),
            ..Default::default()
        };
        let translate = TranslateProviderConfig {
            base_url: "wss://custom.invalid/realtime".into(),
            cascade_translate_model: "custom-mt-model".into(),
            ..Default::default()
        };

        let reg = ModelRegistry::migrate_from_legacy(&speak, &translate);
        assert_eq!(reg.bailian().unwrap().api_key, "sk-legacy-123");
        assert_eq!(
            reg.speak_asr_ref.as_deref(),
            Some("bailian::qwen-audio-3.1-asr-flash-message")
        );
        assert_eq!(
            reg.speak_translate_ref.as_deref(),
            Some("bailian::qwen-mt-lite")
        );
        assert_eq!(
            reg.translate_cascade_translate_ref.as_deref(),
            Some("bailian::custom-mt-model")
        );
        let live = reg.active_translate_live().expect("live model");
        assert_eq!(live.endpoint_url, "wss://custom.invalid/realtime");
    }
}
