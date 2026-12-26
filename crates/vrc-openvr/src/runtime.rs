//! Live SteamVR overlay & input runtime ([`SteamVrRuntime`]).
//!
//! Organizes SteamVR lifecycle responsibilities across three internal submodules:
//! - `manifest`: Dynamic `.vrmanifest` generation, `actions.json` registration, and auto-launch sync.
//! - `input`: Action/source handle resolution and per-frame left/right hand input polling.
//! - `bindings`: Human-readable controller binding inspection and SteamVR Dashboard binding UI launch.

mod bindings;
mod input;
mod manifest;

pub use bindings::SteamVrBindingSnapshot;
use glam::Mat4;
use input::InputHandles;
use std::path::Path;
use tracing::{debug, info, warn};
use vrc_core::{HudKind, WindowAnchorMode, WindowPose};
#[cfg(windows)]
use vrc_platform::openvr::D3d11Uploader;
use vrc_platform::openvr::{
    OpenVrApi, OpenVrInitError, VROverlayHandle_t, TRACKED_DEVICE_INDEX_HMD,
    TRACKING_UNIVERSE_STANDING, VR_OVERLAY_FLAG_IS_PREMULTIPLIED,
};

use crate::cursor::{generate_cursor_rgba, CURSOR_SIZE_PX, CURSOR_WIDTH_METERS};
use crate::math::{cursor_matrix34, intersect_hud_quad, matrix34_to_mat4, Matrix34};
use crate::{
    Hand, InputFrame, IntersectionHit, OpenVrBackend, OpenVrError, OVERLAY_KEY_CURSOR,
    OVERLAY_KEY_SETTINGS, OVERLAY_KEY_SPEAK, OVERLAY_KEY_TRANSLATE, SORT_ORDER_CURSOR,
    SORT_ORDER_HUD, SORT_ORDER_SETTINGS,
};

/// Live SteamVR overlay & input runtime backed by `vrc-platform::openvr`.
pub struct SteamVrRuntime {
    api: OpenVrApi,
    #[cfg(windows)]
    d3d11: Option<D3d11Uploader>,
    speak_overlay: VROverlayHandle_t,
    translate_overlay: VROverlayHandle_t,
    settings_overlay: VROverlayHandle_t,
    cursor_overlay: VROverlayHandle_t,
    actions: InputHandles,
    speak_tex_size: (u32, u32),
    translate_tex_size: (u32, u32),
    settings_tex_size: (u32, u32),
    cursor_visible: bool,
}

impl SteamVrRuntime {
    /// Connect to SteamVR, register `.vrmanifest` + `actions.json`, and create the 4 overlays.
    pub fn connect(assets_openvr_dir: &Path) -> Result<Self, OpenVrError> {
        let api = OpenVrApi::init().map_err(|e| match e {
            OpenVrInitError::NotRunning => OpenVrError::NotRunning,
            OpenVrInitError::InitFailed(msg) => OpenVrError::InitFailed(msg),
        })?;

        manifest::register(&api, assets_openvr_dir)?;
        let actions = InputHandles::resolve(&api)?;

        let speak_overlay = api
            .create_overlay(OVERLAY_KEY_SPEAK, "VRCMuteHelper Speak", SORT_ORDER_HUD)
            .map_err(OpenVrError::Overlay)?;
        let translate_overlay = api
            .create_overlay(
                OVERLAY_KEY_TRANSLATE,
                "VRCMuteHelper Translate",
                SORT_ORDER_HUD,
            )
            .map_err(OpenVrError::Overlay)?;
        let settings_overlay = api
            .create_overlay(
                OVERLAY_KEY_SETTINGS,
                "VRCMuteHelper Settings",
                SORT_ORDER_SETTINGS,
            )
            .map_err(OpenVrError::Overlay)?;
        // Slint's software renderer outputs premultiplied RGBA8; inform OpenVR's compositor
        // so semi-transparent panel edges and antialiased text are not darkened twice.
        for overlay in [speak_overlay, translate_overlay, settings_overlay] {
            let rc = api.set_overlay_flag(overlay, VR_OVERLAY_FLAG_IS_PREMULTIPLIED, true);
            if rc != 0 {
                warn!(rc, "SetOverlayFlag(IsPremultiplied) returned non-zero");
            }
        }
        let cursor_overlay = api
            .create_overlay(
                OVERLAY_KEY_CURSOR,
                "VRCMuteHelper Cursor",
                SORT_ORDER_CURSOR,
            )
            .map_err(OpenVrError::Overlay)?;

        // Upload the 32x32 cursor sprite once at startup; never re-uploaded per frame.
        let cursor_rgba = generate_cursor_rgba();
        let _ = api.set_overlay_width_in_meters(cursor_overlay, CURSOR_WIDTH_METERS);
        let _ = api.set_overlay_raw(cursor_overlay, CURSOR_SIZE_PX, CURSOR_SIZE_PX, &cursor_rgba);

        #[cfg(windows)]
        let d3d11 = match D3d11Uploader::new() {
            Ok(uploader) => {
                info!("Initialized D3D11 texture uploader (SetOverlayTexture path)");
                Some(uploader)
            }
            Err(err) => {
                warn!(%err, "D3D11 uploader unavailable; falling back to SetOverlayRaw");
                None
            }
        };

        info!(
            "Connected to SteamVR and initialized 4 overlays (speak, translate, settings, cursor)"
        );

        Ok(Self {
            api,
            #[cfg(windows)]
            d3d11,
            speak_overlay,
            translate_overlay,
            settings_overlay,
            cursor_overlay,
            actions,
            speak_tex_size: (0, 0),
            translate_tex_size: (0, 0),
            settings_tex_size: (0, 0),
            cursor_visible: false,
        })
    }

    fn hud_handle(&self, hud: HudKind) -> VROverlayHandle_t {
        match hud {
            HudKind::Speak => self.speak_overlay,
            HudKind::Translate => self.translate_overlay,
            HudKind::Settings => self.settings_overlay,
        }
    }

    #[cfg(windows)]
    fn hud_slot(hud: HudKind) -> usize {
        match hud {
            HudKind::Speak => 0,
            HudKind::Translate => 1,
            HudKind::Settings => 2,
        }
    }

    /// Query the current HMD world-space transform (`Mat4`) in Standing tracking space.
    pub fn get_hmd_world_pose(&self) -> Option<glam::Mat4> {
        self.api
            .get_hmd_pose(TRACKING_UNIVERSE_STANDING)
            .map(|m| matrix34_to_mat4(&Matrix34 { m }))
    }

    /// Poll OpenVR system events and return `true` if SteamVR requested quit (`VREvent_Quit`).
    pub fn poll_quit_event(&self) -> bool {
        let quit = self.api.poll_quit_event();
        if quit {
            debug!("Received SteamVR VREvent_Quit");
        }
        quit
    }

    /// Compute the closest ray intersection between active hands and visible HUDs
    /// using exact analytical ray-quad intersection against each HUD's anchor-relative pose
    /// and current texture aspect ratio.
    #[allow(clippy::too_many_arguments)]
    pub fn compute_closest_intersection(
        &self,
        input: &InputFrame,
        speak_anchor: Option<Mat4>,
        translate_anchor: Option<Mat4>,
        settings_anchor: Option<Mat4>,
        speak_visible: bool,
        translate_visible: bool,
        settings_visible: bool,
        speak_pose: &WindowPose,
        translate_pose: &WindowPose,
        settings_pose: &WindowPose,
    ) -> Option<IntersectionHit> {
        let mut best: Option<IntersectionHit> = None;
        let hands = [(Hand::Right, input.right), (Hand::Left, input.left)];
        let huds = [
            (
                HudKind::Settings,
                settings_visible,
                settings_anchor,
                settings_pose,
                self.settings_tex_size,
            ),
            (
                HudKind::Speak,
                speak_visible,
                speak_anchor,
                speak_pose,
                self.speak_tex_size,
            ),
            (
                HudKind::Translate,
                translate_visible,
                translate_anchor,
                translate_pose,
                self.translate_tex_size,
            ),
        ];

        for (hand, state) in hands {
            if !state.pose_valid {
                continue;
            }
            for (hud, visible, anchor, pose, tex_size) in huds {
                if !visible {
                    continue;
                }
                let Some(anchor_mat) = anchor else {
                    continue;
                };
                if let Some(hit) = intersect_hud_quad(
                    hud,
                    hand,
                    state.origin,
                    state.forward,
                    anchor_mat,
                    pose,
                    tex_size,
                ) {
                    if best.map_or(true, |b| hit.distance < b.distance) {
                        best = Some(hit);
                    }
                }
            }
        }
        best
    }
}

impl OpenVrBackend for SteamVrRuntime {
    fn set_hud_visible(&mut self, hud: HudKind, visible: bool) -> Result<(), OpenVrError> {
        let handle = self.hud_handle(hud);
        let rc = if visible {
            self.api.show_overlay(handle)
        } else {
            self.api.hide_overlay(handle)
        };
        if rc != 0 {
            return Err(OpenVrError::Overlay(format!(
                "Show/HideOverlay failed with EVROverlayError({rc})"
            )));
        }
        Ok(())
    }

    fn set_hud_transform(
        &mut self,
        hud: HudKind,
        anchor_mode: WindowAnchorMode,
        matrix: &Matrix34,
        width_meters: f32,
        opacity: f32,
    ) -> Result<(), OpenVrError> {
        let handle = self.hud_handle(hud);
        let rc1 = match anchor_mode {
            WindowAnchorMode::Hmd => self.api.set_overlay_transform_tracked_device_relative(
                handle,
                TRACKED_DEVICE_INDEX_HMD,
                &matrix.m,
            ),
            WindowAnchorMode::World => self.api.set_overlay_transform_absolute(
                handle,
                TRACKING_UNIVERSE_STANDING,
                &matrix.m,
            ),
        };
        let rc2 = self.api.set_overlay_width_in_meters(handle, width_meters);
        let rc3 = self
            .api
            .set_overlay_alpha(handle, opacity.clamp(0.0, 1.0));
        if rc1 != 0 || rc2 != 0 || rc3 != 0 {
            return Err(OpenVrError::Overlay(format!(
                "set_hud_transform failed ({rc1}, {rc2}, {rc3})"
            )));
        }
        Ok(())
    }

    fn upload_hud_rgba(
        &mut self,
        hud: HudKind,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<(), OpenVrError> {
        let expected = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| OpenVrError::Overlay(format!("RGBA size overflow: {width}x{height}")))?;
        if rgba.len() != expected {
            return Err(OpenVrError::Overlay(format!(
                "RGBA buffer size mismatch: got {}, expected {expected}",
                rgba.len()
            )));
        }
        let handle = self.hud_handle(hud);

        #[cfg(windows)]
        if let Some(uploader) = self.d3d11.as_mut() {
            self.api
                .upload_overlay_texture_d3d11(
                    uploader,
                    Self::hud_slot(hud),
                    handle,
                    width,
                    height,
                    rgba,
                )
                .map_err(OpenVrError::Overlay)?;

            match hud {
                HudKind::Speak => self.speak_tex_size = (width, height),
                HudKind::Translate => self.translate_tex_size = (width, height),
                HudKind::Settings => self.settings_tex_size = (width, height),
            }
            return Ok(());
        }

        let prev_size = match hud {
            HudKind::Speak => self.speak_tex_size,
            HudKind::Translate => self.translate_tex_size,
            HudKind::Settings => self.settings_tex_size,
        };
        if prev_size != (0, 0) && prev_size != (width, height) {
            let _ = self.api.clear_overlay_texture(handle);
        }
        let mut rc = self
            .api
            .set_overlay_raw(handle, width, height, rgba)
            .map_err(OpenVrError::Overlay)?;
        if rc == 23 {
            let _ = self.api.clear_overlay_texture(handle);
            rc = self
                .api
                .set_overlay_raw(handle, width, height, rgba)
                .map_err(OpenVrError::Overlay)?;
        }
        if rc != 0 {
            return Err(OpenVrError::Overlay(format!(
                "SetOverlayRaw failed with EVROverlayError({rc})"
            )));
        }
        match hud {
            HudKind::Speak => self.speak_tex_size = (width, height),
            HudKind::Translate => self.translate_tex_size = (width, height),
            HudKind::Settings => self.settings_tex_size = (width, height),
        }
        Ok(())
    }

    fn update_cursor(&mut self, hit: Option<&IntersectionHit>) -> Result<(), OpenVrError> {
        match hit {
            Some(h) => {
                let mat = cursor_matrix34(h.world_point, h.world_normal);
                let _ = self.api.set_overlay_transform_absolute(
                    self.cursor_overlay,
                    TRACKING_UNIVERSE_STANDING,
                    &mat.m,
                );
                if !self.cursor_visible {
                    let _ = self.api.show_overlay(self.cursor_overlay);
                    self.cursor_visible = true;
                }
            }
            None => {
                if self.cursor_visible {
                    let _ = self.api.hide_overlay(self.cursor_overlay);
                    self.cursor_visible = false;
                }
            }
        }
        Ok(())
    }

    fn poll_input(&mut self) -> Result<InputFrame, OpenVrError> {
        self.actions.poll(&self.api)
    }
}

impl Drop for SteamVrRuntime {
    fn drop(&mut self) {
        let _ = self.api.clear_overlay_texture(self.speak_overlay);
        let _ = self.api.clear_overlay_texture(self.translate_overlay);
        let _ = self.api.clear_overlay_texture(self.settings_overlay);
        let _ = self.api.destroy_overlay(self.speak_overlay);
        let _ = self.api.destroy_overlay(self.translate_overlay);
        let _ = self.api.destroy_overlay(self.settings_overlay);
        let _ = self.api.destroy_overlay(self.cursor_overlay);
    }
}
