//! Multi-provider model registry, protocol definitions, endpoint resolution, and legacy migration.
//!
//! Separates the supply side ([`ProviderConfig`] -> [`ModelConfig`]) from the consumption side
//! (Speak / Translate scenario bindings stored as `"{provider_id}::{model_id}"` references).
//!
//! Built-in Aliyun Bailian (`"bailian"`) is always pinned at index 0 so first-time users can
//! follow the 5-minute API key onboarding, while third-party relays, official OpenAI/DeepSeek/Groq
//! endpoints, and future local engines plug into the same unified model pool.

use serde::{Deserialize, Serialize};

use crate::{SpeakProviderConfig, TranslateProviderConfig};

/// Built-in Aliyun Bailian provider ID (always pinned first and non-deletable).
pub const BAILIAN_PROVIDER_ID: &str = "bailian";
/// Default Bailian OpenAI-compatible HTTP base URL (for LLM/MT chat completions).
pub const BAILIAN_COMPAT_BASE_URL: &str = "https://dashscope.aliyuncs.com/compatible-mode/v1";
/// Default Bailian DashScope streaming ASR WebSocket URL.
pub const BAILIAN_ASR_WS_URL: &str = "wss://dashscope.aliyuncs.com/api-ws/v1/inference";
/// Default Bailian DashScope Realtime LiveTranslate WebSocket URL.
pub const BAILIAN_LIVE_WS_URL: &str = "wss://dashscope.aliyuncs.com/api-ws/v1/realtime";
/// Default Deepgram live streaming ASR WebSocket URL.
pub const DEEPGRAM_LISTEN_WS_URL: &str = "wss://api.deepgram.com/v1/listen";

/// Functional capability slot of a configured model.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum ModelCapability {
    /// Speech-to-text recognition (required for Speak and Cascade Translate).
    Asr,
    /// Text-to-text translation (optional for Speak multi-lang and Cascade Translate).
    Translate,
    /// End-to-end streaming speech-to-text simultaneous translation (optional for Translate Live mode).
    LiveTranslate,
}

impl ModelCapability {
    /// Chinese display label for UI badges and filters.
    pub fn display_label(self) -> &'static str {
        match self {
            Self::Asr => "语音识别",
            Self::Translate => "翻译",
            Self::LiveTranslate => "同传",
        }
    }

    /// Integer index used by Slint UI controls (`0=Asr, 1=Translate, 2=LiveTranslate`).
    pub fn as_ui_index(self) -> i32 {
        match self {
            Self::Asr => 0,
            Self::Translate => 1,
            Self::LiveTranslate => 2,
        }
    }

    /// Convert a Slint UI integer index back to [`ModelCapability`].
    pub fn from_ui_index(idx: i32) -> Self {
        match idx {
            1 => Self::Translate,
            2 => Self::LiveTranslate,
            _ => Self::Asr,
        }
    }
}

/// Wire protocol used to invoke a configured model.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum ModelProtocol {
    /// Aliyun DashScope duplex streaming ASR WebSocket (`run-task` / `finish-task`).
    DashScopeAsrWs,
    /// OpenAI-compatible HTTP multipart transcription (`POST /audio/transcriptions`),
    /// triggered per utterance using local VAD segmentation.
    OpenAiAudioHttp,
    /// Deepgram native live streaming ASR WebSocket (`wss://api.deepgram.com/v1/listen`).
    DeepgramAsrWs,
    /// OpenAI-compatible streaming chat completions (`POST /chat/completions` SSE).
    OpenAiChat,
    /// Aliyun DashScope specialized `qwen-mt-*` translation over OpenAI-compatible HTTP SSE
    /// with `translation_options`.
    DashScopeMt,
    /// Aliyun DashScope Realtime LiveTranslate WebSocket (`session.update` / Base64 PCM).
    DashScopeLiveTranslate,
}

impl ModelProtocol {
    /// Capability category satisfied by this protocol.
    pub fn capability(self) -> ModelCapability {
        match self {
            Self::DashScopeAsrWs | Self::OpenAiAudioHttp | Self::DeepgramAsrWs => {
                ModelCapability::Asr
            }
            Self::OpenAiChat | Self::DashScopeMt => ModelCapability::Translate,
            Self::DashScopeLiveTranslate => ModelCapability::LiveTranslate,
        }
    }

    /// Whether this protocol streams partial results incrementally while audio is still arriving.
    pub fn is_streaming(self) -> bool {
        match self {
            Self::OpenAiAudioHttp => false,
            Self::DashScopeAsrWs
            | Self::DeepgramAsrWs
            | Self::OpenAiChat
            | Self::DashScopeMt
            | Self::DashScopeLiveTranslate => true,
        }
    }

    /// Short Chinese protocol badge label shown in model cards and pickers.
    pub fn display_label(self) -> &'static str {
        match self {
            Self::DashScopeAsrWs => "百炼流式 WS",
            Self::OpenAiAudioHttp => "OpenAI Audio (分句)",
            Self::DeepgramAsrWs => "Deepgram 流式 WS",
            Self::OpenAiChat => "OpenAI Chat 兼容",
            Self::DashScopeMt => "百炼专用翻译",
            Self::DashScopeLiveTranslate => "百炼同传 WS",
        }
    }

    /// Concise one-line protocol hint shown inside the model editor.
    pub fn description(self) -> &'static str {
        match self {
            Self::DashScopeAsrWs => "阿里百炼双工 WebSocket，边说边出字，延迟极低",
            Self::OpenAiAudioHttp => {
                "兼容 /audio/transcriptions（OpenAI / Groq / 中转站），说完停顿后整句转写"
            }
            Self::DeepgramAsrWs => {
                "Deepgram 原生流式 WebSocket（Authorization: Token），边说边出字，支持 Nova-3 多语种"
            }
            Self::OpenAiChat => {
                "兼容 /chat/completions 流式接口，适配绝大多数中转站、OpenAI、DeepSeek、Gemini 等"
            }
            Self::DashScopeMt => "阿里百炼 qwen-mt-* 专用翻译协议（带 translation_options）",
            Self::DashScopeLiveTranslate => "阿里百炼端到端同传 WebSocket，原生支持多说话人区分",
        }
    }

    /// Supported protocols for a given capability, ordered with the most common choice first.
    pub fn for_capability(cap: ModelCapability) -> &'static [Self] {
        match cap {
            ModelCapability::Asr => &[
                Self::OpenAiAudioHttp,
                Self::DeepgramAsrWs,
                Self::DashScopeAsrWs,
            ],
            ModelCapability::Translate => &[Self::OpenAiChat, Self::DashScopeMt],
            ModelCapability::LiveTranslate => &[Self::DashScopeLiveTranslate],
        }
    }

    /// Default protocol when adding a new model under a given provider preset and capability.
    pub fn default_for(preset: ProviderPreset, cap: ModelCapability) -> Self {
        match (preset, cap) {
            (ProviderPreset::Bailian, ModelCapability::Asr) => Self::DashScopeAsrWs,
            (ProviderPreset::Deepgram, ModelCapability::Asr) => Self::DeepgramAsrWs,
            (_, ModelCapability::Asr) => Self::OpenAiAudioHttp,
            (_, ModelCapability::Translate) => Self::OpenAiChat,
            (_, ModelCapability::LiveTranslate) => Self::DashScopeLiveTranslate,
        }
    }

    /// Stable string identifier used for UI selection callbacks.
    pub fn as_id(self) -> &'static str {
        match self {
            Self::DashScopeAsrWs => "dashscope_asr_ws",
            Self::OpenAiAudioHttp => "openai_audio_http",
            Self::DeepgramAsrWs => "deepgram_asr_ws",
            Self::OpenAiChat => "openai_chat",
            Self::DashScopeMt => "dashscope_mt",
            Self::DashScopeLiveTranslate => "dashscope_live_translate",
        }
    }

    /// Parse a protocol identifier produced by [`Self::as_id`].
    pub fn from_id(id: &str) -> Option<Self> {
        match id.trim() {
            "dashscope_asr_ws" => Some(Self::DashScopeAsrWs),
            "openai_audio_http" => Some(Self::OpenAiAudioHttp),
            "deepgram_asr_ws" => Some(Self::DeepgramAsrWs),
            "openai_chat" => Some(Self::OpenAiChat),
            "dashscope_mt" => Some(Self::DashScopeMt),
            "dashscope_live_translate" => Some(Self::DashScopeLiveTranslate),
            _ => None,
        }
    }
}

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
            Self::Custom => "custom",
        }
    }
}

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
    /// Returns `true` for the pinned built-in Aliyun Bailian provider.
    pub fn is_bailian(&self) -> bool {
        self.id == BAILIAN_PROVIDER_ID || self.preset == ProviderPreset::Bailian
    }

    /// Resolve effective API key strictly from persisted config (`self.api_key`).
    pub fn resolve_api_key(&self) -> Option<String> {
        let trimmed = self.api_key.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    }

    /// Returns `true` when this provider is enabled and has credentials ready for calls.
    pub fn is_ready(&self) -> bool {
        self.enabled && self.resolve_api_key().is_some()
    }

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
                    description: "推荐 · 多语种极低延迟流式识别 · 边说边出字".to_string(),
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
            ProviderPreset::OpenAiCompatible | ProviderPreset::Custom => Vec::new(),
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

/// Split a URL into `(path_without_query, optional_non_empty_query)`.
fn split_url_query(url: &str) -> (&str, Option<&str>) {
    match url.split_once('?') {
        Some((path, query)) if !query.is_empty() => (path, Some(query)),
        Some((path, _)) => (path, None),
        None => (url, None),
    }
}

/// Re-attach an optional query string onto `path`.
fn rejoin_url_query(path: &str, query: Option<&str>) -> String {
    match query {
        Some(q) if !q.is_empty() => format!("{path}?{q}"),
        _ => path.to_string(),
    }
}

/// Returns `true` when `path_without_query` looks like an HTTP API base/version prefix
/// (bare host root or ending in `/v1`, `/v2`, `/v1beta`, etc.) rather than a custom full endpoint.
fn is_http_base_prefix(path_without_query: &str) -> bool {
    let trimmed = path_without_query.trim_end_matches('/');
    let after_scheme = trimmed
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(trimmed);
    let Some((_, path)) = after_scheme.split_once('/') else {
        // Bare `scheme://host[:port]` with no path segment.
        return true;
    };
    let path = path.trim_matches('/');
    if path.is_empty() {
        return true;
    }
    let last_seg = path.rsplit('/').next().unwrap_or("");
    matches!(
        last_seg.to_ascii_lowercase().as_str(),
        "v1" | "v2" | "v3" | "v1beta" | "v1alpha" | "openai" | "compatible-mode"
    )
}

/// Derive a concrete HTTP endpoint URL while preserving `?query` parameters, supporting `#`
/// verbatim escapes, and keeping non-standard full paths in `model_override` intact.
fn resolve_http_endpoint(
    provider_base_url: &str,
    model_override: &str,
    default_full_url: &str,
    target_suffix: &str,
    sibling_suffix: &str,
) -> String {
    if !model_override.is_empty() {
        if let Some(verbatim) = model_override.strip_suffix('#') {
            return verbatim.trim().to_string();
        }
        let (path_part, query_part) = split_url_query(model_override);
        let path_trimmed = path_part.trim_end_matches('/');
        if path_trimmed.is_empty() {
            return default_full_url.to_string();
        }
        if path_trimmed.ends_with(target_suffix) {
            return rejoin_url_query(path_trimmed, query_part);
        }
        if is_http_base_prefix(path_trimmed) {
            return rejoin_url_query(&format!("{path_trimmed}{target_suffix}"), query_part);
        }
        // Preserve explicit non-standard full endpoint overrides (e.g. whisper.cpp `/inference`,
        // custom proxy paths, or Azure deployment URLs) verbatim.
        return rejoin_url_query(path_trimmed, query_part);
    }

    if provider_base_url.is_empty() {
        return default_full_url.to_string();
    }
    if let Some(verbatim) = provider_base_url.strip_suffix('#') {
        return verbatim.trim().to_string();
    }
    let (path_part, query_part) = split_url_query(provider_base_url);
    let path_trimmed = path_part.trim_end_matches('/');
    let path_trimmed = path_trimmed
        .strip_suffix(sibling_suffix)
        .unwrap_or(path_trimmed)
        .trim_end_matches('/');
    if path_trimmed.is_empty() {
        return default_full_url.to_string();
    }
    let final_path = if path_trimmed.ends_with(target_suffix) {
        path_trimmed.to_string()
    } else {
        format!("{path_trimmed}{target_suffix}")
    };
    rejoin_url_query(&final_path, query_part)
}

/// Derive the concrete request URL for a model given its parent provider's base URL, optional
/// model-level override, and wire protocol.
///
/// - For HTTP protocols (`OpenAiChat`, `DashScopeMt`, `OpenAiAudioHttp`):
///   - Preserves `?query` parameters (e.g. Azure `?api-version=...` or gateway routing params)
///     instead of appending path suffixes after the query string.
///   - Appends the standard OpenAI path (`/chat/completions` or `/audio/transcriptions`) to
///     `provider_base_url` (or base/version prefixes in `model_override`) if not already present,
///     stripping any mismatched sibling endpoint suffix first.
///   - Preserves explicit non-standard full endpoint paths in `model_override` verbatim (and
///     supports a trailing `#` escape on either URL to disable automatic path appending).
/// - For DashScope WebSocket protocols (`DashScopeAsrWs`, `DashScopeLiveTranslate`), uses an explicit
///   `model_override` verbatim, inherits `provider_base_url` only when it is already a `ws://`/`wss://`
///   URL, and otherwise falls back to the official Bailian WebSocket endpoint (so Bailian's HTTP
///   `compatible-mode/v1` base URL is never mistakenly used for WebSocket handshakes).
pub fn resolve_endpoint_url(
    provider_base_url: &str,
    model_override: &str,
    protocol: ModelProtocol,
) -> String {
    let override_url = model_override.trim();
    let base_url = provider_base_url.trim();
    let is_ws = |u: &str| u.starts_with("wss://") || u.starts_with("ws://");

    match protocol {
        ModelProtocol::DashScopeAsrWs => {
            if !override_url.is_empty() {
                override_url.to_string()
            } else if is_ws(base_url) {
                base_url.to_string()
            } else {
                BAILIAN_ASR_WS_URL.to_string()
            }
        }
        ModelProtocol::DashScopeLiveTranslate => {
            if !override_url.is_empty() {
                override_url.to_string()
            } else if is_ws(base_url) {
                base_url.to_string()
            } else {
                BAILIAN_LIVE_WS_URL.to_string()
            }
        }
        ModelProtocol::DeepgramAsrWs => {
            let raw = if !override_url.is_empty() {
                override_url
            } else {
                base_url
            };
            if raw.is_empty() {
                return DEEPGRAM_LISTEN_WS_URL.to_string();
            }
            let ws_base = if let Some(rest) = raw.strip_prefix("https://") {
                format!("wss://{rest}")
            } else if let Some(rest) = raw.strip_prefix("http://") {
                format!("ws://{rest}")
            } else {
                raw.to_string()
            };
            let (path_part, query_part) = ws_base
                .split_once('?')
                .map(|(p, q)| (p.trim_end_matches('/'), Some(q)))
                .unwrap_or((ws_base.trim_end_matches('/'), None));
            let full_path = if path_part.contains("/listen") {
                path_part.to_string()
            } else if path_part.ends_with("/v1") {
                format!("{path_part}/listen")
            } else {
                format!("{path_part}/v1/listen")
            };
            rejoin_url_query(&full_path, query_part)
        }
        ModelProtocol::OpenAiChat | ModelProtocol::DashScopeMt => resolve_http_endpoint(
            base_url,
            override_url,
            &format!("{BAILIAN_COMPAT_BASE_URL}/chat/completions"),
            "/chat/completions",
            "/audio/transcriptions",
        ),
        ModelProtocol::OpenAiAudioHttp => resolve_http_endpoint(
            base_url,
            override_url,
            "https://api.openai.com/v1/audio/transcriptions",
            "/audio/transcriptions",
            "/chat/completions",
        ),
    }
}

/// Derive the OpenAI-compatible `GET /models` URL from a provider's base URL, preserving any
/// `?query` parameters present on `provider_base_url`.
pub fn resolve_models_list_url(provider_base_url: &str) -> Option<String> {
    let raw = provider_base_url.trim();
    let raw = raw.strip_suffix('#').unwrap_or(raw).trim();
    if raw.is_empty() || (!raw.starts_with("http://") && !raw.starts_with("https://")) {
        return None;
    }
    let (path_part, query_part) = split_url_query(raw);
    let trimmed = path_part.trim_end_matches('/');
    let root = trimmed
        .strip_suffix("/chat/completions")
        .or_else(|| trimmed.strip_suffix("/audio/transcriptions"))
        .or_else(|| trimmed.strip_suffix("/models"))
        .unwrap_or(trimmed)
        .trim_end_matches('/');
    Some(rejoin_url_query(&format!("{root}/models"), query_part))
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
            providers: vec![ProviderConfig::default_bailian()],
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
    /// 3. Empty/dangling model IDs are sanitized cleanly.
    pub fn ensure_invariants(&mut self) {
        if let Some(pos) = self.providers.iter().position(|p| p.id == BAILIAN_PROVIDER_ID) {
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
            if speak.translate_model.trim().to_lowercase().starts_with("qwen-mt") {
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
            if let Some(existing) = bailian
                .models
                .iter()
                .find(|m| m.capability == capability && (m.id == trimmed || m.model_name == trimmed))
            {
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
        for idx in 1..10_000u32 {
            let candidate = format!("{base}-{idx}");
            if !self.providers.iter().any(|p| p.id == candidate) {
                return candidate;
            }
        }
        format!("{base}-extra")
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

    /// Resolve the explicitly selected Speak ASR model (`None` if unset or deleted).
    ///
    /// Never silently falls back to another provider or model so users retain full control over
    /// which provider is invoked and billed.
    pub fn active_speak_asr(&self) -> Option<ResolvedModel> {
        self.resolve_for(self.speak_asr_ref.as_deref(), ModelCapability::Asr)
    }

    /// Resolve the active Speak text translation model (`None` if explicitly unset or not found).
    pub fn active_speak_translate(&self) -> Option<ResolvedModel> {
        self.resolve_for(
            self.speak_translate_ref.as_deref(),
            ModelCapability::Translate,
        )
    }

    /// Resolve the active Translate Live simultaneous translation model.
    pub fn active_translate_live(&self) -> Option<ResolvedModel> {
        self.resolve_for(
            self.translate_live_ref.as_deref(),
            ModelCapability::LiveTranslate,
        )
    }

    /// Resolve the explicitly selected Translate Cascade ASR model (`None` if unset or deleted).
    pub fn active_translate_cascade_asr(&self) -> Option<ResolvedModel> {
        self.resolve_for(
            self.translate_cascade_asr_ref.as_deref(),
            ModelCapability::Asr,
        )
    }

    /// Resolve the active Translate Cascade text translation model.
    pub fn active_translate_cascade_translate(&self) -> Option<ResolvedModel> {
        self.resolve_for(
            self.translate_cascade_translate_ref.as_deref(),
            ModelCapability::Translate,
        )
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

    /// Clear any scenario references pointing to a deleted provider or deleted model.
    pub fn prune_dangling_refs(&mut self) {
        let valid = [
            self.resolve_for(self.speak_asr_ref.as_deref(), ModelCapability::Asr)
                .is_some(),
            self.resolve_for(
                self.speak_translate_ref.as_deref(),
                ModelCapability::Translate,
            )
            .is_some(),
            self.resolve_for(
                self.translate_live_ref.as_deref(),
                ModelCapability::LiveTranslate,
            )
            .is_some(),
            self.resolve_for(
                self.translate_cascade_asr_ref.as_deref(),
                ModelCapability::Asr,
            )
            .is_some(),
            self.resolve_for(
                self.translate_cascade_translate_ref.as_deref(),
                ModelCapability::Translate,
            )
            .is_some(),
        ];
        let mut_slots = [
            &mut self.speak_asr_ref,
            &mut self.speak_translate_ref,
            &mut self.translate_live_ref,
            &mut self.translate_cascade_asr_ref,
            &mut self.translate_cascade_translate_ref,
        ];
        for (slot, ok) in mut_slots.into_iter().zip(valid) {
            if !ok {
                *slot = None;
            }
        }
    }

    fn build_resolved(provider: &ProviderConfig, model: &ModelConfig) -> ResolvedModel {
        let resolved_key = provider.resolve_api_key().unwrap_or_default();
        let is_ready = provider.enabled
            && !resolved_key.is_empty()
            && !model.model_name.trim().is_empty();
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
        assert_eq!(reg.providers.len(), 1);
        assert_eq!(reg.providers[0].id, BAILIAN_PROVIDER_ID);
        assert_eq!(reg.providers[0].preset, ProviderPreset::Bailian);

        let r = reg.readiness();
        assert_eq!(r.asr_total, 2);
        assert_eq!(r.translate_total, 4);
        assert_eq!(r.live_total, 1);
        assert_eq!(r.total_providers, 1);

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
    fn endpoint_derivation_handles_trailing_slashes_and_overrides() {
        assert_eq!(
            resolve_endpoint_url(
                "https://relay.example.com/v1/",
                "",
                ModelProtocol::OpenAiChat
            ),
            "https://relay.example.com/v1/chat/completions"
        );
        assert_eq!(
            resolve_endpoint_url(
                "https://relay.example.com/v1/chat/completions",
                "",
                ModelProtocol::OpenAiChat
            ),
            "https://relay.example.com/v1/chat/completions"
        );
        assert_eq!(
            resolve_endpoint_url(
                "https://api.groq.com/openai/v1",
                "",
                ModelProtocol::OpenAiAudioHttp
            ),
            "https://api.groq.com/openai/v1/audio/transcriptions"
        );
        assert_eq!(
            resolve_endpoint_url(
                "https://relay.example.com/v1",
                "https://stt.custom.net/audio/transcriptions",
                ModelProtocol::OpenAiAudioHttp
            ),
            "https://stt.custom.net/audio/transcriptions"
        );
        assert_eq!(
            resolve_endpoint_url(
                "https://api.deepgram.com/v1",
                "",
                ModelProtocol::DeepgramAsrWs
            ),
            "wss://api.deepgram.com/v1/listen"
        );
        assert_eq!(
            resolve_endpoint_url(
                "wss://api.deepgram.com/v1/listen?language=zh",
                "",
                ModelProtocol::DeepgramAsrWs
            ),
            "wss://api.deepgram.com/v1/listen?language=zh"
        );
        assert_eq!(
            resolve_endpoint_url(
                BAILIAN_COMPAT_BASE_URL,
                "",
                ModelProtocol::DashScopeAsrWs
            ),
            BAILIAN_ASR_WS_URL
        );
        assert_eq!(
            resolve_endpoint_url(
                BAILIAN_COMPAT_BASE_URL,
                "",
                ModelProtocol::DashScopeLiveTranslate
            ),
            BAILIAN_LIVE_WS_URL
        );
        assert_eq!(
            resolve_endpoint_url(
                "wss://custom-ws.example.com/inference",
                "",
                ModelProtocol::DashScopeAsrWs
            ),
            "wss://custom-ws.example.com/inference"
        );
        assert_eq!(
            resolve_endpoint_url(
                "https://relay.example.com/v1/chat/completions",
                "",
                ModelProtocol::OpenAiAudioHttp
            ),
            "https://relay.example.com/v1/audio/transcriptions"
        );
        assert_eq!(
            resolve_endpoint_url(
                "https://relay.example.com/v1/audio/transcriptions",
                "",
                ModelProtocol::OpenAiChat
            ),
            "https://relay.example.com/v1/chat/completions"
        );
        assert_eq!(
            resolve_endpoint_url(
                "https://api.deepgram.com/v1?language=ja",
                "",
                ModelProtocol::DeepgramAsrWs
            ),
            "wss://api.deepgram.com/v1/listen?language=ja"
        );
        assert_eq!(
            resolve_models_list_url("https://relay.example.com/v1/chat/completions").as_deref(),
            Some("https://relay.example.com/v1/models")
        );
        assert_eq!(resolve_models_list_url("wss://example.com/ws"), None);

        // HTTP URLs with `?query` parameters must keep the query after the derived path.
        assert_eq!(
            resolve_endpoint_url(
                "https://xxx.openai.azure.com/openai/deployments/gpt4/chat/completions?api-version=2024-10-21",
                "",
                ModelProtocol::OpenAiChat
            ),
            "https://xxx.openai.azure.com/openai/deployments/gpt4/chat/completions?api-version=2024-10-21"
        );
        assert_eq!(
            resolve_endpoint_url(
                "https://relay.example.com/v1?group=fast",
                "",
                ModelProtocol::OpenAiChat
            ),
            "https://relay.example.com/v1/chat/completions?group=fast"
        );
        assert_eq!(
            resolve_endpoint_url(
                "https://relay.example.com/v1/chat/completions?group=fast",
                "",
                ModelProtocol::OpenAiAudioHttp
            ),
            "https://relay.example.com/v1/audio/transcriptions?group=fast"
        );
        assert_eq!(
            resolve_models_list_url("https://relay.example.com/v1/chat/completions?group=fast")
                .as_deref(),
            Some("https://relay.example.com/v1/models?group=fast")
        );

        // Non-standard full endpoint overrides (e.g. whisper.cpp `/inference` or custom proxy path)
        // must be preserved verbatim, while version-prefix overrides still derive standard paths.
        assert_eq!(
            resolve_endpoint_url(
                "https://relay.example.com/v1",
                "http://127.0.0.1:8080/inference",
                ModelProtocol::OpenAiAudioHttp
            ),
            "http://127.0.0.1:8080/inference"
        );
        assert_eq!(
            resolve_endpoint_url(
                "https://relay.example.com/v1",
                "https://my.proxy.com/api/translate?route=jp",
                ModelProtocol::OpenAiChat
            ),
            "https://my.proxy.com/api/translate?route=jp"
        );
        assert_eq!(
            resolve_endpoint_url(
                "https://relay.example.com/v1",
                "https://other-relay.example.com/v1",
                ModelProtocol::OpenAiChat
            ),
            "https://other-relay.example.com/v1/chat/completions"
        );
        // Trailing `#` forces verbatim endpoint without path suffix appending.
        assert_eq!(
            resolve_endpoint_url(
                "https://my.proxy.com/custom-chat#",
                "",
                ModelProtocol::OpenAiChat
            ),
            "https://my.proxy.com/custom-chat"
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
        assert_eq!(reg.providers[1].id, "relay-1");

        // Even if bailian is removed manually, ensure_invariants restores it at index 0.
        reg.providers.remove(0);
        reg.ensure_invariants();
        assert_eq!(reg.providers[0].id, BAILIAN_PROVIDER_ID);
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

    #[test]
    fn generic_third_party_presets_start_with_zero_default_models() {
        let relay = ProviderConfig::new_from_preset(
            "relay-1".into(),
            ProviderPreset::OpenAiCompatible,
            None,
        );
        assert!(relay.models.is_empty());

        let custom = ProviderConfig::new_from_preset(
            "custom-1".into(),
            ProviderPreset::Custom,
            None,
        );
        assert!(custom.models.is_empty());

        // Official fixed-catalog presets still seed their official models.
        let deepseek = ProviderConfig::new_from_preset(
            "deepseek-1".into(),
            ProviderPreset::DeepSeek,
            None,
        );
        assert!(!deepseek.models.is_empty());

        // Groq preset only seeds Whisper ASR by default.
        let groq = ProviderConfig::new_from_preset("groq-1".into(), ProviderPreset::Groq, None);
        assert_eq!(groq.models.len(), 1);
        assert_eq!(groq.models[0].id, "whisper-large-v3-turbo");
        assert_eq!(groq.models[0].capability, ModelCapability::Asr);
    }
}
