pub mod config;
pub mod events;
pub mod hotkey;
pub mod logging;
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
pub use osc::{OscClient, OscError};
pub use usage::{
    detailed_token_cost_cny, format_cny, format_model_price_rate, format_tokens_compact,
    is_beijing_off_peak, model_price_tooltip, model_token_prices_per_million_cny, token_cost_cny,
    token_cost_cny_at, ModelUsageEntry, SharedUsageStore, UsageSnapshot, UsageStats,
};
