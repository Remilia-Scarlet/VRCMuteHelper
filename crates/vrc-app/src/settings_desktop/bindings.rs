//! Settings VR & Desktop tabs: SteamVR bindings, global/contextual hotkey recording, and layout actions.

use std::cell::RefCell;
use std::rc::Rc;

use vrc_core::{
    format_hotkey_display, AppConfig, DesktopEditTranslateMode, DesktopModeConfig, HudKind,
    WindowAnchorMode,
};
use vrc_render::{ComponentHandle, SettingsWindow};

use super::{ActionQueue, ConfigSave, SettingsAction, SettingsChange};

fn hud_from_index(idx: i32) -> HudKind {
    if idx == 1 {
        HudKind::Translate
    } else {
        HudKind::Speak
    }
}

fn anchor_mode_from_index(idx: i32) -> WindowAnchorMode {
    if idx == 0 {
        WindowAnchorMode::World
    } else {
        WindowAnchorMode::Hmd
    }
}

fn anchor_mode_to_index(mode: WindowAnchorMode) -> i32 {
    match mode {
        WindowAnchorMode::World => 0,
        WindowAnchorMode::Hmd => 1,
    }
}

pub(super) fn populate_general_ui(ui: &SettingsWindow, cfg: &AppConfig) {
    ui.set_anchor_mode(anchor_mode_to_index(cfg.windows.anchor_mode));
    ui.set_vr_keyboard_default_open(cfg.windows.vr_keyboard_default_open);
    ui.set_vr_auto_open_huds(cfg.windows.auto_open_huds_on_startup);
}

fn edit_translate_mode_to_index(mode: DesktopEditTranslateMode) -> i32 {
    match mode {
        DesktopEditTranslateMode::AutoDebounce => 0,
        DesktopEditTranslateMode::OnSendOnly => 1,
    }
}

pub(super) fn populate_desktop_ui(
    ui: &SettingsWindow,
    cfg: &AppConfig,
    speak_visible: bool,
    translate_visible: bool,
) {
    ui.set_desktop_speak_visible(speak_visible);
    ui.set_desktop_translate_visible(translate_visible);

    ui.set_desktop_hotkey_speak(format_hotkey_display(&cfg.desktop.hotkey_toggle_speak).into());
    ui.set_desktop_hotkey_translate(
        format_hotkey_display(&cfg.desktop.hotkey_toggle_translate).into(),
    );
    ui.set_desktop_hotkey_click_through(
        format_hotkey_display(&cfg.desktop.hotkey_toggle_click_through).into(),
    );
    ui.set_desktop_hotkey_send_chatbox(
        format_hotkey_display(&cfg.desktop.hotkey_send_chatbox).into(),
    );
    ui.set_desktop_hotkey_clear_draft(
        format_hotkey_display(&cfg.desktop.hotkey_clear_draft).into(),
    );

    let opacity = cfg.desktop.opacity.clamp(0.30, 1.0);
    ui.set_desktop_opacity(opacity);
    ui.set_desktop_opacity_text(format!("{}%", (opacity * 100.0).round() as i32).into());
    ui.set_desktop_always_on_top(cfg.desktop.always_on_top);
    ui.set_desktop_auto_open_huds(cfg.desktop.auto_open_huds_on_startup);
    ui.set_desktop_edit_translate_mode(edit_translate_mode_to_index(
        cfg.desktop.edit_translate_mode,
    ));
}

pub(super) fn hotkey_slot_label(slot: i32) -> &'static str {
    match slot {
        0 => "开关 Speak 窗口",
        1 => "开关 Translate 窗口",
        2 => "切换鼠标穿透",
        3 => "发送到 Chatbox",
        4 => "清空",
        _ => "快捷键",
    }
}

pub(super) fn is_contextual_hotkey_slot(slot: i32) -> bool {
    matches!(slot, 3 | 4)
}

pub(super) fn set_desktop_hotkey_slot(
    cfg: &mut DesktopModeConfig,
    slot: i32,
    value: String,
) -> Option<&'static str> {
    // Clear duplicate binding on any other slot so two actions never fight over the same hotkey.
    let mut cleared_other = None;
    if !value.is_empty() {
        if slot != 0 && cfg.hotkey_toggle_speak.eq_ignore_ascii_case(&value) {
            cfg.hotkey_toggle_speak.clear();
            cleared_other = Some(hotkey_slot_label(0));
        }
        if slot != 1 && cfg.hotkey_toggle_translate.eq_ignore_ascii_case(&value) {
            cfg.hotkey_toggle_translate.clear();
            cleared_other = Some(hotkey_slot_label(1));
        }
        if slot != 2 && cfg.hotkey_toggle_click_through.eq_ignore_ascii_case(&value) {
            cfg.hotkey_toggle_click_through.clear();
            cleared_other = Some(hotkey_slot_label(2));
        }
        if slot != 3 && cfg.hotkey_send_chatbox.eq_ignore_ascii_case(&value) {
            cfg.hotkey_send_chatbox.clear();
            cleared_other = Some(hotkey_slot_label(3));
        }
        if slot != 4 && cfg.hotkey_clear_draft.eq_ignore_ascii_case(&value) {
            cfg.hotkey_clear_draft.clear();
            cleared_other = Some(hotkey_slot_label(4));
        }
    }
    match slot {
        0 => cfg.hotkey_toggle_speak = value,
        1 => cfg.hotkey_toggle_translate = value,
        2 => cfg.hotkey_toggle_click_through = value,
        3 => cfg.hotkey_send_chatbox = value,
        4 => cfg.hotkey_clear_draft = value,
        _ => {}
    }
    cleared_other
}

pub(super) fn bind(
    ui: &SettingsWindow,
    save: &ConfigSave,
    actions: &ActionQueue,
    recording_slot: &Rc<RefCell<Option<i32>>>,
    speak_visible: &Rc<RefCell<bool>>,
    translate_visible: &Rc<RefCell<bool>>,
) {
    {
        let cfg = save.config();
        populate_general_ui(ui, &cfg);
        populate_desktop_ui(
            ui,
            &cfg,
            *speak_visible.borrow(),
            *translate_visible.borrow(),
        );
    }

    // Callback: Switch anchor mode ("相对VRC世界固定" vs "相对头显画面固定")
    {
        let save = save.clone();
        let acts = Rc::clone(actions);
        ui.on_anchor_mode_changed(move |idx| {
            let mode = anchor_mode_from_index(idx);
            save.edit(|cfg| cfg.windows.anchor_mode = mode);
            acts.borrow_mut()
                .push(SettingsAction::AnchorModeChanged(mode));
        });
    }

    // Callback: Recenter world-fixed HUDs to current HMD camera pose
    {
        let acts = Rc::clone(actions);
        ui.on_recenter_world_anchor(move || {
            acts.borrow_mut().push(SettingsAction::RecenterWorldAnchor);
        });
    }

    // Callback: Reset specific window pose (0=Speak, 1=Translate)
    {
        let acts = Rc::clone(actions);
        ui.on_reset_hud_pose(move |idx| {
            let hud = hud_from_index(idx);
            acts.borrow_mut().push(SettingsAction::ResetPose(hud));
        });
    }

    // Callback: Open SteamVR controller binding UI
    {
        let acts = Rc::clone(actions);
        ui.on_open_steamvr_bindings(move || {
            acts.borrow_mut().push(SettingsAction::OpenSteamVrBindings);
        });
    }

    // Callback: Toggle SteamVR auto-launch overlay setting
    {
        let acts = Rc::clone(actions);
        ui.on_toggle_steamvr_auto_launch(move || {
            acts.borrow_mut()
                .push(SettingsAction::ToggleSteamVrAutoLaunch);
        });
    }

    // Callback: Toggle auto-opening Speak & Translate HUDs on VR Mode startup
    {
        let ui_weak = ui.as_weak();
        let save = save.clone();
        ui.on_toggle_vr_auto_open_huds(move || {
            let next = save.edit(|cfg| {
                cfg.windows.auto_open_huds_on_startup = !cfg.windows.auto_open_huds_on_startup;
                cfg.windows.auto_open_huds_on_startup
            });
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_vr_auto_open_huds(next);
                ui.set_status_banner(
                    if next {
                        "已开启：进入 VR 模式时自动打开 Speak 与 Translate 窗口（下次启动生效）"
                    } else {
                        "已关闭：进入 VR 模式时不自动打开 Speak 与 Translate 窗口（下次启动生效）"
                    }
                    .into(),
                );
                ui.set_status_banner_level(1);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let save = save.clone();
        let acts = Rc::clone(actions);
        ui.on_toggle_vr_keyboard_default_open(move || {
            let next = save.edit(|cfg| {
                cfg.windows.vr_keyboard_default_open = !cfg.windows.vr_keyboard_default_open;
                cfg.windows.vr_keyboard_default_open
            });
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_vr_keyboard_default_open(next);
            }
            acts.borrow_mut()
                .push(SettingsAction::VrKeyboardDefaultOpenChanged(next));
        });
    }

    // Callback: Explicit save button
    {
        let acts = Rc::clone(actions);
        ui.on_save_config_clicked(move || {
            acts.borrow_mut()
                .push(SettingsAction::Change(SettingsChange::SaveConfigNow));
        });
    }

    // Callback: Toggle desktop overlay HUD visibility (0=Speak, 1=Translate)
    {
        let acts = Rc::clone(actions);
        ui.on_toggle_desktop_hud(move |idx| {
            acts.borrow_mut()
                .push(SettingsAction::ToggleDesktopHud(hud_from_index(idx)));
        });
    }

    // Callback: Start/cancel desktop hotkey recording (0=speak, 1=translate, 2=lock, 3=send, 4=clear, -1=cancel)
    {
        let ui_weak = ui.as_weak();
        let rec_rc = Rc::clone(recording_slot);
        let acts = Rc::clone(actions);
        ui.on_start_hotkey_record(move |slot| {
            let next = if (0..=4).contains(&slot) {
                Some(slot)
            } else {
                None
            };
            let prev = *rec_rc.borrow();
            *rec_rc.borrow_mut() = next;
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_desktop_recording_slot(next.unwrap_or(-1));
                if let Some(s) = next {
                    ui.set_status_banner(
                        format!(
                            "正在录制「{}」快捷键，请按下组合键（按 Esc 取消）",
                            hotkey_slot_label(s)
                        )
                        .into(),
                    );
                    ui.set_status_banner_level(0);
                } else if prev.is_some() {
                    ui.set_status_banner("已取消录制快捷键".into());
                    ui.set_status_banner_level(0);
                }
            }
            if prev.is_some() != next.is_some() {
                acts.borrow_mut()
                    .push(SettingsAction::DesktopHotkeyRecordingChanged(
                        next.is_some(),
                    ));
            }
        });
    }

    // Callback: Clear a single desktop global hotkey
    {
        let ui_weak = ui.as_weak();
        let save = save.clone();
        let rec_rc = Rc::clone(recording_slot);
        let acts = Rc::clone(actions);
        let sv = Rc::clone(speak_visible);
        let tv = Rc::clone(translate_visible);
        ui.on_clear_desktop_hotkey(move |slot| {
            let was_recording = rec_rc.borrow_mut().take().is_some();
            save.edit(|cfg| {
                set_desktop_hotkey_slot(&mut cfg.desktop, slot, String::new());
            });
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_desktop_recording_slot(-1);
                populate_desktop_ui(&ui, &save.config(), *sv.borrow(), *tv.borrow());
                ui.set_status_banner(format!("已清除「{}」快捷键", hotkey_slot_label(slot)).into());
                ui.set_status_banner_level(0);
            }
            if was_recording {
                acts.borrow_mut()
                    .push(SettingsAction::DesktopHotkeyRecordingChanged(false));
            }
            acts.borrow_mut()
                .push(SettingsAction::DesktopHotkeysChanged);
        });
    }

    // Callback: Restore default desktop global hotkeys (Alt+1 / Alt+2 / Alt+3)
    {
        let ui_weak = ui.as_weak();
        let save = save.clone();
        let rec_rc = Rc::clone(recording_slot);
        let acts = Rc::clone(actions);
        let sv = Rc::clone(speak_visible);
        let tv = Rc::clone(translate_visible);
        ui.on_reset_desktop_hotkeys(move || {
            let was_recording = rec_rc.borrow_mut().take().is_some();
            let def = DesktopModeConfig::default();
            save.edit(|cfg| {
                cfg.desktop.hotkey_toggle_speak = def.hotkey_toggle_speak;
                cfg.desktop.hotkey_toggle_translate = def.hotkey_toggle_translate;
                cfg.desktop.hotkey_toggle_click_through = def.hotkey_toggle_click_through;
                cfg.desktop.hotkey_send_chatbox = def.hotkey_send_chatbox;
                cfg.desktop.hotkey_clear_draft = def.hotkey_clear_draft;
            });
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_desktop_recording_slot(-1);
                populate_desktop_ui(&ui, &save.config(), *sv.borrow(), *tv.borrow());
                ui.set_status_banner(
                    "已恢复默认桌面快捷键（Alt+1 / Alt+2 / Alt+3 / Enter / Backspace）".into(),
                );
                ui.set_status_banner_level(1);
            }
            if was_recording {
                acts.borrow_mut()
                    .push(SettingsAction::DesktopHotkeyRecordingChanged(false));
            }
            acts.borrow_mut()
                .push(SettingsAction::DesktopHotkeysChanged);
        });
    }

    // Callback: Desktop overlay opacity slider
    {
        let ui_weak = ui.as_weak();
        let save = save.clone();
        let acts = Rc::clone(actions);
        ui.on_desktop_opacity_changed(move |val| {
            let snapped = ((val * 20.0).round() / 20.0).clamp(0.30, 1.0);
            save.edit(|cfg| cfg.desktop.opacity = snapped);
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_desktop_opacity(snapped);
                ui.set_desktop_opacity_text(
                    format!("{}%", (snapped * 100.0).round() as i32).into(),
                );
            }
            acts.borrow_mut()
                .push(SettingsAction::DesktopOpacityChanged(snapped));
        });
    }

    // Callback: Toggle desktop overlay always-on-top
    {
        let ui_weak = ui.as_weak();
        let save = save.clone();
        let acts = Rc::clone(actions);
        ui.on_toggle_desktop_always_on_top(move || {
            let next = save.edit(|cfg| {
                cfg.desktop.always_on_top = !cfg.desktop.always_on_top;
                cfg.desktop.always_on_top
            });
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_desktop_always_on_top(next);
            }
            acts.borrow_mut()
                .push(SettingsAction::DesktopAlwaysOnTopChanged(next));
        });
    }

    // Callback: Toggle auto-opening Speak & Translate overlays on Desktop Mode startup
    {
        let ui_weak = ui.as_weak();
        let save = save.clone();
        ui.on_toggle_desktop_auto_open_huds(move || {
            let next = save.edit(|cfg| {
                cfg.desktop.auto_open_huds_on_startup = !cfg.desktop.auto_open_huds_on_startup;
                cfg.desktop.auto_open_huds_on_startup
            });
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_desktop_auto_open_huds(next);
                ui.set_status_banner(
                    if next {
                        "已开启：进入桌面模式时自动打开 Speak 与 Translate 窗口（下次启动生效）"
                    } else {
                        "已关闭：进入桌面模式时不自动打开 Speak 与 Translate 窗口（下次启动生效）"
                    }
                    .into(),
                );
                ui.set_status_banner_level(1);
            }
        });
    }

    // Both the VR and desktop pages edit the same Speak draft preference.
    {
        let ui_weak = ui.as_weak();
        let save = save.clone();
        let acts = Rc::clone(actions);
        ui.on_desktop_edit_translate_mode_changed(move |idx| {
            let mode = if idx == 1 {
                DesktopEditTranslateMode::OnSendOnly
            } else {
                DesktopEditTranslateMode::AutoDebounce
            };
            save.edit(|cfg| cfg.desktop.edit_translate_mode = mode);
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_desktop_edit_translate_mode(edit_translate_mode_to_index(mode));
            }
            acts.borrow_mut()
                .push(SettingsAction::DesktopEditTranslateModeChanged(mode));
        });
    }

    // Callback: Reset desktop overlay window position & size
    {
        let acts = Rc::clone(actions);
        ui.on_reset_desktop_window(move |idx| {
            acts.borrow_mut()
                .push(SettingsAction::ResetDesktopWindow(hud_from_index(idx)));
        });
    }

    // Callback: Close (hide) the in-VR Settings overlay without exiting the app
    {
        let acts = Rc::clone(actions);
        ui.on_close_vr_overlay(move || {
            acts.borrow_mut().push(SettingsAction::CloseVrOverlay);
        });
    }
}
