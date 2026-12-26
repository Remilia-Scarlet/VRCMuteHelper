//! Pure-CPU bilinear perspective compositor projecting offscreen HUD surfaces into a 3D preview frame.

use glam::{Mat4, Vec3};
use vrc_core::{HudKind, WindowPose};
use vrc_openvr::math::{intersect_hud_quad, matrix34_to_mat4, pose_to_hmd_matrix34};
use vrc_openvr::{Hand, IntersectionHit};
use vrc_render::OffscreenSurface;

/// Vertical field of view (degrees) for the simulated HMD camera.
/// At 16:9 (1280x720), 58 deg vertical FOV yields ~90 deg horizontal FOV, matching typical VR HMDs.
const PREVIEW_FOV_Y_DEG: f32 = 58.0;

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
                self.frame_bgra[di] =
                    (sb + self.frame_bgra[di] as f32 * inv_a).clamp(0.0, 255.0) as u8;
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
pub(super) fn pick_closest_hud(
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{speak_pose_from_cfg, translate_pose_from_cfg};
    use std::rc::Rc;
    use vrc_core::AppConfig;
    use vrc_render::{
        Color, ModelRc, SpeakHudHost, SubtitleItem, TranslateHudHost, VecModel, VrcSlintPlatform,
    };

    #[test]
    fn desktop_compositor_projects_and_blits_both_huds() {
        let _ = VrcSlintPlatform::install();

        let cfg = AppConfig::default();
        let speak_pose = speak_pose_from_cfg(&cfg);
        let translate_pose = translate_pose_from_cfg(&cfg);

        let mut speak = SpeakHudHost::new(840, 350).expect("SpeakHudHost");
        let mut translate = TranslateHudHost::new(960, 534).expect("TranslateHudHost");
        speak.ui.set_preview_text("桌面预览测试".into());
        translate
            .ui
            .set_items(ModelRc::from(Rc::new(VecModel::from(vec![SubtitleItem {
                speaker_id: "S1".into(),
                speaker_color: Color::from_rgb_u8(56, 189, 248),
                source_lang: "ja".into(),
                original_text: "こんばんは！".into(),
                translated_text: "晚上好！".into(),
                is_final: true,
            }]))));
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
