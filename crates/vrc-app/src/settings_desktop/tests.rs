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
fn model_save_preserves_live_hud_preferences_and_supports_third_party_crud() {
    let host = offscreen_settings();
    let ui = &host.ui;
    let mut cfg = AppConfig::default();
    cfg.models.bailian_mut().unwrap().api_key = "legacy-key".into();
    let config = Rc::new(RefCell::new(cfg));
    let save = ConfigSave::new(config.clone(), Default::default());
    let actions = ActionQueue::default();
    models::bind(ui, &save, &actions);
    assert!(ui.get_has_ready_asr());
    assert_eq!(ui.get_quickstart_bailian_key().as_str(), "legacy-key");

    // Add a third-party OpenAI-compatible relay via the manager modal, configure its key,
    // and add a custom ASR model under it.
    ui.invoke_open_model_manager(-1);
    assert!(ui.get_show_model_manager_dialog());
    assert_eq!(ui.get_mgr_providers().row_count(), 1);
    assert_eq!(ui.get_mgr_selected_provider_id().as_str(), "bailian");

    ui.invoke_mgr_add_provider_preset("openai_compatible".into());
    assert_eq!(ui.get_mgr_providers().row_count(), 2);
    let relay_id = ui.get_mgr_selected_provider_id().to_string();
    assert_ne!(relay_id, "bailian");

    ui.set_mgr_provider_name("我的中转站".into());
    ui.set_mgr_provider_base_url("https://relay.example.com/v1".into());
    ui.set_mgr_provider_api_key(" sk-relay-123 ".into());
    ui.invoke_mgr_save_provider_clicked();

    // Bailian must remain pinned at index 0.
    assert_eq!(
        ui.get_mgr_providers().row_data(0).unwrap().id.as_str(),
        "bailian"
    );

    // Add a custom translation model via fetched-model quick pick.
    ui.invoke_mgr_pick_fetched_model("gpt-4.1-mini".into());
    assert!(ui.get_mgr_editor_open());
    assert_eq!(ui.get_mgr_editor_capability(), 1);
    assert_eq!(ui.get_mgr_editor_model_name().as_str(), "gpt-4.1-mini");
    ui.invoke_mgr_save_model_clicked();
    assert!(!ui.get_mgr_editor_open());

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

    // Bind Speak ASR to Bailian message, Speak Translate to relay gpt-4.1-mini, Cascade ASR to relay whisper-1.
    let relay_asr = format!("{relay_id}::whisper-1");
    let relay_mt = format!("{relay_id}::gpt-4.1-mini");
    ui.invoke_select_speak_asr("bailian::qwen-audio-3.1-asr-flash-message".into());
    ui.invoke_select_speak_translate(relay_mt.clone().into());
    ui.set_translate_mode(1);
    ui.invoke_select_translate_cascade_asr(relay_asr.clone().into());
    ui.invoke_select_translate_cascade_mt("".into()); // Optional: disable cascade MT
    actions.borrow_mut().clear();
    ui.invoke_save_models_clicked();

    let saved = config.borrow().clone();
    assert!(!saved.translate_provider.show_original_text);
    assert!(saved.speak_provider.translate_ko);
    assert!(saved.speak_provider.send_translation_only);
    assert_eq!(
        saved.models.speak_asr_ref.as_deref(),
        Some("bailian::qwen-audio-3.1-asr-flash-message")
    );
    assert_eq!(saved.models.speak_translate_ref.as_deref(), Some(relay_mt.as_str()));
    assert_eq!(
        saved.models.translate_cascade_asr_ref.as_deref(),
        Some(relay_asr.as_str())
    );
    assert!(saved.models.translate_cascade_translate_ref.is_none());
    assert_eq!(saved.translate_provider.mode, TranslateMode::CascadeAsrMt);

    let acts = actions.borrow();
    let [SettingsAction::Change(SettingsChange::ModelsSaved {
        models,
        speak,
        translate,
        banner_message,
    })] = acts.as_slice()
    else {
        panic!("expected exactly one model save");
    };
    assert_eq!(models, &saved.models);
    assert_eq!(speak, &saved.speak_provider);
    assert_eq!(translate, &saved.translate_provider);
    assert_eq!(*banner_message, Some("模型与翻译配置已保存并下发"));

    // Deleting the custom provider prunes dangling references cleanly without touching Bailian.
    drop(acts);
    ui.invoke_mgr_select_provider(relay_id.into());
    ui.invoke_mgr_delete_provider_clicked();
    let after_del = config.borrow().clone();
    assert_eq!(after_del.models.providers.len(), 1);
    assert_eq!(after_del.models.providers[0].id, "bailian");
    assert!(after_del.models.speak_translate_ref.is_none());
    assert!(after_del.models.translate_cascade_asr_ref.is_none());
}

#[test]
fn quickstart_bailian_key_enables_recommended_models_immediately() {
    let host = offscreen_settings();
    let ui = &host.ui;
    let config = Rc::new(RefCell::new(AppConfig::default()));
    let save = ConfigSave::new(config.clone(), Default::default());
    let actions = ActionQueue::default();
    models::bind(ui, &save, &actions);

    ui.set_quickstart_bailian_key("  ".into());
    ui.invoke_apply_quickstart_bailian_key();
    assert_eq!(ui.get_status_banner_level(), 3);
    assert!(actions.borrow().is_empty());

    ui.set_quickstart_bailian_key(" sk-quick-test-123 ".into());
    ui.invoke_apply_quickstart_bailian_key();
    assert!(ui.get_has_ready_asr());
    assert_eq!(
        config.borrow().models.bailian().unwrap().api_key,
        "sk-quick-test-123"
    );
    assert_eq!(config.borrow().speak_provider.api_key, "sk-quick-test-123");
    assert!(matches!(
        actions.borrow().as_slice(),
        [SettingsAction::Change(SettingsChange::ModelsSaved {
            banner_message: Some("已启用阿里百炼推荐模型并保存生效"),
            ..
        })]
    ));

    // Even if slots were previously cleared (e.g. after deleting a third-party provider),
    // quickstart must restore Bailian recommended bindings so Speak/Translate work immediately.
    {
        let mut cfg = config.borrow_mut();
        cfg.models.bailian_mut().unwrap().api_key.clear();
        cfg.models.speak_asr_ref = None;
        cfg.models.translate_cascade_asr_ref = None;
    }
    ui.set_quickstart_bailian_key("sk-quick-restore".into());
    ui.invoke_apply_quickstart_bailian_key();
    assert!(config.borrow().models.active_speak_asr().is_some_and(|m| m.is_ready));
    assert!(config
        .borrow()
        .models
        .active_translate_cascade_asr()
        .is_some_and(|m| m.is_ready));
}

#[test]
fn fetched_models_search_filter_and_bailian_builtin_base_url_work() {
    let host = offscreen_settings();
    let ui = &host.ui;
    let config = Rc::new(RefCell::new(AppConfig::default()));
    let save = ConfigSave::new(config.clone(), Default::default());
    let actions = ActionQueue::default();
    let probe_slot = models::bind(ui, &save, &actions);

    // Bailian keeps its built-in endpoint even if mgr_provider_base_url is cleared in UI.
    ui.invoke_open_model_manager(-1);
    ui.set_mgr_provider_base_url("".into());
    ui.set_mgr_provider_api_key("sk-bailian-ok".into());
    ui.invoke_mgr_save_provider_clicked();
    assert_eq!(
        config.borrow().models.bailian().unwrap().base_url,
        vrc_core::BAILIAN_COMPAT_BASE_URL
    );

    // Inject a large fetched /models list and verify case-insensitive live search filtering.
    models::inject_probe_result_for_test(
        &probe_slot,
        "bailian",
        vrc_speech::ProviderProbeResult {
            ok: true,
            message: "ok".into(),
            models: vec![
                "deepseek-chat".into(),
                "gpt-4o-mini".into(),
                "whisper-1".into(),
                "whisper-large-v3-turbo".into(),
            ],
        },
    );
    models::poll_probe(ui, &probe_slot);
    assert_eq!(ui.get_mgr_fetched_total_count(), 4);
    assert_eq!(ui.get_mgr_fetched_models().row_count(), 4);

    ui.invoke_mgr_fetched_filter_changed("WHISPER".into());
    assert_eq!(ui.get_mgr_fetched_total_count(), 4);
    assert_eq!(ui.get_mgr_fetched_models().row_count(), 2);

    ui.invoke_mgr_fetched_filter_changed("nonexistent".into());
    assert_eq!(ui.get_mgr_fetched_models().row_count(), 0);

    ui.invoke_mgr_fetched_filter_changed("".into());
    assert_eq!(ui.get_mgr_fetched_models().row_count(), 4);

    // Unsaved main-page draft (translate_mode + dropdown selection) must survive modal edits,
    // and switching providers must clear any in-flight probe busy state.
    ui.set_translate_mode(0);
    ui.invoke_select_speak_asr("bailian::qwen-audio-3.1-asr-flash-message".into());
    ui.set_mgr_probe_busy(true);
    ui.invoke_mgr_add_provider_preset("deepgram".into());
    assert!(!ui.get_mgr_probe_busy());
    assert_eq!(ui.get_translate_mode(), 0);
    assert_eq!(
        ui.get_speak_asr_ref().as_str(),
        "bailian::qwen-audio-3.1-asr-flash-message"
    );

    // Built-in Bailian models cannot be opened in the inline editor.
    ui.invoke_mgr_select_provider("bailian".into());
    ui.invoke_mgr_start_edit_model("qwen-audio-3.1-asr-flash-streaming".into());
    assert!(!ui.get_mgr_editor_open());

    // Disabling a configured provider shows "已禁用" rather than misleading "待配Key".
    ui.set_mgr_provider_enabled(false);
    ui.invoke_mgr_save_provider_clicked();
    assert!(!ui.get_speak_asr_ready());
    assert_eq!(ui.get_speak_asr_provider().as_str(), "阿里百炼 · 已禁用");

    // Large fetched model lists search across the full set while capping rendered rows to 100.
    let mut many: Vec<String> = (0..150).map(|i| format!("model-{i:03}")).collect();
    many.push("zzz-whisper-special".into());
    models::inject_probe_result_for_test(
        &probe_slot,
        "bailian",
        vrc_speech::ProviderProbeResult {
            ok: true,
            message: "ok".into(),
            models: many,
        },
    );
    models::poll_probe(ui, &probe_slot);
    assert_eq!(ui.get_mgr_fetched_total_count(), 151);
    assert_eq!(ui.get_mgr_fetched_models().row_count(), 100);
    // Unsaved provider draft (name / base URL / API key) must survive adding or deleting models
    // before the user clicks "保存服务商设置".
    ui.invoke_mgr_add_provider_preset("openai_compatible".into());
    ui.set_mgr_provider_name("草稿中转站".into());
    ui.set_mgr_provider_base_url("https://draft-relay.example.com/v1".into());
    ui.set_mgr_provider_api_key("sk-unsaved-draft-key".into());
    ui.invoke_mgr_pick_fetched_model("gpt-4.1-mini".into());
    actions.borrow_mut().clear();
    ui.invoke_mgr_save_model_clicked();
    assert_eq!(ui.get_mgr_provider_name().as_str(), "草稿中转站");
    assert_eq!(
        ui.get_mgr_provider_base_url().as_str(),
        "https://draft-relay.example.com/v1"
    );
    assert_eq!(
        ui.get_mgr_provider_api_key().as_str(),
        "sk-unsaved-draft-key"
    );
    assert!(ui
        .get_mgr_probe_status()
        .as_str()
        .contains("保存服务商设置"));
    assert!(matches!(
        actions.borrow().as_slice(),
        [SettingsAction::Change(SettingsChange::ModelsSaved {
            banner_message: None,
            ..
        })]
    ));
    ui.invoke_mgr_delete_model("gpt-4.1-mini".into());
    assert_eq!(ui.get_mgr_provider_name().as_str(), "草稿中转站");
    assert_eq!(
        ui.get_mgr_provider_base_url().as_str(),
        "https://draft-relay.example.com/v1"
    );
    assert_eq!(
        ui.get_mgr_provider_api_key().as_str(),
        "sk-unsaved-draft-key"
    );
    assert!(ui
        .get_mgr_probe_status()
        .as_str()
        .contains("保存服务商设置"));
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
