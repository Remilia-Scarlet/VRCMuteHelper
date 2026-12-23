use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::Rc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use glam::{Mat4, Vec3};
use tracing::{debug, info, warn};
use vrc_core::{AppConfig, DesktopEditTranslateMode, HudKind, WindowAnchorMode, WindowPose};
use vrc_openvr::math::{clamp_pose, intersect_hud_quad, matrix34_to_mat4, pose_to_hmd_matrix34};
use vrc_openvr::{
    classify_hit_zone, EdgeMask, Hand, HandInputState, HitZone, InputFrame, InteractionController,
    IntersectionHit,
};
use vrc_render::{
    ChatboxPreviewHost, Color, ModelRc, OffscreenSurface, SharedString, SpeakHudHost, SubtitleItem,
    TranslateHudHost, VecModel,
};

#[cfg(windows)]
use crate::desktop_overlay::{is_nav_or_edit_vk, map_vk_to_slint_key, OverlayTextEvent};
#[cfg(windows)]
use crate::settings_desktop::{DesktopSettingsHost, SettingsAction};
#[cfg(windows)]
use crate::speak_editor::{DraftSyncHint, SpeakDraftEditor};
use crate::speak_session::{SpeakCommand, SpeakController};
use crate::translate_session::{TranslateCommand, TranslateController};
#[cfg(windows)]
use crate::vr_ime_bridge::VrImeBridge;
#[cfg(windows)]
use crate::VrKbAction;
use crate::{
    apply_pose_to_cfg, maybe_resize_speak_surface_for_layout, maybe_resize_surface_for_pose,
    recover_speak_base_pose, speak_display_layout, speak_pose_from_cfg, translate_pose_from_cfg,
    CONFIG_SAVE_DEBOUNCE, LIVE_RESIZE_INTERVAL, LIVE_RESIZE_MIN_DELTA_PX,
};

/// Vertical field of view (degrees) for the simulated HMD camera.
/// At 16:9 (1280x720), 58 deg vertical FOV yields ~90 deg horizontal FOV, matching typical VR HMDs.
const PREVIEW_FOV_Y_DEG: f32 = 58.0;

/// Sample subtitles cycled when pressing `Space` in preview mode.
fn extra_sample_subtitles() -> Vec<SubtitleItem> {
    vec![
        SubtitleItem {
            speaker_id: "S3".into(),
            speaker_color: Color::from_rgb_u8(167, 139, 250),
            source_lang: "en".into(),
            original_text: "That sounds awesome! Let's head over to the balcony where the lighting is really nice.".into(),
            translated_text: "听起来太棒了！我们去阳台那边吧，那里的光线特别好看。".into(),
            is_final: true,
        },
        SubtitleItem {
            speaker_id: "S1".into(),
            speaker_color: Color::from_rgb_u8(56, 189, 248),
            source_lang: "ja".into(),
            original_text: "あ、ちょっと待って！アバターの衣装を変えてから行くね。".into(),
            translated_text: "啊，稍微等一下！我换套模型衣服再过去哦。".into(),
            is_final: true,
        },
        SubtitleItem {
            speaker_id: "S4".into(),
            speaker_color: Color::from_rgb_u8(52, 211, 153),
            source_lang: "ko".into(),
            original_text: "오늘 다들 만나서 반가워요! 같이 게임할래요?".into(),
            translated_text: "今天很高兴见到大家！要一起玩游戏吗？".into(),
            is_final: false,
        },
        SubtitleItem {
            speaker_id: "S2".into(),
            speaker_color: Color::from_rgb_u8(251, 146, 60),
            source_lang: "yue".into(),
            original_text: "好呀，呢個世界入面仲有好多隱藏彩蛋可以搵。".into(),
            translated_text: "好啊，这个世界里面还有很多隐藏彩蛋可以找。".into(),
            is_final: true,
        },
    ]
}

/// Software 3D perspective viewport compositor for desktop HUD preview.
///
/// Renders a dark VR-like backdrop with a subtle perspective floor grid, projects both
/// HMD-relative HUD quads using their exact `WindowPose` + bilinear filtering + premultiplied
/// alpha opacity, and draws a crisp cursor dot at the active ray hit.
pub struct DesktopCompositor {
    width: u32,
    height: u32,
    backdrop_bgra: Vec<u8>,
    frame_bgra: Vec<u8>,
}

impl DesktopCompositor {
    pub fn new(width: u32, height: u32) -> Self {
        let mut c = Self {
            width: 0,
            height: 0,
            backdrop_bgra: Vec::new(),
            frame_bgra: Vec::new(),
        };
        c.resize(width, height);
        c
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn frame_bgra(&self) -> &[u8] {
        &self.frame_bgra
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        let width = width.max(1);
        let height = height.max(1);
        if self.width == width && self.height == height {
            return;
        }
        self.width = width;
        self.height = height;
        let len = (width as usize) * (height as usize) * 4;
        self.backdrop_bgra.resize(len, 0);
        self.frame_bgra.resize(len, 0);
        self.rebuild_backdrop();
    }

    /// Compute camera ray direction (unnormalized, z = -1) for a viewport pixel `(px, py)`.
    pub fn camera_ray(&self, px: f32, py: f32) -> Vec3 {
        let w = self.width.max(1) as f32;
        let h = self.height.max(1) as f32;
        let tan_y = (PREVIEW_FOV_Y_DEG.to_radians() * 0.5).tan();
        let tan_x = tan_y * (w / h);
        let ndc_x = ((px + 0.5) / w) * 2.0 - 1.0;
        let ndc_y = 1.0 - ((py + 0.5) / h) * 2.0;
        Vec3::new(ndc_x * tan_x, ndc_y * tan_y, -1.0)
    }

    /// Project a 3D point in HMD space (`z < 0`) to 2D viewport pixel coordinates.
    pub fn project_point(&self, p: Vec3) -> Option<(f32, f32)> {
        if p.z >= -0.02 {
            return None;
        }
        let w = self.width.max(1) as f32;
        let h = self.height.max(1) as f32;
        let tan_y = (PREVIEW_FOV_Y_DEG.to_radians() * 0.5).tan();
        let tan_x = tan_y * (w / h);
        let inv_z = -1.0 / p.z;
        let ndc_x = (p.x * inv_z) / tan_x;
        let ndc_y = (p.y * inv_z) / tan_y;
        let px = (ndc_x * 0.5 + 0.5) * w;
        let py = (0.5 - ndc_y * 0.5) * h;
        Some((px, py))
    }

    fn rebuild_backdrop(&mut self) {
        let w = self.width;
        let h = self.height;
        let wf = w as f32;
        let hf = h as f32;
        let tan_y = (PREVIEW_FOV_Y_DEG.to_radians() * 0.5).tan();
        let tan_x = tan_y * (wf / hf);
        let floor_y = -1.25_f32;

        for y in 0..h {
            let fy = y as f32 / hf;
            // Subtle dark twilight gradient so semi-transparent glass HUDs stand out clearly.
            let base_r = 22.0 + (1.0 - fy) * 14.0;
            let base_g = 26.0 + (1.0 - fy) * 18.0;
            let base_b = 38.0 + (1.0 - fy) * 24.0;

            let ndc_y = 1.0 - ((y as f32 + 0.5) / hf) * 2.0;
            let ray_y = ndc_y * tan_y;

            let row_offset = (y as usize) * (w as usize) * 4;
            for x in 0..w {
                let mut r = base_r;
                let mut g = base_g;
                let mut b = base_b;

                // Subtle perspective VR floor grid below horizon
                if ray_y < -0.02 {
                    let t = floor_y / ray_y;
                    if t > 0.0 && t < 18.0 {
                        let ndc_x = ((x as f32 + 0.5) / wf) * 2.0 - 1.0;
                        let wx = ndc_x * tan_x * t;
                        let wz = -t;
                        let gx = (wx.abs() + 0.015).fract();
                        let gz = (wz.abs() + 0.015).fract();
                        if gx < 0.03 || gz < 0.03 {
                            let fade = (1.0 - t / 18.0).powi(2) * 0.55;
                            r += 34.0 * fade;
                            g += 48.0 * fade;
                            b += 74.0 * fade;
                        }
                    }
                }

                let idx = row_offset + (x as usize) * 4;
                self.backdrop_bgra[idx] = b.clamp(0.0, 255.0) as u8;
                self.backdrop_bgra[idx + 1] = g.clamp(0.0, 255.0) as u8;
                self.backdrop_bgra[idx + 2] = r.clamp(0.0, 255.0) as u8;
                self.backdrop_bgra[idx + 3] = 255;
            }
        }

        // Faint horizon center reference crosshair (helps judge HMD center alignment)
        let cx = (w / 2) as i32;
        let cy = (h / 2) as i32;
        for d in -8..=8 {
            self.blend_backdrop_pixel(cx + d, cy, 90, 115, 150, 0.35);
            self.blend_backdrop_pixel(cx, cy + d, 90, 115, 150, 0.35);
        }
    }

    fn blend_backdrop_pixel(&mut self, x: i32, y: i32, r: u8, g: u8, b: u8, alpha: f32) {
        if x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 {
            return;
        }
        let idx = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
        let inv = 1.0 - alpha;
        self.backdrop_bgra[idx] = (b as f32 * alpha + self.backdrop_bgra[idx] as f32 * inv) as u8;
        self.backdrop_bgra[idx + 1] =
            (g as f32 * alpha + self.backdrop_bgra[idx + 1] as f32 * inv) as u8;
        self.backdrop_bgra[idx + 2] =
            (r as f32 * alpha + self.backdrop_bgra[idx + 2] as f32 * inv) as u8;
    }

    /// Composite the visible HUD overlays (sorted back-to-front) and optional cursor onto `frame_bgra`.
    pub fn render_scene(
        &mut self,
        speak: Option<(&WindowPose, &OffscreenSurface, f32)>,
        translate: Option<(&WindowPose, &OffscreenSurface, f32)>,
        cursor_hit: Option<&IntersectionHit>,
    ) {
        self.frame_bgra.copy_from_slice(&self.backdrop_bgra);

        let mut layers: Vec<(f32, &WindowPose, &OffscreenSurface, f32)> = Vec::with_capacity(2);
        if let Some((pose, surface, opacity)) = speak {
            layers.push((pose.offset_z, pose, surface, opacity));
        }
        if let Some((pose, surface, opacity)) = translate {
            layers.push((pose.offset_z, pose, surface, opacity));
        }
        // Smaller (more negative) offset_z is farther away -> draw first (painter's algorithm).
        layers.sort_by(|a, b| a.0.total_cmp(&b.0));

        for (_, pose, surface, opacity) in layers {
            self.blit_hud_quad(pose, surface, opacity);
        }

        if let Some(hit) = cursor_hit {
            if let Some((cx, cy)) = self.project_point(hit.world_point) {
                self.draw_cursor_dot(cx, cy);
            }
        }
    }

    /// Exact perspective-correct bilinear blit of an HMD-relative HUD quad onto `frame_bgra`.
    fn blit_hud_quad(&mut self, pose: &WindowPose, surface: &OffscreenSurface, opacity: f32) {
        let tex_w = surface.width();
        let tex_h = surface.height();
        let rgba = surface.rgba_bytes();
        if tex_w == 0 || tex_h == 0 || rgba.len() < (tex_w as usize) * (tex_h as usize) * 4 {
            return;
        }

        let hud_mat = matrix34_to_mat4(&pose_to_hmd_matrix34(pose));
        let center = hud_mat.transform_point3(Vec3::ZERO);
        let right = hud_mat.transform_vector3(Vec3::X).normalize_or_zero();
        let up = hud_mat.transform_vector3(Vec3::Y).normalize_or_zero();
        let normal = hud_mat.transform_vector3(Vec3::Z).normalize_or_zero();

        let width_m = pose.width_meters.max(0.05);
        let height_m = width_m * (tex_h as f32 / tex_w as f32);
        let half_w = width_m * 0.5;
        let half_h = height_m * 0.5;

        // Compute tight screen-space bounding box from the 4 projected 3D corners.
        let corners = [
            center - right * half_w - up * half_h,
            center + right * half_w - up * half_h,
            center - right * half_w + up * half_h,
            center + right * half_w + up * half_h,
        ];

        let mut min_x = self.width as f32;
        let mut min_y = self.height as f32;
        let mut max_x = 0.0_f32;
        let mut max_y = 0.0_f32;
        let mut any_in_front = false;
        for c in corners {
            if let Some((px, py)) = self.project_point(c) {
                any_in_front = true;
                min_x = min_x.min(px);
                min_y = min_y.min(py);
                max_x = max_x.max(px);
                max_y = max_y.max(py);
            } else {
                // Corner behind near plane -> conservatively scan full viewport.
                min_x = 0.0;
                min_y = 0.0;
                max_x = self.width as f32;
                max_y = self.height as f32;
                any_in_front = true;
            }
        }
        if !any_in_front {
            return;
        }

        let x0 = (min_x.floor() as i32 - 1).clamp(0, self.width as i32) as u32;
        let y0 = (min_y.floor() as i32 - 1).clamp(0, self.height as i32) as u32;
        let x1 = (max_x.ceil() as i32 + 1).clamp(0, self.width as i32) as u32;
        let y1 = (max_y.ceil() as i32 + 1).clamp(0, self.height as i32) as u32;
        if x0 >= x1 || y0 >= y1 {
            return;
        }

        // Projective linear ray-plane mapping:
        //   t = cn / (d . normal)
        //   u = (d . vec_u) / (d . normal) + 0.5
        //   v = (d . vec_v) / (d . normal) + 0.5
        let cn = center.dot(normal);
        let cr = center.dot(right);
        let cu = center.dot(up);
        let vec_u = (cn * right - cr * normal) / width_m;
        let vec_v = (cn * up - cu * normal) / height_m;

        let wf = self.width as f32;
        let hf = self.height as f32;
        let tan_y = (PREVIEW_FOV_Y_DEG.to_radians() * 0.5).tan();
        let tan_x = tan_y * (wf / hf);

        let d0 = Vec3::new(
            (0.5 / wf * 2.0 - 1.0) * tan_x,
            (1.0 - 0.5 / hf * 2.0) * tan_y,
            -1.0,
        );
        let d_dx = Vec3::new((2.0 / wf) * tan_x, 0.0, 0.0);
        let d_dy = Vec3::new(0.0, -(2.0 / hf) * tan_y, 0.0);

        let dw_dx = d_dx.dot(normal);
        let du_dx = d_dx.dot(vec_u);
        let dv_dx = d_dx.dot(vec_v);

        let dw_dy = d_dy.dot(normal);
        let du_dy = d_dy.dot(vec_u);
        let dv_dy = d_dy.dot(vec_v);

        let w_base = d0.dot(normal);
        let u_base = d0.dot(vec_u);
        let v_base = d0.dot(vec_v);

        let tex_wf = tex_w as f32;
        let tex_hf = tex_h as f32;
        let max_tx = (tex_w - 1) as i32;
        let max_ty = (tex_h - 1) as i32;
        let opacity = opacity.clamp(0.0, 1.0);
        let vp_w = self.width as usize;

        for py in y0..y1 {
            let pyf = py as f32;
            let mut w_val = w_base + pyf * dw_dy + (x0 as f32) * dw_dx;
            let mut u_val = u_base + pyf * du_dy + (x0 as f32) * du_dx;
            let mut v_val = v_base + pyf * dv_dy + (x0 as f32) * dv_dx;
            let row_offset = (py as usize) * vp_w * 4;

            for px in x0..x1 {
                if w_val < -1e-5 {
                    let inv_w = 1.0 / w_val;
                    let t = cn * inv_w;
                    if t > 0.02 {
                        let u = u_val * inv_w + 0.5;
                        let v = v_val * inv_w + 0.5;
                        if (0.0..=1.0).contains(&u) && (0.0..=1.0).contains(&v) {
                            let fx = (u * tex_wf - 0.5).clamp(0.0, max_tx as f32);
                            let fy = ((1.0 - v) * tex_hf - 0.5).clamp(0.0, max_ty as f32);
                            let ix0 = fx as i32;
                            let iy0 = fy as i32;
                            let ix1 = (ix0 + 1).min(max_tx);
                            let iy1 = (iy0 + 1).min(max_ty);
                            let tx = fx - ix0 as f32;
                            let ty = fy - iy0 as f32;

                            let w00 = (1.0 - tx) * (1.0 - ty);
                            let w10 = tx * (1.0 - ty);
                            let w01 = (1.0 - tx) * ty;
                            let w11 = tx * ty;

                            let stride = tex_w as usize;
                            let i00 = ((iy0 as usize) * stride + (ix0 as usize)) * 4;
                            let i10 = ((iy0 as usize) * stride + (ix1 as usize)) * 4;
                            let i01 = ((iy1 as usize) * stride + (ix0 as usize)) * 4;
                            let i11 = ((iy1 as usize) * stride + (ix1 as usize)) * 4;

                            let sr = (rgba[i00] as f32 * w00
                                + rgba[i10] as f32 * w10
                                + rgba[i01] as f32 * w01
                                + rgba[i11] as f32 * w11)
                                * opacity;
                            let sg = (rgba[i00 + 1] as f32 * w00
                                + rgba[i10 + 1] as f32 * w10
                                + rgba[i01 + 1] as f32 * w01
                                + rgba[i11 + 1] as f32 * w11)
                                * opacity;
                            let sb = (rgba[i00 + 2] as f32 * w00
                                + rgba[i10 + 2] as f32 * w10
                                + rgba[i01 + 2] as f32 * w01
                                + rgba[i11 + 2] as f32 * w11)
                                * opacity;
                            let sa = (rgba[i00 + 3] as f32 * w00
                                + rgba[i10 + 3] as f32 * w10
                                + rgba[i01 + 3] as f32 * w01
                                + rgba[i11 + 3] as f32 * w11)
                                * opacity;

                            if sa > 0.5 {
                                let inv_a = 1.0 - (sa * (1.0 / 255.0));
                                let dst = row_offset + (px as usize) * 4;
                                let ob = sb + self.frame_bgra[dst] as f32 * inv_a;
                                let og = sg + self.frame_bgra[dst + 1] as f32 * inv_a;
                                let or = sr + self.frame_bgra[dst + 2] as f32 * inv_a;
                                self.frame_bgra[dst] = ob.clamp(0.0, 255.0) as u8;
                                self.frame_bgra[dst + 1] = og.clamp(0.0, 255.0) as u8;
                                self.frame_bgra[dst + 2] = or.clamp(0.0, 255.0) as u8;
                            }
                        }
                    }
                }

                w_val += dw_dx;
                u_val += du_dx;
                v_val += dv_dx;
            }
        }
    }

    /// Alpha-blend a 2D screen-space Slint `OffscreenSurface` (premultiplied RGBA8) onto `frame_bgra`
    /// at pixel offset `(dst_x, dst_y)`.
    pub fn blit_screen_overlay(&mut self, surface: &OffscreenSurface, dst_x: i32, dst_y: i32) {
        let tex_w = surface.width() as i32;
        let tex_h = surface.height() as i32;
        let rgba = surface.rgba_bytes();
        if tex_w <= 0 || tex_h <= 0 || rgba.len() < (tex_w as usize) * (tex_h as usize) * 4 {
            return;
        }

        let vp_w = self.width as i32;
        let vp_h = self.height as i32;
        let x_start = dst_x.max(0);
        let y_start = dst_y.max(0);
        let x_end = (dst_x + tex_w).min(vp_w);
        let y_end = (dst_y + tex_h).min(vp_h);
        if x_start >= x_end || y_start >= y_end {
            return;
        }

        for py in y_start..y_end {
            let sy = (py - dst_y) as usize;
            let dst_row = (py as usize) * (self.width as usize) * 4;
            let src_row = sy * (tex_w as usize) * 4;
            for px in x_start..x_end {
                let sx = (px - dst_x) as usize;
                let si = src_row + sx * 4;
                let sa = rgba[si + 3];
                if sa == 0 {
                    continue;
                }
                let di = dst_row + (px as usize) * 4;
                let sr = rgba[si] as f32;
                let sg = rgba[si + 1] as f32;
                let sb = rgba[si + 2] as f32;
                let inv_a = 1.0 - (sa as f32 * (1.0 / 255.0));
                self.frame_bgra[di] = (sb + self.frame_bgra[di] as f32 * inv_a).clamp(0.0, 255.0) as u8;
                self.frame_bgra[di + 1] =
                    (sg + self.frame_bgra[di + 1] as f32 * inv_a).clamp(0.0, 255.0) as u8;
                self.frame_bgra[di + 2] =
                    (sr + self.frame_bgra[di + 2] as f32 * inv_a).clamp(0.0, 255.0) as u8;
            }
        }
    }

    fn draw_cursor_dot(&mut self, cx: f32, cy: f32) {
        let radius = 6.5_f32;
        let x0 = (cx - radius - 1.0).floor().max(0.0) as u32;
        let y0 = (cy - radius - 1.0).floor().max(0.0) as u32;
        let x1 = (cx + radius + 1.0).ceil().min(self.width as f32) as u32;
        let y1 = (cy + radius + 1.0).ceil().min(self.height as f32) as u32;
        let vp_w = self.width as usize;

        for py in y0..y1 {
            for px in x0..x1 {
                let dist = (px as f32 + 0.5 - cx).hypot(py as f32 + 0.5 - cy);
                if dist > radius + 1.0 {
                    continue;
                }
                let (cr, cg, cb, alpha) = if dist <= 3.6 {
                    (245.0_f32, 250.0_f32, 255.0_f32, 0.95_f32)
                } else if dist <= 5.6 {
                    (56.0_f32, 189.0_f32, 248.0_f32, 0.85_f32)
                } else {
                    let edge = (1.0 - (dist - 5.6) / 1.4).clamp(0.0, 1.0);
                    (56.0_f32, 189.0_f32, 248.0_f32, 0.65 * edge)
                };

                let dst = ((py as usize) * vp_w + (px as usize)) * 4;
                let inv = 1.0 - alpha;
                self.frame_bgra[dst] =
                    (cb * alpha + self.frame_bgra[dst] as f32 * inv).clamp(0.0, 255.0) as u8;
                self.frame_bgra[dst + 1] =
                    (cg * alpha + self.frame_bgra[dst + 1] as f32 * inv).clamp(0.0, 255.0) as u8;
                self.frame_bgra[dst + 2] =
                    (cr * alpha + self.frame_bgra[dst + 2] as f32 * inv).clamp(0.0, 255.0) as u8;
            }
        }
    }
}

/// Raycast the desktop preview mouse ray against all currently visible HUDs and return the closest hit.
fn pick_closest_hud(
    ray_forward: Vec3,
    speak_visible: bool,
    translate_visible: bool,
    speak_pose: &WindowPose,
    translate_pose: &WindowPose,
    speak_size: (u32, u32),
    translate_size: (u32, u32),
) -> Option<IntersectionHit> {
    let mut best: Option<IntersectionHit> = None;

    if speak_visible {
        if let Some(hit) = intersect_hud_quad(
            HudKind::Speak,
            Hand::Right,
            Vec3::ZERO,
            ray_forward,
            Mat4::IDENTITY,
            speak_pose,
            speak_size,
        ) {
            best = Some(hit);
        }
    }

    if translate_visible {
        if let Some(hit) = intersect_hud_quad(
            HudKind::Translate,
            Hand::Right,
            Vec3::ZERO,
            ray_forward,
            Mat4::IDENTITY,
            translate_pose,
            translate_size,
        ) {
            if best.map_or(true, |cur| hit.distance < cur.distance) {
                best = Some(hit);
            }
        }
    }

    best
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CursorShape {
    Arrow,
    SizeWE,
    SizeNS,
    SizeNWSE,
    SizeNESW,
    SizeAll,
}

fn cursor_shape_for_edges(edges: EdgeMask) -> CursorShape {
    match (edges.left, edges.right, edges.top, edges.bottom) {
        (true, false, true, false) | (false, true, false, true) => CursorShape::SizeNWSE,
        (false, true, true, false) | (true, false, false, true) => CursorShape::SizeNESW,
        (true, _, false, false) | (_, true, false, false) => CursorShape::SizeWE,
        (false, false, true, _) | (false, false, _, true) => CursorShape::SizeNS,
        _ => CursorShape::SizeAll,
    }
}

#[cfg(windows)]
mod win32_host {
    use std::ffi::c_void;

    use anyhow::{anyhow, Result};
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        BeginPaint, EndPaint, GetDC, ReleaseDC, SetDIBitsToDevice, BITMAPINFO, BITMAPINFOHEADER,
        BI_RGB, DIB_RGB_COLORS, PAINTSTRUCT,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_ESCAPE,
        VK_SPACE,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        AdjustWindowRectEx, CreateWindowExW, DefWindowProcW, DispatchMessageW, GetClientRect,
        GetWindowLongPtrW, LoadCursorW, PeekMessageW, PostQuitMessage, RegisterClassExW, SetCursor,
        SetWindowLongPtrW, ShowWindow, TranslateMessage, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT,
        GWLP_USERDATA, HCURSOR, HTCLIENT, IDC_ARROW, IDC_SIZEALL, IDC_SIZENESW, IDC_SIZENS,
        IDC_SIZENWSE, IDC_SIZEWE, MA_NOACTIVATE, MSG, PM_REMOVE, SW_SHOW, WINDOW_EX_STYLE,
        WM_CLOSE, WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP,
        WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT, WM_RBUTTONDOWN, WM_RBUTTONUP,
        WM_SETCURSOR, WM_SIZE, WNDCLASSEXW, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
    };

    const WM_MOUSELEAVE: u32 = 0x02A3;

    use super::CursorShape;

    pub struct WindowEvents {
        pub quit: bool,
        pub resized: Option<(u32, u32)>,
        pub mouse_pos: Option<(f32, f32)>,
        pub left_down: bool,
        pub right_down: bool,
        pub wheel_steps: i32,
        pub toggle_speak: bool,
        pub toggle_translate: bool,
        pub push_subtitle: bool,
        pub toggle_original: bool,
        pub reset_poses: bool,
        pub needs_repaint: bool,
        pub cursor_shape: CursorShape,
        pub ime_focus_passthrough: bool,
        tracking_leave: bool,
    }

    impl WindowEvents {
        fn new() -> Self {
            Self {
                quit: false,
                resized: None,
                mouse_pos: None,
                left_down: false,
                right_down: false,
                wheel_steps: 0,
                toggle_speak: false,
                toggle_translate: false,
                push_subtitle: false,
                toggle_original: false,
                reset_poses: false,
                needs_repaint: true,
                cursor_shape: CursorShape::Arrow,
                ime_focus_passthrough: false,
                tracking_leave: false,
            }
        }
    }

    pub struct PreviewWindow {
        hwnd: HWND,
        state: Box<WindowEvents>,
    }

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn load_cursor(shape: CursorShape) -> HCURSOR {
        let id = match shape {
            CursorShape::Arrow => IDC_ARROW,
            CursorShape::SizeWE => IDC_SIZEWE,
            CursorShape::SizeNS => IDC_SIZENS,
            CursorShape::SizeNWSE => IDC_SIZENWSE,
            CursorShape::SizeNESW => IDC_SIZENESW,
            CursorShape::SizeAll => IDC_SIZEALL,
        };
        unsafe { LoadCursorW(None, id).unwrap_or_default() }
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WindowEvents;
        if ptr.is_null() {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        let state = &mut *ptr;

        match msg {
            WM_CLOSE => {
                state.quit = true;
                PostQuitMessage(0);
                LRESULT(0)
            }
            WM_DESTROY => {
                state.quit = true;
                PostQuitMessage(0);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_MOUSEACTIVATE => {
                let ht = (lparam.0 & 0xFFFF) as u32;
                if state.ime_focus_passthrough && ht == HTCLIENT {
                    return LRESULT(MA_NOACTIVATE as isize);
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let _ = BeginPaint(hwnd, &mut ps);
                let _ = EndPaint(hwnd, &ps);
                state.needs_repaint = true;
                LRESULT(0)
            }
            WM_SIZE => {
                let w = (lparam.0 & 0xFFFF) as u32;
                let h = ((lparam.0 >> 16) & 0xFFFF) as u32;
                if w > 0 && h > 0 {
                    state.resized = Some((w, h));
                    state.needs_repaint = true;
                }
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                let x = (lparam.0 & 0xFFFF) as i16 as f32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
                state.mouse_pos = Some((x, y));
                if !state.tracking_leave {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    if TrackMouseEvent(&mut tme).is_ok() {
                        state.tracking_leave = true;
                    }
                }
                LRESULT(0)
            }
            WM_MOUSELEAVE => {
                state.tracking_leave = false;
                if !state.left_down && !state.right_down {
                    state.mouse_pos = None;
                }
                LRESULT(0)
            }
            WM_LBUTTONDOWN => {
                let x = (lparam.0 & 0xFFFF) as i16 as f32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
                state.mouse_pos = Some((x, y));
                state.left_down = true;
                let _ = SetCapture(hwnd);
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                let x = (lparam.0 & 0xFFFF) as i16 as f32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
                state.mouse_pos = Some((x, y));
                state.left_down = false;
                if !state.right_down {
                    let _ = ReleaseCapture();
                }
                LRESULT(0)
            }
            WM_RBUTTONDOWN => {
                let x = (lparam.0 & 0xFFFF) as i16 as f32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
                state.mouse_pos = Some((x, y));
                state.right_down = true;
                let _ = SetCapture(hwnd);
                LRESULT(0)
            }
            WM_RBUTTONUP => {
                let x = (lparam.0 & 0xFFFF) as i16 as f32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
                state.mouse_pos = Some((x, y));
                state.right_down = false;
                if !state.left_down {
                    let _ = ReleaseCapture();
                }
                LRESULT(0)
            }
            WM_MOUSEWHEEL => {
                let delta = ((wparam.0 >> 16) & 0xFFFF) as i16;
                state.wheel_steps += (delta / 120) as i32;
                LRESULT(0)
            }
            WM_SETCURSOR => {
                if (lparam.0 & 0xFFFF) as u32 == HTCLIENT {
                    SetCursor(Some(load_cursor(state.cursor_shape)));
                    LRESULT(1)
                } else {
                    DefWindowProcW(hwnd, msg, wparam, lparam)
                }
            }
            WM_KEYDOWN => {
                let vk = wparam.0 as u16;
                if vk == VK_ESCAPE.0 {
                    state.quit = true;
                    PostQuitMessage(0);
                } else if vk == b'1' as u16 {
                    state.toggle_speak = true;
                } else if vk == b'2' as u16 {
                    state.toggle_translate = true;
                } else if vk == VK_SPACE.0 || vk == 0xBB {
                    state.push_subtitle = true;
                } else if vk == b'O' as u16 {
                    state.toggle_original = true;
                } else if vk == b'R' as u16 {
                    state.reset_poses = true;
                }
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    impl PreviewWindow {
        pub fn create(client_w: u32, client_h: u32, title: &str) -> Result<Self> {
            unsafe {
                let hmodule = GetModuleHandleW(None)?;
                let hinstance: HINSTANCE = hmodule.into();
                let class_name = to_wide("VRCMuteHelperDesktopPreviewClass");
                let title_w = to_wide(title);

                let wc = WNDCLASSEXW {
                    cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                    style: CS_HREDRAW | CS_VREDRAW,
                    lpfnWndProc: Some(wnd_proc),
                    hInstance: hinstance,
                    hCursor: LoadCursorW(None, IDC_ARROW)?,
                    lpszClassName: PCWSTR(class_name.as_ptr()),
                    ..Default::default()
                };
                // Ignore re-registration error if called more than once in-process.
                let _ = RegisterClassExW(&wc);

                let mut rect = RECT {
                    left: 0,
                    top: 0,
                    right: client_w as i32,
                    bottom: client_h as i32,
                };
                let style = WS_OVERLAPPEDWINDOW | WS_VISIBLE;
                let _ = AdjustWindowRectEx(&mut rect, style, false, WINDOW_EX_STYLE(0));
                let win_w = rect.right - rect.left;
                let win_h = rect.bottom - rect.top;

                let hwnd = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    PCWSTR(class_name.as_ptr()),
                    PCWSTR(title_w.as_ptr()),
                    style,
                    CW_USEDEFAULT,
                    CW_USEDEFAULT,
                    win_w,
                    win_h,
                    None,
                    None,
                    Some(hinstance),
                    None,
                )?;
                if hwnd.0.is_null() {
                    return Err(anyhow!("CreateWindowExW returned null HWND"));
                }

                let mut state = Box::new(WindowEvents::new());
                let state_ptr = (&mut *state) as *mut WindowEvents;
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
                let _ = ShowWindow(hwnd, SW_SHOW);

                Ok(Self { hwnd, state })
            }
        }

        pub fn client_size(&self) -> (u32, u32) {
            unsafe {
                let mut rc = RECT::default();
                let _ = GetClientRect(self.hwnd, &mut rc);
                (
                    (rc.right - rc.left).max(1) as u32,
                    (rc.bottom - rc.top).max(1) as u32,
                )
            }
        }

        pub fn pump_events(&mut self) {
            unsafe {
                let mut msg = MSG::default();
                for _ in 0..256 {
                    if !PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        break;
                    }
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        }

        pub fn events(&mut self) -> &mut WindowEvents {
            &mut self.state
        }

        pub fn set_cursor_shape(&mut self, shape: CursorShape) {
            if self.state.cursor_shape != shape {
                self.state.cursor_shape = shape;
                unsafe {
                    SetCursor(Some(load_cursor(shape)));
                }
            }
        }

        pub fn present_bgra(&self, width: u32, height: u32, bgra: &[u8]) {
            if width == 0 || height == 0 || bgra.len() < (width as usize) * (height as usize) * 4 {
                return;
            }
            unsafe {
                let hdc = GetDC(Some(self.hwnd));
                if hdc.0.is_null() {
                    return;
                }
                let bmi = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: width as i32,
                        biHeight: -(height as i32),
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB.0,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let _ = SetDIBitsToDevice(
                    hdc,
                    0,
                    0,
                    width,
                    height,
                    0,
                    0,
                    0,
                    height,
                    bgra.as_ptr() as *const c_void,
                    &bmi,
                    DIB_RGB_COLORS,
                );
                let _ = ReleaseDC(Some(self.hwnd), hdc);
            }
        }
    }

    impl Drop for PreviewWindow {
        fn drop(&mut self) {
            unsafe {
                SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
            }
        }
    }
}

/// Run the interactive desktop VR preview loop without requiring SteamVR or a headset.
#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
pub fn run_desktop_preview(
    config: Rc<RefCell<AppConfig>>,
    config_path: &Path,
    config_dirty_since: Rc<RefCell<Option<Instant>>>,
    speak_hud: &mut SpeakHudHost,
    translate_hud: &mut TranslateHudHost,
    speak_visible: Rc<RefCell<bool>>,
    translate_visible: Rc<RefCell<bool>>,
    settings_btn_clicked: Rc<RefCell<bool>>,
    speak_drag_pressed: Rc<Cell<bool>>,
    translate_drag_pressed: Rc<Cell<bool>>,
    speak_send_requested: Rc<Cell<bool>>,
    speak_clear_requested: Rc<Cell<bool>>,
    speak_draft_edited: Rc<Cell<bool>>,
    suppress_draft_edit: Rc<Cell<bool>>,
    vr_kb_actions: Rc<RefCell<Vec<VrKbAction>>>,
    cur_speak_pose: &mut WindowPose,
    cur_translate_pose: &mut WindowPose,
    speak_ctrl: &mut SpeakController,
    translate_ctrl: &mut TranslateController,
    desktop_settings: &mut DesktopSettingsHost,
) -> Result<()> {
    let title = "VRCMuteHelper 桌面预览 | 左键统一交互（点按钮/拖空白/拉边缩放） · 滚轮远近 · [1]Speak [2]Translate [Space]+字幕 [O]原文 [R]重置";
    let mut window = win32_host::PreviewWindow::create(1280, 720, title)?;
    let (init_w, init_h) = window.client_size();
    let mut compositor = DesktopCompositor::new(init_w, init_h);

    let cmd_tx = speak_ctrl.command_sender();
    let tr_cmd_tx = translate_ctrl.command_sender();
    let max_chars = config.borrow().osc.max_chars_per_message.max(1);

    // Enable the exact same VR editable Speak HUD + collapsible keyboard drawer + TSF UILess IME bridge
    speak_hud.ui.set_vr_mode(true);
    speak_hud.ui.set_editable_mode(true);
    let mut speak_editor = SpeakDraftEditor::new(Rc::clone(&suppress_draft_edit));
    let mut vr_ime = match VrImeBridge::create() {
        Ok(bridge) => Some(bridge),
        Err(err) => {
            warn!(%err, "Preview: failed to initialize TSF IME bridge");
            None
        }
    };
    let vr_candidates_model: Rc<VecModel<SharedString>> = Rc::new(VecModel::default());
    speak_hud
        .ui
        .set_vr_candidates(ModelRc::from(Rc::clone(&vr_candidates_model)));
    if let Some(ime) = vr_ime.as_ref() {
        let (badge, native) = ime.ime_badge();
        speak_hud.ui.set_vr_ime_badge(badge.into());
        speak_hud.ui.set_vr_ime_native(native);
    }
    let _ = cmd_tx.send(SpeakCommand::SetManualEditMode {
        enabled: true,
        translate_mode: config.borrow().desktop.edit_translate_mode,
    });

    let mut vr_keyboard_open = config.borrow().windows.vr_keyboard_default_open;
    let mut applied_vr_kb_open = vr_keyboard_open;
    let mut applied_speak_vis = *speak_visible.borrow();
    let mut applied_auto_send = speak_hud.ui.get_auto_send();
    speak_hud.ui.set_vr_keyboard_open(vr_keyboard_open);
    let _ = maybe_resize_speak_surface_for_layout(
        &mut speak_hud.surface,
        cur_speak_pose,
        vr_keyboard_open,
        1,
    );

    // Ensure both HUD surfaces and the bottom-right VRChat Chatbox simulator render their initial frame.
    let mut chatbox_preview = ChatboxPreviewHost::new(420, 220)?;
    chatbox_preview
        .ui
        .set_max_chars(config.borrow().osc.max_chars_per_message as i32);
    let _ = chatbox_preview.surface.render_if_needed();
    let _ = speak_hud.surface.render_if_needed();
    let _ = translate_hud.surface.render_if_needed();

    let mut interaction = InteractionController::new();
    let mut hovered_hud: Option<HudKind> = None;
    let mut active_resize_highlight: Option<HudKind> = None;
    let mut last_live_resize = Instant::now() - LIVE_RESIZE_INTERVAL;
    let mut prev_left_down = false;
    let mut prev_mouse_pos: Option<(f32, f32)> = None;
    let mut scene_dirty = true;

    let extra_samples = extra_sample_subtitles();
    let mut next_sample_idx = 0usize;

    let dispatch_draft_sync = |hint: DraftSyncHint| {
        if let Some(reached) = hint.limit_reached_changed {
            let _ = cmd_tx.send(SpeakCommand::SetManualLimitReached(reached));
        }
        if let Some(text) = hint.draft_text {
            let _ = cmd_tx.send(SpeakCommand::SyncManualDraft {
                text,
                translate_now: hint.translate_now,
                translate_debounced: hint.translate_debounced,
            });
        }
    };

    info!("Desktop preview mode active (Unified left-click = click/move/resize, Wheel = depth, 1/2/Space/O/R/Esc)");

    loop {
        window.pump_events();
        if desktop_settings.is_closed() {
            break;
        }
        let mut quit_for_update = false;
        let settings_actions = desktop_settings.tick(false);
        for act in settings_actions {
            match act {
                SettingsAction::AnchorModeChanged(mode) => {
                    *config_dirty_since.borrow_mut() = Some(Instant::now());
                    let msg = match mode {
                        WindowAnchorMode::World => {
                            "已切换为「相对VRC世界固定」（VR 中转头时面板将保持在世界空间固定）"
                        }
                        WindowAnchorMode::Hmd => {
                            "已切换为「相对头显画面固定」（VR 中面板将随头显视野移动）"
                        }
                    };
                    desktop_settings.set_banner(msg, 1);
                    scene_dirty = true;
                }
                SettingsAction::RecenterWorldAnchor => {
                    desktop_settings.set_banner("桌面预览视角已居中", 1);
                    scene_dirty = true;
                }
                SettingsAction::ResetPose(hud) => {
                    let def = AppConfig::default();
                    {
                        let mut cfg = config.borrow_mut();
                        match hud {
                            HudKind::Speak => {
                                cfg.windows.speak = def.windows.speak;
                                *cur_speak_pose = speak_pose_from_cfg(&cfg);
                                maybe_resize_speak_surface_for_layout(
                                    &mut speak_hud.surface,
                                    cur_speak_pose,
                                    vr_keyboard_open,
                                    1,
                                );
                            }
                            HudKind::Translate => {
                                cfg.windows.translate = def.windows.translate;
                                *cur_translate_pose = translate_pose_from_cfg(&cfg);
                                maybe_resize_surface_for_pose(
                                    &mut translate_hud.surface,
                                    cur_translate_pose,
                                    1,
                                );
                            }
                            HudKind::Settings => {
                                cfg.windows.settings = def.windows.settings;
                            }
                        }
                    }
                    *config_dirty_since.borrow_mut() = None;
                    desktop_settings.sync_pose_view(
                        &config.borrow(),
                        *speak_visible.borrow(),
                        *translate_visible.borrow(),
                    );
                    desktop_settings.persist_and_report(
                        &config.borrow(),
                        config_path,
                        "已重置所选 VR 窗口坐标并生效",
                    );
                    scene_dirty = true;
                }
                SettingsAction::OpenSteamVrBindings => {
                    desktop_settings.set_banner("桌面预览模式未连接 SteamVR，请启动 SteamVR 后打开绑定页面", 0);
                }
                SettingsAction::ToggleSteamVrAutoLaunch => {
                    desktop_settings.set_banner("桌面预览模式未连接 SteamVR，请启动 SteamVR 后设置自动启动", 0);
                }
                SettingsAction::ModelsSaved { speak, translate } => {
                    let fallback_key = speak.api_key.clone();
                    translate_hud
                        .ui
                        .set_show_original(translate.show_original_text);
                    let _ = cmd_tx.send(SpeakCommand::UpdateProviderConfig(speak));
                    let _ = tr_cmd_tx.send(TranslateCommand::UpdateProviderConfig {
                        translate,
                        fallback_speak_api_key: fallback_key,
                    });
                    *config_dirty_since.borrow_mut() = None;
                    desktop_settings.persist_and_report(
                        &config.borrow(),
                        config_path,
                        "模型与翻译配置已保存并热生效",
                    );
                    scene_dirty = true;
                }
                SettingsAction::AudioSaved { audio } => {
                    let _ = cmd_tx.send(SpeakCommand::UpdateAudioConfig(audio.clone()));
                    let _ = tr_cmd_tx.send(TranslateCommand::UpdateAudioConfig(audio));
                    *config_dirty_since.borrow_mut() = None;
                    desktop_settings.persist_and_report(
                        &config.borrow(),
                        config_path,
                        "音频与 VAD 设置已保存并热切换",
                    );
                }
                SettingsAction::ResetUsage => {
                    let _ = cmd_tx.send(SpeakCommand::ResetUsage);
                    desktop_settings.set_banner("已清零本地语音消耗统计", 1);
                }
                SettingsAction::SaveConfigNow => {
                    *config_dirty_since.borrow_mut() = None;
                    desktop_settings.persist_and_report(
                        &config.borrow(),
                        config_path,
                        "配置已保存到 config.json",
                    );
                }
                SettingsAction::ToggleDesktopHud(hud) => {
                    match hud {
                        HudKind::Speak => {
                            let mut v = speak_visible.borrow_mut();
                            *v = !*v;
                        }
                        HudKind::Translate => {
                            let mut v = translate_visible.borrow_mut();
                            *v = !*v;
                        }
                        HudKind::Settings => {
                            desktop_settings.bring_to_front();
                        }
                    }
                    scene_dirty = true;
                    desktop_settings.sync_pose_view(
                        &config.borrow(),
                        *speak_visible.borrow(),
                        *translate_visible.borrow(),
                    );
                }
                SettingsAction::ToggleDesktopClickThrough => {
                    desktop_settings.set_banner("桌面鼠标穿透仅在独立桌面悬浮窗模式下生效", 0);
                }
                SettingsAction::DesktopHotkeyRecordingChanged(_) => {}
                SettingsAction::DesktopHotkeysChanged
                | SettingsAction::DesktopOpacityChanged(_)
                | SettingsAction::DesktopAlwaysOnTopChanged(_) => {
                    *config_dirty_since.borrow_mut() = Some(Instant::now());
                }
                SettingsAction::DesktopEditTranslateModeChanged(mode) => {
                    let _ = cmd_tx.send(SpeakCommand::SetManualEditMode {
                        enabled: true,
                        translate_mode: mode,
                    });
                    *config_dirty_since.borrow_mut() = Some(Instant::now());
                    desktop_settings.set_banner(
                        match mode {
                            DesktopEditTranslateMode::AutoDebounce => {
                                "Speak 手动编辑已切换为「停手自动重译（实时预览）」"
                            }
                            DesktopEditTranslateMode::OnSendOnly => {
                                "Speak 手动编辑已切换为「仅在发送时翻译（省 Token）」"
                            }
                        },
                        1,
                    );
                }
                SettingsAction::VrKeyboardDefaultOpenChanged(enabled) => {
                    *config_dirty_since.borrow_mut() = Some(Instant::now());
                    if *speak_visible.borrow() {
                        vr_keyboard_open = enabled;
                        scene_dirty = true;
                    }
                    desktop_settings.set_banner(
                        if enabled {
                            "已开启：打开 Speak 窗口时默认展开 VR 虚拟键盘"
                        } else {
                            "已关闭：打开 Speak 窗口时默认收起 VR 虚拟键盘"
                        },
                        1,
                    );
                }
                SettingsAction::ResetDesktopWindow(hud) => {
                    {
                        let mut cfg = config.borrow_mut();
                        match hud {
                            HudKind::Speak => {
                                cfg.desktop.speak = vrc_core::DesktopWindowRect::speak_default();
                            }
                            HudKind::Translate => {
                                cfg.desktop.translate =
                                    vrc_core::DesktopWindowRect::translate_default();
                            }
                            HudKind::Settings => {}
                        }
                    }
                    *config_dirty_since.borrow_mut() = None;
                    desktop_settings.sync_pose_view(
                        &config.borrow(),
                        *speak_visible.borrow(),
                        *translate_visible.borrow(),
                    );
                    desktop_settings.persist_and_report(
                        &config.borrow(),
                        config_path,
                        "已重置所选桌面悬浮窗位置（下次进入桌面模式生效）",
                    );
                }
                SettingsAction::CloseVrOverlay => {}
                SettingsAction::QuitForUpdate => {
                    info!("Exiting preview mode to apply downloaded update");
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

        let ev = window.events();
        if ev.quit {
            break;
        }

        if let Some((w, h)) = ev.resized.take() {
            compositor.resize(w, h);
            scene_dirty = true;
        }

        if ev.toggle_speak {
            ev.toggle_speak = false;
            let mut v = speak_visible.borrow_mut();
            *v = !*v;
            scene_dirty = true;
            info!(visible = *v, "Preview toggled Speak HUD");
            desktop_settings.sync_pose_view(&config.borrow(), *v, *translate_visible.borrow());
        }
        if ev.toggle_translate {
            ev.toggle_translate = false;
            let mut v = translate_visible.borrow_mut();
            *v = !*v;
            scene_dirty = true;
            info!(visible = *v, "Preview toggled Translate HUD");
            desktop_settings.sync_pose_view(&config.borrow(), *speak_visible.borrow(), *v);
        }
        if ev.push_subtitle {
            ev.push_subtitle = false;
            let item = extra_samples[next_sample_idx % extra_samples.len()].clone();
            next_sample_idx += 1;
            let max_items = config.borrow().windows.translate.max_visible_lines.max(2);
            translate_ctrl.push_preview_sample(item, max_items);
            scene_dirty = true;
            info!("Preview appended sample subtitle");
        }
        if ev.toggle_original {
            ev.toggle_original = false;
            let next = !translate_hud.ui.get_show_original();
            translate_hud.ui.set_show_original(next);
            scene_dirty = true;
            info!(show_original = next, "Preview toggled original text visibility");
        }
        if ev.reset_poses {
            ev.reset_poses = false;
            let def = AppConfig::default();
            *cur_speak_pose = speak_pose_from_cfg(&def);
            *cur_translate_pose = translate_pose_from_cfg(&def);
            {
                let mut cfg = config.borrow_mut();
                apply_pose_to_cfg(&mut cfg, HudKind::Speak, *cur_speak_pose);
                apply_pose_to_cfg(&mut cfg, HudKind::Translate, *cur_translate_pose);
            }
            maybe_resize_speak_surface_for_layout(
                &mut speak_hud.surface,
                cur_speak_pose,
                vr_keyboard_open,
                1,
            );
            maybe_resize_surface_for_pose(&mut translate_hud.surface, cur_translate_pose, 1);
            *speak_visible.borrow_mut() = true;
            *translate_visible.borrow_mut() = true;
            *config_dirty_since.borrow_mut() = Some(Instant::now());
            desktop_settings.sync_pose_view(
                &config.borrow(),
                *speak_visible.borrow(),
                *translate_visible.borrow(),
            );
            scene_dirty = true;
            info!("Preview reset Speak & Translate HUD poses to defaults");
        }

        let mouse_pos = ev.mouse_pos;
        let left_down = ev.left_down;
        let wheel_steps = std::mem::take(&mut ev.wheel_steps);
        if ev.needs_repaint {
            ev.needs_repaint = false;
            scene_dirty = true;
        }

        if mouse_pos != prev_mouse_pos {
            prev_mouse_pos = mouse_pos;
            scene_dirty = true;
        }

        let cur_speak = *speak_visible.borrow();
        let cur_translate = *translate_visible.borrow();

        if cur_speak != applied_speak_vis {
            applied_speak_vis = cur_speak;
            if cur_speak {
                vr_keyboard_open = config.borrow().windows.vr_keyboard_default_open;
                applied_vr_kb_open = vr_keyboard_open;
                speak_hud.ui.set_vr_keyboard_open(vr_keyboard_open);
                speak_editor.clear_all(speak_hud);
                speak_hud.surface.inject_window_active(true);
                let _ = maybe_resize_speak_surface_for_layout(
                    &mut speak_hud.surface,
                    cur_speak_pose,
                    vr_keyboard_open,
                    1,
                );
            } else {
                speak_editor.cancel_ime_preedit(speak_hud);
                speak_hud.ui.invoke_clear_draft_focus();
                speak_hud.ui.set_editor_focused(false);
                if let Some(ime) = vr_ime.as_mut() {
                    ime.set_active(false);
                }
                vr_candidates_model.set_vec(Vec::new());
                speak_hud.ui.set_vr_candidate_selected(-1);
                speak_hud.ui.set_vr_cand_has_prev(false);
                speak_hud.ui.set_vr_cand_has_next(false);
                speak_hud.ui.set_vr_ime_reading("".into());
            }
            scene_dirty = true;
        }

        let cur_auto_send_now = speak_hud.ui.get_auto_send();
        if cur_auto_send_now != applied_auto_send {
            applied_auto_send = cur_auto_send_now;
            if cur_auto_send_now {
                speak_editor.cancel_ime_preedit(speak_hud);
                speak_hud.ui.invoke_clear_draft_focus();
                speak_hud.ui.set_editor_focused(false);
                if let Some(ime) = vr_ime.as_mut() {
                    ime.cancel_composition();
                }
                speak_editor.clear_all(speak_hud);
            } else {
                speak_editor.seed_from_preview(speak_hud);
                let seeded = speak_editor.clean_draft_text(speak_hud);
                if !seeded.trim().is_empty() {
                    let _ = cmd_tx.send(SpeakCommand::SyncManualDraft {
                        text: seeded,
                        translate_now: true,
                        translate_debounced: false,
                    });
                }
                if cur_speak && vr_keyboard_open {
                    speak_hud.surface.inject_window_active(true);
                    speak_hud.ui.invoke_focus_draft();
                    speak_hud.ui.set_editor_focused(true);
                }
            }
            scene_dirty = true;
        }

        speak_ctrl.set_listening(cur_speak, speak_hud);
        if speak_ctrl.poll_ui(speak_hud) {
            scene_dirty = true;
        }
        if let Some(tr_text) = speak_ctrl.take_manual_translation_text() {
            speak_editor.set_cached_translation(tr_text);
            if !cur_auto_send_now {
                speak_editor.sync_hud_counters(speak_hud);
            }
            scene_dirty = true;
        }
        let speech_chunks = speak_ctrl.take_speech_chunks();
        if !cur_auto_send_now && !speech_chunks.is_empty() {
            let translation_only = speak_hud.ui.get_send_translation_only()
                && (speak_hud.ui.get_translate_en()
                    || speak_hud.ui.get_translate_ja()
                    || speak_hud.ui.get_translate_ko());
            for (sid, text, is_final) in speech_chunks {
                let hint = speak_editor.on_speech_chunk(
                    speak_hud,
                    sid,
                    &text,
                    is_final,
                    max_chars,
                    translation_only,
                );
                dispatch_draft_sync(hint);
            }
            scene_dirty = true;
        }
        let auto_send_speech_active =
            cur_auto_send_now && !speak_hud.ui.get_preview_text().is_empty();
        if auto_send_speech_active
            && (speak_hud.ui.get_editor_focused()
                || speak_hud.ui.invoke_draft_has_focus()
                || vr_ime.as_ref().is_some_and(|i| i.is_ime_composing()))
        {
            speak_editor.cancel_ime_preedit(speak_hud);
            speak_hud.ui.invoke_clear_draft_focus();
            speak_hud.ui.set_editor_focused(false);
            if let Some(ime) = vr_ime.as_mut() {
                ime.cancel_composition();
            }
            speak_draft_edited.set(false);
            scene_dirty = true;
            debug!("Preview: incoming auto-send speech disarmed empty VR Speak input cursor");
        }
        if let Some(sent_text) = speak_ctrl.take_chatbox_sent() {
            let count = sent_text.chars().count() as i32;
            chatbox_preview.ui.set_message_text(sent_text.into());
            chatbox_preview.ui.set_char_count(count);
            chatbox_preview.ui.set_typing(false);
            scene_dirty = true;
        }
        if let Some(typing) = speak_ctrl.take_chatbox_typing() {
            chatbox_preview.ui.set_typing(typing);
            scene_dirty = true;
        }
        if let Some(snap) = speak_ctrl.take_usage_update() {
            desktop_settings.update_usage(&snap);
        }

        translate_ctrl.set_listening(cur_translate);
        if translate_ctrl.poll_ui(translate_hud) {
            scene_dirty = true;
        }
        if let Some(snap) = translate_ctrl.take_usage_update() {
            desktop_settings.update_usage(&snap);
        }

        let (ray_valid, ray_forward) = match mouse_pos {
            Some((mx, my)) => (true, compositor.camera_ray(mx, my).normalize()),
            None => (false, Vec3::NEG_Z),
        };

        let input = InputFrame {
            right: HandInputState {
                ui_click_active: true,
                ui_click: left_down,
                ui_click_changed: left_down != prev_left_down,
                pose_valid: ray_valid,
                origin: Vec3::ZERO,
                forward: ray_forward,
                ..Default::default()
            },
            ..Default::default()
        };
        prev_left_down = left_down;

        let (_, mut speak_display_pose) = speak_display_layout(cur_speak_pose, vr_keyboard_open);

        let hit = if ray_valid {
            pick_closest_hud(
                ray_forward,
                cur_speak,
                cur_translate,
                &speak_display_pose,
                cur_translate_pose,
                (speak_hud.surface.width(), speak_hud.surface.height()),
                (translate_hud.surface.width(), translate_hud.surface.height()),
            )
        } else {
            None
        };

        // Mouse wheel adjusts depth (`offset_z`) of the hovered unlocked HUD
        if wheel_steps != 0 {
            if let Some(h) = hit {
                let locked = match h.hud {
                    HudKind::Speak => speak_hud.ui.get_locked(),
                    HudKind::Translate => translate_hud.ui.get_locked(),
                    HudKind::Settings => true,
                };
                if !locked {
                    let delta_z = wheel_steps as f32 * 0.05;
                    let updated = match h.hud {
                        HudKind::Speak => {
                            let mut p = *cur_speak_pose;
                            p.offset_z += delta_z;
                            *cur_speak_pose = clamp_pose(p);
                            *cur_speak_pose
                        }
                        HudKind::Translate => {
                            let mut p = *cur_translate_pose;
                            p.offset_z += delta_z;
                            *cur_translate_pose = clamp_pose(p);
                            *cur_translate_pose
                        }
                        HudKind::Settings => unreachable!(),
                    };
                    apply_pose_to_cfg(&mut config.borrow_mut(), h.hud, updated);
                    *config_dirty_since.borrow_mut() = Some(Instant::now());
                    desktop_settings.sync_pose_view(&config.borrow(), cur_speak, cur_translate);
                    scene_dirty = true;
                }
            }
        }

        let speak_locked = speak_hud.ui.get_locked();
        let translate_locked = translate_hud.ui.get_locked();

        let inter = interaction.update(
            &input,
            hit.as_ref(),
            Some(Mat4::IDENTITY),
            Some(Mat4::IDENTITY),
            Some(Mat4::IDENTITY),
            speak_display_pose,
            *cur_translate_pose,
            speak_locked,
            translate_locked,
        );

        if let Some((hud, new_pose)) = inter.pose_update {
            match hud {
                HudKind::Speak => {
                    *cur_speak_pose =
                        recover_speak_base_pose(cur_speak_pose, &new_pose, vr_keyboard_open);
                    let (_, next_disp) = speak_display_layout(cur_speak_pose, vr_keyboard_open);
                    speak_display_pose = next_disp;
                }
                HudKind::Translate => *cur_translate_pose = new_pose,
                HudKind::Settings => {}
            }
            scene_dirty = true;

            if last_live_resize.elapsed() >= LIVE_RESIZE_INTERVAL {
                let resized = match hud {
                    HudKind::Speak => maybe_resize_speak_surface_for_layout(
                        &mut speak_hud.surface,
                        cur_speak_pose,
                        vr_keyboard_open,
                        LIVE_RESIZE_MIN_DELTA_PX,
                    ),
                    HudKind::Translate => maybe_resize_surface_for_pose(
                        &mut translate_hud.surface,
                        &new_pose,
                        LIVE_RESIZE_MIN_DELTA_PX,
                    ),
                    HudKind::Settings => false,
                };
                if resized {
                    last_live_resize = Instant::now();
                }
            }
        }

        if inter.resize_highlight != active_resize_highlight {
            active_resize_highlight = inter.resize_highlight;
            speak_hud
                .ui
                .set_resize_highlight(active_resize_highlight == Some(HudKind::Speak));
            translate_hud
                .ui
                .set_resize_highlight(active_resize_highlight == Some(HudKind::Translate));
            scene_dirty = true;
        }

        if let Some((hud, committed)) = inter.committed_pose {
            let committed_base = match hud {
                HudKind::Speak => {
                    recover_speak_base_pose(cur_speak_pose, &committed, vr_keyboard_open)
                }
                _ => committed,
            };
            apply_pose_to_cfg(&mut config.borrow_mut(), hud, committed_base);
            let (w, h) = match hud {
                HudKind::Speak => {
                    *cur_speak_pose = committed_base;
                    maybe_resize_speak_surface_for_layout(
                        &mut speak_hud.surface,
                        cur_speak_pose,
                        vr_keyboard_open,
                        1,
                    );
                    let (_, next_disp) = speak_display_layout(cur_speak_pose, vr_keyboard_open);
                    speak_display_pose = next_disp;
                    (speak_hud.surface.width(), speak_hud.surface.height())
                }
                HudKind::Translate => {
                    *cur_translate_pose = committed_base;
                    maybe_resize_surface_for_pose(&mut translate_hud.surface, &committed_base, 1);
                    (translate_hud.surface.width(), translate_hud.surface.height())
                }
                HudKind::Settings => (840, 720),
            };
            *config_dirty_since.borrow_mut() = Some(Instant::now());
            desktop_settings.sync_pose_view(&config.borrow(), cur_speak, cur_translate);
            scene_dirty = true;
            info!(
                ?hud,
                width = committed_base.width_meters,
                aspect = committed_base.aspect_ratio,
                tex_w = w,
                tex_h = h,
                "Preview committed HUD transform"
            );
        }

        // Update desktop mouse cursor shape to reflect resize edges / drag state
        let desired_cursor = if interaction.is_dragging() {
            if active_resize_highlight.is_some() {
                hit.map(|h| match classify_hit_zone(h.u, h.v) {
                    HitZone::Resize(edges) => cursor_shape_for_edges(edges),
                    _ => CursorShape::SizeAll,
                })
                .unwrap_or(CursorShape::SizeAll)
            } else {
                CursorShape::SizeAll
            }
        } else if let Some(h) = hit {
            let locked = match h.hud {
                HudKind::Speak => speak_locked,
                HudKind::Translate => translate_locked,
                HudKind::Settings => true,
            };
            if !locked {
                match classify_hit_zone(h.u, h.v) {
                    HitZone::Resize(edges) => cursor_shape_for_edges(edges),
                    _ => CursorShape::Arrow,
                }
            } else {
                CursorShape::Arrow
            }
        } else {
            CursorShape::Arrow
        };
        window.set_cursor_shape(desired_cursor);

        // Forward pointer hover / click events to Slint when not dragging
        if inter.forward_to_slint {
            if let Some(h) = hit {
                if hovered_hud != Some(h.hud) {
                    if let Some(prev) = hovered_hud {
                        match prev {
                            HudKind::Speak => speak_hud.surface.inject_pointer_exited(),
                            HudKind::Translate => translate_hud.surface.inject_pointer_exited(),
                            HudKind::Settings => {}
                        }
                    }
                    hovered_hud = Some(h.hud);
                }
                let surface_opt = match h.hud {
                    HudKind::Speak => Some(&speak_hud.surface),
                    HudKind::Translate => Some(&translate_hud.surface),
                    HudKind::Settings => None,
                };
                if let Some(surface) = surface_opt {
                    let sx = h.u * surface.width() as f32;
                    let sy = (1.0 - h.v) * surface.height() as f32;
                    surface.inject_pointer_moved(sx, sy);
                    if input.right.ui_click_changed {
                        if input.right.ui_click {
                            match h.hud {
                                HudKind::Speak => {
                                    speak_drag_pressed.set(false);
                                    if !auto_send_speech_active {
                                        let ex = speak_hud.ui.get_edit_area_x();
                                        let ey = speak_hud.ui.get_edit_area_y();
                                        let ew = speak_hud.ui.get_edit_area_width();
                                        let eh = speak_hud.ui.get_edit_area_height();
                                        if ew > 0.0
                                            && eh > 0.0
                                            && sx >= ex
                                            && sx <= ex + ew
                                            && sy >= ey
                                            && sy <= ey + eh
                                        {
                                            speak_editor.detach_voice_anchor();
                                            speak_hud.surface.inject_window_active(true);
                                            speak_hud.ui.set_editor_focused(true);
                                        }
                                    }
                                }
                                HudKind::Translate => translate_drag_pressed.set(false),
                                HudKind::Settings => {}
                            }
                            surface.inject_pointer_pressed(sx, sy);
                            let hit_empty_bg = match h.hud {
                                HudKind::Speak => speak_drag_pressed.replace(false),
                                HudKind::Translate => translate_drag_pressed.replace(false),
                                HudKind::Settings => false,
                            };
                            if hit_empty_bg {
                                let (pose, locked) = match h.hud {
                                    HudKind::Speak => (speak_display_pose, speak_locked),
                                    HudKind::Translate => (*cur_translate_pose, translate_locked),
                                    HudKind::Settings => (speak_display_pose, true),
                                };
                                if interaction.begin_move(&h, Some(Mat4::IDENTITY), pose, locked) {
                                    surface.inject_pointer_exited();
                                    hovered_hud = None;
                                    scene_dirty = true;
                                }
                            }
                        } else {
                            surface.inject_pointer_released(sx, sy);
                        }
                    }
                }
            } else if let Some(prev) = hovered_hud.take() {
                match prev {
                    HudKind::Speak => speak_hud.surface.inject_pointer_exited(),
                    HudKind::Translate => translate_hud.surface.inject_pointer_exited(),
                    HudKind::Settings => {}
                }
            }
        } else if let Some(prev) = hovered_hud.take() {
            match prev {
                HudKind::Speak => speak_hud.surface.inject_pointer_exited(),
                HudKind::Translate => translate_hud.surface.inject_pointer_exited(),
                HudKind::Settings => {}
            }
        }

        // Process VR Speak virtual keyboard drawer actions, TSF UILess IME events, and manual draft send/clear
        {
            let queued_kb: Vec<VrKbAction> = std::mem::take(&mut *vr_kb_actions.borrow_mut());
            for act in queued_kb {
                scene_dirty = true;
                match act {
                    VrKbAction::ToggleDrawer => {
                        vr_keyboard_open = !vr_keyboard_open;
                        info!(vr_keyboard_open, "Preview toggled VR Speak keyboard drawer");
                    }
                    VrKbAction::DraftAreaPressed => {
                        if !auto_send_speech_active {
                            speak_editor.detach_voice_anchor();
                            speak_hud.surface.inject_window_active(true);
                            if !speak_hud.ui.invoke_draft_has_focus() {
                                speak_hud.ui.invoke_focus_draft();
                            }
                            speak_hud.ui.set_editor_focused(true);
                        }
                    }
                    VrKbAction::Key { vk, shift } => {
                        if !auto_send_speech_active {
                            speak_hud.surface.inject_window_active(true);
                            if !speak_hud.ui.invoke_draft_has_focus() {
                                speak_hud.ui.invoke_focus_draft();
                            }
                            speak_hud.ui.set_editor_focused(true);
                            if let Some(ime) = vr_ime.as_mut() {
                                ime.send_virtual_key(vk, shift);
                            }
                        }
                    }
                    VrKbAction::DirectText(text) => {
                        if !auto_send_speech_active {
                            speak_hud.surface.inject_window_active(true);
                            if !speak_hud.ui.invoke_draft_has_focus() {
                                speak_hud.ui.invoke_focus_draft();
                            }
                            speak_hud.ui.set_editor_focused(true);
                            if let Some(ime) = vr_ime.as_mut() {
                                ime.send_direct_text(&text);
                            }
                        }
                    }
                    VrKbAction::Newline => {
                        if !auto_send_speech_active {
                            speak_hud.surface.inject_window_active(true);
                            if !speak_hud.ui.invoke_draft_has_focus() {
                                speak_hud.ui.invoke_focus_draft();
                            }
                            speak_hud.ui.set_editor_focused(true);
                            if let Some(ime) = vr_ime.as_mut() {
                                ime.send_newline();
                            } else {
                                speak_editor.detach_voice_anchor();
                                let nl = SharedString::from("\n");
                                speak_hud.surface.inject_key_pressed(nl.clone());
                                speak_hud.surface.inject_key_released(nl);
                                speak_draft_edited.set(true);
                            }
                        }
                    }
                    VrKbAction::SelectCandidate(slot) => {
                        if !auto_send_speech_active {
                            speak_hud.surface.inject_window_active(true);
                            if !speak_hud.ui.invoke_draft_has_focus() {
                                speak_hud.ui.invoke_focus_draft();
                            }
                            speak_hud.ui.set_editor_focused(true);
                            if let Some(ime) = vr_ime.as_mut() {
                                ime.select_candidate(slot);
                            }
                        }
                    }
                    VrKbAction::PageCandidates(next) => {
                        if !auto_send_speech_active {
                            if let Some(ime) = vr_ime.as_mut() {
                                ime.page_candidates(next);
                            }
                        }
                    }
                    VrKbAction::ToggleImeMode => {
                        if let Some(ime) = vr_ime.as_mut() {
                            ime.toggle_ime_native_mode();
                        }
                    }
                    VrKbAction::CycleLang => {
                        if let Some(ime) = vr_ime.as_mut() {
                            ime.cycle_input_language();
                        }
                    }
                }
            }

            if vr_keyboard_open != applied_vr_kb_open {
                applied_vr_kb_open = vr_keyboard_open;
                speak_hud.ui.set_vr_keyboard_open(vr_keyboard_open);
                let _ = maybe_resize_speak_surface_for_layout(
                    &mut speak_hud.surface,
                    cur_speak_pose,
                    vr_keyboard_open,
                    1,
                );
                let (_, next_disp) = speak_display_layout(cur_speak_pose, vr_keyboard_open);
                speak_display_pose = next_disp;
                if !vr_keyboard_open {
                    speak_editor.cancel_ime_preedit(speak_hud);
                    vr_candidates_model.set_vec(Vec::new());
                    speak_hud.ui.set_vr_candidate_selected(-1);
                    speak_hud.ui.set_vr_cand_has_prev(false);
                    speak_hud.ui.set_vr_cand_has_next(false);
                    speak_hud.ui.set_vr_ime_reading("".into());
                } else if cur_speak && !auto_send_speech_active {
                    speak_hud.surface.inject_window_active(true);
                    speak_hud.ui.invoke_focus_draft();
                    speak_hud.ui.set_editor_focused(true);
                }
                scene_dirty = true;
            }

            let want_ime_active = cur_speak && vr_keyboard_open && !auto_send_speech_active;
            window.events().ime_focus_passthrough = want_ime_active;
            if let Some(ime) = vr_ime.as_mut() {
                if ime.is_active() != want_ime_active {
                    ime.set_active(want_ime_active);
                    if want_ime_active {
                        speak_hud.surface.inject_window_active(true);
                        speak_hud.ui.invoke_focus_draft();
                        speak_hud.ui.set_editor_focused(true);
                    }
                }
            }

            let cur_auto_send_eff = Cell::new(cur_auto_send_now);
            let mut auto_uncheck_for_typing = |ui: &vrc_render::SpeakHud| {
                if cur_auto_send_eff.get() {
                    cur_auto_send_eff.set(false);
                    applied_auto_send = false;
                    ui.set_auto_send(false);
                    config.borrow_mut().osc.auto_send = false;
                    *config_dirty_since.borrow_mut() = Some(Instant::now());
                    let _ = cmd_tx.send(SpeakCommand::SetAutoSend(false));
                }
            };

            let mut submit_manual_draft = speak_send_requested.replace(false);
            let clear_manual_draft = speak_clear_requested.replace(false);

            if let Some(ime) = vr_ime.as_mut() {
                let ime_res = ime.tick();
                if ime_res.ime_badge_changed {
                    let (badge, native) = ime.ime_badge();
                    speak_hud.ui.set_vr_ime_badge(badge.into());
                    speak_hud.ui.set_vr_ime_native(native);
                    scene_dirty = true;
                }
                if ime_res.candidates_changed {
                    let c = ime.candidates();
                    let list: Vec<SharedString> =
                        c.candidates.iter().map(|s| SharedString::from(s.as_str())).collect();
                    vr_candidates_model.set_vec(list);
                    speak_hud.ui.set_vr_candidate_selected(c.selected_in_page);
                    speak_hud.ui.set_vr_cand_has_prev(c.has_prev_page);
                    speak_hud.ui.set_vr_cand_has_next(c.has_next_page);
                    speak_hud.ui.set_vr_ime_reading(c.reading.clone().into());
                    scene_dirty = true;
                }

                for tev in ime_res.text_events {
                    scene_dirty = true;
                    match tev {
                        OverlayTextEvent::FocusChanged(active) => {
                            if active && !auto_send_speech_active {
                                speak_hud.surface.inject_window_active(true);
                                speak_hud.ui.invoke_focus_draft();
                                speak_hud.ui.set_editor_focused(true);
                            } else if !active {
                                speak_editor.cancel_ime_preedit(speak_hud);
                            }
                        }
                        OverlayTextEvent::EditorPointerDown => {}
                        OverlayTextEvent::KeyDown { vk, ctrl_down } => {
                            if !auto_send_speech_active {
                                if let Some(key) = map_vk_to_slint_key(vk, ctrl_down) {
                                    speak_hud.surface.inject_key_pressed(key);
                                    if is_nav_or_edit_vk(vk, ctrl_down) {
                                        speak_editor.detach_voice_anchor();
                                    }
                                }
                            }
                        }
                        OverlayTextEvent::KeyUp { vk, ctrl_down } => {
                            if !auto_send_speech_active {
                                if let Some(key) = map_vk_to_slint_key(vk, ctrl_down) {
                                    speak_hud.surface.inject_key_released(key);
                                }
                            }
                        }
                        OverlayTextEvent::NewlineRequested => {
                            if !auto_send_speech_active {
                                speak_editor.detach_voice_anchor();
                                let nl = SharedString::from("\n");
                                speak_hud.surface.inject_key_pressed(nl.clone());
                                speak_hud.surface.inject_key_released(nl);
                                if !speak_hud.ui.get_draft_text().is_empty() {
                                    auto_uncheck_for_typing(&speak_hud.ui);
                                }
                            }
                        }
                        OverlayTextEvent::CharInput(ch) => {
                            if !auto_send_speech_active {
                                speak_editor.detach_voice_anchor();
                                let s = SharedString::from(ch.to_string());
                                speak_hud.surface.inject_key_pressed(s.clone());
                                speak_hud.surface.inject_key_released(s);
                                if !speak_hud.ui.get_draft_text().is_empty() {
                                    auto_uncheck_for_typing(&speak_hud.ui);
                                }
                            }
                        }
                        OverlayTextEvent::ImeStart => {
                            if !auto_send_speech_active {
                                auto_uncheck_for_typing(&speak_hud.ui);
                                speak_editor.on_ime_start();
                            }
                        }
                        OverlayTextEvent::ImePreedit(preedit) => {
                            if !auto_send_speech_active {
                                if !preedit.is_empty() {
                                    auto_uncheck_for_typing(&speak_hud.ui);
                                }
                                speak_editor.on_ime_preedit(speak_hud, &preedit);
                            }
                        }
                        OverlayTextEvent::ImeCommit(committed) => {
                            if !auto_send_speech_active {
                                if !committed.is_empty() {
                                    auto_uncheck_for_typing(&speak_hud.ui);
                                }
                                let hint =
                                    speak_editor.on_ime_commit(speak_hud, &committed, max_chars);
                                dispatch_draft_sync(hint);
                            }
                        }
                        OverlayTextEvent::ImeEnd => {
                            if !auto_send_speech_active {
                                let hint = speak_editor.on_ime_end(speak_hud, max_chars);
                                dispatch_draft_sync(hint);
                            }
                        }
                        OverlayTextEvent::EscapeRequested => {
                            vr_keyboard_open = false;
                        }
                        OverlayTextEvent::SubmitRequested => {
                            if !cur_auto_send_eff.get() && !speak_editor.is_ime_composing() {
                                submit_manual_draft = true;
                            }
                        }
                    }
                }
            }

            if speak_draft_edited.replace(false) && !auto_send_speech_active {
                if !speak_hud.ui.get_draft_text().is_empty() {
                    auto_uncheck_for_typing(&speak_hud.ui);
                }
                if !cur_auto_send_eff.get() {
                    let hint = speak_editor.on_user_edited(speak_hud, max_chars);
                    dispatch_draft_sync(hint);
                }
                scene_dirty = true;
            }

            if submit_manual_draft {
                if cur_auto_send_eff.get() {
                    let text = speak_hud.ui.get_preview_text().to_string();
                    if !text.trim().is_empty() {
                        let _ = cmd_tx.send(SpeakCommand::SendText(text));
                        if let Some(ime) = vr_ime.as_mut() {
                            ime.cancel_composition();
                        }
                        speak_editor.clear_all(speak_hud);
                    }
                } else {
                    let clean = speak_editor.clean_draft_text(speak_hud);
                    if !clean.trim().is_empty() {
                        let _ = cmd_tx.send(SpeakCommand::SendManualDraft(clean));
                        if let Some(ime) = vr_ime.as_mut() {
                            ime.cancel_composition();
                        }
                        speak_editor.clear_all(speak_hud);
                        if vr_keyboard_open {
                            speak_hud.surface.inject_window_active(true);
                            speak_hud.ui.invoke_focus_draft();
                            speak_hud.ui.set_editor_focused(true);
                        }
                    }
                }
                scene_dirty = true;
            } else if clear_manual_draft {
                let _ = cmd_tx.send(SpeakCommand::Clear);
                if let Some(ime) = vr_ime.as_mut() {
                    ime.cancel_composition();
                }
                speak_editor.clear_all(speak_hud);
                if vr_keyboard_open && !auto_send_speech_active {
                    speak_hud.surface.inject_window_active(true);
                    speak_hud.ui.invoke_focus_draft();
                    speak_hud.ui.set_editor_focused(true);
                }
                scene_dirty = true;
            }
        }

        // Re-render Slint surfaces if dirty
        if speak_hud.surface.render_if_needed().is_some() {
            scene_dirty = true;
        }
        if translate_hud.surface.render_if_needed().is_some() {
            scene_dirty = true;
        }
        if chatbox_preview.surface.render_if_needed().is_some() {
            scene_dirty = true;
        }

        // Visibility may have just changed inside a Slint close-button callback
        let speak_now = *speak_visible.borrow();
        let translate_now = *translate_visible.borrow();
        if speak_now != cur_speak || translate_now != cur_translate {
            speak_ctrl.set_listening(speak_now, speak_hud);
            desktop_settings.sync_pose_view(&config.borrow(), speak_now, translate_now);
            scene_dirty = true;
        }

        if scene_dirty {
            scene_dirty = false;
            let (speak_opacity, translate_opacity) = {
                let cfg = config.borrow();
                (cfg.windows.speak.opacity, cfg.windows.translate.opacity)
            };
            let cursor_for_render = if inter.forward_to_slint {
                hit.as_ref()
            } else {
                None
            };
            compositor.render_scene(
                speak_now.then_some((&speak_display_pose, &speak_hud.surface, speak_opacity)),
                translate_now.then_some((
                    &*cur_translate_pose,
                    &translate_hud.surface,
                    translate_opacity,
                )),
                cursor_for_render,
            );
            let cb_x = compositor.width() as i32 - chatbox_preview.surface.width() as i32 - 20;
            let cb_y = compositor.height() as i32 - chatbox_preview.surface.height() as i32 - 20;
            compositor.blit_screen_overlay(&chatbox_preview.surface, cb_x, cb_y);
            window.present_bgra(
                compositor.width(),
                compositor.height(),
                compositor.frame_bgra(),
            );
        }

        let should_save = config_dirty_since
            .borrow()
            .map_or(false, |t| t.elapsed() >= CONFIG_SAVE_DEBOUNCE);
        if should_save {
            *config_dirty_since.borrow_mut() = None;
            if let Err(err) = config.borrow().save(config_path) {
                warn!(%err, "Failed to persist config.json");
            } else {
                info!(path = %config_path.display(), "Saved updated HUD layout to config.json");
            }
        }

        thread::sleep(Duration::from_millis(16));
    }

    if config_dirty_since.borrow().is_some() {
        if let Err(err) = config.borrow().save(config_path) {
            warn!(%err, "Failed to flush config.json on shutdown");
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use vrc_render::{ModelRc, VecModel, VrcSlintPlatform};

    #[test]
    fn desktop_compositor_projects_and_blits_both_huds() {
        let _ = VrcSlintPlatform::install();

        let cfg = AppConfig::default();
        let speak_pose = speak_pose_from_cfg(&cfg);
        let translate_pose = translate_pose_from_cfg(&cfg);

        let mut speak = SpeakHudHost::new(840, 350).expect("SpeakHudHost");
        let mut translate = TranslateHudHost::new(960, 534).expect("TranslateHudHost");
        speak.ui.set_preview_text("桌面预览测试".into());
        translate.ui.set_items(ModelRc::from(Rc::new(VecModel::from(vec![
            SubtitleItem {
                speaker_id: "S1".into(),
                speaker_color: Color::from_rgb_u8(56, 189, 248),
                source_lang: "ja".into(),
                original_text: "こんばんは！".into(),
                translated_text: "晚上好！".into(),
                is_final: true,
            },
        ]))));
        let _ = speak.surface.render_if_needed();
        let _ = translate.surface.render_if_needed();

        let mut comp = DesktopCompositor::new(1280, 720);
        comp.render_scene(None, None, None);
        let backdrop_only = comp.frame_bgra().to_vec();

        // Center of Translate HUD should project inside the viewport and raycast back cleanly.
        let t_center = Vec3::new(
            translate_pose.offset_x,
            translate_pose.offset_y,
            translate_pose.offset_z,
        );
        let (px, py) = comp
            .project_point(t_center)
            .expect("translate HUD center should project into viewport");
        assert!(px > 0.0 && px < 1280.0 && py > 0.0 && py < 720.0);

        let ray = comp.camera_ray(px, py).normalize();
        let hit = pick_closest_hud(
            ray,
            true,
            true,
            &speak_pose,
            &translate_pose,
            (840, 350),
            (960, 534),
        )
        .expect("camera ray through projected center must hit translate HUD");
        assert_eq!(hit.hud, HudKind::Translate);
        assert!((hit.u - 0.5).abs() < 0.02);
        assert!((hit.v - 0.5).abs() < 0.02);

        comp.render_scene(
            Some((&speak_pose, &speak.surface, 0.78)),
            Some((&translate_pose, &translate.surface, 0.72)),
            Some(&hit),
        );
        let changed = backdrop_only
            .chunks_exact(4)
            .zip(comp.frame_bgra().chunks_exact(4))
            .filter(|(a, b)| a != b)
            .count();
        assert!(
            changed > 10_000,
            "expected both HUD quads to composite visibly onto viewport (changed={changed})"
        );
    }
}
