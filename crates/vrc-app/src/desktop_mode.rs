//! VRChat Desktop Mode event loop hosting transparent layered overlays and global hotkeys.
//!
//! Runs whenever SteamVR is not active (or `--desktop-overlay` is passed), driving the Speak
//! and Translate [`LayeredHudWindow`]s, global/contextual hotkeys, click-through locking,
//! inline IME editing, and the shared desktop Settings console.

use crate::desktop_overlay::{
    resolve_desktop_rect, DesktopHotkeyEvent, GlobalHotkeyHost, LayeredHudWindow,
};
use crate::settings_desktop::SettingsAction;
use crate::speak_input::SpeakInput;
use crate::HudSignals;
use anyhow::Result;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::thread;
use std::time::Duration;
use tracing::{debug, info};
use vrc_core::{
    format_hotkey_button_badge, format_hotkey_display, DesktopWindowRect, HudKind, WindowAnchorMode,
};

/// Set the initial `(speak_visible, translate_visible)` flags when entering Desktop Mode
/// according to `desktop.auto_open_huds_on_startup`.
fn apply_desktop_startup_visibility(
    speak_visible: &RefCell<bool>,
    translate_visible: &RefCell<bool>,
    auto_open_huds: bool,
) {
    *speak_visible.borrow_mut() = auto_open_huds;
    *translate_visible.borrow_mut() = auto_open_huds;
}

pub(crate) fn run(session: crate::UiSession<'_>) -> Result<()> {
    let crate::UiSession {
        save: config_save,
        mut speak_hud,
        mut translate_hud,
        signals,
        speak_ctrl,
        translate_ctrl,
        mut desktop_settings,
    } = session;
    let HudSignals {
        speak_visible,
        translate_visible,
        settings_btn_clicked,
        speak_drag_pressed,
        translate_drag_pressed,
        is_desktop_mode,
    } = signals;
    let speak_cursor_pos = Rc::new(Cell::new(None));
    let cursor_cell = Rc::clone(&speak_cursor_pos);
    speak_hud.ui.on_draft_cursor_changed(move |x, y| {
        cursor_cell.set(Some((x.round() as i32, y.round() as i32)));
    });
    *is_desktop_mode.borrow_mut() = true;
    let auto_open_huds = config_save.config().desktop.auto_open_huds_on_startup;
    apply_desktop_startup_visibility(&speak_visible, &translate_visible, auto_open_huds);
    if auto_open_huds {
        info!("Desktop mode started; opening Speak and Translate overlays on startup");
    } else {
        info!("Desktop mode started with Speak and Translate overlays hidden by config");
    }
    desktop_settings.set_desktop_mode_active(true);

    let (speak_rect_cfg, translate_rect_cfg, desktop_opacity, desktop_topmost) = {
        let cfg = config_save.config();
        (
            cfg.desktop.speak.clone(),
            cfg.desktop.translate.clone(),
            cfg.desktop.opacity,
            cfg.desktop.always_on_top,
        )
    };

    let mut speak_overlay = LayeredHudWindow::create(
        HudKind::Speak,
        &speak_rect_cfg,
        desktop_opacity,
        desktop_topmost,
    )?;
    let mut translate_overlay = LayeredHudWindow::create(
        HudKind::Translate,
        &translate_rect_cfg,
        desktop_opacity,
        desktop_topmost,
    )?;

    let (sw, sh) = speak_overlay.size();
    speak_hud.surface.resize(sw, sh);
    speak_hud.ui.set_locked(speak_rect_cfg.locked);
    speak_hud.ui.set_editable_mode(true);
    let _ = speak_hud.surface.render_if_needed();

    let (tw, th) = translate_overlay.size();
    translate_hud.surface.resize(tw, th);
    translate_hud.ui.set_locked(translate_rect_cfg.locked);
    let _ = translate_hud.surface.render_if_needed();

    let mut hotkeys = GlobalHotkeyHost::create()?;
    let hk_warnings = hotkeys.apply_config(&config_save.config().desktop);
    {
        let cfg = config_save.config();
        speak_hud.ui.set_send_hotkey_hint(
            format_hotkey_button_badge(&cfg.desktop.hotkey_send_chatbox).into(),
        );
        speak_hud.ui.set_clear_hotkey_hint(
            format_hotkey_button_badge(&cfg.desktop.hotkey_clear_draft).into(),
        );
    }
    if hk_warnings.is_empty() {
        let cfg = config_save.config();
        let sk = format_hotkey_display(&cfg.desktop.hotkey_toggle_speak);
        let tk = format_hotkey_display(&cfg.desktop.hotkey_toggle_translate);
        desktop_settings.set_banner(
            format!(
                "桌面模式已就绪：按 {} 开关 Speak 窗口、{} 开关 Translate 窗口（可在「桌面模式设置」修改）",
                sk, tk
            ),
            1,
        );
    } else {
        desktop_settings.set_banner(
            format!("桌面模式已就绪（部分热键冲突：{}）", hk_warnings.join("；")),
            3,
        );
    }
    desktop_settings.sync_pose_view(
        &config_save.config(),
        *speak_visible.borrow(),
        *translate_visible.borrow(),
    );

    let mut input = SpeakInput::new(&speak_hud, speak_ctrl.command_sender(), config_save);
    speak_overlay.set_text_edit_enabled(
        *speak_visible.borrow()
            && !speak_rect_cfg.locked
            && (!speak_hud.ui.get_auto_send() || speak_hud.ui.get_preview_text().is_empty()),
    );
    let mut applied_speak_vis = false;
    let mut applied_translate_vis = false;
    let mut applied_speak_lock = speak_rect_cfg.locked;
    let mut applied_translate_lock = translate_rect_cfg.locked;
    let mut speak_resize_hl = false;
    let mut translate_resize_hl = false;

    let mut quit_for_update = false;
    while !desktop_settings.is_closed() && !quit_for_update {
        let actions = desktop_settings.tick(true);
        for act in actions {
            match act {
                SettingsAction::AnchorModeChanged(mode) => {
                    let msg = match mode {
                        WindowAnchorMode::World => {
                            "已切换为「相对VRC世界固定」（启动 SteamVR 后生效）"
                        }
                        WindowAnchorMode::Hmd => {
                            "已切换为「相对头显画面固定」（启动 SteamVR 后生效）"
                        }
                    };
                    desktop_settings.set_banner(msg, 0);
                }
                SettingsAction::RecenterWorldAnchor => {
                    desktop_settings
                        .set_banner("当前为桌面模式，VR 世界锚定仅在 SteamVR 中生效", 0);
                }
                SettingsAction::ResetPose(hud) => {
                    desktop_settings.reset_vr_pose(hud);
                    desktop_settings.sync_pose_view(
                        &config_save.config(),
                        *speak_visible.borrow(),
                        *translate_visible.borrow(),
                    );
                    desktop_settings.persist_and_report("已重置所选 VR 窗口坐标并保存");
                }
                SettingsAction::OpenSteamVrBindings => {
                    desktop_settings
                        .set_banner("未检测到 SteamVR，请先启动 SteamVR 再打开绑定页面", 3);
                }
                SettingsAction::ToggleSteamVrAutoLaunch => {
                    desktop_settings
                        .set_banner("未检测到 SteamVR，请先启动 SteamVR 再设置自动启动", 3);
                }
                SettingsAction::VrKeyboardDefaultOpenChanged(enabled) => {
                    desktop_settings.set_banner(
                        if enabled {
                            "已设置 VR 模式打开 Speak 窗口时默认展开虚拟键盘（启动 SteamVR 后生效）"
                        } else {
                            "已设置 VR 模式打开 Speak 窗口时默认收起虚拟键盘（启动 SteamVR 后生效）"
                        },
                        1,
                    );
                }
                SettingsAction::Change(change) => change.apply(
                    speak_ctrl,
                    translate_ctrl,
                    &translate_hud,
                    &desktop_settings,
                ),
                SettingsAction::ToggleDesktopHud(hud) => match hud {
                    HudKind::Speak => {
                        let mut v = speak_visible.borrow_mut();
                        *v = !*v;
                        info!(visible = *v, "Desktop console toggled Speak overlay");
                    }
                    HudKind::Translate => {
                        let mut v = translate_visible.borrow_mut();
                        *v = !*v;
                        info!(visible = *v, "Desktop console toggled Translate overlay");
                    }
                    HudKind::Settings => {
                        desktop_settings.bring_to_front();
                    }
                },
                SettingsAction::DesktopHotkeyRecordingChanged(recording) => {
                    let warnings = hotkeys.set_suspended(recording);
                    if !recording && !warnings.is_empty() {
                        desktop_settings.set_banner(warnings.join("；"), 3);
                    }
                }
                SettingsAction::DesktopHotkeysChanged => {
                    let warnings = hotkeys.apply_config(&config_save.config().desktop);
                    {
                        let cfg = config_save.config();
                        speak_hud.ui.set_send_hotkey_hint(
                            format_hotkey_button_badge(&cfg.desktop.hotkey_send_chatbox).into(),
                        );
                        speak_hud.ui.set_clear_hotkey_hint(
                            format_hotkey_button_badge(&cfg.desktop.hotkey_clear_draft).into(),
                        );
                    }
                    if !warnings.is_empty() {
                        desktop_settings.set_banner(warnings.join("；"), 3);
                    }
                }
                SettingsAction::DesktopOpacityChanged(opacity) => {
                    speak_overlay.set_opacity(opacity);
                    translate_overlay.set_opacity(opacity);
                }
                SettingsAction::DesktopAlwaysOnTopChanged(topmost) => {
                    speak_overlay.set_always_on_top(topmost);
                    translate_overlay.set_always_on_top(topmost);
                    desktop_settings.set_banner(
                        if topmost {
                            "已开启桌面悬浮窗始终置顶"
                        } else {
                            "已关闭桌面悬浮窗始终置顶"
                        },
                        1,
                    );
                }

                SettingsAction::DesktopEditTranslateModeChanged(mode) => {
                    crate::settings_actions::apply_edit_mode(mode, speak_ctrl, &desktop_settings)
                }
                SettingsAction::ResetDesktopWindow(hud) => {
                    let def_rect = match hud {
                        HudKind::Speak => DesktopWindowRect::speak_default(),
                        HudKind::Translate | HudKind::Settings => {
                            DesktopWindowRect::translate_default()
                        }
                    };
                    let (rx, ry, rw, rh) = resolve_desktop_rect(hud, &def_rect);
                    match hud {
                        HudKind::Speak => {
                            config_save.edit(|cfg| cfg.desktop.speak = def_rect);
                            speak_hud.ui.set_locked(false);
                            speak_overlay.set_rect(rx, ry, rw, rh, &mut speak_hud.surface);
                        }
                        HudKind::Translate => {
                            config_save.edit(|cfg| cfg.desktop.translate = def_rect);
                            translate_hud.ui.set_locked(false);
                            translate_overlay.set_rect(rx, ry, rw, rh, &mut translate_hud.surface);
                        }
                        HudKind::Settings => {}
                    }
                    desktop_settings.sync_pose_view(
                        &config_save.config(),
                        *speak_visible.borrow(),
                        *translate_visible.borrow(),
                    );
                    desktop_settings.persist_and_report("已重置所选桌面悬浮窗位置与尺寸");
                }
                SettingsAction::CloseVrOverlay => {}
                SettingsAction::QuitForUpdate => {
                    info!("Exiting desktop mode to apply downloaded update");
                    quit_for_update = true;
                    break;
                }
            }
        }
        if quit_for_update {
            break;
        }

        if *settings_btn_clicked.borrow() {
            *settings_btn_clicked.borrow_mut() = false;
            desktop_settings.bring_to_front();
        }

        // Dynamically activate contextual Send / Clear hotkeys when VRChat or Speak HUD
        // has focus (or cursor is interacting with the unlocked Speak overlay), Speak HUD
        // is visible, auto-send is off, a draft is waiting, AND the user is NOT actively
        // editing inside the Speak text input (so Backspace/Enter work normally while typing).
        let cur_auto_send = speak_hud.ui.get_auto_send();
        let speak_editing_focused =
            speak_overlay.has_focus() && !cur_auto_send && !speak_hud.ui.get_locked();

        let has_pending_draft = !cur_auto_send && input.has_draft(&speak_hud);
        let draft_hotkeys_active = *speak_visible.borrow()
            && !cur_auto_send
            && !speak_editing_focused
            && has_pending_draft
            && (hotkeys.is_vrchat_or_hwnd_foreground(speak_overlay.hwnd_raw())
                || speak_overlay.is_hovered());

        let warnings = hotkeys.sync_draft_hotkeys(draft_hotkeys_active);
        if !warnings.is_empty() {
            desktop_settings.set_banner(warnings.join("；"), 3);
        }

        // Process system-wide & contextual desktop hotkeys (work even while VRChat has focus)
        for hk in hotkeys.drain_events() {
            match hk {
                DesktopHotkeyEvent::ToggleSpeak => {
                    let mut v = speak_visible.borrow_mut();
                    *v = !*v;
                    info!(visible = *v, "Global hotkey toggled desktop Speak overlay");
                }
                DesktopHotkeyEvent::ToggleTranslate => {
                    let mut v = translate_visible.borrow_mut();
                    *v = !*v;
                    info!(
                        visible = *v,
                        "Global hotkey toggled desktop Translate overlay"
                    );
                }
                DesktopHotkeyEvent::ToggleClickThrough => {
                    let next_locked = !(speak_hud.ui.get_locked() || translate_hud.ui.get_locked());
                    speak_hud.ui.set_locked(next_locked);
                    translate_hud.ui.set_locked(next_locked);

                    config_save.edit(|cfg| {
                        cfg.desktop.speak.locked = next_locked;
                        cfg.desktop.translate.locked = next_locked;
                    });
                    info!(
                        locked = next_locked,
                        "Global hotkey toggled desktop click-through"
                    );
                    desktop_settings.set_banner(
                        if next_locked {
                            "快捷键：悬浮窗已锁定（鼠标穿透）"
                        } else {
                            "快捷键：悬浮窗已解锁（可拖拽与点击）"
                        },
                        1,
                    );
                }

                DesktopHotkeyEvent::SendChatbox => {
                    if draft_hotkeys_active && *speak_visible.borrow() && input.submit(&speak_hud) {
                        hotkeys.sync_draft_hotkeys(false);
                    }
                }
                DesktopHotkeyEvent::ClearDraft => {
                    if draft_hotkeys_active
                        && *speak_visible.borrow()
                        && input.has_draft(&speak_hud)
                    {
                        input.clear(&speak_hud);
                        hotkeys.sync_draft_hotkeys(false);
                    }
                }
            }
        }

        let cur_speak = *speak_visible.borrow();
        let cur_translate = *translate_visible.borrow();
        let mut status_dirty = false;

        if cur_speak != applied_speak_vis {
            if !cur_speak {
                input.blur(&speak_hud);
            } else {
                input.reset(&speak_hud);
            }
            speak_overlay.set_visible(cur_speak);
            applied_speak_vis = cur_speak;
            status_dirty = true;
        }
        if cur_translate != applied_translate_vis {
            translate_overlay.set_visible(cur_translate);
            applied_translate_vis = cur_translate;
            status_dirty = true;
        }

        let cur_speak_lock = speak_hud.ui.get_locked();
        if cur_speak_lock != applied_speak_lock {
            applied_speak_lock = cur_speak_lock;
            if cur_speak_lock {
                input.blur(&speak_hud);
            }
            speak_overlay.set_click_through(cur_speak_lock, &speak_hud.surface);
            status_dirty = true;
            if cur_speak_lock {
                let hk = format_hotkey_display(
                    &config_save.config().desktop.hotkey_toggle_click_through,
                );
                desktop_settings.set_banner(
                    format!("Speak 窗口已锁定穿透（可点击「已锁」按钮或按 {} 解锁）", hk),
                    0,
                );
            }
        }

        if input.mode_change(&speak_hud) == Some(true) && speak_overlay.has_focus() {
            speak_overlay.exit_text_edit_and_restore_focus();
        }
        let cur_translate_lock = translate_hud.ui.get_locked();
        if cur_translate_lock != applied_translate_lock {
            applied_translate_lock = cur_translate_lock;
            translate_overlay.set_click_through(cur_translate_lock, &translate_hud.surface);
            status_dirty = true;
            if cur_translate_lock {
                let hk = format_hotkey_display(
                    &config_save.config().desktop.hotkey_toggle_click_through,
                );
                desktop_settings.set_banner(
                    format!("Translate 窗口已锁定穿透（可点击「已锁」按钮或按 {} 解锁）", hk),
                    0,
                );
            }
        }

        if status_dirty {
            desktop_settings.sync_pose_view(&config_save.config(), cur_speak, cur_translate);
        }

        // Drive live audio capture + Bailian STT / LiveTranslate sessions BEFORE overlay tick
        // so any incoming auto-send speech immediately disarms an empty armed editor cursor.

        input.poll(speak_ctrl, &speak_hud, cur_speak);
        if let Some(snap) = speak_ctrl.take_usage_update() {
            desktop_settings.update_usage(&snap);
        }

        // When auto-send is ON and speech transcript enters the box, immediately disable
        // the armed typing cursor so the user cannot edit text about to auto-send.

        let auto_send_speech_active = input.speech_active(&speak_hud);
        if auto_send_speech_active
            && (speak_overlay.has_focus()
                || speak_hud.ui.get_editor_focused()
                || speak_hud.ui.invoke_draft_has_focus())
        {
            input.blur(&speak_hud);
            speak_overlay.exit_text_edit_and_restore_focus();
            debug!("Incoming auto-send speech disarmed empty Speak input cursor");
        }

        let text_edit_allowed = cur_speak && !cur_speak_lock && !auto_send_speech_active;
        speak_overlay.set_text_edit_enabled(text_edit_allowed);
        if text_edit_allowed {
            speak_overlay.set_edit_rect(
                speak_hud.ui.get_edit_area_x(),
                speak_hud.ui.get_edit_area_y(),
                speak_hud.ui.get_edit_area_width(),
                speak_hud.ui.get_edit_area_height(),
            );
        } else {
            speak_overlay.set_edit_rect(0.0, 0.0, 0.0, 0.0);
        }
        if let Some((cx, cy)) = speak_cursor_pos.take() {
            speak_overlay.set_ime_caret_pos(cx, cy);
        }

        translate_ctrl.set_listening(cur_translate);
        let _ = translate_ctrl.poll_ui(&translate_hud);
        if let Some(snap) = translate_ctrl.take_usage_update() {
            desktop_settings.update_usage(&snap);
        }

        if cur_speak {
            speak_overlay.set_lock_btn_rect(
                speak_hud.ui.get_lock_btn_x(),
                speak_hud.ui.get_lock_btn_y(),
                speak_hud.ui.get_lock_btn_width(),
                speak_hud.ui.get_lock_btn_height(),
            );
            speak_overlay.set_header_drag_rect(
                speak_hud.ui.get_header_drag_x(),
                speak_hud.ui.get_header_drag_y(),
                speak_hud.ui.get_header_drag_width(),
                speak_hud.ui.get_header_drag_height(),
            );
        }

        // Tick & render floating layered desktop overlays
        let s_res = speak_overlay.tick(&mut speak_hud.surface, &speak_drag_pressed);
        if s_res.resize_highlight != speak_resize_hl {
            speak_resize_hl = s_res.resize_highlight;
            speak_hud.ui.set_resize_highlight(speak_resize_hl);
        }
        if let Some((x, y, w, h)) = s_res.committed_rect {
            config_save.edit(|cfg| {
                cfg.desktop.speak.x = Some(x);
                cfg.desktop.speak.y = Some(y);
                cfg.desktop.speak.width = w;
                cfg.desktop.speak.height = h;
            });
        }
        let result = input.process(&speak_hud, s_res.text_events);
        if result.escape {
            input.blur(&speak_hud);
            speak_overlay.exit_text_edit_and_restore_focus();
        }
        if result.consumed_draft {
            hotkeys.sync_draft_hotkeys(false);
            if !result.escape && !speak_hud.ui.get_auto_send() && speak_overlay.has_focus() {
                speak_hud.ui.invoke_focus_draft();
                speak_hud.ui.set_editor_focused(true);
            }
        }
        if let Some((cx, cy)) = speak_cursor_pos.take() {
            speak_overlay.set_ime_caret_pos(cx, cy);
        }
        speak_overlay.present_if_dirty(&mut speak_hud.surface);

        if cur_translate {
            translate_overlay.set_lock_btn_rect(
                translate_hud.ui.get_lock_btn_x(),
                translate_hud.ui.get_lock_btn_y(),
                translate_hud.ui.get_lock_btn_width(),
                translate_hud.ui.get_lock_btn_height(),
            );
            translate_overlay.set_header_drag_rect(
                translate_hud.ui.get_header_drag_x(),
                translate_hud.ui.get_header_drag_y(),
                translate_hud.ui.get_header_drag_width(),
                translate_hud.ui.get_header_drag_height(),
            );
        }

        let t_res = translate_overlay.tick(&mut translate_hud.surface, &translate_drag_pressed);
        if t_res.resize_highlight != translate_resize_hl {
            translate_resize_hl = t_res.resize_highlight;
            translate_hud.ui.set_resize_highlight(translate_resize_hl);
        }
        if let Some((x, y, w, h)) = t_res.committed_rect {
            config_save.edit(|cfg| {
                cfg.desktop.translate.x = Some(x);
                cfg.desktop.translate.y = Some(y);
                cfg.desktop.translate.width = w;
                cfg.desktop.translate.height = h;
            });
        }

        config_save.tick();
        thread::sleep(Duration::from_millis(16));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_startup_visibility_follows_auto_open_config() {
        let speak_visible = RefCell::new(false);
        let translate_visible = RefCell::new(false);

        apply_desktop_startup_visibility(&speak_visible, &translate_visible, true);
        assert!(*speak_visible.borrow());
        assert!(*translate_visible.borrow());

        // Calling again with `true` is idempotent and preserves open state.
        apply_desktop_startup_visibility(&speak_visible, &translate_visible, true);
        assert!(*speak_visible.borrow());
        assert!(*translate_visible.borrow());

        // Disabling auto-open keeps both overlays hidden on startup.
        apply_desktop_startup_visibility(&speak_visible, &translate_visible, false);
        assert!(!*speak_visible.borrow());
        assert!(!*translate_visible.borrow());
    }
}
