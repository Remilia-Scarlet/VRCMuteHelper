//! VRChat Desktop Mode event loop hosting transparent layered overlays and global hotkeys.
//!
//! Runs whenever SteamVR is not active (or `--desktop-overlay` is passed), driving the Speak
//! and Translate [`LayeredHudWindow`]s, global/contextual hotkeys, click-through locking,
//! inline IME editing, and the shared desktop Settings console.

use crate::UiSession;
use crate::desktop_overlay::{
    DesktopHotkeyEvent, GlobalHotkeyHost, LayeredHudWindow, resolve_desktop_rect,
};
use crate::settings_desktop::SettingsAction;
use crate::speak_input::SpeakInput;
use anyhow::Result;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::thread;
use std::time::Duration;
use tracing::{debug, info};
use vrc_core::{
    DesktopWindowRect, HudKind, WindowAnchorMode, format_hotkey_button_badge, format_hotkey_display,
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

/// Run the layered desktop host until Settings closes or an update requests exit.
pub(crate) fn run(session: UiSession<'_>) -> Result<()> {
    DesktopLoop::new(session)?.run();
    Ok(())
}

/// Own native resources and the last state applied to them; Slint callbacks may
/// change the requested state independently between frames.
struct DesktopLoop<'a> {
    hotkeys: GlobalHotkeyHost,
    speak_overlay: LayeredHudWindow,
    translate_overlay: LayeredHudWindow,
    input: SpeakInput,
    speak_cursor_pos: Rc<Cell<Option<(i32, i32)>>>,
    applied_speak_vis: bool,
    applied_translate_vis: bool,
    applied_speak_lock: bool,
    applied_translate_lock: bool,
    speak_resize_hl: bool,
    translate_resize_hl: bool,
    session: UiSession<'a>,
}

impl<'a> DesktopLoop<'a> {
    fn new(mut session: UiSession<'a>) -> Result<Self> {
        let config_save = session.save;
        let speak_hud = &mut session.speak_hud;
        let translate_hud = &mut session.translate_hud;
        let desktop_settings = &mut session.desktop_settings;
        let signals = &session.signals;
        let speak_cursor_pos = Rc::new(Cell::new(None));
        let cursor_cell = Rc::clone(&speak_cursor_pos);
        speak_hud.ui.on_draft_cursor_changed(move |x, y| {
            cursor_cell.set(Some((x.round() as i32, y.round() as i32)));
        });
        *signals.is_desktop_mode.borrow_mut() = true;
        let auto_open_huds = config_save.config().desktop.auto_open_huds_on_startup;
        apply_desktop_startup_visibility(
            &signals.speak_visible,
            &signals.translate_visible,
            auto_open_huds,
        );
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

        let speak_overlay = LayeredHudWindow::create(
            HudKind::Speak,
            &speak_rect_cfg,
            desktop_opacity,
            desktop_topmost,
        )?;
        let translate_overlay = LayeredHudWindow::create(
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

        let hotkeys = GlobalHotkeyHost::create()?;
        let input = SpeakInput::new(speak_hud, session.speak_ctrl.command_sender(), config_save);
        let mut host = Self {
            hotkeys,
            speak_overlay,
            translate_overlay,
            input,
            speak_cursor_pos,
            applied_speak_vis: false,
            applied_translate_vis: false,
            applied_speak_lock: speak_rect_cfg.locked,
            applied_translate_lock: translate_rect_cfg.locked,
            speak_resize_hl: false,
            translate_resize_hl: false,
            session,
        };
        host.configure_hotkeys(true);
        host.sync_pose_view();
        host.speak_overlay.set_text_edit_enabled(
            *host.session.signals.speak_visible.borrow()
                && !speak_rect_cfg.locked
                && (!host.session.speak_hud.ui.get_auto_send()
                    || host.session.speak_hud.ui.get_preview_text().is_empty()),
        );
        Ok(host)
    }

    fn run(&mut self) {
        while !self.session.desktop_settings.is_closed() {
            if self.process_settings() {
                break;
            }
            self.process_hotkeys();
            self.sync_windows();
            // Incoming auto-send speech must disarm editing before native input is consumed.
            self.poll_sessions();
            self.tick_speak();
            self.tick_translate();
            self.session.save.tick();
            thread::sleep(Duration::from_millis(16));
        }
    }

    fn sync_pose_view(&mut self) {
        self.session.desktop_settings.sync_pose_view(
            &self.session.save.config(),
            *self.session.signals.speak_visible.borrow(),
            *self.session.signals.translate_visible.borrow(),
        );
    }

    fn configure_hotkeys(&mut self, startup: bool) {
        let hk_warnings = self
            .hotkeys
            .apply_config(&self.session.save.config().desktop);
        {
            let cfg = self.session.save.config();
            self.session.speak_hud.ui.set_send_hotkey_hint(
                format_hotkey_button_badge(&cfg.desktop.hotkey_send_chatbox).into(),
            );
            self.session.speak_hud.ui.set_clear_hotkey_hint(
                format_hotkey_button_badge(&cfg.desktop.hotkey_clear_draft).into(),
            );
        }

        if !startup {
            if !hk_warnings.is_empty() {
                self.session
                    .desktop_settings
                    .set_banner(hk_warnings.join("；"), 3);
            }
            return;
        }
        if hk_warnings.is_empty() {
            let cfg = self.session.save.config();
            let sk = format_hotkey_display(&cfg.desktop.hotkey_toggle_speak);
            let tk = format_hotkey_display(&cfg.desktop.hotkey_toggle_translate);
            let message = format!(
                "桌面模式已就绪：按 {sk} 开关 Speak 窗口、{tk} 开关 Translate 窗口（可在「桌面模式设置」修改）"
            );
            self.session.desktop_settings.set_banner(message, 1);
        } else {
            self.session.desktop_settings.set_banner(
                format!("桌面模式已就绪（部分热键冲突：{}）", hk_warnings.join("；")),
                3,
            );
        }
    }

    /// Return immediately on update so later queued actions cannot touch retiring windows.
    fn process_settings(&mut self) -> bool {
        let actions = self.session.desktop_settings.tick(true);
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
                    self.session.desktop_settings.set_banner(msg, 0);
                }
                SettingsAction::RecenterWorldAnchor => {
                    self.session
                        .desktop_settings
                        .set_banner("当前为桌面模式，VR 世界锚定仅在 SteamVR 中生效", 0);
                }
                SettingsAction::ResetPose(hud) => {
                    self.session.desktop_settings.reset_vr_pose(hud);
                    self.sync_pose_view();
                    self.session
                        .desktop_settings
                        .persist_and_report("已重置所选 VR 窗口坐标并保存");
                }
                SettingsAction::OpenSteamVrBindings => {
                    self.session
                        .desktop_settings
                        .set_banner("未检测到 SteamVR，请先启动 SteamVR 再打开绑定页面", 3);
                }
                SettingsAction::ToggleSteamVrAutoLaunch => {
                    self.session
                        .desktop_settings
                        .set_banner("未检测到 SteamVR，请先启动 SteamVR 再设置自动启动", 3);
                }
                SettingsAction::VrKeyboardDefaultOpenChanged(enabled) => {
                    self.session.desktop_settings.set_banner(
                        if enabled {
                            "已设置 VR 模式打开 Speak 窗口时默认展开虚拟键盘（启动 SteamVR 后生效）"
                        } else {
                            "已设置 VR 模式打开 Speak 窗口时默认收起虚拟键盘（启动 SteamVR 后生效）"
                        },
                        1,
                    );
                }
                SettingsAction::Change(change) => change.apply(
                    self.session.speak_ctrl,
                    self.session.translate_ctrl,
                    &self.session.translate_hud,
                    &self.session.desktop_settings,
                ),
                SettingsAction::ToggleDesktopHud(hud) => match hud {
                    HudKind::Speak => {
                        let mut v = self.session.signals.speak_visible.borrow_mut();
                        *v = !*v;
                        info!(visible = *v, "Desktop console toggled Speak overlay");
                    }
                    HudKind::Translate => {
                        let mut v = self.session.signals.translate_visible.borrow_mut();
                        *v = !*v;
                        info!(visible = *v, "Desktop console toggled Translate overlay");
                    }
                    HudKind::Settings => {
                        self.session.desktop_settings.bring_to_front();
                    }
                },
                SettingsAction::DesktopHotkeyRecordingChanged(recording) => {
                    let warnings = self.hotkeys.set_suspended(recording);
                    if !recording && !warnings.is_empty() {
                        self.session
                            .desktop_settings
                            .set_banner(warnings.join("；"), 3);
                    }
                }
                SettingsAction::DesktopHotkeysChanged => self.configure_hotkeys(false),
                SettingsAction::DesktopOpacityChanged(opacity) => {
                    self.speak_overlay.set_opacity(opacity);
                    self.translate_overlay.set_opacity(opacity);
                }
                SettingsAction::DesktopAlwaysOnTopChanged(topmost) => {
                    self.speak_overlay.set_always_on_top(topmost);
                    self.translate_overlay.set_always_on_top(topmost);
                    self.session.desktop_settings.set_banner(
                        if topmost {
                            "已开启桌面悬浮窗始终置顶"
                        } else {
                            "已关闭桌面悬浮窗始终置顶"
                        },
                        1,
                    );
                }

                SettingsAction::DesktopEditTranslateModeChanged(mode) => {
                    crate::settings_actions::apply_edit_mode(
                        mode,
                        self.session.speak_ctrl,
                        &self.session.desktop_settings,
                    )
                }
                SettingsAction::ResetDesktopWindow(hud) => self.reset_window(hud),
                SettingsAction::CloseVrOverlay => {}
                SettingsAction::QuitForUpdate => {
                    info!("Exiting desktop mode to apply downloaded update");
                    return true;
                }
            }
        }
        if self.session.signals.settings_btn_clicked.take() {
            self.session.desktop_settings.bring_to_front();
        }
        if let Some(filter) = self.session.signals.history_btn_clicked.borrow_mut().take() {
            self.session.desktop_settings.open_history_tab(filter);
            self.session.desktop_settings.bring_to_front();
        }
        false
    }

    fn reset_window(&mut self, hud: HudKind) {
        let def_rect = match hud {
            HudKind::Speak => DesktopWindowRect::speak_default(),
            HudKind::Translate | HudKind::Settings => DesktopWindowRect::translate_default(),
        };
        let (rx, ry, rw, rh) = resolve_desktop_rect(hud, &def_rect);
        match hud {
            HudKind::Speak => {
                self.session.save.edit(|cfg| cfg.desktop.speak = def_rect);
                self.session.speak_hud.ui.set_locked(false);
                self.speak_overlay
                    .set_rect(rx, ry, rw, rh, &mut self.session.speak_hud.surface);
            }
            HudKind::Translate => {
                self.session
                    .save
                    .edit(|cfg| cfg.desktop.translate = def_rect);
                self.session.translate_hud.ui.set_locked(false);
                self.translate_overlay.set_rect(
                    rx,
                    ry,
                    rw,
                    rh,
                    &mut self.session.translate_hud.surface,
                );
            }
            HudKind::Settings => {}
        }
        self.sync_pose_view();
        self.session
            .desktop_settings
            .persist_and_report("已重置所选桌面悬浮窗位置与尺寸");
    }

    fn process_hotkeys(&mut self) {
        // Leave Enter and Backspace to the focused editor, even with a pending draft.
        let speak = &self.session.speak_hud;
        let editing = self.speak_overlay.has_focus() && !speak.ui.get_locked();
        let draft_hotkeys_active = *self.session.signals.speak_visible.borrow()
            && !speak.ui.get_auto_send()
            && !editing
            && self.input.has_draft(speak)
            && (self
                .hotkeys
                .is_vrchat_or_hwnd_foreground(self.speak_overlay.hwnd_raw())
                || self.speak_overlay.is_hovered());

        let warnings = self.hotkeys.sync_draft_hotkeys(draft_hotkeys_active);
        if !warnings.is_empty() {
            self.session
                .desktop_settings
                .set_banner(warnings.join("；"), 3);
        }

        // A toggle earlier in this batch may hide Speak before a send or clear event.
        for hk in self.hotkeys.drain_events() {
            match hk {
                DesktopHotkeyEvent::ToggleSpeak => {
                    let mut v = self.session.signals.speak_visible.borrow_mut();
                    *v = !*v;
                    info!(visible = *v, "Global hotkey toggled desktop Speak overlay");
                }
                DesktopHotkeyEvent::ToggleTranslate => {
                    let mut v = self.session.signals.translate_visible.borrow_mut();
                    *v = !*v;
                    info!(
                        visible = *v,
                        "Global hotkey toggled desktop Translate overlay"
                    );
                }
                DesktopHotkeyEvent::ToggleClickThrough => {
                    let next_locked = !(self.session.speak_hud.ui.get_locked()
                        || self.session.translate_hud.ui.get_locked());
                    self.session.speak_hud.ui.set_locked(next_locked);
                    self.session.translate_hud.ui.set_locked(next_locked);

                    self.session.save.edit(|cfg| {
                        cfg.desktop.speak.locked = next_locked;
                        cfg.desktop.translate.locked = next_locked;
                    });
                    info!(
                        locked = next_locked,
                        "Global hotkey toggled desktop click-through"
                    );
                    self.session.desktop_settings.set_banner(
                        if next_locked {
                            "快捷键：悬浮窗已锁定（鼠标穿透）"
                        } else {
                            "快捷键：悬浮窗已解锁（可拖拽与点击）"
                        },
                        1,
                    );
                }

                DesktopHotkeyEvent::SendChatbox => {
                    if draft_hotkeys_active
                        && *self.session.signals.speak_visible.borrow()
                        && self.input.submit(&self.session.speak_hud)
                    {
                        self.hotkeys.sync_draft_hotkeys(false);
                    }
                }
                DesktopHotkeyEvent::ClearDraft => {
                    if draft_hotkeys_active
                        && *self.session.signals.speak_visible.borrow()
                        && self.input.has_draft(&self.session.speak_hud)
                    {
                        self.input.clear(&self.session.speak_hud);
                        self.hotkeys.sync_draft_hotkeys(false);
                    }
                }
            }
        }
    }

    fn sync_windows(&mut self) {
        let cur_speak = *self.session.signals.speak_visible.borrow();
        let cur_translate = *self.session.signals.translate_visible.borrow();
        let mut status_dirty = false;

        if cur_speak != self.applied_speak_vis {
            if !cur_speak {
                self.input.blur(&self.session.speak_hud);
            } else {
                self.input.reset(&self.session.speak_hud);
            }
            self.speak_overlay.set_visible(cur_speak);
            self.applied_speak_vis = cur_speak;
            status_dirty = true;
        }
        if cur_translate != self.applied_translate_vis {
            self.translate_overlay.set_visible(cur_translate);
            self.applied_translate_vis = cur_translate;
            status_dirty = true;
        }

        let cur_speak_lock = self.session.speak_hud.ui.get_locked();
        if cur_speak_lock != self.applied_speak_lock {
            self.applied_speak_lock = cur_speak_lock;
            if cur_speak_lock {
                self.input.blur(&self.session.speak_hud);
            }
            self.speak_overlay
                .set_click_through(cur_speak_lock, &self.session.speak_hud.surface);
            status_dirty = true;
            if cur_speak_lock {
                self.show_lock_hint("Speak");
            }
        }

        if self.input.mode_change(&self.session.speak_hud) == Some(true)
            && self.speak_overlay.has_focus()
        {
            self.speak_overlay.exit_text_edit_and_restore_focus();
        }
        let cur_translate_lock = self.session.translate_hud.ui.get_locked();
        if cur_translate_lock != self.applied_translate_lock {
            self.applied_translate_lock = cur_translate_lock;
            self.translate_overlay
                .set_click_through(cur_translate_lock, &self.session.translate_hud.surface);
            status_dirty = true;
            if cur_translate_lock {
                self.show_lock_hint("Translate");
            }
        }

        if status_dirty {
            self.session.desktop_settings.sync_pose_view(
                &self.session.save.config(),
                cur_speak,
                cur_translate,
            );
        }
    }

    fn show_lock_hint(&self, name: &str) {
        let hotkey = format_hotkey_display(
            &self
                .session
                .save
                .config()
                .desktop
                .hotkey_toggle_click_through,
        );
        self.session.desktop_settings.set_banner(
            format!("{name} 窗口已锁定穿透（可点击「已锁」按钮或按 {hotkey} 解锁）"),
            0,
        );
    }

    fn poll_sessions(&mut self) {
        self.session.local_lifecycle.sync(
            &self.session.save.config(),
            self.applied_speak_vis,
            self.applied_translate_vis,
            &self.session.speak_hud,
            &self.session.translate_hud,
        );
        self.input.poll(
            self.session.speak_ctrl,
            &self.session.speak_hud,
            self.applied_speak_vis,
        );
        if let Some(snap) = self.session.speak_ctrl.take_usage_update() {
            self.session.desktop_settings.update_usage(&snap);
        }
        self.sync_editor();
        self.session
            .translate_ctrl
            .set_listening(self.applied_translate_vis);
        let _ = self
            .session
            .translate_ctrl
            .poll_ui(&self.session.translate_hud);
        if let Some(snap) = self.session.translate_ctrl.take_usage_update() {
            self.session.desktop_settings.update_usage(&snap);
        }
    }

    fn sync_editor(&mut self) {
        // When auto-send is ON and speech transcript enters the box, immediately disable
        // the armed typing cursor so the user cannot edit text about to auto-send.

        let auto_send_speech_active = self.input.speech_active(&self.session.speak_hud);
        if auto_send_speech_active
            && (self.speak_overlay.has_focus()
                || self.session.speak_hud.ui.get_editor_focused()
                || self.session.speak_hud.ui.invoke_draft_has_focus())
        {
            self.input.blur(&self.session.speak_hud);
            self.speak_overlay.exit_text_edit_and_restore_focus();
            debug!("Incoming auto-send speech disarmed empty Speak input cursor");
        }

        let text_edit_allowed =
            self.applied_speak_vis && !self.applied_speak_lock && !auto_send_speech_active;
        self.speak_overlay.set_text_edit_enabled(text_edit_allowed);
        if text_edit_allowed {
            self.speak_overlay.set_edit_rect(
                self.session.speak_hud.ui.get_edit_area_x(),
                self.session.speak_hud.ui.get_edit_area_y(),
                self.session.speak_hud.ui.get_edit_area_width(),
                self.session.speak_hud.ui.get_edit_area_height(),
            );
        } else {
            self.speak_overlay.set_edit_rect(0.0, 0.0, 0.0, 0.0);
        }
        self.sync_caret();
    }

    fn sync_caret(&mut self) {
        if let Some((cx, cy)) = self.speak_cursor_pos.take() {
            self.speak_overlay.set_ime_caret_pos(cx, cy);
        }
    }

    fn tick_speak(&mut self) {
        if self.applied_speak_vis {
            self.speak_overlay.set_lock_btn_rect(
                self.session.speak_hud.ui.get_lock_btn_x(),
                self.session.speak_hud.ui.get_lock_btn_y(),
                self.session.speak_hud.ui.get_lock_btn_width(),
                self.session.speak_hud.ui.get_lock_btn_height(),
            );
            self.speak_overlay.set_header_drag_rect(
                self.session.speak_hud.ui.get_header_drag_x(),
                self.session.speak_hud.ui.get_header_drag_y(),
                self.session.speak_hud.ui.get_header_drag_width(),
                self.session.speak_hud.ui.get_header_drag_height(),
            );
        }

        let s_res = self.speak_overlay.tick(
            &mut self.session.speak_hud.surface,
            &self.session.signals.speak_drag_pressed,
        );
        if s_res.resize_highlight != self.speak_resize_hl {
            self.speak_resize_hl = s_res.resize_highlight;
            self.session
                .speak_hud
                .ui
                .set_resize_highlight(self.speak_resize_hl);
        }
        if let Some(rect) = s_res.committed_rect {
            self.session
                .save
                .edit(|cfg| commit_rect(&mut cfg.desktop.speak, rect));
        }
        let result = self
            .input
            .process(&self.session.speak_hud, s_res.text_events);
        if result.escape {
            self.input.blur(&self.session.speak_hud);
            self.speak_overlay.exit_text_edit_and_restore_focus();
        }
        if result.consumed_draft {
            self.hotkeys.sync_draft_hotkeys(false);
            if !result.escape
                && !self.session.speak_hud.ui.get_auto_send()
                && self.speak_overlay.has_focus()
            {
                self.session.speak_hud.ui.invoke_focus_draft();
                self.session.speak_hud.ui.set_editor_focused(true);
            }
        }
        // Editing can move the caret again within this frame.
        self.sync_caret();
        self.speak_overlay
            .present_if_dirty(&mut self.session.speak_hud.surface);
    }

    fn tick_translate(&mut self) {
        if self.applied_translate_vis {
            self.translate_overlay.set_lock_btn_rect(
                self.session.translate_hud.ui.get_lock_btn_x(),
                self.session.translate_hud.ui.get_lock_btn_y(),
                self.session.translate_hud.ui.get_lock_btn_width(),
                self.session.translate_hud.ui.get_lock_btn_height(),
            );
            self.translate_overlay.set_header_drag_rect(
                self.session.translate_hud.ui.get_header_drag_x(),
                self.session.translate_hud.ui.get_header_drag_y(),
                self.session.translate_hud.ui.get_header_drag_width(),
                self.session.translate_hud.ui.get_header_drag_height(),
            );
        }

        let t_res = self.translate_overlay.tick(
            &mut self.session.translate_hud.surface,
            &self.session.signals.translate_drag_pressed,
        );
        if t_res.resize_highlight != self.translate_resize_hl {
            self.translate_resize_hl = t_res.resize_highlight;
            self.session
                .translate_hud
                .ui
                .set_resize_highlight(self.translate_resize_hl);
        }
        if let Some(rect) = t_res.committed_rect {
            self.session
                .save
                .edit(|cfg| commit_rect(&mut cfg.desktop.translate, rect));
        }
    }
}

/// A drag commits geometry only; preserve independent click-through preferences.
fn commit_rect(target: &mut DesktopWindowRect, (x, y, w, h): (i32, i32, u32, u32)) {
    target.x = Some(x);
    target.y = Some(y);
    target.width = w;
    target.height = h;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drag_commit_preserves_lock_and_negative_monitor_coordinates() {
        let mut rect = DesktopWindowRect::speak_default();
        rect.locked = true;
        commit_rect(&mut rect, (-1280, -40, 720, 320));
        assert_eq!((rect.x, rect.y), (Some(-1280), Some(-40)));
        assert_eq!((rect.width, rect.height), (720, 320));
        assert!(rect.locked);
    }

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
