//! Model capabilities and wire protocols shared by the registry and adapters.
use super::ProviderPreset;
use serde::{Deserialize, Serialize};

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

impl ModelCapability {
    /// Suggest a capability for a discovered wire name. Unknown names default to text
    /// translation; the protocol chosen by the user determines the saved capability.
    pub fn guess(model_name: &str) -> Self {
        let lower = model_name.trim().to_lowercase();
        if lower.contains("livetranslate") {
            ModelCapability::LiveTranslate
        } else if lower.contains("whisper")
            || lower.contains("asr")
            || lower.contains("transcribe")
            || lower.contains("paraformer")
            || lower.contains("sensevoice")
            || lower.contains("stt")
            || lower.starts_with("nova-")
            || lower == "enhanced"
        {
            ModelCapability::Asr
        } else {
            ModelCapability::Translate
        }
    }
}
