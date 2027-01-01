//! SteamVR Overlay event loop managing 3D HUD poses, controller ray interaction, and VR Settings.
//!
//! Splits per-frame work across three internal submodules:
//! - `interaction`: Controller ray intersection, cursor placement, Slint pointer/scroll injection, and move/resize.
//! - `settings`: In-VR Settings overlay panel synchronization and desktop console action dispatch.
//! - `upload`: Dirty-region software rendering and D3D11 OpenVR overlay texture upload.

mod interaction;
#[cfg(windows)]
mod settings;
mod upload;

use crate::config_save::ConfigSave;
use crate::hud_layout::{
    maybe_resize_speak_surface_for_layout, settings_pose_from_cfg, LIVE_RESIZE_INTERVAL,
};
use crate::local_lifecycle::LocalHudLifecycle;
use crate::speak_session::SpeakController;
use crate::translate_session::TranslateController;
#[cfg(windows)]
use crate::{settings_desktop::DesktopSettingsHost, speak_input, vr_keyboard};
use crate::{HudSignals, UiSession};
use anyhow::Result;
use glam::Mat4;
use std::cell::RefCell;
use std::thread;
use std::time::{Duration, Instant};
use tracing::{debug, info};
use upload::{upload_if_dirty, HudUploadState};
#[cfg(windows)]
use upload::upload_settings_if_dirty;
use vrc_core::{HudKind, WindowAnchorMode, WindowPose};
use vrc_openvr::math::level_world_anchor;
use vrc_openvr::{
    InputFrame, InteractionController, OpenVrBackend, SteamVrBindingSnapshot, SteamVrRuntime,
};
use vrc_render::{SpeakHudHost, TranslateHudHost};

/// Apply initial `(speak_visible, translate_visible)` flags when entering VR Mode
/// according to `windows.auto_open_huds_on_startup`.
fn apply_vr_startup_visibility(
    speak_visible: &RefCell<bool>,
    translate_visible: &RefCell<bool>,
    auto_open_huds: bool,
) {
    *speak_visible.borrow_mut() = auto_open_huds;
    *translate_visible.borrow_mut() = auto_open_huds;
}

struct VrLoop<'a> {
    config_save: &'a ConfigSave,
    speak_hud: SpeakHudHost,
    translate_hud: TranslateHudHost,
    signals: HudSignals,
    speak_ctrl: &'a mut SpeakController,
    translate_ctrl: &'a mut TranslateController,
    local_lifecycle: LocalHudLifecycle,
    #[cfg(windows)]
    desktop_settings: DesktopSettingsHost,
    vr: SteamVrRuntime,

    #[cfg(windows)]
    editor: speak_input::SpeakInput,
    #[cfg(windows)]
    keyboard: vr_keyboard::VrKeyboard,
    vr_keyboard_open: bool,

    cur_speak_pose: WindowPose,
    cur_translate_pose: WindowPose,
    cur_settings_pose: WindowPose,
    cur_anchor_mode: WindowAnchorMode,
    speak_world_anchor: Option<Mat4>,
    translate_world_anchor: Option<Mat4>,
    settings_world_anchor: Option<Mat4>,

    speak_upload_state: HudUploadState,
    translate_upload_state: HudUploadState,
    #[cfg(windows)]
    settings_upload_state: HudUploadState,

    interaction: InteractionController,
    applied_speak_vis: bool,
    applied_translate_vis: bool,
    settings_vr_visible: bool,
    applied_settings_vis: bool,
    hovered_hud: Option<HudKind>,
    active_resize_highlight: Option<HudKind>,
    last_live_resize: Instant,
    last_debug_log: Instant,
    last_bindings_poll: Instant,
    last_bindings_snapshot: Option<SteamVrBindingSnapshot>,
}

impl<'a> VrLoop<'a> {
    fn new(
        session: UiSession<'a>,
        vr: SteamVrRuntime,
        cur_speak_pose: WindowPose,
        cur_translate_pose: WindowPose,
    ) -> Result<Self> {
        let UiSession {
            save: config_save,
            mut speak_hud,
            translate_hud,
            signals,
            speak_ctrl,
            translate_ctrl,
            chatbox_pool: _,
            local_lifecycle,
            #[cfg(windows)]
            desktop_settings,
        } = session;

        #[cfg(windows)]
        {
            desktop_settings.set_banner("SteamVR 已连接：VR 窗口与桌面控制台已同步", 1);
            desktop_settings.update_auto_launch(true, vr.get_auto_launch());
        }

        #[cfg(windows)]
        let editor =
            speak_input::SpeakInput::new(&speak_hud, speak_ctrl.command_sender(), config_save);
        #[cfg(windows)]
        let keyboard = vr_keyboard::VrKeyboard::new(&speak_hud);
        let vr_keyboard_open = config_save.config().windows.vr_keyboard_default_open;
        speak_hud.ui.set_vr_keyboard_open(vr_keyboard_open);
        let _ = maybe_resize_speak_surface_for_layout(
            &mut speak_hud.surface,
            &cur_speak_pose,
            vr_keyboard_open,
            1,
        );

        let auto_open_huds = config_save.config().windows.auto_open_huds_on_startup;
        apply_vr_startup_visibility(
            &signals.speak_visible,
            &signals.translate_visible,
            auto_open_huds,
        );
        if auto_open_huds {
            info!("VR mode started; opening Speak and Translate HUDs on startup");
        } else {
            info!("VR mode started with Speak and Translate HUDs hidden by config");
        }

        let cur_anchor_mode = config_save.config().windows.anchor_mode;
        let initial_hmd = vr.get_hmd_world_pose().map(level_world_anchor);
        #[cfg(windows)]
        let cur_settings_pose =
            settings_pose_from_cfg(&config_save.config(), desktop_settings.aspect_ratio());
        #[cfg(not(windows))]
        let cur_settings_pose = settings_pose_from_cfg(&config_save.config(), 840.0 / 720.0);

        let mut this = Self {
            config_save,
            speak_hud,
            translate_hud,
            signals,
            speak_ctrl,
            translate_ctrl,
            local_lifecycle,
            #[cfg(windows)]
            desktop_settings,
            vr,
            #[cfg(windows)]
            editor,
            #[cfg(windows)]
            keyboard,
            vr_keyboard_open,
            cur_speak_pose,
            cur_translate_pose,
            cur_settings_pose,
            cur_anchor_mode,
            speak_world_anchor: initial_hmd,
            translate_world_anchor: initial_hmd,
            settings_world_anchor: initial_hmd,
            speak_upload_state: HudUploadState::default(),
            translate_upload_state: HudUploadState::default(),
            #[cfg(windows)]
            settings_upload_state: HudUploadState::default(),
            interaction: InteractionController::new(),
            applied_speak_vis: false,
            applied_translate_vis: false,
            settings_vr_visible: false,
            applied_settings_vis: false,
            hovered_hud: None,
            active_resize_highlight: None,
            last_live_resize: Instant::now() - LIVE_RESIZE_INTERVAL,
            last_debug_log: Instant::now(),
            last_bindings_poll: Instant::now() - Duration::from_secs(5),
            last_bindings_snapshot: None,
        };

        // Apply initial HUD transforms (HMD-relative or World-fixed) and upload initial frames
        let init_speak_display = this.speak_display_pose();
        this.apply_speak_transform(&init_speak_display)?;
        upload_if_dirty(
            &mut this.vr,
            HudKind::Speak,
            &mut this.speak_hud.surface,
            &mut this.speak_upload_state,
        );

        this.apply_translate_transform()?;
        upload_if_dirty(
            &mut this.vr,
            HudKind::Translate,
            &mut this.translate_hud.surface,
            &mut this.translate_upload_state,
        );

        Ok(this)
    }

    fn run(&mut self) -> Result<()> {
        info!("Entering OpenVR overlay loop (press SteamVR bindings to toggle Speak / Translate HUD)");

        loop {
            if self.vr.poll_quit_event() {
                info!("SteamVR quit requested, shutting down cleanly");
                break;
            }

            #[cfg(windows)]
            if self.poll_desktop_settings() {
                break;
            }

            let input = self.vr.poll_input()?;
            self.poll_bindings_and_toggles(&input);
            let (cur_speak, cur_translate) = self.sync_visibility_and_speech()?;

            if cur_speak || cur_translate || self.settings_vr_visible {
                self.step_visible_frame(&input, cur_speak, cur_translate)?;
            } else {
                self.vr.update_cursor(None)?;
            }

            self.config_save.tick();
            thread::sleep(Duration::from_millis(16)); // Keep desktop settings responsive even with HUDs hidden
        }

        Ok(())
    }

    fn poll_bindings_and_toggles(&mut self, input: &InputFrame) {
        if self.last_bindings_poll.elapsed() >= Duration::from_secs(2) {
            self.last_bindings_poll = Instant::now();
            let snap = self.vr.query_bindings();
            if self.last_bindings_snapshot.as_ref() != Some(&snap) {
                #[cfg(windows)]
                self.desktop_settings.update_bindings(&snap);
                self.last_bindings_snapshot = Some(snap);
            }
            #[cfg(windows)]
            self.desktop_settings
                .update_auto_launch(true, self.vr.get_auto_launch());
        }

        if input.left.ui_click_changed {
            debug!(
                hand = "Left",
                click_active = input.left.ui_click_active,
                click = input.left.ui_click,
                "Hand button edge detected"
            );
        }
        if input.right.ui_click_changed {
            debug!(
                hand = "Right",
                click_active = input.right.ui_click_active,
                click = input.right.ui_click,
                "Hand button edge detected"
            );
        }
        if input.toggle_speak_rising {
            let mut v = self.signals.speak_visible.borrow_mut();
            *v = !*v;
            info!(visible = *v, "Toggled Speak HUD");
        }
        if input.toggle_translate_rising {
            let mut v = self.signals.translate_visible.borrow_mut();
            *v = !*v;
            info!(visible = *v, "Toggled Translate HUD");
        }
    }

    fn sync_visibility_and_speech(&mut self) -> Result<(bool, bool)> {
        let cur_speak = *self.signals.speak_visible.borrow();
        let cur_translate = *self.signals.translate_visible.borrow();

        if cur_speak != self.applied_speak_vis {
            self.sync_speak_visibility(cur_speak, cur_translate)?;
        }

        #[cfg(windows)]
        {
            self.keyboard.poll_speech(
                &self.speak_hud,
                &mut self.editor,
                self.speak_ctrl,
                cur_speak,
                self.vr_keyboard_open,
            );
            if let Some(snap) = self.speak_ctrl.take_usage_update() {
                self.desktop_settings.update_usage(&snap);
            }
        }
        #[cfg(not(windows))]
        {
            self.speak_ctrl.set_listening(cur_speak, &self.speak_hud);
            self.speak_ctrl.poll_ui(&self.speak_hud);
        }

        if cur_translate != self.applied_translate_vis {
            self.sync_translate_visibility(cur_speak, cur_translate)?;
        }
        self.local_lifecycle.sync(
            &self.config_save.config(),
            cur_speak,
            cur_translate,
            &self.speak_hud,
            &self.translate_hud,
        );
        self.translate_ctrl.set_listening(cur_translate);
        self.translate_ctrl.poll_ui(&self.translate_hud);
        #[cfg(windows)]
        if let Some(snap) = self.translate_ctrl.take_usage_update() {
            self.desktop_settings.update_usage(&snap);
        }

        if *self.signals.settings_btn_clicked.borrow() {
            *self.signals.settings_btn_clicked.borrow_mut() = false;
            self.settings_vr_visible = !self.settings_vr_visible;
            info!(
                visible = self.settings_vr_visible,
                "Toggled in-VR Settings overlay"
            );
        }

        if let Some(filter) = self.signals.history_btn_clicked.borrow_mut().take() {
            #[cfg(windows)]
            self.desktop_settings.open_history_tab(filter);
            self.settings_vr_visible = true;
            info!(filter, "Opened in-VR Settings overlay on History tab");
        }

        if self.settings_vr_visible != self.applied_settings_vis {
            self.sync_settings_visibility()?;
        }

        Ok((cur_speak, cur_translate))
    }

    fn sync_speak_visibility(&mut self, cur_speak: bool, cur_translate: bool) -> Result<()> {
        if cur_speak {
            self.vr_keyboard_open = self.config_save.config().windows.vr_keyboard_default_open;
            self.speak_hud.ui.set_vr_keyboard_open(self.vr_keyboard_open);
            #[cfg(windows)]
            {
                self.editor.reset(&self.speak_hud);
                self.speak_hud.surface.inject_window_active(true);
            }
            let _ = maybe_resize_speak_surface_for_layout(
                &mut self.speak_hud.surface,
                &self.cur_speak_pose,
                self.vr_keyboard_open,
                1,
            );
            let speak_disp = self.speak_display_pose();
            if self.cur_anchor_mode == WindowAnchorMode::World {
                self.speak_world_anchor = self.vr.get_hmd_world_pose().map(level_world_anchor);
            }
            let _ = self.apply_speak_transform(&speak_disp);
        } else {
            self.interaction.cancel_hud(HudKind::Speak);
            #[cfg(windows)]
            self.keyboard.hide(&self.speak_hud, &mut self.editor);
            if self.cur_anchor_mode == WindowAnchorMode::World {
                self.speak_world_anchor = None;
            }
        }
        self.vr.set_hud_visible(HudKind::Speak, cur_speak)?;
        self.applied_speak_vis = cur_speak;
        #[cfg(windows)]
        self.desktop_settings
            .sync_pose_view(&self.config_save.config(), cur_speak, cur_translate);
        Ok(())
    }

    fn sync_translate_visibility(&mut self, cur_speak: bool, cur_translate: bool) -> Result<()> {
        if !cur_translate {
            self.interaction.cancel_hud(HudKind::Translate);
        }
        if self.cur_anchor_mode == WindowAnchorMode::World {
            if cur_translate {
                self.translate_world_anchor =
                    self.vr.get_hmd_world_pose().map(level_world_anchor);
                if self.translate_world_anchor.is_some() {
                    let _ = self.apply_translate_transform();
                }
            } else {
                self.translate_world_anchor = None;
            }
        }
        self.vr.set_hud_visible(HudKind::Translate, cur_translate)?;
        self.applied_translate_vis = cur_translate;
        #[cfg(windows)]
        self.desktop_settings
            .sync_pose_view(&self.config_save.config(), cur_speak, cur_translate);
        Ok(())
    }

    fn sync_settings_visibility(&mut self) -> Result<()> {
        #[cfg(windows)]
        {
            self.desktop_settings
                .set_vr_overlay_visible(self.settings_vr_visible);
            self.cur_settings_pose.aspect_ratio = self.desktop_settings.aspect_ratio();
        }
        if self.settings_vr_visible {
            // Always spawn the in-VR Settings panel dead-center in front of the user's eyes
            // (preserving the user's chosen `width_meters` scale).
            let def_settings = vrc_core::SettingsVrWindowConfig::default();
            self.cur_settings_pose.offset_x = def_settings.offset_x;
            self.cur_settings_pose.offset_y = def_settings.offset_y;
            self.cur_settings_pose.offset_z = def_settings.offset_z;
            self.cur_settings_pose.pitch_deg = def_settings.pitch_deg;
            self.cur_settings_pose.yaw_deg = def_settings.yaw_deg;
            if self.cur_anchor_mode == WindowAnchorMode::World {
                self.settings_world_anchor = self.vr.get_hmd_world_pose().map(level_world_anchor);
            }
            let _ = self.apply_settings_transform();
            #[cfg(windows)]
            upload_settings_if_dirty(
                &mut self.vr,
                &mut self.desktop_settings,
                &mut self.settings_upload_state,
            );
        } else {
            self.interaction.cancel_hud(HudKind::Settings);
            if self.cur_anchor_mode == WindowAnchorMode::World {
                self.settings_world_anchor = None;
            }
        }
        self.vr
            .set_hud_visible(HudKind::Settings, self.settings_vr_visible)?;
        self.applied_settings_vis = self.settings_vr_visible;
        Ok(())
    }

    fn step_visible_frame(
        &mut self,
        input: &InputFrame,
        cur_speak: bool,
        cur_translate: bool,
    ) -> Result<()> {
        let hmd_world = self.vr.get_hmd_world_pose();
        let mut speak_display_pose = self.speak_display_pose();
        self.ensure_world_anchors(hmd_world, cur_speak, cur_translate, &speak_display_pose);

        #[cfg(windows)]
        if self.settings_vr_visible {
            self.cur_settings_pose.aspect_ratio = self.desktop_settings.aspect_ratio();
        }

        self.step_interaction(
            input,
            hmd_world,
            cur_speak,
            cur_translate,
            &mut speak_display_pose,
        )?;

        #[cfg(windows)]
        self.tick_vr_keyboard();

        self.upload_visible_surfaces(cur_speak, cur_translate);
        Ok(())
    }

    #[cfg(windows)]
    fn tick_vr_keyboard(&mut self) {
        if self.keyboard.tick(
            &self.speak_hud,
            &mut self.editor,
            *self.signals.speak_visible.borrow(),
            &mut self.vr_keyboard_open,
        ) {
            let _ = maybe_resize_speak_surface_for_layout(
                &mut self.speak_hud.surface,
                &self.cur_speak_pose,
                self.vr_keyboard_open,
                1,
            );
            let next_disp = self.speak_display_pose();
            let _ = self.apply_speak_transform(&next_disp);
        }
    }
}

pub(crate) fn run(
    session: UiSession<'_>,
    vr: SteamVrRuntime,
    cur_speak_pose: WindowPose,
    cur_translate_pose: WindowPose,
) -> Result<()> {
    VrLoop::new(session, vr, cur_speak_pose, cur_translate_pose)?.run()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vr_startup_visibility_follows_auto_open_config() {
        let speak_visible = RefCell::new(false);
        let translate_visible = RefCell::new(false);

        apply_vr_startup_visibility(&speak_visible, &translate_visible, true);
        assert!(*speak_visible.borrow());
        assert!(*translate_visible.borrow());

        // Calling again with `true` is idempotent.
        apply_vr_startup_visibility(&speak_visible, &translate_visible, true);
        assert!(*speak_visible.borrow());
        assert!(*translate_visible.borrow());

        // Disabling auto-open keeps both VR HUDs hidden on startup.
        apply_vr_startup_visibility(&speak_visible, &translate_visible, false);
        assert!(!*speak_visible.borrow());
        assert!(!*translate_visible.borrow());
    }
}
