//! Shared pure-Rust domain layer for VRCMuteHelper.
//!
//! Contains all OS- and UI-agnostic models and utilities shared across workspace crates:
//! - [`config`]: Persistent application settings (`config.json`) with atomic write and defaults.
//! - [`models`]: Multi-provider model registry, wire protocol metadata, and endpoint resolution.
//! - [`local_models`]: Built-in local model catalog, storage paths, hardware profiles, and download routing.
//! - [`usage`]: Shared token/CNY cost ledger (`usage.json`) with daily/monthly rollover.
//! - [`events`]: Cross-layer application events and 3D HUD pose descriptors.
//! - [`history`]: Daily-partitioned JSONL Speak & Translate history store (`history/YYYY-MM-DD.jsonl`).
//! - [`hotkey`]: Parsing, validation, and formatting for Windows global/contextual hotkeys.
//! - [`osc`]: VRChat UDP OSC client (`/chatbox/input`, `/chatbox/typing`) and packet encoders.
//! - [`markdown`]: Lightweight CommonMark/GFM subset parser for release notes and help dialogs.
//! - [`logging`]: Console + daily rotating log file + optional `--debug` tracing setup.

pub mod config;
pub mod events;
pub mod history;
pub mod hotkey;
pub mod local_models;
pub mod logging;
pub mod markdown;
pub mod models;
pub mod osc;
#[cfg(test)]
mod test_dir;
pub mod usage;

pub use config::{
    AppConfig, AudioConfig, ConfigError, DesktopEditTranslateMode, DesktopModeConfig,
    DesktopWindowRect, HistoryConfig, OscConfig, SettingsVrWindowConfig, SpeakProviderConfig,
    SpeakWindowConfig, TranslateCaptureMode, TranslateMode, TranslateProviderConfig,
    TranslateWindowConfig, WindowAnchorMode, WindowsConfig,
};
pub use events::{AppEvent, HudKind, WindowPose};
pub use history::{
    history_dir_beside_config, parse_date_key, HistoryEntry, HistoryKind, HistoryTranslation,
    SharedHistoryStore,
};
pub use local_models::{
    builtin_local_models, default_local_models_dir, find_local_model_spec, join_mirror_file_url,
    LocalDownloadCandidate, LocalDownloadPayload, LocalDownloadSource,
    LocalHardwareProfile, LocalModelMirrorFile, LocalModelSpec, LocalModelsConfig,
    LocalRuntimeCheck, LocalRuntimeKind, SherpaAsrLayout, BUILTIN_LOCAL_MODELS, DEFAULT_IDLE_UNLOAD_SECS,
    DEFAULT_LOCAL_BASE_URL, LLAMA_CPP_PINNED_ASSET_NAME, LLAMA_CPP_PINNED_DOWNLOAD_URL,
    LLAMA_CPP_PINNED_TAG, LLAMA_CPP_RELEASES_PAGE_URL, LOCAL_PROVIDER_ID, MAX_IDLE_UNLOAD_SECS,
    MIN_IDLE_UNLOAD_SECS, SHERPA_ONNX_PINNED_ASSET_NAME, SHERPA_ONNX_PINNED_DOWNLOAD_URL,
    SHERPA_ONNX_PINNED_TAG, SHERPA_ONNX_RELEASES_PAGE_URL,
};
pub use hotkey::{
    format_hotkey_button_badge, format_hotkey_display, is_modifier_vk, vk_to_label, HotkeySpec,
};
pub use models::{
    default_bailian_models, make_model_ref, resolve_endpoint_url, resolve_models_list_url,
    split_model_ref, CapabilityReadiness, ModelCapability, ModelConfig, ModelProtocol,
    ModelEdit, ModelEditError, ModelRegistry, ModelSlot, ProviderConfig, ProviderEdit, ProviderPreset,
    ResolvedModel, BAILIAN_ASR_WS_URL,
    BAILIAN_COMPAT_BASE_URL, BAILIAN_LIVE_WS_URL, BAILIAN_PROVIDER_ID, DEEPGRAM_LISTEN_WS_URL,
};
pub use osc::{OscClient, OscError};
pub use usage::{
    detailed_token_cost_cny, format_cny, format_model_price_rate, format_tokens_compact,
    is_beijing_off_peak, known_model_token_prices_per_million_cny, model_price_tooltip,
    model_price_tooltip_title, model_token_prices_per_million_cny, token_cost_cny,
    token_cost_cny_at, ModelUsageEntry,
    SharedUsageStore, UsageSnapshot, UsageStats,
};
