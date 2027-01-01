//! Shared Slint callback wiring for Speak and Translate HUDs across VR, Desktop, and Preview hosts.

use crate::config_save::ConfigSave;
use crate::speak_session::{SpeakCommand, SpeakController, SpeakTranslateTargets};
use crate::translate_session::{TranslateCommand, TranslateController};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use tracing::info;
use vrc_render::{ComponentHandle, SpeakHudHost, TranslateHudHost};

/// Callback state shared by the two HUDs and whichever host runs the event loop.
pub(crate) struct HudSignals {
    pub speak_visible: Rc<RefCell<bool>>,
    pub translate_visible: Rc<RefCell<bool>>,
    pub settings_btn_clicked: Rc<RefCell<bool>>,
    /// Requested History tab filter when a HUD's "历史" shortcut is clicked (`1=speak, 2=translate`).
    pub history_btn_clicked: Rc<RefCell<Option<i32>>>,
    pub speak_drag_pressed: Rc<Cell<bool>>,
    pub translate_drag_pressed: Rc<Cell<bool>>,
    pub is_desktop_mode: Rc<RefCell<bool>>,
}

pub(crate) fn bind_hud_callbacks(
    speak_hud: &SpeakHudHost,
    translate_hud: &TranslateHudHost,
    speak_ctrl: &SpeakController,
    translate_ctrl: &TranslateController,
    config_save: &ConfigSave,
    preview_mode: bool,
) -> HudSignals {
    // Shared UI action flags driven by Slint button callbacks
    let speak_visible = Rc::new(RefCell::new(preview_mode));
    let translate_visible = Rc::new(RefCell::new(preview_mode));
    let settings_btn_clicked = Rc::new(RefCell::new(false));
    let history_btn_clicked = Rc::new(RefCell::new(None));
    let speak_drag_pressed = Rc::new(Cell::new(false));
    let translate_drag_pressed = Rc::new(Cell::new(false));
    let is_desktop_mode = Rc::new(RefCell::new(false));

    #[cfg(not(windows))]
    {
        let cmd_tx = speak_ctrl.command_sender();
        let ui_weak = speak_hud.ui.as_weak();
        speak_hud.ui.on_send_clicked(move || {
            info!("Slint callback fired: SpeakHud::send_clicked");
            if let Some(ui) = ui_weak.upgrade() {
                let text = ui.get_preview_text().to_string();
                if !text.trim().is_empty() {
                    let _ = cmd_tx.send(SpeakCommand::SendText(text));
                    ui.set_preview_text("".into());
                    ui.set_preview_translation_text("".into());
                    ui.set_preview_original_text("".into());
                    ui.set_char_count(0);
                }
            }
        });
    }
    // Windows routes the toggle through SpeakInput, which owns the IME-clean draft.
    #[cfg(not(windows))]
    {
        let cmd_tx = speak_ctrl.command_sender();
        let ui_weak = speak_hud.ui.as_weak();
        let save = config_save.clone();
        speak_hud.ui.on_toggle_auto_send(move || {
            info!("Slint callback fired: SpeakHud::toggle_auto_send");
            if let Some(ui) = ui_weak.upgrade() {
                let next = !ui.get_auto_send();
                ui.set_auto_send(next);
                save.edit(|cfg| cfg.osc.auto_send = next);
                let _ = cmd_tx.send(if next {
                    SpeakCommand::EnableAutoSend(String::new())
                } else {
                    SpeakCommand::DisableAutoSend
                });
            }
        });
    }
    let toggle_language = |toggle: fn(&vrc_render::SpeakHud)| {
        let cmd_tx = speak_ctrl.command_sender();
        let ui_weak = speak_hud.ui.as_weak();
        let save = config_save.clone();
        move || {
            if let Some(ui) = ui_weak.upgrade() {
                toggle(&ui);
                let targets = SpeakTranslateTargets {
                    en: ui.get_translate_en(),
                    ja: ui.get_translate_ja(),
                    ko: ui.get_translate_ko(),
                };
                save.edit(|cfg| {
                    cfg.speak_provider.translate_en = targets.en;
                    cfg.speak_provider.translate_ja = targets.ja;
                    cfg.speak_provider.translate_ko = targets.ko;
                });
                let _ = cmd_tx.send(SpeakCommand::SetTranslateTargets(targets));
            }
        }
    };
    speak_hud.ui.on_toggle_translate_en(toggle_language(|ui| {
        ui.set_translate_en(!ui.get_translate_en())
    }));
    speak_hud.ui.on_toggle_translate_ja(toggle_language(|ui| {
        ui.set_translate_ja(!ui.get_translate_ja())
    }));
    speak_hud.ui.on_toggle_translate_ko(toggle_language(|ui| {
        ui.set_translate_ko(!ui.get_translate_ko())
    }));
    {
        let cmd_tx = speak_ctrl.command_sender();
        let ui_weak = speak_hud.ui.as_weak();
        let save = config_save.clone();
        speak_hud.ui.on_toggle_send_translation_only(move || {
            info!("Slint callback fired: SpeakHud::toggle_send_translation_only");
            if let Some(ui) = ui_weak.upgrade() {
                let next = !ui.get_send_translation_only();
                ui.set_send_translation_only(next);
                save.edit(|cfg| cfg.speak_provider.send_translation_only = next);
                let _ = cmd_tx.send(SpeakCommand::SetSendTranslationOnly(next));
            }
        });
    }

    #[cfg(not(windows))]
    {
        let cmd_tx = speak_ctrl.command_sender();
        let ui_weak = speak_hud.ui.as_weak();
        speak_hud.ui.on_clear_clicked(move || {
            info!("Slint callback fired: SpeakHud::clear_clicked");
            let _ = cmd_tx.send(SpeakCommand::Clear);
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_preview_text("".into());
                ui.set_preview_translation_text("".into());
                ui.set_preview_original_text("".into());
                ui.set_char_count(0);
            }
        });
    }
    {
        let vis = Rc::clone(&speak_visible);
        speak_hud.ui.on_close_clicked(move || {
            info!("Slint callback fired: SpeakHud::close_clicked");
            *vis.borrow_mut() = false;
        });
    }
    {
        let ui_weak = speak_hud.ui.as_weak();
        let save = config_save.clone();
        let desktop_flag = Rc::clone(&is_desktop_mode);
        speak_hud.ui.on_toggle_lock(move || {
            info!("Slint callback fired: SpeakHud::toggle_lock");
            if let Some(ui) = ui_weak.upgrade() {
                let next = !ui.get_locked();
                ui.set_locked(next);
                save.edit(|cfg| {
                    if *desktop_flag.borrow() {
                        cfg.desktop.speak.locked = next;
                    } else {
                        cfg.windows.speak.locked = next;
                    }
                });
            }
        });
    }
    {
        let vis = Rc::clone(&translate_visible);
        translate_hud.ui.on_close_clicked(move || {
            info!("Slint callback fired: TranslateHud::close_clicked");
            *vis.borrow_mut() = false;
        });
    }
    {
        let ui_weak = translate_hud.ui.as_weak();
        let save = config_save.clone();
        let desktop_flag = Rc::clone(&is_desktop_mode);
        translate_hud.ui.on_toggle_lock(move || {
            info!("Slint callback fired: TranslateHud::toggle_lock");
            if let Some(ui) = ui_weak.upgrade() {
                let next = !ui.get_locked();
                ui.set_locked(next);
                save.edit(|cfg| {
                    if *desktop_flag.borrow() {
                        cfg.desktop.translate.locked = next;
                    } else {
                        cfg.windows.translate.locked = next;
                    }
                });
            }
        });
    }
    {
        let ui_weak = translate_hud.ui.as_weak();
        let tr_cmd_tx = translate_ctrl.command_sender();
        translate_hud.ui.on_toggle_sync_to_osc(move || {
            info!("Slint callback fired: TranslateHud::toggle_sync_to_osc");
            if let Some(ui) = ui_weak.upgrade() {
                let next = !ui.get_sync_to_osc();
                ui.set_sync_to_osc(next);
                let _ = tr_cmd_tx.send(TranslateCommand::SetSyncToOsc(next));
            }
        });
    }
    {
        let tr_cmd_tx = translate_ctrl.command_sender();
        translate_hud.ui.on_clear_clicked(move || {
            info!("Slint callback fired: TranslateHud::clear_clicked");
            let _ = tr_cmd_tx.send(TranslateCommand::Clear);
        });
    }
    {
        let flag = Rc::clone(&history_btn_clicked);
        speak_hud.ui.on_history_clicked(move || {
            info!("Slint callback fired: SpeakHud::history_clicked");
            *flag.borrow_mut() = Some(1);
        });
    }
    {
        let flag = Rc::clone(&history_btn_clicked);
        translate_hud.ui.on_history_clicked(move || {
            info!("Slint callback fired: TranslateHud::history_clicked");
            *flag.borrow_mut() = Some(2);
        });
    }
    {
        let flag = Rc::clone(&settings_btn_clicked);
        speak_hud.ui.on_settings_clicked(move || {
            info!("Slint callback fired: SpeakHud::settings_clicked");
            *flag.borrow_mut() = true;
        });
    }
    {
        let flag = Rc::clone(&settings_btn_clicked);
        translate_hud.ui.on_settings_clicked(move || {
            info!("Slint callback fired: TranslateHud::settings_clicked");
            *flag.borrow_mut() = true;
        });
    }
    {
        let flag = Rc::clone(&speak_drag_pressed);
        speak_hud.ui.on_drag_surface_pressed(move || {
            flag.set(true);
        });
    }
    {
        let flag = Rc::clone(&translate_drag_pressed);
        translate_hud.ui.on_drag_surface_pressed(move || {
            flag.set(true);
        });
    }

    HudSignals {
        speak_visible,
        translate_visible,
        settings_btn_clicked,
        history_btn_clicked,
        speak_drag_pressed,
        translate_drag_pressed,
        is_desktop_mode,
    }
}
