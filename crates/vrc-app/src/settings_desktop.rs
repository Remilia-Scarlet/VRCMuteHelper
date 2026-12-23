use std::cell::{Cell, RefCell};
use std::rc::Rc;

use anyhow::Result;
use tracing::{info, warn};
use vrc_audio::{list_input_devices, list_output_devices};
use vrc_core::{
    is_modifier_vk, AppConfig, DesktopEditTranslateMode, DesktopWindowRect, HotkeySpec, HudKind,
    UsageSnapshot, WindowAnchorMode,
};
use vrc_openvr::SteamVrBindingSnapshot;
use vrc_render::{Key, OffscreenSurface, SettingsWindowHost, SharedString};

use crate::config_save::ConfigSave;
use crate::settings_actions::SettingsChange;
use crate::updater::{UpdateController, UpdateStage, CURRENT_VERSION};

mod audio;
mod bindings;
mod models;
#[cfg(test)]
mod tests;
mod updates;
mod usage;
#[cfg(windows)]
mod win32_settings;

use bindings::{
    hotkey_slot_label, is_contextual_hotkey_slot, populate_desktop_ui, populate_general_ui,
    set_desktop_hotkey_slot,
};

type ActionQueue = Rc<RefCell<Vec<SettingsAction>>>;

const DEFAULT_SETTINGS_W: u32 = 840;
const DEFAULT_SETTINGS_H: u32 = 720;

/// Actions emitted by the desktop settings window for the main VR / desktop / preview loop to apply live.
#[derive(Debug, Clone)]
pub enum SettingsAction {
    AnchorModeChanged(WindowAnchorMode),
    RecenterWorldAnchor,
    ResetPose(HudKind),
    OpenSteamVrBindings,
    ToggleSteamVrAutoLaunch,
    VrKeyboardDefaultOpenChanged(bool),
    Change(SettingsChange),
    ToggleDesktopHud(HudKind),
    ToggleDesktopClickThrough,
    DesktopHotkeyRecordingChanged(bool),
    DesktopHotkeysChanged,
    DesktopOpacityChanged(f32),
    DesktopAlwaysOnTopChanged(bool),
    DesktopEditTranslateModeChanged(DesktopEditTranslateMode),
    ResetDesktopWindow(HudKind),
    CloseVrOverlay,
    QuitForUpdate,
}

/// Non-VR desktop control window hosting `SettingsWindow` on the same Slint software renderer.
#[cfg(windows)]
pub struct DesktopSettingsHost {
    window: win32_settings::NativeSettingsWindow,
    host: SettingsWindowHost,
    actions: ActionQueue,
    save: ConfigSave,
    speak_visible: Rc<RefCell<bool>>,
    translate_visible: Rc<RefCell<bool>>,
    recording_slot: Rc<RefCell<Option<i32>>>,
    drag_surface_pressed: Rc<Cell<bool>>,
    vr_frame_dirty: bool,
    last_usage: Rc<RefCell<UsageSnapshot>>,
    updater: Rc<UpdateController>,
    last_update_ui: (UpdateStage, u64, Option<u64>),
}

#[cfg(windows)]
impl DesktopSettingsHost {
    pub fn open(
        save: ConfigSave,
        speak_visible: Rc<RefCell<bool>>,
        translate_visible: Rc<RefCell<bool>>,
    ) -> Result<Self> {
        let window_title = format!("VRCMuteHelper 控制台 v{}", CURRENT_VERSION);
        let window = win32_settings::NativeSettingsWindow::create(
            DEFAULT_SETTINGS_W,
            DEFAULT_SETTINGS_H,
            &window_title,
        )?;
        let (init_w, init_h) = window.client_size();
        let host = SettingsWindowHost::new(init_w, init_h)?;
        let actions: ActionQueue = Rc::new(RefCell::new(Vec::new()));
        let recording_slot: Rc<RefCell<Option<i32>>> = Rc::new(RefCell::new(None));

        host.ui
            .set_config_path(save.path().display().to_string().into());
        let last_usage = usage::bind(&host.ui, save.path(), &actions);
        models::bind(&host.ui, &save, &actions);
        audio::bind(
            &host.ui,
            &save,
            &actions,
            list_input_devices,
            list_output_devices,
        );
        bindings::bind(
            &host.ui,
            &save,
            &actions,
            &recording_slot,
            &speak_visible,
            &translate_visible,
        );

        // Callback: Background empty-space press (used by VR unified click+drag interaction)
        let drag_surface_pressed = Rc::new(Cell::new(false));
        {
            let flag = Rc::clone(&drag_surface_pressed);
            host.ui.on_drag_surface_pressed(move || {
                flag.set(true);
            });
        }

        // Background GitHub Releases auto-updater
        let updater = updates::bind(&host.ui, &actions, &recording_slot);

        // Initial render and present immediately so the desktop window appears crisp on startup.
        let mut me = Self {
            window,
            host,
            actions,
            save,
            speak_visible,
            translate_visible,
            recording_slot,
            drag_surface_pressed,
            vr_frame_dirty: true,
            last_usage,
            updater,
            last_update_ui: (UpdateStage::Idle, 0, None),
        };
        let (w, h) = (me.host.surface.width(), me.host.surface.height());
        if let Some(rgba) = me.host.surface.render_if_needed() {
            me.window.present_rgba(w, h, rgba);
        }
        info!("Opened desktop VRCMuteHelper settings window");
        Ok(me)
    }

    pub fn is_closed(&self) -> bool {
        self.window.is_closed()
    }

    pub fn set_banner(&self, text: impl Into<String>, level: i32) {
        self.host.ui.set_status_banner(text.into().into());
        self.host.ui.set_status_banner_level(level);
    }

    pub fn set_desktop_mode_active(&self, active: bool) {
        self.host.ui.set_desktop_mode_active(active);
    }

    pub fn update_usage(&self, snap: &UsageSnapshot) {
        usage::update(&self.host.ui, &self.last_usage, snap);
    }

    pub fn update_bindings(&self, bindings: &SteamVrBindingSnapshot) {
        self.host.ui.set_binding_speak(bindings.toggle_speak.as_str().into());
        self.host
            .ui
            .set_binding_translate(bindings.toggle_translate.as_str().into());
        self.host.ui.set_binding_click(bindings.ui_click.as_str().into());
        self.host.ui.set_binding_scroll(bindings.ui_scroll.as_str().into());
    }

    pub fn clear_drag_surface_flag(&self) {
        self.drag_surface_pressed.set(false);
    }

    pub fn take_drag_surface_pressed(&self) -> bool {
        self.drag_surface_pressed.replace(false)
    }

    pub fn bring_to_front(&self) {
        self.window.bring_to_front();
    }

    pub fn set_vr_overlay_visible(&mut self, visible: bool) {
        self.host.ui.set_vr_overlay_visible(visible);
        if visible {
            self.vr_frame_dirty = true;
        }
    }

    pub fn set_vr_resize_highlight(&self, highlight: bool) {
        self.host.ui.set_vr_resize_highlight(highlight);
    }

    pub fn surface(&self) -> &OffscreenSurface {
        &self.host.surface
    }

    pub fn aspect_ratio(&self) -> f32 {
        (self.host.surface.width() as f32 / self.host.surface.height().max(1) as f32)
            .clamp(0.8, 2.5)
    }

    /// Render any pending Slint dirty regions (syncing the desktop window too) and return
    /// the RGBA8 buffer when the VR Settings overlay needs a texture upload.
    pub fn render_and_take_vr_rgba(&mut self) -> Option<(u32, u32, &[u8])> {
        let (w, h) = (self.host.surface.width(), self.host.surface.height());
        if let Some(rgba) = self.host.surface.render_if_needed() {
            self.window.present_rgba(w, h, rgba);
            self.vr_frame_dirty = false;
            return Some((w, h, self.host.surface.rgba_bytes()));
        }
        if self.vr_frame_dirty {
            self.vr_frame_dirty = false;
            return Some((w, h, self.host.surface.rgba_bytes()));
        }
        None
    }

    pub fn mark_vr_upload_failed(&mut self) {
        self.vr_frame_dirty = true;
    }

    pub fn update_auto_launch(&self, connected: bool, enabled: bool) {
        self.host.ui.set_steamvr_connected(connected);
        self.host.ui.set_steamvr_auto_launch(enabled);
    }

    /// Refresh VR & desktop settings UI when config or HUD visibility changes externally.
    pub fn sync_pose_view(
        &self,
        cfg: &AppConfig,
        speak_visible: bool,
        translate_visible: bool,
    ) {
        populate_general_ui(&self.host.ui, cfg);
        populate_desktop_ui(&self.host.ui, cfg, speak_visible, translate_visible);
    }

    pub fn reset_vr_pose(&self, hud: HudKind) {
        let defaults = AppConfig::default().windows;
        self.save.edit(|cfg| match hud {
            HudKind::Speak => cfg.windows.speak = defaults.speak,
            HudKind::Translate => cfg.windows.translate = defaults.translate,
            HudKind::Settings => cfg.windows.settings = defaults.settings,
        });
    }

    pub fn reset_inactive_desktop_window(&self, hud: HudKind) {
        self.save.edit(|cfg| match hud {
            HudKind::Speak => cfg.desktop.speak = DesktopWindowRect::speak_default(),
            HudKind::Translate => cfg.desktop.translate = DesktopWindowRect::translate_default(),
            HudKind::Settings => {}
        });
        self.sync_pose_view(
            &self.save.config(),
            *self.speak_visible.borrow(),
            *self.translate_visible.borrow(),
        );
        self.persist_and_report("已重置所选桌面悬浮窗位置（下次进入桌面模式生效）");
    }

    fn sync_update_ui(&mut self) {
        let snap = self.updater.snapshot();
        let key = (snap.stage, snap.downloaded_bytes, snap.total_bytes);
        if key != self.last_update_ui {
            self.last_update_ui = key;
            updates::apply_update_snapshot_to_ui(&self.host.ui, &snap);
        }
    }

    /// Pump Win32 messages (optional when another window on the same thread already pumped),
    /// inject desktop mouse/keyboard events into Slint, redraw if dirty, and drain pending actions.
    pub fn tick(&mut self, pump_os_messages: bool) -> Vec<SettingsAction> {
        if self.window.is_closed() {
            return Vec::new();
        }
        self.sync_update_ui();
        self.window
            .set_recording_hotkey(self.recording_slot.borrow().is_some());
        if pump_os_messages {
            self.window.pump_events();
        }

        let events = self.window.drain_events();
        let mut suppress_recording_followup = false;
        for ev in events {
            match ev {
                win32_settings::InputEvent::Resized(w, h) => {
                    self.host.surface.resize(w, h);
                }
                win32_settings::InputEvent::MouseMoved(x, y) => {
                    self.host.surface.inject_pointer_moved(x, y);
                }
                win32_settings::InputEvent::MouseLeftDown(x, y) => {
                    self.host.surface.inject_pointer_moved(x, y);
                    self.host.surface.inject_pointer_pressed(x, y);
                }
                win32_settings::InputEvent::MouseLeftUp(x, y) => {
                    self.host.surface.inject_pointer_moved(x, y);
                    self.host.surface.inject_pointer_released(x, y);
                }
                win32_settings::InputEvent::MouseLeave => {
                    self.host.surface.inject_pointer_exited();
                }
                win32_settings::InputEvent::MouseWheel(x, y, steps) => {
                    self.host
                        .surface
                        .inject_pointer_scrolled(x, y, 0.0, steps as f32 * 40.0);
                }
                win32_settings::InputEvent::KeyDown {
                    vk,
                    ctrl_down,
                    alt_down,
                    shift_down,
                    win_down,
                } => {
                    let active_slot = *self.recording_slot.borrow();
                    if let Some(slot) = active_slot {
                        // Escape cancels hotkey recording.
                        if vk == 0x1B {
                            *self.recording_slot.borrow_mut() = None;
                            suppress_recording_followup = true;
                            self.window.set_recording_hotkey(false);
                            self.host.ui.set_desktop_recording_slot(-1);
                            self.set_banner("已取消录制快捷键", 0);
                            self.actions
                                .borrow_mut()
                                .push(SettingsAction::DesktopHotkeyRecordingChanged(false));
                            continue;
                        }
                        // Ignore lone modifier key presses while user holds Ctrl/Alt/Shift.
                        if is_modifier_vk(vk as u32) {
                            continue;
                        }
                        let captured = if is_contextual_hotkey_slot(slot) {
                            HotkeySpec::from_capture_contextual(
                                ctrl_down,
                                alt_down,
                                shift_down,
                                win_down,
                                vk as u32,
                            )
                        } else {
                            HotkeySpec::from_capture(
                                ctrl_down,
                                alt_down,
                                shift_down,
                                win_down,
                                vk as u32,
                            )
                        };
                        if let Some(spec) = captured {
                            let canonical = spec.to_config_string();
                            let display = spec.to_display_string();
                            let cleared_other = self.save.edit(|cfg| {
                                set_desktop_hotkey_slot(&mut cfg.desktop, slot, canonical)
                            });
                            *self.recording_slot.borrow_mut() = None;
                            suppress_recording_followup = true;
                            self.window.set_recording_hotkey(false);
                            self.host.ui.set_desktop_recording_slot(-1);
                            populate_desktop_ui(
                                &self.host.ui,
                                &self.save.config(),
                                *self.speak_visible.borrow(),
                                *self.translate_visible.borrow(),
                            );
                            let msg = if let Some(other) = cleared_other {
                                format!(
                                    "已将「{}」设为 {}（原「{}」的重复绑定已清除）",
                                    hotkey_slot_label(slot),
                                    display,
                                    other
                                )
                            } else {
                                format!("已将「{}」设为 {}", hotkey_slot_label(slot), display)
                            };
                            self.set_banner(msg, 1);
                            self.actions
                                .borrow_mut()
                                .push(SettingsAction::DesktopHotkeyRecordingChanged(false));
                            self.actions
                                .borrow_mut()
                                .push(SettingsAction::DesktopHotkeysChanged);
                        } else {
                            self.set_banner(
                                if is_contextual_hotkey_slot(slot) {
                                    "普通按键请搭配 Ctrl / Alt / Shift 使用（或单独按 Enter / Backspace / Delete / F1~F12）"
                                } else {
                                    "普通按键请搭配 Ctrl / Alt / Shift 使用（或单独按 F1~F12）"
                                },
                                3,
                            );
                        }
                        continue;
                    }
                    if let Some(key) = win32_settings::map_vk_to_slint_key(vk, ctrl_down) {
                        self.host.surface.inject_key_pressed(key);
                    }
                }
                win32_settings::InputEvent::KeyUp { vk, ctrl_down } => {
                    if self.recording_slot.borrow().is_some() || suppress_recording_followup {
                        continue;
                    }
                    if let Some(key) = win32_settings::map_vk_to_slint_key(vk, ctrl_down) {
                        self.host.surface.inject_key_released(key);
                    }
                }
                win32_settings::InputEvent::CharInput { ch, ctrl_down } => {
                    if self.recording_slot.borrow().is_some() || suppress_recording_followup {
                        continue;
                    }
                    if !ctrl_down && !ch.is_control() {
                        let s = SharedString::from(ch.to_string());
                        self.host.surface.inject_key_pressed(s.clone());
                        self.host.surface.inject_key_released(s);
                    }
                }
                win32_settings::InputEvent::FocusChanged(active) => {
                    self.host.surface.inject_window_active(active);
                    if !active {
                        if self.recording_slot.borrow_mut().take().is_some() {
                            self.window.set_recording_hotkey(false);
                            self.host.ui.set_desktop_recording_slot(-1);
                            self.actions
                                .borrow_mut()
                                .push(SettingsAction::DesktopHotkeyRecordingChanged(false));
                        }
                        self.host
                            .surface
                            .inject_key_released(SharedString::from(Key::Control));
                        self.host
                            .surface
                            .inject_key_released(SharedString::from(Key::Shift));
                    }
                }
            }
        }
        self.window
            .set_recording_hotkey(self.recording_slot.borrow().is_some());

        let needs_repaint = self.window.take_needs_repaint();
        let (w, h) = (self.host.surface.width(), self.host.surface.height());
        if let Some(rgba) = self.host.surface.render_if_needed() {
            self.window.present_rgba(w, h, rgba);
            self.vr_frame_dirty = true;
        } else if needs_repaint {
            let rgba = self.host.surface.rgba_bytes();
            self.window.present_rgba(w, h, rgba);
        }

        let drained = std::mem::take(&mut *self.actions.borrow_mut());
        if !drained.is_empty() {
            // Re-render promptly if a callback mutated UI state (e.g. banner or sliders).
            let (w, h) = (self.host.surface.width(), self.host.surface.height());
            if let Some(rgba) = self.host.surface.render_if_needed() {
                self.window.present_rgba(w, h, rgba);
                self.vr_frame_dirty = true;
            }
        }
        drained
    }

    /// Persist config immediately and reflect status in the bottom banner.
    pub fn persist_and_report(&self, ok_msg: &str) -> bool {
        match self.save.save_now() {
            Ok(()) => {
                info!(path = %self.save.path().display(), "Saved config from desktop settings window");
                self.set_banner(ok_msg, 1);
                true
            }
            Err(err) => {
                warn!(%err, "Failed to save config.json from desktop settings window");
                self.set_banner(format!("保存失败，将自动重试: {err}"), 3);
                false
            }
        }
    }
}
