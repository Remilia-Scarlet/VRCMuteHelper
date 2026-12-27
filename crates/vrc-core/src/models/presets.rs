//! Provider templates and recommended catalogs for new installations.
use super::*;
use serde::{Deserialize, Serialize};

/// Provider template preset controlling default base URL, onboarding UI, and billing rules.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum ProviderPreset {
    /// Official Aliyun Bailian (pinned first, non-deletable, built-in CNY pricing).
    Bailian,
    /// OpenAI official or OpenAI-compatible third-party relay (OneAPI / NewAPI / etc.).
    OpenAiCompatible,
    /// DeepSeek official API (`https://api.deepseek.com/v1`).
    DeepSeek,
    /// Groq official API (`https://api.groq.com/openai/v1`, fast Whisper ASR).
    Groq,
    /// Deepgram official live streaming ASR (`wss://api.deepgram.com/v1/listen`, Nova-3).
    Deepgram,
    /// Built-in offline local models managed by VRCMuteHelper (no API key required).
    Local,
    /// Generic custom third-party provider.
    Custom,
}

impl ProviderPreset {
    /// Human-readable preset display name.
    pub fn display_label(self) -> &'static str {
        match self {
            Self::Bailian => "阿里百炼（官方）",
            Self::OpenAiCompatible => "OpenAI / 通用中转站",
            Self::DeepSeek => "DeepSeek 官方",
            Self::Groq => "Groq（高速 Whisper）",
            Self::Deepgram => "Deepgram（流式识别）",
            Self::Local => "本地模型（离线免费）",
            Self::Custom => "自定义服务商",
        }
    }

    /// Default base URL prefilled when creating a provider from this preset.
    pub fn default_base_url(self) -> &'static str {
        match self {
            Self::Bailian => BAILIAN_COMPAT_BASE_URL,
            Self::OpenAiCompatible => "https://api.openai.com/v1",
            Self::DeepSeek => "https://api.deepseek.com/v1",
            Self::Groq => "https://api.groq.com/openai/v1",
            Self::Deepgram => DEEPGRAM_LISTEN_WS_URL,
            Self::Local => crate::local_models::DEFAULT_LOCAL_BASE_URL,
            Self::Custom => "",
        }
    }

    /// Parse preset identifier from UI actions.
    pub fn from_id(id: &str) -> Self {
        match id.trim() {
            "bailian" => Self::Bailian,
            "deepseek" => Self::DeepSeek,
            "groq" => Self::Groq,
            "deepgram" => Self::Deepgram,
            "local" => Self::Local,
            "custom" => Self::Custom,
            _ => Self::OpenAiCompatible,
        }
    }

    /// Stable string identifier for UI actions.
    pub fn as_id(self) -> &'static str {
        match self {
            Self::Bailian => "bailian",
            Self::OpenAiCompatible => "openai_compatible",
            Self::DeepSeek => "deepseek",
            Self::Groq => "groq",
            Self::Deepgram => "deepgram",
            Self::Local => "local",
            Self::Custom => "custom",
        }
    }
}

impl ProviderConfig {
    /// Construct the default built-in Aliyun Bailian provider with all official recommended models.
    pub fn default_bailian() -> Self {
        Self {
            id: BAILIAN_PROVIDER_ID.to_string(),
            name: "阿里百炼".to_string(),
            preset: ProviderPreset::Bailian,
            enabled: true,
            base_url: BAILIAN_COMPAT_BASE_URL.to_string(),
            api_key: String::new(),
            models: default_bailian_models(),
        }
    }

    /// Construct the default built-in offline local model provider (pinned at index 1).
    pub fn default_local() -> Self {
        Self {
            id: crate::local_models::LOCAL_PROVIDER_ID.to_string(),
            name: "本地模型".to_string(),
            preset: ProviderPreset::Local,
            enabled: true,
            base_url: crate::local_models::DEFAULT_LOCAL_BASE_URL.to_string(),
            api_key: String::new(),
            models: Vec::new(),
        }
    }

    /// Create a new third-party provider seeded with sensible defaults for `preset`.
    ///
    /// Official fixed-catalog providers (`Bailian`, `DeepSeek`, `Groq`, `Deepgram`) are seeded
    /// with their known official models. Generic third-party relays (`OpenAiCompatible` and
    /// `Custom`) start with an empty model list so users must fetch or manually add models that
    /// their endpoint actually supports.
    pub fn new_from_preset(id: String, preset: ProviderPreset, name: Option<String>) -> Self {
        let display = name
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| match preset {
                ProviderPreset::Bailian => "阿里百炼".to_string(),
                ProviderPreset::OpenAiCompatible => "OpenAI / 中转站".to_string(),
                ProviderPreset::DeepSeek => "DeepSeek".to_string(),
                ProviderPreset::Groq => "Groq".to_string(),
                ProviderPreset::Deepgram => "Deepgram".to_string(),
                ProviderPreset::Local => "本地模型".to_string(),
                ProviderPreset::Custom => "自定义服务商".to_string(),
            });

        let models = match preset {
            ProviderPreset::Bailian => default_bailian_models(),
            ProviderPreset::DeepSeek => vec![ModelConfig {
                id: "deepseek-flash".to_string(),
                capability: ModelCapability::Translate,
                model_name: "deepseek-flash".to_string(),
                display_name: String::new(),
                protocol: ModelProtocol::OpenAiChat,
                endpoint_override: String::new(),
                disable_thinking: true,
                description: "DeepSeek 官方对话/翻译模型".to_string(),
                builtin: false,
            }],
            ProviderPreset::Groq => vec![ModelConfig {
                id: "whisper-large-v3-turbo".to_string(),
                capability: ModelCapability::Asr,
                model_name: "whisper-large-v3-turbo".to_string(),
                display_name: String::new(),
                protocol: ModelProtocol::OpenAiAudioHttp,
                endpoint_override: String::new(),
                disable_thinking: false,
                description: "Groq 极速 Whisper 多语种识别".to_string(),
                builtin: false,
            }],
            ProviderPreset::Deepgram => vec![
                ModelConfig {
                    id: "nova-3".to_string(),
                    capability: ModelCapability::Asr,
                    model_name: "nova-3".to_string(),
                    display_name: String::new(),
                    protocol: ModelProtocol::DeepgramAsrWs,
                    endpoint_override: String::new(),
                    disable_thinking: false,
                    description: "西方语系识别率极高，但日语中文识别较差".to_string(),
                    builtin: false,
                },
                ModelConfig {
                    id: "nova-2".to_string(),
                    capability: ModelCapability::Asr,
                    model_name: "nova-2".to_string(),
                    display_name: String::new(),
                    protocol: ModelProtocol::DeepgramAsrWs,
                    endpoint_override: String::new(),
                    disable_thinking: false,
                    description: "经典高性价比流式识别".to_string(),
                    builtin: false,
                },
            ],
            // Generic relays and custom gateways have no guaranteed model catalog;
            // keep them empty so users add or fetch only models their endpoint supports.
            ProviderPreset::OpenAiCompatible | ProviderPreset::Custom | ProviderPreset::Local => {
                Vec::new()
            }
        };

        Self {
            id,
            name: display,
            preset,
            enabled: true,
            base_url: preset.default_base_url().to_string(),
            api_key: String::new(),
            models,
        }
    }
}

/// Built-in official Aliyun Bailian model catalog.
pub fn default_bailian_models() -> Vec<ModelConfig> {
    vec![
        ModelConfig {
            id: "qwen-audio-3.1-asr-flash-streaming".to_string(),
            capability: ModelCapability::Asr,
            model_name: "qwen-audio-3.1-asr-flash-streaming".to_string(),
            display_name: String::new(),
            protocol: ModelProtocol::DashScopeAsrWs,
            endpoint_override: BAILIAN_ASR_WS_URL.to_string(),
            disable_thinking: false,
            description: "推荐 · ¥6/¥4.5 百万tok · 边说边出字".to_string(),
            builtin: true,
        },
        ModelConfig {
            id: "qwen-audio-3.1-asr-flash-message".to_string(),
            capability: ModelCapability::Asr,
            model_name: "qwen-audio-3.1-asr-flash-message".to_string(),
            display_name: String::new(),
            protocol: ModelProtocol::DashScopeAsrWs,
            endpoint_override: BAILIAN_ASR_WS_URL.to_string(),
            disable_thinking: false,
            description: "¥6/¥4.5 百万tok · 去口癖整文".to_string(),
            builtin: true,
        },
        ModelConfig {
            id: "deepseek-v4.1-flash".to_string(),
            capability: ModelCapability::Translate,
            model_name: "deepseek-v4.1-flash".to_string(),
            display_name: String::new(),
            protocol: ModelProtocol::OpenAiChat,
            endpoint_override: String::new(),
            disable_thinking: true,
            description: "推荐 · 口语/二次元梗意译强 · ¥2/¥8(闲半价)".to_string(),
            builtin: true,
        },
        ModelConfig {
            id: "qwen-mt-flash".to_string(),
            capability: ModelCapability::Translate,
            model_name: "qwen-mt-flash".to_string(),
            display_name: String::new(),
            protocol: ModelProtocol::DashScopeMt,
            endpoint_override: String::new(),
            disable_thinking: false,
            description: "翻译专用92语种 · ¥0.7/¥1.95".to_string(),
            builtin: true,
        },
        ModelConfig {
            id: "qwen-mt-lite".to_string(),
            capability: ModelCapability::Translate,
            model_name: "qwen-mt-lite".to_string(),
            display_name: String::new(),
            protocol: ModelProtocol::DashScopeMt,
            endpoint_override: String::new(),
            disable_thinking: false,
            description: "极速弹幕版 · 32语种 · ¥0.6/¥1.6".to_string(),
            builtin: true,
        },
        ModelConfig {
            id: "qwen3.8-flash".to_string(),
            capability: ModelCapability::Translate,
            model_name: "qwen3.8-flash".to_string(),
            display_name: String::new(),
            protocol: ModelProtocol::OpenAiChat,
            endpoint_override: String::new(),
            disable_thinking: true,
            description: "高速通用意译 · ¥0.8/¥2.7".to_string(),
            builtin: true,
        },
        ModelConfig {
            id: "qwen3.8-livetranslate-flash-realtime".to_string(),
            capability: ModelCapability::LiveTranslate,
            model_name: "qwen3.8-livetranslate-flash-realtime".to_string(),
            display_name: String::new(),
            protocol: ModelProtocol::DashScopeLiveTranslate,
            endpoint_override: BAILIAN_LIVE_WS_URL.to_string(),
            disable_thinking: false,
            description: "端到端同传 · 支持说话人区分 · ¥40/¥100".to_string(),
            builtin: true,
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generic_third_party_presets_start_with_zero_default_models() {
        let relay = ProviderConfig::new_from_preset(
            "relay-1".into(),
            ProviderPreset::OpenAiCompatible,
            None,
        );
        assert!(relay.models.is_empty());

        let custom =
            ProviderConfig::new_from_preset("custom-1".into(), ProviderPreset::Custom, None);
        assert!(custom.models.is_empty());

        // Official fixed-catalog presets still seed their official models.
        let deepseek =
            ProviderConfig::new_from_preset("deepseek-1".into(), ProviderPreset::DeepSeek, None);
        assert!(!deepseek.models.is_empty());

        // Groq preset only seeds Whisper ASR by default.
        let groq = ProviderConfig::new_from_preset("groq-1".into(), ProviderPreset::Groq, None);
        assert_eq!(groq.models.len(), 1);
        assert_eq!(groq.models[0].id, "whisper-large-v3-turbo");
        assert_eq!(groq.models[0].capability, ModelCapability::Asr);
    }
}
