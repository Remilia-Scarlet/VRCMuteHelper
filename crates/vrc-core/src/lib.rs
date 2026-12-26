//! Shared pure-Rust domain layer for VRCMuteHelper.
//!
//! Contains all OS- and UI-agnostic models and utilities shared across workspace crates:
//! - [`config`]: Persistent application settings (`config.json`) with atomic write and defaults.
//! - [`models`]: Multi-provider model registry, wire protocol metadata, and endpoint resolution.
//! - [`usage`]: Shared token/CNY cost ledger (`usage.json`) with daily/monthly rollover.
//! - [`events`]: Cross-layer application events and 3D HUD pose descriptors.
//! - [`hotkey`]: Parsing, validation, and formatting for Windows global/contextual hotkeys.
//! - [`osc`]: VRChat UDP OSC client (`/chatbox/input`, `/chatbox/typing`) and packet encoders.
//! - [`markdown`]: Lightweight CommonMark/GFM subset parser for release notes and help dialogs.
//! - [`logging`]: Console + daily rotating log file + optional `--debug` tracing setup.

pub mod config;
pub mod events;
pub mod hotkey;
pub mod logging;
pub mod markdown;
pub mod models;
pub mod osc;
#[cfg(test)]
mod test_dir;
pub mod usage;

pub use config::{
    AppConfig, AudioConfig, ConfigError, DesktopEditTranslateMode, DesktopModeConfig,
    DesktopWindowRect, OscConfig, SettingsVrWindowConfig, SpeakProviderConfig, SpeakWindowConfig,
    TranslateCaptureMode, TranslateMode, TranslateProviderConfig, TranslateWindowConfig,
    WindowAnchorMode, WindowsConfig,
};
pub use events::{AppEvent, HudKind, WindowPose};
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
    model_token_prices_per_million_cny, token_cost_cny, token_cost_cny_at, ModelUsageEntry,
    SharedUsageStore, UsageSnapshot, UsageStats,
};
