pub mod config;
pub mod events;
pub mod hotkey;
pub mod logging;
pub mod osc;
pub mod usage;

pub use config::{
    AppConfig, AudioConfig, ConfigError, DesktopModeConfig, DesktopWindowRect, OscConfig,
    SettingsVrWindowConfig, SpeakProviderConfig, SpeakWindowConfig, TranslateCaptureMode,
    TranslateMode, TranslateProviderConfig, TranslateWindowConfig, WindowAnchorMode, WindowsConfig,
};
pub use events::{AppEvent, HudKind, WindowPose};
pub use hotkey::{format_hotkey_display, is_modifier_vk, vk_to_label, HotkeySpec};
pub use osc::{OscClient, OscError};
pub use usage::{
    detailed_token_cost_cny, format_cny, format_tokens_compact, model_token_prices_per_million_cny,
    token_cost_cny, SharedUsageStore, UsageSnapshot, UsageStats,
};
