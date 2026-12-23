use std::rc::Rc;

use tracing::{info, warn};
use vrc_core::{AppConfig, SpeakProviderConfig, TranslateMode, TranslateProviderConfig};
use vrc_render::{ComponentHandle, SettingsWindow};

use super::{ActionQueue, ConfigSave, SettingsAction, SettingsChange};

const BAILIAN_API_KEY_URL: &str = "https://bailian.console.aliyun.com/cn-beijing/?tab=app#/api-key";
const LIVE_MODEL: &str = "qwen3.8-livetranslate-flash-realtime";

fn mt_model(model: &str) -> &str {
    match model.trim() {
        name @ ("qwen-mt-flash" | "qwen-mt-lite" | "deepseek-v4.1-flash" | "qwen3.8-flash") => name,
        _ => "deepseek-v4.1-flash",
    }
}

fn populate_models_ui(ui: &SettingsWindow, cfg: &AppConfig) {
    let unified_key = if !cfg.speak_provider.api_key.trim().is_empty() {
        cfg.speak_provider.api_key.trim()
    } else {
        cfg.translate_provider.api_key.trim()
    };
    ui.set_bailian_api_key(unified_key.into());

    ui.set_speak_backend(0);
    let model = match cfg.speak_provider.model.trim() {
        "qwen-audio-3.1-asr-flash-streaming" | "qwen-audio-3.1-asr-flash-message" => {
            cfg.speak_provider.model.trim()
        }
        _ => "qwen-audio-3.1-asr-flash-streaming",
    };
    ui.set_speak_model(model.into());

    ui.set_speak_translate_model(mt_model(&cfg.speak_provider.translate_model).into());

    let tr_mode_idx = match cfg.translate_provider.mode {
        TranslateMode::LiveTranslate => 0,
        TranslateMode::CascadeAsrMt => 1,
    };
    ui.set_translate_mode(tr_mode_idx);
    ui.set_translate_model(LIVE_MODEL.into());
    ui.set_translate_cascade_mt_model(
        mt_model(&cfg.translate_provider.cascade_translate_model).into(),
    );
}

// Patch the live providers so HUD preferences changed since the window opened survive the save.
fn save_models(ui: &SettingsWindow, cfg: &mut AppConfig) -> SettingsChange {
    let speak = &mut cfg.speak_provider;
    if speak.base_url.trim().is_empty() {
        speak.base_url = SpeakProviderConfig::default().base_url;
    }
    if speak.translate_base_url.trim().is_empty() {
        speak.translate_base_url = SpeakProviderConfig::default().translate_base_url;
    }
    speak.api_key = ui.get_bailian_api_key().trim().to_string();
    speak.model = ui.get_speak_model().trim().to_string();
    speak.translate_model = ui.get_speak_translate_model().trim().to_string();

    let translate = &mut cfg.translate_provider;
    if translate.base_url.trim().is_empty() {
        translate.base_url = TranslateProviderConfig::default().base_url;
    }
    if translate.cascade_asr_base_url.trim().is_empty() {
        translate.cascade_asr_base_url = TranslateProviderConfig::default().cascade_asr_base_url;
    }
    if translate.cascade_translate_base_url.trim().is_empty() {
        translate.cascade_translate_base_url =
            TranslateProviderConfig::default().cascade_translate_base_url;
    }
    translate.mode = if ui.get_translate_mode() == 1 {
        TranslateMode::CascadeAsrMt
    } else {
        TranslateMode::LiveTranslate
    };
    // The legacy separate translate key must not override the unified Bailian key.
    translate.api_key.clear();
    translate.model = LIVE_MODEL.to_string();
    translate.cascade_translate_model = ui.get_translate_cascade_mt_model().trim().to_string();

    SettingsChange::ModelsSaved {
        speak: speak.clone(),
        translate: translate.clone(),
    }
}

pub(super) fn bind(ui: &SettingsWindow, save: &ConfigSave, actions: &ActionQueue) {
    populate_models_ui(ui, &save.config());

    {
        let ui_weak = ui.as_weak();
        let save = save.clone();
        let acts = Rc::clone(actions);
        ui.on_save_models_clicked(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let change = save.edit(|cfg| save_models(&ui, cfg));
            acts.borrow_mut().push(SettingsAction::Change(change));
        });
    }

    // Callback: Open Aliyun Bailian API Key console page in system default browser
    {
        let ui_weak = ui.as_weak();
        ui.on_open_bailian_console(move || {
            match std::process::Command::new("rundll32.exe")
                .args(["url.dll,FileProtocolHandler", BAILIAN_API_KEY_URL])
                .spawn()
            {
                Ok(_) => {
                    info!(
                        url = BAILIAN_API_KEY_URL,
                        "Opened Aliyun Bailian API Key page in browser"
                    );
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_status_banner("已在默认浏览器打开阿里云百炼 API-KEY 页面".into());
                        ui.set_status_banner_level(1);
                    }
                }
                Err(err) => {
                    warn!(%err, "Failed to open Aliyun Bailian URL in browser");
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_status_banner(format!("打开浏览器失败: {err}").into());
                        ui.set_status_banner_level(3);
                    }
                }
            }
        });
    }
}
