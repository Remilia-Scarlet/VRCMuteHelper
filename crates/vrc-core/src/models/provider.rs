//! Persisted provider and model records, labels and credential readiness.
use super::*;
use serde::{Deserialize, Serialize};

/// A single model configured under a [`ProviderConfig`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ModelConfig {
    /// Unique identifier within its parent provider (often equals `model_name`).
    pub id: String,
    /// Capability role: ASR, Translate, or LiveTranslate.
    pub capability: ModelCapability,
    /// Wire model ID sent in API requests.
    pub model_name: String,
    /// Optional friendly label shown in UI (falls back to `model_name` when empty).
    pub display_name: String,
    /// Wire protocol used to call this model.
    pub protocol: ModelProtocol,
    /// Optional full endpoint override (when empty, derived from `provider.base_url` + `protocol`).
    pub endpoint_override: String,
    /// Hint for OpenAI-compatible reasoning models to disable chain-of-thought for low-latency translation.
    pub disable_thinking: bool,
    /// Short human-readable note (pricing, strengths, etc.).
    pub description: String,
    /// Whether this entry is shipped as a built-in recommended model.
    pub builtin: bool,
}

impl Default for ModelConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            capability: ModelCapability::Translate,
            model_name: String::new(),
            display_name: String::new(),
            protocol: ModelProtocol::OpenAiChat,
            endpoint_override: String::new(),
            disable_thinking: false,
            description: String::new(),
            builtin: false,
        }
    }
}

impl ModelConfig {
    /// Label displayed in pickers and lists (`display_name` if non-empty, else `model_name`).
    pub fn effective_label(&self) -> &str {
        let d = self.display_name.trim();
        if !d.is_empty() {
            d
        } else {
            self.model_name.trim()
        }
    }
}

/// A configured model provider grouping shared credentials, base URL, and its models.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ProviderConfig {
    /// Stable unique provider identifier (e.g. `"bailian"`, `"openai-1"`).
    pub id: String,
    /// Friendly provider name shown in sidebar and model badges.
    pub name: String,
    /// Preset category governing onboarding hints, deletion protection, and pricing.
    pub preset: ProviderPreset,
    /// Master enable switch; disabled providers' models are hidden from active scenario pickers.
    pub enabled: bool,
    /// Shared base URL inherited by models unless overridden per model.
    pub base_url: String,
    /// Shared API key stored in `config.json`.
    pub api_key: String,
    /// Models registered under this provider.
    pub models: Vec<ModelConfig>,
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            preset: ProviderPreset::OpenAiCompatible,
            enabled: true,
            base_url: String::new(),
            api_key: String::new(),
            models: Vec::new(),
        }
    }
}

impl ProviderConfig {
    /// Retain a compatible protocol when changing capability, otherwise use this provider's
    /// default. This also supplies a valid protocol for new or partially restored edits.
    pub fn protocol_for(
        &self,
        capability: ModelCapability,
        preferred: Option<ModelProtocol>,
    ) -> ModelProtocol {
        preferred
            .filter(|p| p.capability() == capability)
            .unwrap_or_else(|| ModelProtocol::default_for(self.preset, capability))
    }

    /// Default reasoning preference for a new custom model under this provider.
    pub fn disable_thinking_by_default(&self) -> bool {
        matches!(
            self.preset,
            ProviderPreset::Bailian | ProviderPreset::DeepSeek
        )
    }

    /// Returns `true` for the pinned built-in Aliyun Bailian provider.
    pub fn is_bailian(&self) -> bool {
        self.id == BAILIAN_PROVIDER_ID || self.preset == ProviderPreset::Bailian
    }

    /// Returns `true` for the built-in offline local model provider.
    pub fn is_local(&self) -> bool {
        self.id == crate::local_models::LOCAL_PROVIDER_ID || self.preset == ProviderPreset::Local
    }

    /// Resolve effective API key strictly from persisted config (`self.api_key`).
    pub fn resolve_api_key(&self) -> Option<String> {
        let trimmed = self.api_key.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    }

    /// Returns `true` when this provider is enabled and has credentials ready for calls
    /// (local providers require no API key and are ready whenever enabled with models installed).
    pub fn is_ready(&self) -> bool {
        if !self.enabled {
            return false;
        }
        if self.is_local() {
            return !self.models.is_empty();
        }
        self.resolve_api_key().is_some()
    }
}
