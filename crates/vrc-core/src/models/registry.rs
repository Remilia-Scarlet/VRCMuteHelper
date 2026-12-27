//! Registry lookup, readiness, built-in catalog repair and runtime resolution.
use super::edit::unique_id;
use super::*;
use serde::{Deserialize, Serialize};

/// Format a composite `"{provider_id}::{model_id}"` model reference string.
pub fn make_model_ref(provider_id: &str, model_id: &str) -> String {
    format!("{}::{}", provider_id.trim(), model_id.trim())
}

/// Split a composite `"{provider_id}::{model_id}"` reference into `(provider_id, model_id)`.
pub fn split_model_ref(ref_id: &str) -> Option<(&str, &str)> {
    let (p, m) = ref_id.trim().split_once("::")?;
    if p.is_empty() || m.is_empty() {
        return None;
    }
    Some((p, m))
}

/// Fully resolved runtime invocation target produced by [`ModelRegistry::resolve`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedModel {
    /// Composite reference `"{provider_id}::{model_id}"`.
    pub ref_id: String,
    pub provider_id: String,
    pub provider_name: String,
    pub provider_preset: ProviderPreset,
    pub model_id: String,
    pub model_name: String,
    pub display_name: String,
    pub capability: ModelCapability,
    pub protocol: ModelProtocol,
    /// Concrete HTTP or WebSocket URL ready for client invocation.
    pub endpoint_url: String,
    /// Resolved API key (empty string if unconfigured).
    pub api_key: String,
    pub disable_thinking: bool,
    pub description: String,
    /// `true` if parent provider is enabled.
    pub provider_enabled: bool,
    /// `true` if parent provider is enabled and has credentials (and model name is non-empty).
    pub is_ready: bool,
}

impl ResolvedModel {
    /// Model key recorded in `usage.json`.
    ///
    /// Built-in Aliyun Bailian models preserve their bare model IDs (e.g. `deepseek-v4.1-flash`)
    /// for seamless continuity with existing ledgers and exact official CNY pricing. Third-party
    /// models are prefixed with `[ProviderName] ` so they never collide with Bailian pricing rules.
    pub fn billing_key(&self) -> String {
        if self.provider_preset == ProviderPreset::Bailian {
            self.model_name.clone()
        } else {
            format!("[{}] {}", self.provider_name, self.model_name)
        }
    }
}

/// Summary counts of ready (enabled + configured) and total models across capabilities.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CapabilityReadiness {
    pub asr_ready: usize,
    pub asr_total: usize,
    pub translate_ready: usize,
    pub translate_total: usize,
    pub live_ready: usize,
    pub live_total: usize,
    pub ready_providers: usize,
    pub total_providers: usize,
}

/// Unified multi-provider model catalog and active scenario bindings persisted in `config.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ModelRegistry {
    /// Configured providers; built-in `"bailian"` is always ensured and pinned at index 0.
    pub providers: Vec<ProviderConfig>,
    /// Selected ASR model for Speak HUD (`"{provider_id}::{model_id}"`).
    pub speak_asr_ref: Option<String>,
    /// Selected text translation model for Speak HUD (`None` = disabled/unconfigured).
    pub speak_translate_ref: Option<String>,
    /// Selected end-to-end live translation model for Translate HUD Live mode.
    pub translate_live_ref: Option<String>,
    /// Selected ASR model for Translate HUD Cascade mode.
    pub translate_cascade_asr_ref: Option<String>,
    /// Selected text translation model for Translate HUD Cascade mode.
    pub translate_cascade_translate_ref: Option<String>,
}

impl Default for ModelRegistry {
    fn default() -> Self {
        Self {
            providers: vec![ProviderConfig::default_bailian(), ProviderConfig::default_local()],
            speak_asr_ref: Some(make_model_ref(
                BAILIAN_PROVIDER_ID,
                "qwen-audio-3.1-asr-flash-streaming",
            )),
            speak_translate_ref: Some(make_model_ref(BAILIAN_PROVIDER_ID, "deepseek-v4.1-flash")),
            translate_live_ref: Some(make_model_ref(
                BAILIAN_PROVIDER_ID,
                "qwen3.8-livetranslate-flash-realtime",
            )),
            translate_cascade_asr_ref: Some(make_model_ref(
                BAILIAN_PROVIDER_ID,
                "qwen-audio-3.1-asr-flash-streaming",
            )),
            translate_cascade_translate_ref: Some(make_model_ref(
                BAILIAN_PROVIDER_ID,
                "deepseek-v4.1-flash",
            )),
        }
    }
}

impl ModelRegistry {
    /// Ensure invariants:
    /// 1. Built-in `"bailian"` provider always exists and sits at index 0.
    /// 2. Built-in Bailian default models are present (preserving any user-added models or key).
    /// 3. Capabilities follow their protocols and missing IDs use the wire name when available.
    /// Use [`Self::prune_dangling_refs`] separately to remove invalid scenario bindings.
    pub fn ensure_invariants(&mut self) {
        if let Some(pos) = self
            .providers
            .iter()
            .position(|p| p.id == BAILIAN_PROVIDER_ID)
        {
            if pos != 0 {
                let bailian = self.providers.remove(pos);
                self.providers.insert(0, bailian);
            }
        } else {
            self.providers.insert(0, ProviderConfig::default_bailian());
        }

        let bailian = &mut self.providers[0];
        bailian.preset = ProviderPreset::Bailian;
        if bailian.name.trim().is_empty() {
            bailian.name = "阿里百炼".to_string();
        }
        if bailian.base_url.trim().is_empty() {
            bailian.base_url = BAILIAN_COMPAT_BASE_URL.to_string();
        }
        // Ensure all built-in recommended Bailian models exist so upgrades never lose new defaults.
        for builtin in default_bailian_models() {
            if !bailian.models.iter().any(|m| m.id == builtin.id) {
                bailian.models.push(builtin);
            }
        }

        // Ensure built-in "local" provider always exists and sits pinned at index 1.
        if let Some(pos) = self
            .providers
            .iter()
            .position(|p| p.id == crate::local_models::LOCAL_PROVIDER_ID)
        {
            if pos != 1 {
                let local = self.providers.remove(pos);
                self.providers.insert(1, local);
            }
        } else {
            self.providers.insert(1, ProviderConfig::default_local());
        }
        let local = &mut self.providers[1];
        local.preset = ProviderPreset::Local;
        if local.name.trim().is_empty() {
            local.name = "本地模型".to_string();
        }
        if local.base_url.trim().is_empty() {
            local.base_url = crate::local_models::DEFAULT_LOCAL_BASE_URL.to_string();
        }
        local.api_key.clear();

        // Normalize every model's capability to match its protocol and ensure non-empty IDs.
        for provider in &mut self.providers {
            for model in &mut provider.models {
                model.capability = model.protocol.capability();
                if model.id.trim().is_empty() && !model.model_name.trim().is_empty() {
                    model.id = model.model_name.trim().to_string();
                }
            }
        }
    }

    /// Borrow the pinned built-in Aliyun Bailian provider.
    pub fn bailian(&self) -> Option<&ProviderConfig> {
        self.providers.iter().find(|p| p.id == BAILIAN_PROVIDER_ID)
    }

    /// Mutably borrow the pinned built-in Aliyun Bailian provider.
    pub fn bailian_mut(&mut self) -> Option<&mut ProviderConfig> {
        self.providers
            .iter_mut()
            .find(|p| p.id == BAILIAN_PROVIDER_ID)
    }

    /// Look up a provider by ID.
    pub fn provider(&self, id: &str) -> Option<&ProviderConfig> {
        self.providers.iter().find(|p| p.id == id)
    }

    /// Mutably look up a provider by ID.
    pub fn provider_mut(&mut self, id: &str) -> Option<&mut ProviderConfig> {
        self.providers.iter_mut().find(|p| p.id == id)
    }

    /// Generate a unique provider ID derived from `prefix` (e.g. `"openai-1"`).
    pub fn next_provider_id(&self, prefix: &str) -> String {
        let base = prefix.trim();
        let base = if base.is_empty() { "provider" } else { base };
        let ids: std::collections::HashSet<_> =
            self.providers.iter().map(|p| p.id.as_str()).collect();
        unique_id(base, 1, &ids)
    }

    /// Resolve a `"{provider_id}::{model_id}"` reference into a full [`ResolvedModel`].
    pub fn resolve(&self, ref_id: &str) -> Option<ResolvedModel> {
        let (pid, mid) = split_model_ref(ref_id)?;
        let provider = self.provider(pid)?;
        let model = provider.models.iter().find(|m| m.id == mid)?;
        Some(Self::build_resolved(provider, model))
    }

    /// Resolve an optional reference while ensuring it matches `expected_cap`.
    pub fn resolve_for(
        &self,
        ref_id: Option<&str>,
        expected_cap: ModelCapability,
    ) -> Option<ResolvedModel> {
        let resolved = self.resolve(ref_id?)?;
        if resolved.capability == expected_cap {
            Some(resolved)
        } else {
            None
        }
    }

    /// List all models across providers matching `capability`.
    /// When `ready_only` is `true`, only returns models whose parent provider is enabled and ready.
    pub fn models_by_capability(
        &self,
        capability: ModelCapability,
        ready_only: bool,
    ) -> Vec<ResolvedModel> {
        let mut out = Vec::new();
        for provider in &self.providers {
            if ready_only && !provider.is_ready() {
                continue;
            }
            for model in &provider.models {
                if model.capability == capability && !model.model_name.trim().is_empty() {
                    out.push(Self::build_resolved(provider, model));
                }
            }
        }
        out
    }

    /// Compute capability and provider readiness counts for the main Settings overview card.
    pub fn readiness(&self) -> CapabilityReadiness {
        let mut stats = CapabilityReadiness {
            total_providers: self.providers.len(),
            ..Default::default()
        };
        for provider in &self.providers {
            let ready = provider.is_ready();
            if ready {
                stats.ready_providers += 1;
            }
            for model in &provider.models {
                if model.model_name.trim().is_empty() {
                    continue;
                }
                match model.capability {
                    ModelCapability::Asr => {
                        stats.asr_total += 1;
                        if ready {
                            stats.asr_ready += 1;
                        }
                    }
                    ModelCapability::Translate => {
                        stats.translate_total += 1;
                        if ready {
                            stats.translate_ready += 1;
                        }
                    }
                    ModelCapability::LiveTranslate => {
                        stats.live_total += 1;
                        if ready {
                            stats.live_ready += 1;
                        }
                    }
                }
            }
        }
        stats
    }

    /// Returns `true` if at least one speech-to-text model is enabled and ready to run.
    pub fn has_ready_asr(&self) -> bool {
        self.readiness().asr_ready > 0
    }

    /// Synchronize the pinned built-in `"local"` provider (index 1) with models currently installed
    /// on disk under `local_cfg`, pruning any dangling bindings when a model is deleted.
    pub fn sync_local_models(&mut self, local_cfg: &crate::local_models::LocalModelsConfig) {
        self.ensure_invariants();
        let installed: Vec<ModelConfig> = crate::local_models::builtin_local_models()
            .iter()
            .filter(|spec| local_cfg.is_model_installed(spec))
            .map(|spec| spec.to_model_config())
            .collect();

        if let Some(local) = self
            .providers
            .iter_mut()
            .find(|p| p.id == crate::local_models::LOCAL_PROVIDER_ID)
        {
            local.preset = ProviderPreset::Local;
            if local.name.trim().is_empty() {
                local.name = "本地模型".to_string();
            }
            local.models = installed;
        }
        self.prune_dangling_refs();
    }

    /// Update the loopback OpenAI-compatible base URL of the pinned `"local"` provider
    /// (called once the in-process local gateway binds its loopback port).
    pub fn set_local_base_url(&mut self, base_url: &str) {
        self.ensure_invariants();
        if let Some(local) = self
            .providers
            .iter_mut()
            .find(|p| p.id == crate::local_models::LOCAL_PROVIDER_ID)
        {
            local.base_url = base_url.trim().to_string();
        }
    }

    fn build_resolved(provider: &ProviderConfig, model: &ModelConfig) -> ResolvedModel {
        let resolved_key = provider.resolve_api_key().unwrap_or_default();
        let has_auth = provider.is_local() || !resolved_key.is_empty();
        let is_ready = provider.enabled && has_auth && !model.model_name.trim().is_empty();
        ResolvedModel {
            ref_id: make_model_ref(&provider.id, &model.id),
            provider_id: provider.id.clone(),
            provider_name: provider.name.clone(),
            provider_preset: provider.preset,
            model_id: model.id.clone(),
            model_name: model.model_name.trim().to_string(),
            display_name: model.effective_label().to_string(),
            capability: model.capability,
            protocol: model.protocol,
            endpoint_url: resolve_endpoint_url(
                &provider.base_url,
                &model.endpoint_override,
                model.protocol,
            ),
            api_key: resolved_key,
            disable_thinking: model.disable_thinking,
            description: model.description.clone(),
            provider_enabled: provider.enabled,
            is_ready,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_registry_pins_bailian_with_all_recommended_models() {
        let reg = ModelRegistry::default();
        assert_eq!(reg.providers.len(), 2);
        assert_eq!(reg.providers[0].id, BAILIAN_PROVIDER_ID);
        assert_eq!(reg.providers[0].preset, ProviderPreset::Bailian);
        assert_eq!(reg.providers[1].id, crate::local_models::LOCAL_PROVIDER_ID);
        assert_eq!(reg.providers[1].preset, ProviderPreset::Local);

        let r = reg.readiness();
        assert_eq!(r.asr_total, 2);
        assert_eq!(r.translate_total, 4);
        assert_eq!(r.live_total, 1);
        assert_eq!(r.total_providers, 2);

        let asr = reg.active_speak_asr().expect("default speak asr");
        assert_eq!(asr.model_name, "qwen-audio-3.1-asr-flash-streaming");
        assert_eq!(asr.protocol, ModelProtocol::DashScopeAsrWs);
        assert_eq!(asr.endpoint_url, BAILIAN_ASR_WS_URL);
        assert_eq!(asr.billing_key(), "qwen-audio-3.1-asr-flash-streaming");

        let mt = reg.active_speak_translate().expect("default speak mt");
        assert_eq!(mt.model_name, "deepseek-v4.1-flash");
        assert_eq!(mt.protocol, ModelProtocol::OpenAiChat);
        assert_eq!(
            mt.endpoint_url,
            "https://dashscope.aliyuncs.com/compatible-mode/v1/chat/completions"
        );
    }

    #[test]
    fn ensure_invariants_repins_bailian_to_index_zero() {
        let mut reg = ModelRegistry {
            providers: vec![
                ProviderConfig::new_from_preset(
                    "relay-1".into(),
                    ProviderPreset::OpenAiCompatible,
                    Some("中转站".into()),
                ),
                ProviderConfig::default_bailian(),
            ],
            ..Default::default()
        };
        reg.ensure_invariants();
        assert_eq!(reg.providers[0].id, BAILIAN_PROVIDER_ID);
        assert_eq!(reg.providers[1].id, crate::local_models::LOCAL_PROVIDER_ID);
        assert_eq!(reg.providers[2].id, "relay-1");

        // Even if bailian is removed manually, ensure_invariants restores it at index 0.
        reg.providers.remove(0);
        reg.ensure_invariants();
        assert_eq!(reg.providers[0].id, BAILIAN_PROVIDER_ID);
        assert_eq!(reg.providers[1].id, crate::local_models::LOCAL_PROVIDER_ID);
    }

    #[test]
    fn third_party_billing_key_is_prefixed_to_avoid_bailian_pricing_collision() {
        let mut reg = ModelRegistry::default();
        let mut ds = ProviderConfig::new_from_preset(
            "deepseek-1".into(),
            ProviderPreset::DeepSeek,
            Some("DeepSeek官方".into()),
        );
        ds.api_key = "sk-ds-123".into();
        reg.providers.push(ds);
        let resolved = reg
            .resolve("deepseek-1::deepseek-flash")
            .expect("resolve deepseek");
        assert!(resolved.is_ready);
        assert_eq!(resolved.billing_key(), "[DeepSeek官方] deepseek-flash");
    }

    #[test]
    fn prune_dangling_refs_clears_deleted_models_only() {
        let mut reg = ModelRegistry {
            speak_translate_ref: Some("deleted-provider::gpt-4o-mini".into()),
            ..Default::default()
        };
        reg.prune_dangling_refs();
        assert!(reg.speak_translate_ref.is_none());
        assert!(reg.speak_asr_ref.is_some());
    }

    #[test]
    fn active_asr_slots_never_silently_switch_to_another_provider_or_slot() {
        let mut reg = ModelRegistry::default();
        // Selected speak ASR is Bailian (no key), while a third-party provider IS ready.
        let mut relay = ProviderConfig::new_from_preset(
            "relay-1".into(),
            ProviderPreset::OpenAiCompatible,
            Some("中转站".into()),
        );
        relay.api_key = "sk-relay".into();
        relay.models.push(ModelConfig {
            id: "whisper-1".into(),
            capability: ModelCapability::Asr,
            model_name: "whisper-1".into(),
            display_name: String::new(),
            protocol: ModelProtocol::OpenAiAudioHttp,
            endpoint_override: String::new(),
            disable_thinking: false,
            description: String::new(),
            builtin: false,
        });
        reg.providers.push(relay);

        let selected = reg.active_speak_asr().expect("explicitly selected bailian");
        assert_eq!(selected.provider_id, BAILIAN_PROVIDER_ID);
        assert!(!selected.is_ready);

        // When speak_asr_ref is unset (e.g. deleted provider), it must return None instead of
        // silently switching to another provider.
        reg.speak_asr_ref = None;
        assert!(reg.active_speak_asr().is_none());

        // Cascade ASR must also respect its own unset slot instead of silently borrowing Speak ASR.
        reg.speak_asr_ref = Some("relay-1::whisper-1".into());
        reg.translate_cascade_asr_ref = None;
        assert!(reg.active_translate_cascade_asr().is_none());
    }
}
