//! Multi-provider model registry, protocol definitions, endpoint resolution, and legacy migration.
//!
//! Separates the supply side ([`ProviderConfig`] -> [`ModelConfig`]) from the consumption side
//! (Speak / Translate scenario bindings stored as `"{provider_id}::{model_id}"` references).
//!
//! Built-in Aliyun Bailian (`"bailian"`) is always pinned at index 0 so first-time users can
//! follow the 5-minute API key onboarding, while third-party relays, official OpenAI/DeepSeek/Groq
//! endpoints, and future local engines plug into the same unified model pool.

//! `protocol` and `presets` describe the catalog; `provider` holds persisted entries.
//! `registry` resolves them through `endpoint`, while `slot` owns scenario bindings and
//! `edit` validates mutations. `migration` adapts legacy flat configuration fields.

mod edit;
mod endpoint;
mod migration;
mod presets;
mod protocol;
mod provider;
mod registry;
mod slot;

pub use edit::{ModelEdit, ModelEditError, ProviderEdit};
pub use endpoint::{resolve_endpoint_url, resolve_models_list_url};
pub use presets::{ProviderPreset, default_bailian_models};
pub use protocol::{ModelCapability, ModelProtocol};
pub use provider::{ModelConfig, ProviderConfig};
pub use registry::{
    CapabilityReadiness, ModelRegistry, ResolvedModel, make_model_ref, split_model_ref,
};
pub use slot::ModelSlot;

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
