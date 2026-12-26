//! HUD pixel-size derivation, VR keyboard drawer top-edge anchoring, and pose config synchronization.

use std::time::Duration;
use tracing::debug;
use vrc_core::{AppConfig, HudKind, WindowPose};
use vrc_openvr::math::clamp_pose;
use vrc_render::OffscreenSurface;

const HUD_PIXELS_PER_METER: f32 = 2000.0;
const MIN_HUD_WIDTH_PX: f32 = 440.0;
const MIN_HUD_HEIGHT_PX: f32 = 240.0;
const MAX_HUD_WIDTH_PX: f32 = 1024.0;
const MAX_HUD_PIXELS: f32 = 520_000.0; // ~2.08 MB RGBA8, safely within SteamVR SetOverlayRaw IPC limits
/// Additional vertical pixel height appended below Speak HUD when the integrated VR virtual
/// keyboard drawer is expanded (`332px` drawer panel + `10px` outer VerticalLayout spacing).
const VR_KEYBOARD_DRAWER_PX: u32 = 342;
pub(crate) const LIVE_RESIZE_INTERVAL: Duration = Duration::from_millis(80);
pub(crate) const LIVE_RESIZE_MIN_DELTA_PX: u32 = 16;
/// Compute offscreen HUD pixel dimensions using a roughly constant physical pixel density
/// (`HUD_PIXELS_PER_METER`) while respecting readable minimums and a total pixel cap (~2 MB).
pub(crate) fn hud_pixel_size_for_pose(pose: &WindowPose) -> (u32, u32) {
    let aspect = pose.aspect_ratio.clamp(1.0, 3.5);
    let mut w = pose.width_meters.max(0.15) * HUD_PIXELS_PER_METER;
    let mut h = w / aspect;

    if w < MIN_HUD_WIDTH_PX {
        w = MIN_HUD_WIDTH_PX;
        h = w / aspect;
    }
    if h < MIN_HUD_HEIGHT_PX {
        h = MIN_HUD_HEIGHT_PX;
        w = h * aspect;
    }

    if w > MAX_HUD_WIDTH_PX {
        w = MAX_HUD_WIDTH_PX;
        h = w / aspect;
    }
    let pixels = w * h;
    if pixels > MAX_HUD_PIXELS {
        let scale = (MAX_HUD_PIXELS / pixels).sqrt();
        w *= scale;
        h *= scale;
    }

    let w_px = ((w / 2.0).round() as u32 * 2).max(2);
    let h_px = ((h / 2.0).round() as u32 * 2).max(2).min(w_px);
    (w_px, h_px)
}

fn speak_drawer_local_up(pose: &WindowPose) -> glam::Vec3 {
    let rot = glam::Quat::from_euler(
        glam::EulerRot::YXZ,
        pose.yaw_deg.to_radians(),
        pose.pitch_deg.to_radians(),
        0.0,
    );
    rot * glam::Vec3::Y
}

/// Convert the saved collapsed Speak `base_pose` into runtime `(surface_w, surface_h)` and
/// `display_pose` when the integrated VR virtual keyboard drawer is open or closed.
///
/// Expanding appends `VR_KEYBOARD_DRAWER_PX` vertically while keeping `width_meters` fixed
/// and shifts the overlay center downward along the HUD's local `-Y` axis by `ΔH / 2`, so the
/// upper Speak panel stays locked in 3D space without jumping.
pub(crate) fn speak_display_layout(
    base_pose: &WindowPose,
    kb_open: bool,
) -> ((u32, u32), WindowPose) {
    let (base_w, base_h) = hud_pixel_size_for_pose(base_pose);
    if !kb_open {
        return ((base_w, base_h), *base_pose);
    }
    let exp_h = base_h + VR_KEYBOARD_DRAWER_PX;
    let delta_h_m = base_pose.width_meters * (VR_KEYBOARD_DRAWER_PX as f32 / base_w as f32);
    let shift = speak_drawer_local_up(base_pose) * (-0.5 * delta_h_m);
    let mut display = *base_pose;
    display.offset_x += shift.x;
    display.offset_y += shift.y;
    display.offset_z += shift.z;
    display.aspect_ratio = base_w as f32 / exp_h as f32;
    ((base_w, exp_h), display)
}

/// Recover the saved collapsed Speak `base_pose` from an interacted display pose (drag-move
/// or edge-resize while the VR keyboard drawer is open or closed).
pub(crate) fn recover_speak_base_pose(
    prev_base_pose: &WindowPose,
    display_pose: &WindowPose,
    kb_open: bool,
) -> WindowPose {
    if !kb_open {
        return clamp_pose(*display_pose);
    }
    let (_, prev_disp) = speak_display_layout(prev_base_pose, true);
    let moved_only = (display_pose.width_meters - prev_disp.width_meters).abs() < 1e-4
        && (display_pose.aspect_ratio - prev_disp.aspect_ratio).abs() < 1e-3;
    let base_aspect = if moved_only {
        prev_base_pose.aspect_ratio
    } else {
        let approx_base_w = (display_pose.width_meters * HUD_PIXELS_PER_METER)
            .clamp(MIN_HUD_WIDTH_PX, MAX_HUD_WIDTH_PX);
        let drawer_h_m = display_pose.width_meters * (VR_KEYBOARD_DRAWER_PX as f32 / approx_base_w);
        let disp_h_m = display_pose.width_meters / display_pose.aspect_ratio.max(0.5);
        let base_h_m = (disp_h_m - drawer_h_m).max(display_pose.width_meters / 3.5);
        (display_pose.width_meters / base_h_m).clamp(1.0, 3.5)
    };
    let (new_base_w, _) = hud_pixel_size_for_pose(&WindowPose {
        width_meters: display_pose.width_meters,
        aspect_ratio: base_aspect,
        ..*display_pose
    });
    let delta_h_m = display_pose.width_meters * (VR_KEYBOARD_DRAWER_PX as f32 / new_base_w as f32);
    let unshift = speak_drawer_local_up(display_pose) * (0.5 * delta_h_m);
    clamp_pose(WindowPose {
        offset_x: display_pose.offset_x + unshift.x,
        offset_y: display_pose.offset_y + unshift.y,
        offset_z: display_pose.offset_z + unshift.z,
        pitch_deg: display_pose.pitch_deg,
        yaw_deg: display_pose.yaw_deg,
        width_meters: display_pose.width_meters,
        aspect_ratio: base_aspect,
    })
}

pub(crate) fn maybe_resize_speak_surface_for_layout(
    surface: &mut OffscreenSurface,
    base_pose: &WindowPose,
    kb_open: bool,
    min_delta_px: u32,
) -> bool {
    let ((target_w, target_h), _) = speak_display_layout(base_pose, kb_open);
    let dw = surface.width().abs_diff(target_w);
    let dh = surface.height().abs_diff(target_h);
    if dw >= min_delta_px || dh >= min_delta_px {
        debug!(
            old_w = surface.width(),
            old_h = surface.height(),
            new_w = target_w,
            new_h = target_h,
            kb_open,
            "Resizing Speak HUD offscreen buffer"
        );
        surface.resize(target_w, target_h);
        true
    } else {
        false
    }
}

pub(crate) fn speak_pose_from_cfg(cfg: &AppConfig) -> WindowPose {
    clamp_pose(WindowPose {
        offset_x: cfg.windows.speak.offset_x,
        offset_y: cfg.windows.speak.offset_y,
        offset_z: cfg.windows.speak.offset_z,
        pitch_deg: cfg.windows.speak.pitch_deg,
        yaw_deg: cfg.windows.speak.yaw_deg,
        width_meters: cfg.windows.speak.width_meters,
        aspect_ratio: cfg.windows.speak.aspect_ratio,
    })
}

pub(crate) fn translate_pose_from_cfg(cfg: &AppConfig) -> WindowPose {
    clamp_pose(WindowPose {
        offset_x: cfg.windows.translate.offset_x,
        offset_y: cfg.windows.translate.offset_y,
        offset_z: cfg.windows.translate.offset_z,
        pitch_deg: cfg.windows.translate.pitch_deg,
        yaw_deg: cfg.windows.translate.yaw_deg,
        width_meters: cfg.windows.translate.width_meters,
        aspect_ratio: cfg.windows.translate.aspect_ratio,
    })
}

pub(crate) fn settings_pose_from_cfg(cfg: &AppConfig, aspect_ratio: f32) -> WindowPose {
    clamp_pose(WindowPose {
        offset_x: cfg.windows.settings.offset_x,
        offset_y: cfg.windows.settings.offset_y,
        offset_z: cfg.windows.settings.offset_z,
        pitch_deg: cfg.windows.settings.pitch_deg,
        yaw_deg: cfg.windows.settings.yaw_deg,
        width_meters: cfg.windows.settings.width_meters,
        aspect_ratio: aspect_ratio.clamp(1.0, 2.5),
    })
}

pub(crate) fn apply_pose_to_cfg(cfg: &mut AppConfig, hud: HudKind, pose: WindowPose) {
    match hud {
        HudKind::Speak => {
            cfg.windows.speak.offset_x = pose.offset_x;
            cfg.windows.speak.offset_y = pose.offset_y;
            cfg.windows.speak.offset_z = pose.offset_z;
            cfg.windows.speak.pitch_deg = pose.pitch_deg;
            cfg.windows.speak.yaw_deg = pose.yaw_deg;
            cfg.windows.speak.width_meters = pose.width_meters;
            cfg.windows.speak.aspect_ratio = pose.aspect_ratio;
        }
        HudKind::Translate => {
            cfg.windows.translate.offset_x = pose.offset_x;
            cfg.windows.translate.offset_y = pose.offset_y;
            cfg.windows.translate.offset_z = pose.offset_z;
            cfg.windows.translate.pitch_deg = pose.pitch_deg;
            cfg.windows.translate.yaw_deg = pose.yaw_deg;
            cfg.windows.translate.width_meters = pose.width_meters;
            cfg.windows.translate.aspect_ratio = pose.aspect_ratio;
        }
        HudKind::Settings => {
            cfg.windows.settings.offset_x = pose.offset_x;
            cfg.windows.settings.offset_y = pose.offset_y;
            cfg.windows.settings.offset_z = pose.offset_z;
            cfg.windows.settings.pitch_deg = pose.pitch_deg;
            cfg.windows.settings.yaw_deg = pose.yaw_deg;
            cfg.windows.settings.width_meters = pose.width_meters;
        }
    }
}

pub(crate) fn maybe_resize_surface_for_pose(
    surface: &mut OffscreenSurface,
    pose: &WindowPose,
    min_delta_px: u32,
) -> bool {
    let (target_w, target_h) = hud_pixel_size_for_pose(pose);
    let dw = surface.width().abs_diff(target_w);
    let dh = surface.height().abs_diff(target_h);
    if dw >= min_delta_px || dh >= min_delta_px {
        debug!(
            old_w = surface.width(),
            old_h = surface.height(),
            new_w = target_w,
            new_h = target_h,
            aspect = pose.aspect_ratio,
            "Resizing HUD offscreen buffer"
        );
        surface.resize(target_w, target_h);
        true
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_pose(width_meters: f32, aspect_ratio: f32) -> WindowPose {
        WindowPose {
            offset_x: 0.0,
            offset_y: 0.0,
            offset_z: -0.9,
            pitch_deg: 0.0,
            yaw_deg: 0.0,
            width_meters,
            aspect_ratio,
        }
    }

    #[test]
    fn narrowing_keeps_pixel_height_stable_and_shrinks_width() {
        let wide = hud_pixel_size_for_pose(&make_pose(0.42, 2.4)); // 0.42m x 0.175m
        let narrow = hud_pixel_size_for_pose(&make_pose(0.25, 0.25 / 0.175)); // 0.25m x 0.175m
        assert_eq!(wide, (840, 350));
        assert_eq!(narrow, (500, 350));
    }

    #[test]
    fn large_hud_respects_pixel_budget_and_aspect_ratio() {
        let (w, h) = hud_pixel_size_for_pose(&make_pose(0.90, 1.0));
        assert!(w >= h);
        assert!((w as u64) * (h as u64) <= MAX_HUD_PIXELS as u64 + 2048);
        assert_eq!(w, h);
    }

    #[test]
    fn tiny_hud_respects_minimum_readable_dimensions() {
        let (w, h) = hud_pixel_size_for_pose(&make_pose(0.15, 1.0));
        assert!(w >= MIN_HUD_WIDTH_PX as u32);
        assert!(h >= MIN_HUD_HEIGHT_PX as u32);
        assert!(w >= h);
    }

    #[test]
    fn vr_keyboard_drawer_keeps_upper_speak_top_edge_anchored_and_round_trips() {
        let base = WindowPose {
            offset_x: 0.05,
            offset_y: -0.18,
            offset_z: -0.85,
            pitch_deg: 8.0,
            yaw_deg: -12.0,
            width_meters: 0.42,
            aspect_ratio: 2.4,
        };
        let ((base_w, base_h), closed_disp) = speak_display_layout(&base, false);
        assert_eq!((base_w, base_h), (840, 350));
        assert_eq!(closed_disp, base);

        let ((exp_w, exp_h), open_disp) = speak_display_layout(&base, true);
        assert_eq!(exp_w, base_w);
        assert_eq!(exp_h, base_h + VR_KEYBOARD_DRAWER_PX);
        assert!((open_disp.width_meters - base.width_meters).abs() < 1e-6);

        // Verify top edge center in 3D anchor space is IDENTICAL before and after expansion
        let up = speak_drawer_local_up(&base);
        let base_h_m = base.width_meters * (base_h as f32 / base_w as f32);
        let exp_h_m = open_disp.width_meters * (exp_h as f32 / exp_w as f32);
        let top_closed =
            glam::Vec3::new(base.offset_x, base.offset_y, base.offset_z) + up * (0.5 * base_h_m);
        let top_open = glam::Vec3::new(open_disp.offset_x, open_disp.offset_y, open_disp.offset_z)
            + up * (0.5 * exp_h_m);
        assert!(
            (top_closed - top_open).length() < 1e-5,
            "top edge shifted: closed={top_closed:?}, open={top_open:?}"
        );

        // Verify recovering base pose after moving/unchanged display pose round-trips exactly
        let recovered = recover_speak_base_pose(&base, &open_disp, true);
        assert!((recovered.offset_x - base.offset_x).abs() < 1e-5);
        assert!((recovered.offset_y - base.offset_y).abs() < 1e-5);
        assert!((recovered.offset_z - base.offset_z).abs() < 1e-5);
        assert!((recovered.width_meters - base.width_meters).abs() < 1e-5);
        assert!((recovered.aspect_ratio - base.aspect_ratio).abs() < 1e-5);
    }
}
