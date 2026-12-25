use std::cell::RefCell;
use std::rc::Rc;

use vrc_core::{
    AppConfig, AudioConfig, DesktopEditTranslateMode, TranslateCaptureMode, TranslateMode,
    UsageSnapshot,
};
use vrc_render::{Model, SettingsWindowHost, VrcSlintPlatform};

use super::{
    audio, bind_about_callbacks, bindings, models, usage, ActionQueue, ConfigSave, SettingsAction,
    SettingsChange,
};

fn offscreen_settings() -> SettingsWindowHost {
    let _ = VrcSlintPlatform::install();
    SettingsWindowHost::new(840, 720).expect("create offscreen settings")
}

#[test]
fn vr_keyboard_and_shared_edit_timing_follow_config_across_tabs() {
    use DesktopEditTranslateMode::{AutoDebounce, OnSendOnly};

    let host = offscreen_settings();
    let ui = &host.ui;
    assert_eq!(ui.get_translate_mode(), 1);
    assert!(!ui.get_vr_keyboard_default_open());
    assert_eq!(ui.get_desktop_edit_translate_mode(), 0);

    let mut cfg = AppConfig::default();
    cfg.windows.vr_keyboard_default_open = true;
    cfg.desktop.edit_translate_mode = OnSendOnly;
    let save = ConfigSave::new(Rc::new(RefCell::new(cfg)), Default::default());
    let actions = ActionQueue::default();
    bindings::bind(
        ui,
        &save,
        &actions,
        &Rc::default(),
        &Rc::default(),
        &Rc::default(),
    );
    ui.set_active_tab(2);
    assert!(ui.get_vr_keyboard_default_open());
    assert_eq!(ui.get_desktop_edit_translate_mode(), 1);
    ui.invoke_toggle_vr_keyboard_default_open();
    ui.invoke_desktop_edit_translate_mode_changed(0);
    assert!(!save.config().windows.vr_keyboard_default_open);
    assert_eq!(save.config().desktop.edit_translate_mode, AutoDebounce);

    ui.set_active_tab(3);
    assert_eq!(ui.get_desktop_edit_translate_mode(), 0);
    ui.invoke_desktop_edit_translate_mode_changed(1);
    assert_eq!(save.config().desktop.edit_translate_mode, OnSendOnly);
    ui.set_active_tab(2);
    assert!(!ui.get_vr_keyboard_default_open());
    assert_eq!(ui.get_desktop_edit_translate_mode(), 1);
    assert!(matches!(
        actions.borrow().as_slice(),
        [
            SettingsAction::VrKeyboardDefaultOpenChanged(false),
            SettingsAction::DesktopEditTranslateModeChanged(AutoDebounce),
            SettingsAction::DesktopEditTranslateModeChanged(OnSendOnly),
        ]
    ));
}

#[test]
fn stale_usage_cannot_clear_a_save_failure_or_undo_recovery() {
    let host = offscreen_settings();
    let ui = &host.ui;
    let last = RefCell::default();
    let saved = UsageSnapshot {
        revision: 1,
        session_tokens: 10,
        ..Default::default()
    };
    let failed = UsageSnapshot {
        revision: 2,
        session_tokens: 20,
        unsaved: true,
        ..Default::default()
    };
    let reset = UsageSnapshot {
        revision: 3,
        ..Default::default()
    };

    usage::update(ui, &last, &failed);
    let tokens = ui.get_usage_session_text();
    usage::update(ui, &last, &saved);
    assert_eq!(last.borrow().revision, 2);
    assert!(last.borrow().unsaved);
    assert_eq!(ui.get_usage_session_text(), tokens);
    assert_eq!(ui.get_status_banner_level(), 3);
    assert!(ui.get_status_banner().contains("无法保存"));

    usage::update(ui, &last, &reset);
    usage::update(ui, &last, &failed);
    assert_eq!(last.borrow().revision, 3);
    assert!(!last.borrow().unsaved);
    assert_ne!(ui.get_usage_session_text(), tokens);
    assert_eq!(ui.get_status_banner_level(), 1);
    assert_eq!(ui.get_status_banner().as_str(), "用量统计已恢复保存");
}

#[test]
fn model_save_preserves_live_hud_preferences_and_custom_endpoints() {
    let host = offscreen_settings();
    let ui = &host.ui;
    let mut cfg = AppConfig::default();
    cfg.translate_provider.api_key = "legacy-key".into();
    cfg.translate_provider.base_url = "wss://example.invalid/translate".into();
    cfg.speak_provider.translate_base_url.clear();
    let config = Rc::new(RefCell::new(cfg));
    let save = ConfigSave::new(config.clone(), Default::default());
    let actions = ActionQueue::default();
    models::bind(ui, &save, &actions);
    assert_eq!(ui.get_bailian_api_key().as_str(), "legacy-key");

    // The HUD can change preferences while the settings window is already open.
    {
        let mut cfg = config.borrow_mut();
        cfg.translate_provider.show_original_text = false;
        cfg.translate_provider.enable_speaker_diarization = false;
        cfg.translate_provider.skip_chinese_translation = false;
        cfg.translate_provider.target_language = "ja".into();
        cfg.speak_provider.translate_ko = true;
        cfg.speak_provider.send_translation_only = true;
    }
    let mut expected = config.borrow().clone();
    expected.speak_provider.translate_base_url =
        AppConfig::default().speak_provider.translate_base_url;
    expected.speak_provider.api_key = "new-key".into();
    expected.speak_provider.model = "qwen-audio-3.1-asr-flash-message".into();
    expected.speak_provider.translate_model = "qwen-mt-lite".into();
    expected.translate_provider.api_key.clear();
    expected.translate_provider.mode = TranslateMode::CascadeAsrMt;
    expected.translate_provider.cascade_translate_model = "qwen-mt-flash".into();

    ui.set_bailian_api_key(" new-key ".into());
    ui.set_speak_model("qwen-audio-3.1-asr-flash-message".into());
    ui.set_speak_translate_model("qwen-mt-lite".into());
    ui.set_translate_mode(1);
    ui.set_translate_cascade_mt_model("qwen-mt-flash".into());
    ui.invoke_save_models_clicked();

    assert_eq!(*config.borrow(), expected);
    let actions = actions.borrow();
    let [SettingsAction::Change(SettingsChange::ModelsSaved { speak, translate })] =
        actions.as_slice()
    else {
        panic!("expected exactly one model save");
    };
    assert_eq!(speak, &expected.speak_provider);
    assert_eq!(translate, &expected.translate_provider);
}

#[test]
fn audio_edits_survive_refresh_and_stay_private_until_audio_save() {
    let host = offscreen_settings();
    let ui = &host.ui;
    let config = Rc::new(RefCell::new(AppConfig::default()));
    let save = ConfigSave::new(config.clone(), Default::default());
    let actions = ActionQueue::default();
    let inputs = Rc::new(RefCell::new(vec!["Mic".into()]));
    let outputs = Rc::new(RefCell::new(vec!["Speaker".into()]));
    models::bind(ui, &save, &actions);
    audio::bind(
        ui,
        &save,
        &actions,
        {
            let inputs = Rc::clone(&inputs);
            move || inputs.borrow().clone()
        },
        {
            let outputs = Rc::clone(&outputs);
            move || outputs.borrow().clone()
        },
    );

    ui.invoke_select_mic_device(1);
    ui.invoke_select_output_device(1);
    ui.invoke_audio_field_changed("sensitivity".into(), 0.68);
    ui.invoke_audio_field_changed("hangover".into(), 936.0);
    ui.invoke_audio_field_changed("preroll".into(), 258.0);
    ui.set_target_process_name("  player.exe ".into());
    ui.set_translate_capture_mode(1);

    inputs.borrow_mut().insert(0, "Mic Pro".into());
    outputs.borrow_mut().insert(0, "Headset".into());
    ui.invoke_refresh_mic_devices();
    assert_eq!(ui.get_selected_mic_index(), 2);
    assert_eq!(ui.get_output_devices().row_count(), 2);
    ui.invoke_refresh_output_devices();
    assert_eq!(ui.get_selected_output_index(), 2);
    assert_eq!(ui.get_target_process_name().as_str(), "  player.exe ");
    assert_eq!(ui.get_translate_capture_mode(), 1);
    assert_eq!(ui.get_vad_sensitivity(), 0.7);
    assert_eq!(ui.get_vad_hangover_ms(), 950.0);
    assert_eq!(ui.get_vad_preroll_ms(), 250.0);
    assert!(actions.borrow().is_empty());

    ui.invoke_save_models_clicked();
    assert!(matches!(
        actions.borrow().as_slice(),
        [SettingsAction::Change(SettingsChange::ModelsSaved { .. })]
    ));
    assert_eq!(config.borrow().audio, AudioConfig::default());

    ui.invoke_save_audio_clicked();
    let expected = AudioConfig {
        microphone_device: "Mic".into(),
        fallback_playback_device: "Speaker".into(),
        translate_capture_mode: TranslateCaptureMode::PlaybackDevice,
        target_process_name: "player.exe".into(),
        local_vad_enabled: true,
        vad_sensitivity: 0.7,
        vad_silence_threshold_ms: 950,
        pre_roll_ms: 250,
    };
    assert_eq!(config.borrow().audio, expected);
    let actions = actions.borrow();
    let [_, SettingsAction::Change(SettingsChange::AudioSaved { audio })] = actions.as_slice()
    else {
        panic!("expected one audio save after model save");
    };
    assert_eq!(audio, &expected);
}

#[test]
fn unavailable_device_and_blank_process_do_not_corrupt_audio_selection() {
    let host = offscreen_settings();
    let ui = &host.ui;
    let mut cfg = AppConfig::default();
    cfg.audio.microphone_device = "USB Mic".into();
    cfg.audio.target_process_name = "other.exe".into();
    cfg.audio.local_vad_enabled = false;
    let config = Rc::new(RefCell::new(cfg));
    let save = ConfigSave::new(config.clone(), Default::default());
    let actions = ActionQueue::default();
    audio::bind(ui, &save, &actions, Vec::new, Vec::new);
    ui.set_target_process_name("   ".into());
    ui.invoke_refresh_mic_devices();
    assert_ne!(ui.get_selected_mic_index(), 0);
    ui.invoke_select_mic_device(-1);
    ui.invoke_select_output_device(9);
    ui.invoke_save_audio_clicked();
    assert_eq!(config.borrow().audio.microphone_device, "USB Mic");
    assert_eq!(config.borrow().audio.target_process_name, "VRChat.exe");
    assert!(config.borrow().audio.local_vad_enabled);

    ui.invoke_select_mic_device(0);
    assert_eq!(config.borrow().audio.microphone_device, "USB Mic");
    ui.invoke_save_audio_clicked();
    assert_eq!(config.borrow().audio, AudioConfig::default());
}

#[test]
fn about_tab_copy_qq_group_reports_clipboard_success_and_failure() {
    let host = offscreen_settings();
    let ui = &host.ui;
    let copied = Rc::new(RefCell::new(Vec::<String>::new()));
    let should_succeed = Rc::new(std::cell::Cell::new(true));

    bind_about_callbacks(ui, {
        let copied = Rc::clone(&copied);
        let should_succeed = Rc::clone(&should_succeed);
        move |text| {
            copied.borrow_mut().push(text.to_string());
            should_succeed.get()
        }
    });

    ui.set_active_tab(4);
    ui.invoke_copy_qq_group_clicked();
    assert_eq!(copied.borrow().as_slice(), ["1138981290"]);
    assert_eq!(ui.get_status_banner_level(), 1);
    assert!(ui.get_status_banner().contains("1138981290"));

    should_succeed.set(false);
    ui.invoke_copy_qq_group_clicked();
    assert_eq!(copied.borrow().as_slice(), ["1138981290", "1138981290"]);
    assert_eq!(ui.get_status_banner_level(), 3);
    assert!(ui.get_status_banner().contains("失败"));
    assert!(ui.get_status_banner().contains("1138981290"));
}

#[test]
fn vr_and_desktop_auto_open_huds_default_on_and_toggle_independently() {
    let host = offscreen_settings();
    let ui = &host.ui;
    assert!(ui.get_vr_auto_open_huds());
    assert!(ui.get_desktop_auto_open_huds());

    let save = ConfigSave::new(Rc::new(RefCell::new(AppConfig::default())), Default::default());
    let actions = ActionQueue::default();
    bindings::bind(
        ui,
        &save,
        &actions,
        &Rc::default(),
        &Rc::default(),
        &Rc::default(),
    );

    assert!(ui.get_vr_auto_open_huds());
    assert!(ui.get_desktop_auto_open_huds());

    ui.invoke_toggle_vr_auto_open_huds();
    assert!(!ui.get_vr_auto_open_huds());
    assert!(!save.config().windows.auto_open_huds_on_startup);
    assert!(ui.get_desktop_auto_open_huds());
    assert!(save.config().desktop.auto_open_huds_on_startup);
    assert_eq!(ui.get_status_banner_level(), 1);
    assert!(ui.get_status_banner().contains("VR 模式"));
    assert!(ui.get_status_banner().contains("已关闭"));

    ui.invoke_toggle_desktop_auto_open_huds();
    assert!(!ui.get_desktop_auto_open_huds());
    assert!(!save.config().desktop.auto_open_huds_on_startup);
    assert_eq!(ui.get_status_banner_level(), 1);
    assert!(ui.get_status_banner().contains("桌面模式"));
    assert!(ui.get_status_banner().contains("已关闭"));

    ui.invoke_toggle_vr_auto_open_huds();
    assert!(ui.get_vr_auto_open_huds());
    assert!(save.config().windows.auto_open_huds_on_startup);
    assert!(!save.config().desktop.auto_open_huds_on_startup);
    assert_eq!(ui.get_status_banner_level(), 1);
    assert!(ui.get_status_banner().contains("VR 模式"));
    assert!(ui.get_status_banner().contains("已开启"));

    ui.invoke_toggle_desktop_auto_open_huds();
    assert!(ui.get_desktop_auto_open_huds());
    assert!(save.config().desktop.auto_open_huds_on_startup);
    assert_eq!(ui.get_status_banner_level(), 1);
    assert!(ui.get_status_banner().contains("桌面模式"));
    assert!(ui.get_status_banner().contains("已开启"));
    assert!(actions.borrow().is_empty());
}
