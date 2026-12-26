//! VR mode Settings panel lifecycle, SteamVR binding polling, and console action dispatch.

use super::upload::apply_hud_transform;
use super::VrLoop;
use crate::hud_layout::{
    maybe_resize_speak_surface_for_layout, maybe_resize_surface_for_pose, settings_pose_from_cfg,
    speak_display_layout, speak_pose_from_cfg, translate_pose_from_cfg,
};
use crate::settings_actions;
use crate::settings_desktop::SettingsAction;
use std::time::{Duration, Instant};
use tracing::{info, warn};
use vrc_core::{HudKind, WindowAnchorMode};
use vrc_openvr::math::level_world_anchor;

impl VrLoop<'_> {
    /// Returns `true` when the VR main loop should exit.
    pub(super) fn poll_desktop_settings(&mut self) -> bool {
        if self.desktop_settings.is_closed() {
            info!("Desktop settings window closed, shutting down cleanly");
            return true;
        }
        let actions = self.desktop_settings.tick(true);
        for act in actions {
            if self.handle_settings_action(act) {
                return true;
            }
        }
        false
    }

    fn handle_settings_action(&mut self, act: SettingsAction) -> bool {
        match act {
            SettingsAction::AnchorModeChanged(mode) => self.handle_anchor_mode_changed(mode),
            SettingsAction::RecenterWorldAnchor => self.handle_recenter_world_anchor(),
            SettingsAction::ResetPose(hud) => self.handle_reset_pose(hud),
            SettingsAction::OpenSteamVrBindings => {
                match self.vr.open_binding_ui() {
                    Ok(()) => {
                        info!("Opened SteamVR controller binding UI in VR Dashboard via OpenBindingUI");
                        self.desktop_settings.set_banner(
                            "已在 VR 空间（SteamVR 仪表盘）中打开绑定设置页面",
                            1,
                        );
                    }
                    Err(err) => {
                        warn!(%err, "OpenBindingUI failed");
                        self.desktop_settings
                            .set_banner(format!("打开 SteamVR 绑定页面失败: {err}"), 3);
                    }
                }
                self.last_bindings_poll = Instant::now() - Duration::from_secs(5);
            }
            SettingsAction::ToggleSteamVrAutoLaunch => {
                let next = !self.vr.get_auto_launch();
                match self.vr.set_auto_launch(next) {
                    Ok(()) => {
                        self.desktop_settings.update_auto_launch(true, next);
                        let msg = if next {
                            "已开启随 SteamVR 自动启动"
                        } else {
                            "已关闭随 SteamVR 自动启动"
                        };
                        self.desktop_settings.set_banner(msg, 1);
                    }
                    Err(err) => {
                        warn!(%err, "Failed to toggle SteamVR auto-launch");
                        self.desktop_settings
                            .set_banner(format!("设置 SteamVR 自动启动失败: {err}"), 3);
                    }
                }
            }
            SettingsAction::VrKeyboardDefaultOpenChanged(enabled) => {
                if *self.signals.speak_visible.borrow() {
                    self.vr_keyboard_open = enabled;
                }
                self.desktop_settings.set_banner(
                    if enabled {
                        "已开启：打开 Speak 窗口时默认展开 VR 虚拟键盘"
                    } else {
                        "已关闭：打开 Speak 窗口时默认收起 VR 虚拟键盘"
                    },
                    1,
                );
            }
            SettingsAction::Change(change) => change.apply(
                self.speak_ctrl,
                self.translate_ctrl,
                &self.translate_hud,
                &self.desktop_settings,
            ),
            SettingsAction::ToggleDesktopHud(_) => {
                self.desktop_settings.set_banner(
                    "当前处于 VR 模式（未启动 SteamVR 时自动启用桌面悬浮窗）",
                    0,
                );
            }
            SettingsAction::DesktopHotkeyRecordingChanged(_)
            | SettingsAction::DesktopHotkeysChanged
            | SettingsAction::DesktopOpacityChanged(_)
            | SettingsAction::DesktopAlwaysOnTopChanged(_) => {}
            SettingsAction::DesktopEditTranslateModeChanged(mode) => {
                settings_actions::apply_edit_mode(mode, self.speak_ctrl, &self.desktop_settings)
            }
            SettingsAction::ResetDesktopWindow(hud) => {
                self.desktop_settings.reset_inactive_desktop_window(hud);
            }
            SettingsAction::CloseVrOverlay => {
                self.settings_vr_visible = false;
                info!("Closed in-VR Settings overlay via Close button");
            }
            SettingsAction::QuitForUpdate => {
                info!("Exiting VR mode to apply downloaded update");
                return true;
            }
        }
        false
    }

    fn handle_anchor_mode_changed(&mut self, mode: WindowAnchorMode) {
        self.interaction.cancel_all();
        self.cur_anchor_mode = mode;
        if mode == WindowAnchorMode::World {
            self.reanchor_all_to_hmd();
        }
        let speak_disp = self.speak_display_pose();
        if let Err(err) = self.apply_speak_transform(&speak_disp) {
            warn!(?mode, %err, "Failed to switch Speak HUD anchor mode");
        }
        if let Err(err) = self.apply_translate_transform() {
            warn!(?mode, %err, "Failed to switch Translate HUD anchor mode");
        }
        if self.settings_vr_visible {
            let _ = self.apply_settings_transform();
        }
        let msg = match mode {
            WindowAnchorMode::World => "已切换为「相对VRC世界固定」：面板已锚定在当前世界空间",
            WindowAnchorMode::Hmd => "已切换为「相对头显画面固定」：面板将随头显视野移动",
        };
        self.desktop_settings.set_banner(msg, 1);
    }

    fn handle_recenter_world_anchor(&mut self) {
        if self.cur_anchor_mode != WindowAnchorMode::World {
            return;
        }
        self.interaction.cancel_all();
        if self.reanchor_all_to_hmd() {
            let speak_disp = self.speak_display_pose();
            let _ = self.apply_speak_transform(&speak_disp);
            let _ = self.apply_translate_transform();
            if self.settings_vr_visible {
                let _ = self.apply_settings_transform();
            }
            self.desktop_settings
                .set_banner("已将世界固定窗口重新锚定到当前视野前方", 1);
        } else {
            self.desktop_settings
                .set_banner("未获取到头显姿态，暂无法重新锚定", 3);
        }
    }

    fn handle_reset_pose(&mut self, hud: HudKind) {
        self.interaction.cancel_hud(hud);
        self.desktop_settings.reset_vr_pose(hud);
        if self.cur_anchor_mode == WindowAnchorMode::World {
            let fresh_hmd = self.vr.get_hmd_world_pose().map(level_world_anchor);
            match hud {
                HudKind::Speak => self.speak_world_anchor = fresh_hmd,
                HudKind::Translate => self.translate_world_anchor = fresh_hmd,
                HudKind::Settings => self.settings_world_anchor = fresh_hmd,
            }
        }
        let (pose, opacity, world_anchor) = {
            let cfg = self.config_save.config();
            match hud {
                HudKind::Speak => {
                    self.cur_speak_pose = speak_pose_from_cfg(&cfg);
                    maybe_resize_speak_surface_for_layout(
                        &mut self.speak_hud.surface,
                        &self.cur_speak_pose,
                        self.vr_keyboard_open,
                        1,
                    );
                    let (_, speak_disp) =
                        speak_display_layout(&self.cur_speak_pose, self.vr_keyboard_open);
                    (
                        speak_disp,
                        cfg.windows.speak.opacity,
                        self.speak_world_anchor,
                    )
                }
                HudKind::Translate => {
                    self.cur_translate_pose = translate_pose_from_cfg(&cfg);
                    maybe_resize_surface_for_pose(
                        &mut self.translate_hud.surface,
                        &self.cur_translate_pose,
                        1,
                    );
                    (
                        self.cur_translate_pose,
                        cfg.windows.translate.opacity,
                        self.translate_world_anchor,
                    )
                }
                HudKind::Settings => {
                    self.cur_settings_pose =
                        settings_pose_from_cfg(&cfg, self.desktop_settings.aspect_ratio());
                    (
                        self.cur_settings_pose,
                        cfg.windows.settings.opacity,
                        self.settings_world_anchor,
                    )
                }
            }
        };
        let _ = apply_hud_transform(
            &mut self.vr,
            hud,
            self.cur_anchor_mode,
            world_anchor,
            &pose,
            opacity,
        );
        self.desktop_settings.sync_pose_view(
            &self.config_save.config(),
            *self.signals.speak_visible.borrow(),
            *self.signals.translate_visible.borrow(),
        );
        let msg = if self.cur_anchor_mode == WindowAnchorMode::World {
            "已重置所选 VR 窗口坐标并重新锚定到眼前"
        } else {
            "已重置所选 VR 窗口坐标并生效"
        };
        self.desktop_settings.persist_and_report(msg);
    }
}
