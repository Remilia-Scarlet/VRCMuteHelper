//! Persistent application configuration (`config.json`), defaults, and legacy migrations.
//!
//! Configuration is stored under `%AppData%\VRCMuteHelper\config.json` (or beside the executable
//! in portable mode) and written atomically via `.json.tmp` rename. Unknown or missing fields fall
//! back to sensible defaults via `#[serde(default)]` for forward/backward compatibility.

use std::fs;
use std::path::{Path, PathBuf};

use directories::BaseDirs;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::local_models::LocalModelsConfig;
use crate::models::{ModelEditError, ModelRegistry};

const DEFAULT_ASR_MODEL: &str = "qwen-audio-3.1-asr-flash-streaming";
const DEFAULT_LIVE_TRANSLATE_MODEL: &str = "qwen3.8-livetranslate-flash-realtime";

/// Errors returned when locating, reading, parsing, serializing, or atomically saving `config.json` / `usage.json`.
#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to determine config directory")]
    NoConfigDir,
    #[error("failed to read config file {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to write config file {path}: {source}")]
    Write {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to parse config JSON {path}: {source}")]
    Parse {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("failed to serialize config JSON: {0}")]
    Serialize(#[from] serde_json::Error),
}

/// Root application configuration persisted in `config.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AppConfig {
    pub osc: OscConfig,
    pub audio: AudioConfig,
    pub models: ModelRegistry,
    pub local_models: LocalModelsConfig,
    pub speak_provider: SpeakProviderConfig,
    pub translate_provider: TranslateProviderConfig,
    pub windows: WindowsConfig,
    pub desktop: DesktopModeConfig,
    pub history: HistoryConfig,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            osc: OscConfig::default(),
            audio: AudioConfig::default(),
            models: ModelRegistry::default(),
            local_models: LocalModelsConfig::default(),
            speak_provider: SpeakProviderConfig::default(),
            translate_provider: TranslateProviderConfig::default(),
            windows: WindowsConfig::default(),
            desktop: DesktopModeConfig::default(),
            history: HistoryConfig::default(),
        }
    }
}

/// Persistent settings for local Speak & Translate history recording.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct HistoryConfig {
    /// Master switch for recording finalized Speak utterances and Translate subtitles.
    pub enabled: bool,
    /// Number of days to retain daily `.jsonl` files (`0` = keep forever; default `30`).
    pub retention_days: u32,
}

impl Default for HistoryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            retention_days: 30,
        }
    }
}

/// VRChat OSC delivery, auto-send, character limit, and rate-limiting settings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct OscConfig {
    pub host: String,
    pub port: u16,
    pub send_typing_indicator: bool,
    pub auto_send: bool,
    pub max_chars_per_message: usize,
    pub min_send_interval_ms: u64,
}

impl Default for OscConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: 9000,
            send_typing_indicator: true,
            auto_send: false,
            max_chars_per_message: 144,
            min_send_interval_ms: 1500,
        }
    }
}

/// Audio source strategy used by the Translate channel to capture other players' speech.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TranslateCaptureMode {
    /// Capture only the configured target process tree (default `VRChat.exe`) via WASAPI process loopback.
    ProcessLoopback,
    /// Capture full system mix from a playback output device via `cpal` loopback.
    PlaybackDevice,
}

/// Microphone, loopback capture, and local neural VAD gating settings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AudioConfig {
    pub microphone_device: String,
    pub translate_capture_mode: TranslateCaptureMode,
    pub target_process_name: String,
    pub fallback_playback_device: String,
    pub vad_sensitivity: f32,
    /// Silence required to end speech, in milliseconds (default 800, capped at 1500).
    pub vad_silence_threshold_ms: u64,
    /// Audio retained before speech onset, in milliseconds (default 300, capped at 500).
    pub pre_roll_ms: u64,
}

impl AudioConfig {
    /// Maximum VAD hangover in milliseconds, matching the settings slider.
    pub const MAX_VAD_SILENCE_MS: u64 = 1500;
    /// Maximum pre-roll in milliseconds, bounding the per-stream PCM buffer.
    pub const MAX_PRE_ROLL_MS: u64 = 500;
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            microphone_device: "default".to_string(),
            translate_capture_mode: TranslateCaptureMode::ProcessLoopback,
            target_process_name: "VRChat.exe".to_string(),
            fallback_playback_device: "default".to_string(),
            vad_sensitivity: 0.5,
            vad_silence_threshold_ms: 800,
            pre_roll_ms: 300,
        }
    }
}

/// Speak-channel STT, outbound multi-language translation toggles, and legacy Bailian endpoint fields.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SpeakProviderConfig {
    pub provider: String,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub translate_base_url: String,
    pub translate_model: String,
    pub translate_en: bool,
    pub translate_ja: bool,
    pub translate_ko: bool,
    pub send_translation_only: bool,
    pub language_hints: Vec<String>,
    pub semantic_punctuation_enabled: bool,
    pub max_sentence_silence_ms: u32,
}

impl Default for SpeakProviderConfig {
    fn default() -> Self {
        Self {
            provider: "dashscope_paraformer".to_string(),
            base_url: "wss://dashscope.aliyuncs.com/api-ws/v1/inference".to_string(),
            api_key: String::new(),
            model: DEFAULT_ASR_MODEL.to_string(),
            translate_base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1".to_string(),
            translate_model: "deepseek-v4.1-flash".to_string(),
            translate_en: false,
            translate_ja: false,
            translate_ko: false,
            send_translation_only: false,
            language_hints: vec!["zh".to_string(), "en".to_string()],
            semantic_punctuation_enabled: false,
            max_sentence_silence_ms: 600,
        }
    }
}

impl SpeakProviderConfig {
    /// Resolve API key strictly from `config.json`.
    pub fn resolve_api_key(&self) -> Option<String> {
        let trimmed = self.api_key.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    }
}

/// Pipeline strategy for translating incoming speech on the Translate HUD.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TranslateMode {
    /// Plan A: End-to-end realtime simultaneous translation (`qwen3.8-livetranslate-flash-realtime`)
    /// with native multi-speaker diarization.
    LiveTranslate,
    /// Plan B: Cascade `qwen-audio-3.1-asr-flash-streaming` + fast streaming text translation
    /// (`qwen-mt-flash` / `qwen-mt-lite` / `deepseek-v4.1-flash` / `qwen3.8-flash`).
    CascadeAsrMt,
}

impl Default for TranslateMode {
    fn default() -> Self {
        Self::CascadeAsrMt
    }
}

/// Translate-channel mode selection, subtitle display toggles, and legacy Bailian endpoint fields.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct TranslateProviderConfig {
    pub provider: String,
    pub mode: TranslateMode,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub cascade_asr_base_url: String,
    pub cascade_asr_model: String,
    pub cascade_translate_base_url: String,
    pub cascade_translate_model: String,
    pub target_language: String,
    pub enable_speaker_diarization: bool,
    pub skip_chinese_translation: bool,
    pub idle_timeout_secs: u64,
}

impl Default for TranslateProviderConfig {
    fn default() -> Self {
        Self {
            provider: "dashscope_live_translate".to_string(),
            mode: TranslateMode::CascadeAsrMt,
            base_url: "wss://dashscope.aliyuncs.com/api-ws/v1/realtime".to_string(),
            api_key: String::new(),
            model: DEFAULT_LIVE_TRANSLATE_MODEL.to_string(),
            cascade_asr_base_url: "wss://dashscope.aliyuncs.com/api-ws/v1/inference".to_string(),
            cascade_asr_model: DEFAULT_ASR_MODEL.to_string(),
            cascade_translate_base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1"
                .to_string(),
            cascade_translate_model: "deepseek-v4.1-flash".to_string(),
            target_language: "zh".to_string(),
            enable_speaker_diarization: true,
            skip_chinese_translation: true,
            idle_timeout_secs: 25,
        }
    }
}

impl TranslateProviderConfig {
    /// Resolve Bailian API key strictly from `config.json`:
    /// 1. `translate_provider.api_key` if non-empty;
    /// 2. `fallback_speak_key` (typically `speak_provider.api_key`) if non-empty.
    pub fn resolve_api_key(&self, fallback_speak_key: &str) -> Option<String> {
        let trimmed = self.api_key.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
        let speak_trimmed = fallback_speak_key.trim();
        (!speak_trimmed.is_empty()).then(|| speak_trimmed.to_string())
    }
}

/// Reference frame used to anchor VR HUD overlays in SteamVR.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WindowAnchorMode {
    /// Fixed in the camera's world space (Standing tracking universe); stays stationary in VRChat world when turning head.
    World,
    /// Fixed relative to the HMD view; follows the player's head rotation.
    Hmd,
}

impl Default for WindowAnchorMode {
    fn default() -> Self {
        Self::World
    }
}

/// VR overlay anchor mode, startup behavior, and per-window 3D pose settings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct WindowsConfig {
    pub anchor_mode: WindowAnchorMode,
    /// Whether the integrated VR virtual keyboard drawer opens expanded by default
    /// whenever the Speak HUD is shown (independent of `osc.auto_send`).
    pub vr_keyboard_default_open: bool,
    /// Whether VR Mode automatically opens both Speak and Translate HUDs on startup.
    pub auto_open_huds_on_startup: bool,
    pub speak: SpeakWindowConfig,
    pub translate: TranslateWindowConfig,
    pub settings: SettingsVrWindowConfig,
}

impl Default for WindowsConfig {
    fn default() -> Self {
        Self {
            anchor_mode: WindowAnchorMode::World,
            vr_keyboard_default_open: false,
            auto_open_huds_on_startup: true,
            speak: SpeakWindowConfig::default(),
            translate: TranslateWindowConfig::default(),
            settings: SettingsVrWindowConfig::default(),
        }
    }
}

/// Persisted VR pose for the in-VR Settings overlay panel.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SettingsVrWindowConfig {
    pub offset_x: f32,
    pub offset_y: f32,
    pub offset_z: f32,
    pub pitch_deg: f32,
    pub yaw_deg: f32,
    pub width_meters: f32,
    pub opacity: f32,
}

impl Default for SettingsVrWindowConfig {
    fn default() -> Self {
        Self {
            offset_x: 0.0,
            offset_y: 0.0,
            offset_z: -0.92,
            pitch_deg: 0.0,
            yaw_deg: 0.0,
            width_meters: 0.58,
            opacity: 0.94,
        }
    }
}

/// Persisted VR 3D pose, opacity, font size, and lock state for the Speak HUD.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SpeakWindowConfig {
    pub offset_x: f32,
    pub offset_y: f32,
    pub offset_z: f32,
    pub pitch_deg: f32,
    pub yaw_deg: f32,
    pub width_meters: f32,
    pub aspect_ratio: f32,
    pub opacity: f32,
    pub font_size: f32,
    pub locked: bool,
}

impl Default for SpeakWindowConfig {
    fn default() -> Self {
        Self {
            offset_x: 0.0,
            offset_y: -0.18,
            offset_z: -0.85,
            pitch_deg: 8.0,
            yaw_deg: 0.0,
            width_meters: 0.42,
            aspect_ratio: 2.4,
            opacity: 0.78,
            font_size: 22.0,
            locked: false,
        }
    }
}

/// Persisted VR 3D pose, opacity, font size, and lock state for the Translate HUD.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct TranslateWindowConfig {
    pub offset_x: f32,
    pub offset_y: f32,
    pub offset_z: f32,
    pub pitch_deg: f32,
    pub yaw_deg: f32,
    pub width_meters: f32,
    pub aspect_ratio: f32,
    pub opacity: f32,
    pub font_size: f32,
    pub locked: bool,
}

impl Default for TranslateWindowConfig {
    fn default() -> Self {
        Self {
            offset_x: -0.22,
            offset_y: 0.14,
            offset_z: -0.95,
            pitch_deg: -4.0,
            yaw_deg: 12.0,
            width_meters: 0.48,
            aspect_ratio: 1.8,
            opacity: 0.72,
            font_size: 20.0,
            locked: false,
        }
    }
}

/// Persisted geometry and lock state for a floating desktop overlay window.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct DesktopWindowRect {
    /// Saved screen X coordinate (`None` = auto-place on primary monitor work area).
    pub x: Option<i32>,
    /// Saved screen Y coordinate (`None` = auto-place on primary monitor work area).
    pub y: Option<i32>,
    pub width: u32,
    pub height: u32,
    /// When `true` in Desktop Mode, the overlay becomes click-through (`WS_EX_TRANSPARENT`).
    pub locked: bool,
}

impl Default for DesktopWindowRect {
    fn default() -> Self {
        Self::speak_default()
    }
}

impl DesktopWindowRect {
    /// Default desktop floating geometry for the Speak overlay (`700x290`, auto-positioned).
    pub fn speak_default() -> Self {
        Self {
            x: None,
            y: None,
            width: 700,
            height: 290,
            locked: false,
        }
    }

    /// Default desktop floating geometry for the Translate overlay (`760x360`, auto-positioned).
    pub fn translate_default() -> Self {
        Self {
            x: None,
            y: None,
            width: 760,
            height: 360,
            locked: false,
        }
    }
}

/// Controls when manual Speak draft edits in Desktop Mode trigger translation.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DesktopEditTranslateMode {
    /// Automatically re-translate the edited draft after a short typing pause (~600ms) for live preview.
    AutoDebounce,
    /// Skip live re-translation while editing and translate once when sending to Chatbox.
    OnSendOnly,
}

impl Default for DesktopEditTranslateMode {
    fn default() -> Self {
        Self::AutoDebounce
    }
}

/// Configuration for VRChat Desktop Mode (non-VR floating layered overlays + global hotkeys).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct DesktopModeConfig {
    /// Global hotkey to toggle the desktop Speak overlay (empty string disables).
    pub hotkey_toggle_speak: String,
    /// Global hotkey to toggle the desktop Translate overlay (empty string disables).
    pub hotkey_toggle_translate: String,
    /// Global hotkey to toggle mouse click-through / lock on desktop overlays (empty string disables).
    pub hotkey_toggle_click_through: String,
    /// Contextual hotkey to send current Speak draft to Chatbox in manual desktop mode (empty string disables).
    pub hotkey_send_chatbox: String,
    /// Contextual hotkey to clear current Speak draft in manual desktop mode (empty string disables).
    pub hotkey_clear_draft: String,
    /// Master opacity (0.30..=1.0) applied to desktop layered overlays.
    pub opacity: f32,
    /// Keep desktop overlays always-on-top (`HWND_TOPMOST`).
    pub always_on_top: bool,
    /// Whether Desktop Mode automatically opens both Speak and Translate overlays on startup.
    pub auto_open_huds_on_startup: bool,
    /// When to re-translate manual Speak draft edits in Desktop Mode (`auto_debounce` or `on_send_only`).
    pub edit_translate_mode: DesktopEditTranslateMode,
    pub speak: DesktopWindowRect,
    pub translate: DesktopWindowRect,
}

impl Default for DesktopModeConfig {
    fn default() -> Self {
        Self {
            hotkey_toggle_speak: "Alt+1".to_string(),
            hotkey_toggle_translate: "Alt+2".to_string(),
            hotkey_toggle_click_through: "Alt+3".to_string(),
            hotkey_send_chatbox: "Enter".to_string(),
            hotkey_clear_draft: "Backspace".to_string(),
            opacity: 0.90,
            always_on_top: true,
            auto_open_huds_on_startup: true,
            edit_translate_mode: DesktopEditTranslateMode::default(),
            speak: DesktopWindowRect::speak_default(),
            translate: DesktopWindowRect::translate_default(),
        }
    }
}

impl AppConfig {
    /// Apply a batch of catalog edits atomically. A failed operation discards the entire batch;
    /// the returned flag is true only if the registry changed and legacy fields were updated.
    /// Stage just the registry so unrelated live HUD preferences are never restored from a copy.
    pub fn edit_models<T>(
        &mut self,
        edit: impl FnOnce(&mut ModelRegistry) -> Result<T, ModelEditError>,
    ) -> Result<(T, bool), ModelEditError> {
        let mut next = self.models.clone();
        let value = edit(&mut next)?;
        let changed = next != self.models;
        if changed {
            self.models = next;
            self.sync_model_settings();
        }
        Ok((value, changed))
    }

    /// Switch the incoming translation pipeline and refresh the same compatibility fields as
    /// a catalog edit. Loaded files can contain stale flat settings alongside a valid registry.
    pub fn set_translate_mode(&mut self, mode: TranslateMode) {
        self.translate_provider.mode = mode;
        self.sync_model_settings();
    }

    fn sync_model_settings(&mut self) {
        self.models
            .sync_legacy_configs(&mut self.speak_provider, &mut self.translate_provider);
    }

    /// Resolve the default config path:
    /// 1. Portable mode: `config.json` next to the executable if it already exists.
    /// 2. Standard mode: `%AppData%\VRCMuteHelper\config.json`.
    pub fn resolve_path() -> Result<PathBuf, ConfigError> {
        if let Ok(exe_path) = std::env::current_exe() {
            if let Some(exe_dir) = exe_path.parent() {
                let portable = exe_dir.join("config.json");
                if portable.exists() {
                    return Ok(portable);
                }
            }
        }

        let base_dirs = BaseDirs::new().ok_or(ConfigError::NoConfigDir)?;
        Ok(base_dirs
            .config_dir()
            .join("VRCMuteHelper")
            .join("config.json"))
    }

    /// Load config from `path`, or create and persist default config if missing.
    pub fn load_or_create(path: &Path) -> Result<Self, ConfigError> {
        if !path.exists() {
            let cfg = Self::default();
            cfg.save(path)?;
            return Ok(cfg);
        }
        Self::load(path)
    }

    /// Load config from an existing JSON file, automatically migrating retired legacy model IDs,
    /// legacy single-provider credentials into `models`, enabling local VAD and capping its timings.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let raw = fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        let raw_val: serde_json::Value =
            serde_json::from_str(&raw).map_err(|source| ConfigError::Parse {
                path: path.to_path_buf(),
                source,
            })?;
        let has_models_section = raw_val
            .as_object()
            .is_some_and(|obj| obj.contains_key("models"));
        let mut cfg: Self = serde_json::from_value(raw_val).map_err(|source| ConfigError::Parse {
            path: path.to_path_buf(),
            source,
        })?;
        for model in [
            &mut cfg.speak_provider.model,
            &mut cfg.translate_provider.cascade_asr_model,
        ] {
            if model.trim().eq_ignore_ascii_case("paraformer-realtime-v2") {
                *model = DEFAULT_ASR_MODEL.to_string();
            }
        }
        // Migrate retired Phase 1 placeholder `qwen3.5-livetranslate-flash-realtime` to 3.8
        // (which adds native speaker diarization and 1M free tokens at the exact same pricing).
        if cfg
            .translate_provider
            .model
            .trim()
            .eq_ignore_ascii_case("qwen3.5-livetranslate-flash-realtime")
        {
            cfg.translate_provider.model = DEFAULT_LIVE_TRANSLATE_MODEL.to_string();
        }
        if has_models_section {
            cfg.models.ensure_invariants();
        } else {
            cfg.models =
                ModelRegistry::migrate_from_legacy(&cfg.speak_provider, &cfg.translate_provider);
        }
        // Hand-edited files bypass the sliders. Preserve shorter custom timings.
        cfg.audio.pre_roll_ms = cfg.audio.pre_roll_ms.min(AudioConfig::MAX_PRE_ROLL_MS);
        cfg.audio.vad_silence_threshold_ms = cfg
            .audio
            .vad_silence_threshold_ms
            .min(AudioConfig::MAX_VAD_SILENCE_MS);
        Ok(cfg)
    }

    /// Atomically write config JSON (write temp file then rename).
    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|source| ConfigError::Write {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let json = serde_json::to_string_pretty(self)?;
        let tmp_path = path.with_extension("json.tmp");
        fs::write(&tmp_path, json).map_err(|source| ConfigError::Write {
            path: tmp_path.clone(),
            source,
        })?;
        fs::rename(&tmp_path, path).map_err(|source| ConfigError::Write {
            path: path.to_path_buf(),
            source,
        })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_dir::TestDir;

    #[test]
    fn model_batch_rolls_back_connections_and_only_syncs_legacy_fields_on_commit() {
        use crate::{ProviderEdit, ProviderPreset, BAILIAN_PROVIDER_ID};
        let mut cfg = AppConfig::default();
        let relay = cfg.models.add_provider(ProviderPreset::Custom).unwrap();
        cfg.speak_provider.translate_ko = true;
        cfg.translate_provider.target_language = "ja".into();
        let draft = ProviderEdit {
            name: "Relay".into(),
            enabled: true,
            base_url: "https://relay.example".into(),
            api_key: " new-key ".into(),
        };
        let before = cfg.clone();
        let apply = |models: &mut ModelRegistry| {
            models.update_provider(BAILIAN_PROVIDER_ID, &draft)?;
            models.update_provider(&relay, &draft)
        };
        let result = cfg.edit_models(|models| {
            apply(models)?;
            models.update_provider("deleted", &draft)
        });
        assert_eq!(result, Err(ModelEditError::ProviderNotFound));
        assert_eq!(cfg, before);
        assert_eq!(cfg.edit_models(apply), Ok(((), true)));
        assert_eq!(cfg.speak_provider.api_key, "new-key");
        assert_eq!(cfg.models.provider(&relay).unwrap().api_key, "new-key");
        assert!(cfg.speak_provider.translate_ko);
        assert_eq!(cfg.translate_provider.target_language, "ja");
        assert_eq!(cfg.edit_models(apply), Ok(((), false)));
    }

    #[test]
    fn load_ignores_legacy_show_original_text_field() {
        let dir = TestDir::new();
        let path = dir.join("config.json");
        let raw = r#"{
            "translate_provider": {
                "show_original_text": false,
                "target_language": "zh"
            }
        }"#;
        fs::write(&path, raw).unwrap();
        let cfg = AppConfig::load(&path).expect("legacy config must still load");
        assert_eq!(cfg.translate_provider.target_language, "zh");
    }

    #[test]
    fn default_config_round_trip() {
        let dir = TestDir::new();
        let path = dir.join("config.json");

        let created = AppConfig::load_or_create(&path).expect("create default config");
        assert_eq!(created, AppConfig::default());

        let loaded = AppConfig::load(&path).expect("reload config");
        assert_eq!(loaded, created);
    }

    #[test]
    fn load_migrates_retired_models_without_rewriting_config() {
        let dir = TestDir::new();
        let path = dir.join("config.json");
        let raw = r#"{
            "speak_provider": {
                "model": "paraformer-realtime-v2",
                "translate_model": "paraformer-realtime-v2"
            },
            "translate_provider": {
                "model": "qwen3.5-livetranslate-flash-realtime",
                "cascade_asr_model": "  PARAFORMER-REALTIME-V2 ",
                "cascade_translate_model": "custom-mt"
            }
        }"#;
        fs::write(&path, raw).unwrap();
        let cfg = AppConfig::load(&path).unwrap();
        assert_eq!(
            cfg.speak_provider.model,
            "qwen-audio-3.1-asr-flash-streaming"
        );
        assert_eq!(
            cfg.translate_provider.cascade_asr_model,
            cfg.speak_provider.model
        );
        assert_eq!(
            cfg.translate_provider.model,
            "qwen3.8-livetranslate-flash-realtime"
        );
        assert_eq!(cfg.speak_provider.translate_model, "paraformer-realtime-v2");
        assert_eq!(cfg.translate_provider.cascade_translate_model, "custom-mt");
        assert_eq!(fs::read_to_string(&path).unwrap(), raw);
    }

    #[test]
    fn load_preserves_custom_models_and_reports_invalid_json() {
        let dir = TestDir::new();
        let path = dir.join("config.json");
        let raw = r#"{
            "speak_provider": {"model": "paraformer-realtime-v2-custom"},
            "translate_provider": {
                "model": "qwen3.5-livetranslate-flash-realtime-custom",
                "cascade_asr_model": " custom-asr "
            }
        }"#;
        fs::write(&path, raw).unwrap();
        let cfg = AppConfig::load_or_create(&path).unwrap();
        let mut expected = serde_json::from_str::<AppConfig>(raw).unwrap();
        expected.models =
            ModelRegistry::migrate_from_legacy(&expected.speak_provider, &expected.translate_provider);
        assert_eq!(cfg, expected);
        assert_eq!(
            cfg.models.speak_asr_ref.as_deref(),
            Some("bailian::paraformer-realtime-v2-custom")
        );
        assert_eq!(
            cfg.models.translate_live_ref.as_deref(),
            Some("bailian::qwen3.5-livetranslate-flash-realtime-custom")
        );
        assert_eq!(
            cfg.models.translate_cascade_asr_ref.as_deref(),
            Some("bailian::custom-asr")
        );

        fs::write(&path, "{").unwrap();
        assert!(matches!(
            AppConfig::load_or_create(&path),
            Err(ConfigError::Parse { .. })
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), "{");
    }

    #[test]
    fn load_caps_vad_timings_without_rewriting_custom_values() {
        let dir = TestDir::new();
        let path = dir.join("config.json");
        for (pre_roll, silence, expected) in [
            (u64::MAX, u64::MAX, (500, 1500)),
            (501, 950, (500, 950)),
            (250, 1501, (250, 1500)),
            (64, 48, (64, 48)),
        ] {
            let json = serde_json::json!({"audio": {
                "pre_roll_ms": pre_roll,
                "vad_silence_threshold_ms": silence,
            }});
            fs::write(&path, json.to_string()).unwrap();
            let audio = AppConfig::load(&path).unwrap().audio;
            assert_eq!((audio.pre_roll_ms, audio.vad_silence_threshold_ms), expected);
        }
    }

    #[test]
    fn load_ignores_legacy_local_vad_enabled_field() {
        let dir = TestDir::new();
        let path = dir.join("config.json");
        let raw = r#"{
            "audio": {
                "local_vad_enabled": false,
                "vad_sensitivity": 0.65
            }
        }"#;
        fs::write(&path, raw).unwrap();
        let cfg = AppConfig::load(&path).expect("load config with legacy local_vad_enabled field");
        assert!((cfg.audio.vad_sensitivity - 0.65).abs() < 1e-6);
    }

    #[test]
    fn legacy_config_deserializes_with_new_defaults() {
        let legacy_json = r#"{
            "audio": {
                "microphone_device": "default",
                "vad_sensitivity": 0.6
            },
            "speak_provider": {
                "provider": "dashscope_paraformer",
                "api_key": "sk-test-123"
            },
            "windows": {
                "translate": {
                    "max_visible_lines": 5
                }
            }
        }"#;
        let dir = TestDir::new();
        let path = dir.join("config.json");
        fs::write(&path, legacy_json).unwrap();
        let cfg = AppConfig::load(&path).expect("load legacy json");
        assert!(!cfg.osc.auto_send);
        assert!((cfg.audio.vad_sensitivity - 0.6).abs() < 1e-6);
        assert_eq!(cfg.speak_provider.resolve_api_key().as_deref(), Some("sk-test-123"));
        assert_eq!(cfg.speak_provider.translate_model, "deepseek-v4.1-flash");
        assert!(!cfg.speak_provider.translate_en);
        assert!(!cfg.speak_provider.translate_ja);
        assert!(!cfg.speak_provider.translate_ko);
        assert!(!cfg.speak_provider.semantic_punctuation_enabled);
        assert_eq!(cfg.speak_provider.max_sentence_silence_ms, 600);
        assert_eq!(cfg.translate_provider.mode, TranslateMode::CascadeAsrMt);
        assert_eq!(
            cfg.translate_provider.model,
            "qwen3.8-livetranslate-flash-realtime"
        );
        assert_eq!(cfg.translate_provider.cascade_translate_model, "deepseek-v4.1-flash");
        assert_eq!(
            cfg.translate_provider
                .resolve_api_key(&cfg.speak_provider.api_key)
                .as_deref(),
            Some("sk-test-123")
        );
        assert_eq!(cfg.desktop.hotkey_toggle_speak, "Alt+1");
        assert_eq!(cfg.desktop.hotkey_toggle_translate, "Alt+2");
        assert_eq!(cfg.desktop.hotkey_toggle_click_through, "Alt+3");
        assert!(cfg.desktop.always_on_top);
        assert!(cfg.desktop.auto_open_huds_on_startup);
        assert!(!cfg.windows.vr_keyboard_default_open);
        assert!(cfg.windows.auto_open_huds_on_startup);
        assert_eq!(
            cfg.desktop.edit_translate_mode,
            DesktopEditTranslateMode::AutoDebounce
        );
        assert!((cfg.desktop.opacity - 0.90).abs() < 1e-6);
        assert!(!cfg.desktop.speak.locked);
        assert!(!cfg.desktop.translate.locked);
    }

    #[test]
    fn startup_auto_open_huds_flags_persist_independently_for_vr_and_desktop() {
        let dir = TestDir::new();
        let path = dir.join("config.json");
        let mut cfg = AppConfig::default();
        assert!(cfg.windows.auto_open_huds_on_startup);
        assert!(cfg.desktop.auto_open_huds_on_startup);

        cfg.windows.auto_open_huds_on_startup = false;
        cfg.save(&path).expect("save config");
        let reloaded = AppConfig::load(&path).expect("reload config");
        assert!(!reloaded.windows.auto_open_huds_on_startup);
        assert!(reloaded.desktop.auto_open_huds_on_startup);

        let mut cfg2 = reloaded;
        cfg2.windows.auto_open_huds_on_startup = true;
        cfg2.desktop.auto_open_huds_on_startup = false;
        cfg2.save(&path).expect("save updated config");
        let reloaded2 = AppConfig::load(&path).expect("reload updated config");
        assert!(reloaded2.windows.auto_open_huds_on_startup);
        assert!(!reloaded2.desktop.auto_open_huds_on_startup);
    }
}
