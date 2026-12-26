//! Dirty-region Slint rasterization and OpenVR overlay transform/texture submission.

use super::VrLoop;
use crate::hud_layout::speak_display_layout;
use glam::Mat4;
use std::time::{Duration, Instant};
use tracing::{info, warn};
use vrc_core::{HudKind, WindowAnchorMode, WindowPose};
use vrc_openvr::math::{level_world_anchor, pose_to_hmd_matrix34, pose_to_world_matrix34};
use vrc_openvr::{OpenVrBackend, OpenVrError, SteamVrRuntime};
use vrc_render::OffscreenSurface;

#[cfg(windows)]
use crate::settings_desktop::DesktopSettingsHost;

#[derive(Default)]
pub(super) struct HudUploadState {
    next_retry_at: Option<Instant>,
    consecutive_failures: u32,
}

impl HudUploadState {
    fn waiting(&self) -> bool {
        self.next_retry_at.is_some_and(|at| Instant::now() < at)
    }

    /// Both kinds of surface need the same backoff, but each owns its dirty flag.
    fn upload(
        &mut self,
        vr: &mut SteamVrRuntime,
        hud: HudKind,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> bool {
        if let Err(err) = vr.upload_hud_rgba(hud, width, height, rgba) {
            self.consecutive_failures = self.consecutive_failures.saturating_add(1);
            let shift = (self.consecutive_failures - 1).min(4);
            let backoff_ms = (50u64 << shift).min(500);
            self.next_retry_at = Some(Instant::now() + Duration::from_millis(backoff_ms));
            if self.consecutive_failures <= 3 || self.consecutive_failures % 20 == 0 {
                warn!(
                    ?hud, width, height, bytes = rgba.len(), failures = self.consecutive_failures,
                    backoff_ms, %err, "HUD texture upload failed; queued for retry"
                );
            }
            return false;
        }
        if self.consecutive_failures > 0 {
            info!(
                ?hud,
                width,
                height,
                recovered_after = self.consecutive_failures,
                "HUD texture upload recovered"
            );
            *self = Self::default();
        }
        true
    }
}

pub(super) fn apply_hud_transform(
    vr: &mut SteamVrRuntime,
    hud: HudKind,
    anchor_mode: WindowAnchorMode,
    world_anchor: Option<Mat4>,
    pose: &WindowPose,
    opacity: f32,
) -> Result<(), OpenVrError> {
    match anchor_mode {
        WindowAnchorMode::Hmd => vr.set_hud_transform(
            hud,
            WindowAnchorMode::Hmd,
            &pose_to_hmd_matrix34(pose),
            pose.width_meters,
            opacity,
        ),
        WindowAnchorMode::World => {
            let anchor = world_anchor.unwrap_or(Mat4::IDENTITY);
            let mat = pose_to_world_matrix34(anchor, pose);
            vr.set_hud_transform(
                hud,
                WindowAnchorMode::World,
                &mat,
                pose.width_meters,
                opacity,
            )
        }
    }
}

pub(super) fn upload_if_dirty(
    vr: &mut SteamVrRuntime,
    hud: HudKind,
    surface: &mut OffscreenSurface,
    state: &mut HudUploadState,
) {
    if state.waiting() {
        return;
    }
    let (w, h) = (surface.width(), surface.height());
    let Some(rgba) = surface.render_if_needed() else {
        return;
    };
    if !state.upload(vr, hud, w, h, rgba) {
        surface.mark_upload_failed();
    }
}

#[cfg(windows)]
pub(super) fn upload_settings_if_dirty(
    vr: &mut SteamVrRuntime,
    desktop_settings: &mut DesktopSettingsHost,
    state: &mut HudUploadState,
) {
    if state.waiting() {
        return;
    }
    let Some((w, h, rgba)) = desktop_settings.render_and_take_vr_rgba() else {
        return;
    };
    if !state.upload(vr, HudKind::Settings, w, h, rgba) {
        desktop_settings.mark_vr_upload_failed();
    }
}

impl VrLoop<'_> {
    pub(super) fn speak_display_pose(&self) -> WindowPose {
        speak_display_layout(&self.cur_speak_pose, self.vr_keyboard_open).1
    }

    pub(super) fn apply_speak_transform(&mut self, display_pose: &WindowPose) -> Result<(), OpenVrError> {
        let opacity = self.config_save.config().windows.speak.opacity;
        apply_hud_transform(
            &mut self.vr,
            HudKind::Speak,
            self.cur_anchor_mode,
            self.speak_world_anchor,
            display_pose,
            opacity,
        )
    }

    pub(super) fn apply_translate_transform(&mut self) -> Result<(), OpenVrError> {
        let opacity = self.config_save.config().windows.translate.opacity;
        apply_hud_transform(
            &mut self.vr,
            HudKind::Translate,
            self.cur_anchor_mode,
            self.translate_world_anchor,
            &self.cur_translate_pose,
            opacity,
        )
    }

    pub(super) fn apply_settings_transform(&mut self) -> Result<(), OpenVrError> {
        let opacity = self.config_save.config().windows.settings.opacity;
        apply_hud_transform(
            &mut self.vr,
            HudKind::Settings,
            self.cur_anchor_mode,
            self.settings_world_anchor,
            &self.cur_settings_pose,
            opacity,
        )
    }

    #[cfg(windows)]
    pub(super) fn reanchor_all_to_hmd(&mut self) -> bool {
        let Some(hmd) = self.vr.get_hmd_world_pose().map(level_world_anchor) else {
            return false;
        };
        self.speak_world_anchor = Some(hmd);
        self.translate_world_anchor = Some(hmd);
        self.settings_world_anchor = Some(hmd);
        true
    }

    pub(super) fn ensure_world_anchors(
        &mut self,
        hmd_world: Option<Mat4>,
        cur_speak: bool,
        cur_translate: bool,
        speak_display_pose: &WindowPose,
    ) {
        if self.cur_anchor_mode != WindowAnchorMode::World {
            return;
        }
        let Some(hmd) = hmd_world.map(level_world_anchor) else {
            return;
        };
        if cur_speak && self.speak_world_anchor.is_none() {
            self.speak_world_anchor = Some(hmd);
            let _ = self.apply_speak_transform(speak_display_pose);
        }
        if cur_translate && self.translate_world_anchor.is_none() {
            self.translate_world_anchor = Some(hmd);
            let _ = self.apply_translate_transform();
        }
        if self.settings_vr_visible && self.settings_world_anchor.is_none() {
            self.settings_world_anchor = Some(hmd);
            let _ = self.apply_settings_transform();
        }
    }

    pub(super) fn upload_visible_surfaces(&mut self, cur_speak: bool, cur_translate: bool) {
        if cur_speak {
            upload_if_dirty(
                &mut self.vr,
                HudKind::Speak,
                &mut self.speak_hud.surface,
                &mut self.speak_upload_state,
            );
        }
        if cur_translate {
            upload_if_dirty(
                &mut self.vr,
                HudKind::Translate,
                &mut self.translate_hud.surface,
                &mut self.translate_upload_state,
            );
        }
        #[cfg(windows)]
        if self.settings_vr_visible {
            upload_settings_if_dirty(
                &mut self.vr,
                &mut self.desktop_settings,
                &mut self.settings_upload_state,
            );
        }
    }
}
