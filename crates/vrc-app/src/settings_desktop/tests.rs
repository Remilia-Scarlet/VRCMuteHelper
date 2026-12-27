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
    models::bind(ui, &save, &actions, None);
    assert!(ui.get_has_ready_asr());
    assert_eq!(ui.get_quickstart_bailian_key().as_str(), "legacy-key");

    // Add a third-party OpenAI-compatible relay via the manager modal, configure its key,
    // and add a custom ASR model under it.
    ui.invoke_open_model_manager(-1);
    assert!(ui.get_show_model_manager_dialog());
    assert_eq!(ui.get_mgr_providers().row_count(), 2);
    assert_eq!(ui.get_mgr_providers().row_data(1).unwrap().id.as_str(), "local");
    assert_eq!(ui.get_mgr_selected_provider_id().as_str(), "bailian");

    ui.invoke_mgr_add_provider_preset("openai_compatible".into());
    assert_eq!(ui.get_mgr_providers().row_count(), 3);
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

    // Generic OpenAI-compatible relays start with 0 default models.
    assert_eq!(ui.get_mgr_models().row_count(), 0);

    // Add a custom ASR model and a custom translation model via fetched-model quick pick.
    ui.invoke_mgr_pick_fetched_model("whisper-1".into());
    assert!(ui.get_mgr_editor_open());
    assert_eq!(ui.get_mgr_editor_capability(), 0);
    assert_eq!(ui.get_mgr_editor_model_name().as_str(), "whisper-1");
    ui.invoke_mgr_save_model_clicked();
    assert!(!ui.get_mgr_editor_open());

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
    // Each selection auto-saves and hot-reloads immediately without a manual Save button.
    let relay_asr = format!("{relay_id}::whisper-1");
    let relay_mt = format!("{relay_id}::gpt-4.1-mini");
    actions.borrow_mut().clear();
    ui.invoke_select_speak_asr("bailian::qwen-audio-3.1-asr-flash-message".into());
    ui.invoke_select_speak_translate(relay_mt.clone().into());
    ui.invoke_select_translate_mode(0);
    assert_eq!(config.borrow().translate_provider.mode, TranslateMode::LiveTranslate);
    ui.invoke_select_translate_mode(1);
    ui.invoke_select_translate_cascade_asr(relay_asr.clone().into());
    ui.invoke_select_translate_cascade_mt("".into()); // Optional: disable cascade MT

    // Re-selecting the same model or mode is a no-op and emits no redundant reload.
    let action_count_before_noop = actions.borrow().len();
    ui.invoke_select_speak_asr("bailian::qwen-audio-3.1-asr-flash-message".into());
    ui.invoke_select_translate_mode(1);
    assert_eq!(actions.borrow().len(), action_count_before_noop);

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
    assert_eq!(acts.len(), 6);
    let Some(SettingsAction::Change(SettingsChange::ModelsSaved {
        models,
        speak,
        translate,
        banner_message,
        ..
    })) = acts.last()
    else {
        panic!("expected final auto-saved ModelsSaved action");
    };
    assert_eq!(models, &saved.models);
    assert_eq!(speak, &saved.speak_provider);
    assert_eq!(translate, &saved.translate_provider);
    assert!(banner_message.is_none());
    assert_eq!(ui.get_status_banner_level(), 1);
    assert!(ui.get_status_banner().as_str().contains("已保存并热生效"));

    // Deleting the custom provider prunes dangling references cleanly without touching Bailian.
    drop(acts);
    ui.invoke_mgr_select_provider(relay_id.into());
    ui.invoke_mgr_delete_provider_clicked();
    let after_del = config.borrow().clone();
    assert_eq!(after_del.models.providers.len(), 2);
    assert_eq!(after_del.models.providers[1].id, "local");
    assert_eq!(after_del.models.providers[0].id, "bailian");
    assert!(after_del.models.speak_translate_ref.is_none());
    assert!(after_del.models.translate_cascade_asr_ref.is_none());
}

#[test]
fn model_mode_switch_publishes_legacy_fields_from_the_current_registry() {
    let host = offscreen_settings();
    let ui = &host.ui;
    // A config with a models section can still contain out-of-date flat fields on load.
    let mut cfg = AppConfig::default();
    cfg.models.bailian_mut().unwrap().api_key = "current-key".into();
    cfg.translate_provider.model = "obsolete".into();
    cfg.translate_provider.api_key = "obsolete-key".into();
    cfg.translate_provider.target_language = "ja".into();
    let save = ConfigSave::new(Rc::new(RefCell::new(cfg)), Default::default());
    let actions = ActionQueue::default();
    models::bind(ui, &save, &actions, None);
    ui.invoke_select_translate_mode(0);
    ui.invoke_select_translate_mode(0);
    let actions = actions.borrow();
    let [SettingsAction::Change(SettingsChange::ModelsSaved { speak, translate, .. })] = actions.as_slice() else {
        panic!("one mode change should publish exactly one snapshot");
    };
    let cfg = save.config();
    assert_eq!(speak.api_key, "current-key");
    assert!(translate.api_key.is_empty());
    assert_eq!(translate.model, cfg.models.active_translate_live().unwrap().model_name);
    assert_eq!(translate.target_language, "ja");
    assert_eq!(&cfg.translate_provider, translate);
    assert_eq!(&cfg.speak_provider, speak);
}

#[test]
fn model_noop_submissions_do_not_mask_a_persistence_failure() {
    let host = offscreen_settings();
    let ui = &host.ui;
    let save = ConfigSave::new(Rc::default(), Default::default());
    let actions = ActionQueue::default();
    models::bind(ui, &save, &actions, None);
    ui.set_quickstart_bailian_key("key".into());
    ui.invoke_apply_quickstart_bailian_key();
    actions.borrow_mut().clear();
    let failure = "保存失败，将自动重试: test";
    ui.set_status_banner(failure.into());
    ui.set_status_banner_level(3);
    ui.invoke_apply_quickstart_bailian_key();
    assert_eq!(ui.get_status_banner().as_str(), failure);
    ui.invoke_open_model_manager(-1);
    ui.set_mgr_probe_status(failure.into());
    ui.set_mgr_probe_status_level(3);
    ui.set_mgr_provider_api_key(" key ".into());
    ui.invoke_mgr_save_provider_clicked();
    assert_eq!(ui.get_mgr_probe_status().as_str(), failure);
    assert!(actions.borrow().is_empty());

    ui.invoke_mgr_add_provider_preset("deepseek".into());
    ui.invoke_mgr_start_edit_model("deepseek-flash".into());
    actions.borrow_mut().clear();
    ui.set_mgr_probe_status(failure.into());
    ui.set_mgr_probe_status_level(3);
    ui.invoke_mgr_save_model_clicked();
    assert!(!ui.get_mgr_editor_open());
    assert_eq!(ui.get_mgr_probe_status().as_str(), failure);
    assert!(actions.borrow().is_empty());
}

#[test]
fn invalid_model_choices_and_unchanged_forms_never_publish_a_reload() {
    let host = offscreen_settings();
    let ui = &host.ui;
    let save = ConfigSave::new(Rc::default(), Default::default());
    let actions = ActionQueue::default();
    models::bind(ui, &save, &actions, None);
    let before = save.config().clone();
    let reference = before.models.speak_asr_ref.as_deref().unwrap();
    ui.invoke_select_speak_asr(before.models.speak_translate_ref.as_deref().unwrap().into());
    assert_eq!(ui.get_status_banner_level(), 3);
    assert_eq!(ui.get_speak_asr_ref().as_str(), reference);
    ui.invoke_open_model_manager(-1);
    ui.set_mgr_provider_api_key("  ".into());
    ui.invoke_mgr_save_provider_clicked();
    ui.invoke_mgr_delete_model(before.models.active_speak_asr().unwrap().model_id.into());
    assert_eq!(ui.get_mgr_probe_status_level(), 3);
    ui.invoke_mgr_delete_provider_clicked();
    assert_eq!(ui.get_mgr_probe_status_level(), 3);
    ui.invoke_mgr_close_requested();
    assert_eq!(*save.config(), before);
    assert!(actions.borrow().is_empty());
}

#[test]
fn quickstart_bailian_key_enables_recommended_models_immediately() {
    let host = offscreen_settings();
    let ui = &host.ui;
    let config = Rc::new(RefCell::new(AppConfig::default()));
    let save = ConfigSave::new(config.clone(), Default::default());
    let actions = ActionQueue::default();
    models::bind(ui, &save, &actions, None);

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
    let models_handle = models::bind(ui, &save, &actions, None);
    let probe_slot = models_handle.probe_slot();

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
    models::poll_probe(ui, probe_slot);
    assert_eq!(ui.get_mgr_fetched_total_count(), 4);
    assert_eq!(ui.get_mgr_fetched_models().row_count(), 4);

    ui.invoke_mgr_fetched_filter_changed("WHISPER".into());
    assert_eq!(ui.get_mgr_fetched_total_count(), 4);
    assert_eq!(ui.get_mgr_fetched_models().row_count(), 2);

    ui.invoke_mgr_fetched_filter_changed("nonexistent".into());
    assert_eq!(ui.get_mgr_fetched_models().row_count(), 0);

    ui.invoke_mgr_fetched_filter_changed("".into());
    assert_eq!(ui.get_mgr_fetched_models().row_count(), 4);

    // Main-page selections (translate_mode + dropdown selection) auto-save immediately and
    // survive modal edits; switching providers clears any in-flight probe busy state.
    ui.invoke_select_translate_mode(0);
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
    models::poll_probe(ui, probe_slot);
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
fn closing_model_manager_auto_saves_unsaved_provider_draft() {
    let host = offscreen_settings();
    let ui = &host.ui;
    let config = Rc::new(RefCell::new(AppConfig::default()));
    let save = ConfigSave::new(config.clone(), Default::default());
    let actions = ActionQueue::default();
    models::bind(ui, &save, &actions, None);

    ui.invoke_open_model_manager(-1);
    assert!(ui.get_show_model_manager_dialog());

    // Closing with no unsaved edits should not emit ModelsSaved.
    actions.borrow_mut().clear();
    ui.invoke_mgr_close_requested();
    assert!(!ui.get_show_model_manager_dialog());
    assert!(actions.borrow().is_empty());

    // Reopen, edit a custom provider without clicking "保存服务商设置", then close.
    ui.invoke_open_model_manager(-1);
    ui.invoke_mgr_add_provider_preset("deepseek".into());
    let pid = ui.get_mgr_selected_provider_id().to_string();
    ui.set_mgr_provider_name("我的 DeepSeek".into());
    ui.set_mgr_provider_base_url("https://api.deepseek.com/v1".into());
    ui.set_mgr_provider_api_key("  sk-deepseek-autosave  ".into());
    ui.set_mgr_show_add_provider_menu(true);
    ui.set_mgr_editor_open(true);
    actions.borrow_mut().clear();

    ui.invoke_mgr_close_requested();
    assert!(!ui.get_show_model_manager_dialog());
    assert!(!ui.get_mgr_show_add_provider_menu());
    assert!(!ui.get_mgr_editor_open());

    let cfg = config.borrow();
    let saved = cfg.models.provider(&pid).expect("provider exists");
    assert_eq!(saved.name, "我的 DeepSeek");
    assert_eq!(saved.base_url, "https://api.deepseek.com/v1");
    assert_eq!(saved.api_key, "sk-deepseek-autosave");
    assert!(saved.enabled);
    assert!(matches!(
        actions.borrow().as_slice(),
        [SettingsAction::Change(SettingsChange::ModelsSaved {
            banner_message: Some("已自动保存服务商设置"),
            ..
        })]
    ));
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
    models::bind(ui, &save, &actions, None);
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

    ui.invoke_select_speak_asr("bailian::qwen-audio-3.1-asr-flash-message".into());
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
    let [_, SettingsAction::Change(SettingsChange::AudioSaved { audio, .. })] = actions.as_slice()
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

#[test]
fn saving_duplicate_model_under_same_provider_and_capability_is_rejected() {
    let host = offscreen_settings();
    let ui = &host.ui;
    let config = Rc::new(RefCell::new(AppConfig::default()));
    let save = ConfigSave::new(config.clone(), Default::default());
    let actions = ActionQueue::default();
    models::bind(ui, &save, &actions, None);

    ui.invoke_open_model_manager(-1);
    ui.invoke_mgr_add_provider_preset("deepseek".into());
    let pid = ui.get_mgr_selected_provider_id().to_string();
    let initial_count = config.borrow().models.provider(&pid).unwrap().models.len();
    assert_eq!(initial_count, 1);
    let existing_name = config.borrow().models.provider(&pid).unwrap().models[0]
        .model_name
        .clone();

    // 1) Adding a duplicate model with exact or case/whitespace-variant name is blocked.
    ui.invoke_mgr_pick_fetched_model(existing_name.as_str().into());
    assert!(ui.get_mgr_editor_open());
    assert!(ui.get_mgr_editor_error().is_empty());
    ui.set_mgr_editor_model_name(format!("  {}  ", existing_name.to_uppercase()).into());
    actions.borrow_mut().clear();
    ui.invoke_mgr_save_model_clicked();

    assert!(ui.get_mgr_editor_open(), "editor must stay open on duplicate");
    assert!(
        ui.get_mgr_editor_error().as_str().contains("已存在"),
        "inline editor error should warn about duplicate: {}",
        ui.get_mgr_editor_error()
    );
    assert!(ui.get_mgr_probe_status().as_str().contains("已存在"));
    assert_eq!(ui.get_mgr_probe_status_level(), 3);
    assert_eq!(
        config.borrow().models.provider(&pid).unwrap().models.len(),
        initial_count
    );
    assert!(actions.borrow().is_empty());

    // 2) Switching capability clears the error and allows same model_name under a different role.
    ui.invoke_mgr_editor_capability_changed(0); // ASR
    assert!(ui.get_mgr_editor_error().is_empty());
    ui.invoke_mgr_save_model_clicked();
    assert!(!ui.get_mgr_editor_open());
    assert_eq!(
        config.borrow().models.provider(&pid).unwrap().models.len(),
        initial_count + 1
    );

    // 3) Add a second Translate model, then verify editing itself succeeds while renaming to an
    //    existing Translate model is rejected.
    ui.invoke_mgr_pick_fetched_model("deepseek-v4-pro".into());
    ui.invoke_mgr_save_model_clicked();
    assert!(!ui.get_mgr_editor_open());
    assert_eq!(
        config.borrow().models.provider(&pid).unwrap().models.len(),
        initial_count + 2
    );

    // Edit "deepseek-v4-pro" itself (only changing display_name) -> must succeed.
    ui.invoke_mgr_start_edit_model("deepseek-v4-pro".into());
    assert!(ui.get_mgr_editor_open());
    ui.set_mgr_editor_display_name("DeepSeek V4 Pro".into());
    ui.set_mgr_editor_description("自定义高速翻译".into());
    ui.invoke_mgr_save_model_clicked();
    assert!(!ui.get_mgr_editor_open());
    assert!(ui.get_mgr_editor_error().is_empty());

    // Edit "deepseek-v4-pro" and rename its model_name to existing Translate model -> must fail.
    ui.invoke_mgr_start_edit_model("deepseek-v4-pro".into());
    ui.set_mgr_editor_model_name(existing_name.as_str().into());
    actions.borrow_mut().clear();
    ui.invoke_mgr_save_model_clicked();
    assert!(ui.get_mgr_editor_open());
    assert!(ui.get_mgr_editor_error().as_str().contains("已存在"));
    assert_eq!(ui.get_mgr_probe_status_level(), 3);
    assert!(actions.borrow().is_empty());

    // Cancelling clears editor error.
    ui.invoke_mgr_cancel_model_edit();
    assert!(!ui.get_mgr_editor_open());
    assert!(ui.get_mgr_editor_error().is_empty());
}

#[test]
fn switching_providers_stages_connection_and_model_editor_drafts() {
    let host = offscreen_settings();
    let ui = &host.ui;
    let config = Rc::new(RefCell::new(AppConfig::default()));
    let save = ConfigSave::new(config.clone(), Default::default());
    let actions = ActionQueue::default();
    models::bind(ui, &save, &actions, None);

    ui.invoke_open_model_manager(-1);

    // Add two custom providers: DeepSeek (source to copy from) and an OpenAI relay (being filled).
    ui.invoke_mgr_add_provider_preset("deepseek".into());
    let deepseek_id = ui.get_mgr_selected_provider_id().to_string();
    ui.set_mgr_provider_api_key("sk-ds-saved".into());
    ui.invoke_mgr_save_provider_clicked();

    ui.invoke_mgr_add_provider_preset("openai_compatible".into());
    let relay_id = ui.get_mgr_selected_provider_id().to_string();

    // Fill out connection fields AND open the inline model editor without saving yet.
    ui.set_mgr_provider_name("我的中转站".into());
    ui.set_mgr_provider_base_url("https://api.mengluo.win/v1".into());
    ui.set_mgr_provider_api_key("sk-draft-relay".into());
    ui.set_mgr_provider_enabled(false);
    ui.invoke_mgr_start_add_model(1); // Translate
    ui.set_mgr_editor_model_name("deepseek-ch".into());
    ui.set_mgr_editor_display_name("DeepSeek 翻译".into());
    ui.set_mgr_editor_description("中转高性价比翻译".into());
    ui.set_mgr_editor_endpoint_override("https://override.example.com/v1/chat".into());
    ui.set_mgr_editor_show_advanced(true);

    // Clicking the already-selected provider must be a no-op.
    ui.invoke_mgr_select_provider(relay_id.clone().into());
    assert!(ui.get_mgr_editor_open());
    assert_eq!(ui.get_mgr_provider_base_url().as_str(), "https://api.mengluo.win/v1");
    assert_eq!(ui.get_mgr_editor_model_name().as_str(), "deepseek-ch");

    // Switch to DeepSeek to copy a model name -> DeepSeek shows its own persisted values,
    // editor is closed there, and sidebar shows the relay's staged name + "已暂存".
    ui.invoke_mgr_select_provider(deepseek_id.clone().into());
    assert_eq!(ui.get_mgr_selected_provider_id().as_str(), deepseek_id);
    assert_eq!(ui.get_mgr_provider_api_key().as_str(), "sk-ds-saved");
    assert!(!ui.get_mgr_editor_open());
    let relay_row = (0..ui.get_mgr_providers().row_count())
        .filter_map(|i| ui.get_mgr_providers().row_data(i))
        .find(|row| row.id.as_str() == relay_id)
        .expect("relay row present");
    assert_eq!(relay_row.name.as_str(), "我的中转站");
    assert_eq!(relay_row.status_hint.as_str(), "已暂存");

    // Switch back to the relay -> both connection draft and inline model editor draft are restored.
    ui.invoke_mgr_select_provider(relay_id.clone().into());
    assert_eq!(ui.get_mgr_provider_name().as_str(), "我的中转站");
    assert_eq!(ui.get_mgr_provider_base_url().as_str(), "https://api.mengluo.win/v1");
    assert_eq!(ui.get_mgr_provider_api_key().as_str(), "sk-draft-relay");
    assert!(!ui.get_mgr_provider_enabled());
    assert!(ui.get_mgr_editor_open());
    assert!(ui.get_mgr_editor_is_new());
    assert_eq!(ui.get_mgr_editor_capability(), 1);
    assert_eq!(ui.get_mgr_editor_model_name().as_str(), "deepseek-ch");
    assert_eq!(ui.get_mgr_editor_display_name().as_str(), "DeepSeek 翻译");
    assert_eq!(ui.get_mgr_editor_description().as_str(), "中转高性价比翻译");
    assert_eq!(
        ui.get_mgr_editor_endpoint_override().as_str(),
        "https://override.example.com/v1/chat"
    );
    assert!(ui.get_mgr_editor_show_advanced());
    assert!(ui.get_mgr_probe_status().as_str().contains("已恢复暂存"));

    // Adding another provider preset while relay has staged drafts must also keep relay's draft.
    ui.invoke_mgr_add_provider_preset("groq".into());
    let groq_id = ui.get_mgr_selected_provider_id().to_string();
    assert_ne!(groq_id, relay_id);
    assert!(!ui.get_mgr_editor_open());

    ui.invoke_mgr_select_provider(relay_id.clone().into());
    assert_eq!(ui.get_mgr_provider_base_url().as_str(), "https://api.mengluo.win/v1");
    assert!(ui.get_mgr_editor_open());

    // Saving the relay clears its connection draft; cancelling the editor clears "已暂存".
    ui.invoke_mgr_save_provider_clicked();
    assert_eq!(
        config.borrow().models.provider(&relay_id).unwrap().base_url,
        "https://api.mengluo.win/v1"
    );
    ui.invoke_mgr_cancel_model_edit();
    assert!(!ui.get_mgr_editor_open());
    let relay_row_after = (0..ui.get_mgr_providers().row_count())
        .filter_map(|i| ui.get_mgr_providers().row_data(i))
        .find(|row| row.id.as_str() == relay_id)
        .expect("relay row present");
    assert_ne!(relay_row_after.status_hint.as_str(), "已暂存");
}

#[test]
fn closing_model_manager_skips_orphaned_drafts_and_saves_only_effective_changes() {
    for (input, expected, notifications) in [("", "", 0), ("  ", "", 0), (" key ", "key", 1)] {
        let host = offscreen_settings();
        let ui = &host.ui;
        let config = Rc::new(RefCell::new(AppConfig::default()));
        let save = ConfigSave::new(config.clone(), Default::default());
        let actions = ActionQueue::default();
        models::bind(ui, &save, &actions, None);
        ui.invoke_open_model_manager(-1);
        ui.invoke_mgr_add_provider_preset("custom".into());
        let id = ui.get_mgr_selected_provider_id();
        ui.set_mgr_provider_api_key("orphan".into());
        ui.invoke_mgr_select_provider("bailian".into());

        // Simulate a registry refresh outside the dialog, bypassing its draft cleanup.
        config
            .borrow_mut()
            .models
            .remove_provider(id.as_str())
            .unwrap();
        ui.set_mgr_provider_api_key(input.into());
        actions.borrow_mut().clear();
        ui.invoke_mgr_close_requested();

        assert!(!ui.get_show_model_manager_dialog());
        let cfg = config.borrow();
        assert!(cfg.models.provider(id.as_str()).is_none());
        assert_eq!(cfg.models.bailian().unwrap().api_key, expected);
        assert_eq!(actions.borrow().len(), notifications);
    }
}

#[test]
fn closing_model_manager_auto_saves_staged_drafts_on_non_active_providers() {
    let host = offscreen_settings();
    let ui = &host.ui;
    let config = Rc::new(RefCell::new(AppConfig::default()));
    let save = ConfigSave::new(config.clone(), Default::default());
    let actions = ActionQueue::default();
    models::bind(ui, &save, &actions, None);

    ui.invoke_open_model_manager(-1);
    ui.invoke_mgr_add_provider_preset("openai_compatible".into());
    let relay_id = ui.get_mgr_selected_provider_id().to_string();

    // Edit relay, then switch away to Bailian and also edit Bailian's key.
    ui.set_mgr_provider_name("暂存中转站".into());
    ui.set_mgr_provider_base_url("https://staged.example.com/v1".into());
    ui.set_mgr_provider_api_key("  sk-staged-relay  ".into());

    ui.invoke_mgr_select_provider("bailian".into());
    ui.set_mgr_provider_api_key("sk-staged-bailian".into());

    actions.borrow_mut().clear();
    ui.invoke_mgr_close_requested();

    // Both providers' unsaved edits must be persisted on close.
    let cfg = config.borrow();
    let relay = cfg.models.provider(&relay_id).expect("relay exists");
    assert_eq!(relay.name, "暂存中转站");
    assert_eq!(relay.base_url, "https://staged.example.com/v1");
    assert_eq!(relay.api_key, "sk-staged-relay");
    assert_eq!(cfg.models.bailian().unwrap().api_key, "sk-staged-bailian");
    assert!(matches!(
        actions.borrow().as_slice(),
        [SettingsAction::Change(SettingsChange::ModelsSaved {
            banner_message: Some("已自动保存服务商设置"),
            ..
        })]
    ));
}

#[test]
fn local_refresh_preserves_staged_cloud_drafts_and_publishes_reload_on_disk_change() {
    use crate::settings_actions::ModelChange;
    use vrc_core::{LOCAL_PROVIDER_ID, find_local_model_spec, make_model_ref};
    use vrc_speech::LocalGateway;

    let temp_dir = std::env::temp_dir().join(format!(
        "vrc-local-refresh-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let spec = find_local_model_spec("qwen3-1.7b-q4").expect("qwen3-1.7b-q4 spec exists");

    let mut cfg = AppConfig::default();
    cfg.local_models.storage_dir = temp_dir.to_string_lossy().into_owned();
    let model_path = cfg.local_models.model_file_path(spec);
    std::fs::create_dir_all(model_path.parent().unwrap()).expect("create model dir");
    std::fs::write(&model_path, b"GGUFdummy").expect("write dummy model");
    cfg.models.sync_local_models(&cfg.local_models);
    cfg.models.speak_translate_ref = Some(make_model_ref(LOCAL_PROVIDER_ID, spec.id));

    let rt = tokio::runtime::Runtime::new().expect("create tokio runtime");
    let gw = LocalGateway::start(rt.handle(), cfg.local_models.clone()).expect("start gateway");

    let host = offscreen_settings();
    let ui = &host.ui;
    let config = Rc::new(RefCell::new(cfg));
    let save = ConfigSave::new(config.clone(), Default::default());
    let actions = ActionQueue::default();
    let slot = models::LocalModelSlotState::new(gw.clone(), rt.handle().clone());
    models::bind(ui, &save, &actions, Some(&slot));

    let bailian_status = || {
        let providers = ui.get_mgr_providers();
        (0..providers.row_count())
            .filter_map(|i| providers.row_data(i))
            .find(|p| p.id.as_str() == "bailian")
            .map(|p| p.status_hint.to_string())
            .expect("bailian row present")
    };

    // Stage an unsaved cloud edit on Bailian, then switch to the Local panel.
    ui.invoke_open_model_manager(-1);
    ui.set_mgr_provider_api_key("sk-unsaved-bailian".into());
    ui.invoke_mgr_select_provider("local".into());
    assert_eq!(bailian_status(), "已暂存");

    // Delete the model file from disk and click Refresh: staged cloud draft stays visible and
    // a silent hot-reload action is dispatched with banner_message = None.
    std::fs::remove_file(&model_path).expect("remove dummy model");
    actions.borrow_mut().clear();
    ui.invoke_local_refresh_clicked();

    assert_eq!(bailian_status(), "已暂存");
    assert!(matches!(
        actions.borrow().as_slice(),
        [SettingsAction::Change(SettingsChange::ModelsSaved {
            mt_change: ModelChange::Reload,
            banner_message: None,
            ..
        })]
    ));

    // Refreshing again with no further disk change must not emit a spurious reload.
    actions.borrow_mut().clear();
    ui.invoke_local_refresh_clicked();
    assert!(actions.borrow().is_empty());
    assert_eq!(bailian_status(), "已暂存");

    rt.block_on(gw.shutdown());
    let _ = std::fs::remove_dir_all(&temp_dir);
}
