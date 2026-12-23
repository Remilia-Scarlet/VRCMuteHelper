use glam::{Mat4, Vec3};
use vrc_core::{HudKind, WindowPose};

use crate::math::{
    clamp_pose, matrix34_to_mat4, pose_to_hmd_matrix34, MAX_ASPECT_RATIO, MAX_WIDTH_METERS,
    MIN_ASPECT_RATIO, MIN_WIDTH_METERS,
};
use crate::{Hand, InputFrame, IntersectionHit};

/// Outer horizontal border thickness (in normalized UV) treated as a resize hotzone.
pub const RESIZE_BORDER_U: f32 = 0.025;
/// Outer vertical border thickness (in normalized UV) treated as a resize hotzone.
pub const RESIZE_BORDER_V: f32 = 0.035;
/// Top region (in OpenVR V coordinates where V=1 is top) treated as the drag header bar.
pub const DRAG_BAR_MIN_V: f32 = 0.84;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EdgeMask {
    pub left: bool,
    pub right: bool,
    pub top: bool,
    pub bottom: bool,
}

impl EdgeMask {
    pub fn any(self) -> bool {
        self.left || self.right || self.top || self.bottom
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitZone {
    Resize(EdgeMask),
    DragBar,
    Content,
}

/// Classify a normalized OpenVR `(u, v)` hit (`u` left->right, `v` bottom->top).
pub fn classify_hit_zone(u: f32, v: f32) -> HitZone {
    let edges = EdgeMask {
        left: u <= RESIZE_BORDER_U,
        right: u >= 1.0 - RESIZE_BORDER_U,
        top: v >= 1.0 - RESIZE_BORDER_V,
        bottom: v <= RESIZE_BORDER_V,
    };
    if edges.any() {
        HitZone::Resize(edges)
    } else if v >= DRAG_BAR_MIN_V {
        HitZone::DragBar
    } else {
        HitZone::Content
    }
}

#[derive(Debug, Clone)]
enum InteractionMode {
    Idle,
    Moving {
        hud: HudKind,
        hand: Hand,
        grab_distance: f32,
        grab_offset_hmd: Vec3,
        current_pose: WindowPose,
    },
    Resizing {
        hud: HudKind,
        hand: Hand,
        edges: EdgeMask,
        start_pose: WindowPose,
        plane_origin: Vec3,
        plane_right: Vec3,
        plane_up: Vec3,
        plane_normal: Vec3,
        start_local_x: f32,
        start_local_y: f32,
        current_pose: WindowPose,
    },
}

/// Per-frame output from [`InteractionController::update`].
#[derive(Debug, Default)]
pub struct InteractionOutput {
    /// Live pose update while moving or resizing (apply to OpenVR overlay immediately).
    pub pose_update: Option<(HudKind, WindowPose)>,
    /// Final pose emitted once when `UiDrag` is released (persist to `config.json`).
    pub committed_pose: Option<(HudKind, WindowPose)>,
    /// HUD that should show a highlighted resize border (hovering border or actively resizing).
    pub resize_highlight: Option<HudKind>,
    /// Whether pointer hover/click events should be forwarded to Slint this frame.
    pub forward_to_slint: bool,
}

/// Three-state VR HUD interaction controller: `Idle` (Hover/Click), `Moving`, and `Resizing`.
pub struct InteractionController {
    mode: InteractionMode,
}

impl InteractionController {
    pub fn new() -> Self {
        Self {
            mode: InteractionMode::Idle,
        }
    }

    pub fn is_dragging(&self) -> bool {
        !matches!(self.mode, InteractionMode::Idle)
    }

    /// Begin dragging a HUD window after Slint reports that a `UiClick` press landed on
    /// non-interactive background / empty space (unified click + drag interaction).
    pub fn begin_move(
        &mut self,
        hit: &IntersectionHit,
        anchor: Option<Mat4>,
        current_pose: WindowPose,
        locked: bool,
    ) -> bool {
        if locked || !matches!(self.mode, InteractionMode::Idle) {
            return false;
        }
        let Some(anchor) = anchor else {
            return false;
        };
        let anchor_inv = anchor.inverse();
        let hit_in_anchor = anchor_inv.transform_point3(hit.world_point);
        let hud_offset = Vec3::new(
            current_pose.offset_x,
            current_pose.offset_y,
            current_pose.offset_z,
        );
        let grab_offset_hmd = hit_in_anchor - hud_offset;

        self.mode = InteractionMode::Moving {
            hud: hit.hud,
            hand: hit.hand,
            grab_distance: hit.distance.clamp(0.25, 2.5),
            grab_offset_hmd,
            current_pose,
        };
        true
    }

    /// Advance the interaction state machine by one frame (Speak + Translate).
    #[allow(clippy::too_many_arguments)]
    pub fn update(
        &mut self,
        input: &InputFrame,
        hit: Option<&IntersectionHit>,
        hmd_world: Option<Mat4>,
        speak_anchor: Option<Mat4>,
        translate_anchor: Option<Mat4>,
        speak_pose: WindowPose,
        translate_pose: WindowPose,
        speak_locked: bool,
        translate_locked: bool,
    ) -> InteractionOutput {
        self.update_with_settings(
            input,
            hit,
            hmd_world,
            speak_anchor,
            translate_anchor,
            None,
            speak_pose,
            translate_pose,
            None,
            speak_locked,
            translate_locked,
        )
    }

    /// Advance the interaction state machine by one frame, including the optional in-VR Settings panel.
    ///
    /// `speak_anchor`, `translate_anchor`, and `settings_anchor` specify each HUD's reference frame
    /// in world space (`hmd_world` in HMD-relative mode, or the captured world anchor in World-fixed mode).
    #[allow(clippy::too_many_arguments)]
    pub fn update_with_settings(
        &mut self,
        input: &InputFrame,
        hit: Option<&IntersectionHit>,
        hmd_world: Option<Mat4>,
        speak_anchor: Option<Mat4>,
        translate_anchor: Option<Mat4>,
        settings_anchor: Option<Mat4>,
        speak_pose: WindowPose,
        translate_pose: WindowPose,
        settings_pose: Option<WindowPose>,
        speak_locked: bool,
        translate_locked: bool,
    ) -> InteractionOutput {
        let mut out = InteractionOutput {
            forward_to_slint: true,
            ..Default::default()
        };

        let pose_for = |hud: HudKind| match hud {
            HudKind::Speak => speak_pose,
            HudKind::Translate => translate_pose,
            HudKind::Settings => settings_pose.unwrap_or(speak_pose),
        };
        let locked_for = |hud: HudKind| match hud {
            HudKind::Speak => speak_locked,
            HudKind::Translate => translate_locked,
            HudKind::Settings => false,
        };
        let anchor_for = |hud: HudKind| match hud {
            HudKind::Speak => speak_anchor,
            HudKind::Translate => translate_anchor,
            HudKind::Settings => settings_anchor,
        };

        match &mut self.mode {
            InteractionMode::Idle => {
                let Some(hit) = hit else {
                    return out;
                };

                let locked = locked_for(hit.hud);
                let zone = classify_hit_zone(hit.u, hit.v);

                if !locked && matches!(zone, HitZone::Resize(_)) {
                    out.resize_highlight = Some(hit.hud);
                }

                let hand_state = match hit.hand {
                    Hand::Left => input.left,
                    Hand::Right => input.right,
                };

                if !locked
                    && hand_state.ui_click_changed
                    && hand_state.ui_click
                    && hand_state.pose_valid
                {
                    if let HitZone::Resize(edges) = zone {
                        let Some(anchor) = anchor_for(hit.hud) else {
                            return out;
                        };
                        let current = pose_for(hit.hud);
                        let hud_local = matrix34_to_mat4(&pose_to_hmd_matrix34(&current));
                        let hud_world = anchor * hud_local;
                        let plane_origin = hud_world.transform_point3(Vec3::ZERO);
                        let plane_right = hud_world.transform_vector3(Vec3::X).normalize_or_zero();
                        let plane_up = hud_world.transform_vector3(Vec3::Y).normalize_or_zero();
                        let plane_normal = hud_world.transform_vector3(Vec3::Z).normalize_or_zero();

                        let rel = hit.world_point - plane_origin;
                        let start_local_x = rel.dot(plane_right);
                        let start_local_y = rel.dot(plane_up);

                        self.mode = InteractionMode::Resizing {
                            hud: hit.hud,
                            hand: hit.hand,
                            edges,
                            start_pose: current,
                            plane_origin,
                            plane_right,
                            plane_up,
                            plane_normal,
                            start_local_x,
                            start_local_y,
                            current_pose: current,
                        };
                        out.resize_highlight = Some(hit.hud);
                        out.forward_to_slint = false;
                    }
                }
            }

            InteractionMode::Moving {
                hud,
                hand,
                grab_distance,
                grab_offset_hmd,
                current_pose,
            } => {
                out.forward_to_slint = false;
                let hand_state = match *hand {
                    Hand::Left => input.left,
                    Hand::Right => input.right,
                };

                if !hand_state.ui_click {
                    let committed = (*hud, *current_pose);
                    self.mode = InteractionMode::Idle;
                    out.committed_pose = Some(committed);
                    return out;
                }

                if hand_state.pose_valid {
                    if let Some(anchor) = anchor_for(*hud) {
                        let anchor_inv = anchor.inverse();
                        let target_world = hand_state.origin + hand_state.forward * (*grab_distance);
                        let target_anchor = anchor_inv.transform_point3(target_world);
                        let new_offset = target_anchor - *grab_offset_hmd;

                        // Gently orient HUD toward the user's current HMD origin (in anchor space).
                        let eye_in_anchor = hmd_world
                            .map(|hmd| anchor_inv.transform_point3(hmd.transform_point3(Vec3::ZERO)))
                            .unwrap_or(Vec3::ZERO);
                        let to_eye = eye_in_anchor - new_offset;
                        let yaw_deg = to_eye.x.atan2(to_eye.z.max(0.05)).to_degrees().clamp(-60.0, 60.0);
                        let horiz = (to_eye.x * to_eye.x + to_eye.z * to_eye.z).sqrt().max(0.05);
                        let pitch_deg = (-to_eye.y).atan2(horiz).to_degrees().clamp(-35.0, 35.0);

                        // Preserve `width_meters` and `aspect_ratio` verbatim during pure move so
                        // expanded HUD layouts (e.g. VR keyboard drawer with aspect_ratio < 1.0)
                        // are never inadvertently clamped/reshaped while dragging.
                        let next = WindowPose {
                            offset_x: new_offset.x.clamp(-1.5, 1.5),
                            offset_y: new_offset.y.clamp(-1.0, 1.0),
                            offset_z: new_offset.z.clamp(-2.5, -0.25),
                            pitch_deg,
                            yaw_deg,
                            ..*current_pose
                        };
                        *current_pose = next;
                        out.pose_update = Some((*hud, next));
                    }
                }
            }

            InteractionMode::Resizing {
                hud,
                hand,
                edges,
                start_pose,
                plane_origin,
                plane_right,
                plane_up,
                plane_normal,
                start_local_x,
                start_local_y,
                current_pose,
            } => {
                out.forward_to_slint = false;
                out.resize_highlight = Some(*hud);

                let hand_state = match *hand {
                    Hand::Left => input.left,
                    Hand::Right => input.right,
                };

                if !hand_state.ui_click {
                    let committed = (*hud, *current_pose);
                    self.mode = InteractionMode::Idle;
                    out.resize_highlight = None;
                    out.committed_pose = Some(committed);
                    return out;
                }

                if hand_state.pose_valid {
                    if let Some(hit_pt) = ray_plane_intersection(
                        hand_state.origin,
                        hand_state.forward,
                        *plane_origin,
                        *plane_normal,
                    ) {
                        let rel = hit_pt - *plane_origin;
                        let cur_x = rel.dot(*plane_right);
                        let cur_y = rel.dot(*plane_up);
                        let dx = cur_x - *start_local_x;
                        let dy = cur_y - *start_local_y;

                        let start_width = start_pose.width_meters;
                        let start_height = start_pose.width_meters / start_pose.aspect_ratio;
                        let has_horiz = edges.left || edges.right;
                        let has_vert = edges.top || edges.bottom;

                        let min_aspect = if *hud == HudKind::Speak {
                            0.45_f32.min(start_pose.aspect_ratio)
                        } else {
                            MIN_ASPECT_RATIO
                        };
                        let (new_width, new_aspect) = if *hud == HudKind::Settings {
                            // Keep Settings panel aspect ratio locked to its desktop/VR surface;
                            // dragging any edge or corner scales width uniformly.
                            let scale = if has_horiz && has_vert {
                                let signed_dx = if edges.right { dx } else { -dx };
                                let signed_dy = if edges.top { dy } else { -dy };
                                let sx = (start_width + signed_dx * 2.0) / start_width.max(0.05);
                                let sy = (start_height + signed_dy * 2.0) / start_height.max(0.05);
                                0.5 * (sx + sy)
                            } else if has_horiz {
                                let signed_dx = if edges.right { dx } else { -dx };
                                (start_width + signed_dx * 2.0) / start_width.max(0.05)
                            } else {
                                let signed_dy = if edges.top { dy } else { -dy };
                                (start_height + signed_dy * 2.0) / start_height.max(0.05)
                            };
                            let w = (start_width * scale).clamp(0.32, MAX_WIDTH_METERS);
                            (w, start_pose.aspect_ratio)
                        } else if has_horiz && has_vert {
                            // Corner drag: uniform scale keeping aspect ratio fixed.
                            let signed_dx = if edges.right { dx } else { -dx };
                            let signed_dy = if edges.top { dy } else { -dy };
                            let scale_x = (start_width + signed_dx * 2.0) / start_width.max(0.05);
                            let scale_y = (start_height + signed_dy * 2.0) / start_height.max(0.05);
                            let scale = 0.5 * (scale_x + scale_y);
                            let w = (start_width * scale).clamp(MIN_WIDTH_METERS, MAX_WIDTH_METERS);
                            (w, start_pose.aspect_ratio)
                        } else if has_horiz {
                            // Left/right edge drag: change width only, keep physical height constant.
                            let signed_dx = if edges.right { dx } else { -dx };
                            let desired_width = start_width + signed_dx * 2.0;
                            let min_w = MIN_WIDTH_METERS.max(start_height * min_aspect);
                            let max_w = MAX_WIDTH_METERS.min(start_height * MAX_ASPECT_RATIO);
                            let w = if min_w <= max_w {
                                desired_width.clamp(min_w, max_w)
                            } else {
                                desired_width.clamp(MIN_WIDTH_METERS, MAX_WIDTH_METERS)
                            };
                            (w, w / start_height.max(0.05))
                        } else {
                            // Top/bottom edge drag: change height only, keep physical width constant.
                            let signed_dy = if edges.top { dy } else { -dy };
                            let desired_height = start_height + signed_dy * 2.0;
                            let min_h = (start_width / MAX_ASPECT_RATIO).max(0.05);
                            let max_h = (start_width / min_aspect).max(min_h);
                            let h = desired_height.clamp(min_h, max_h);
                            (start_width, start_width / h)
                        };

                        let next = if *hud == HudKind::Speak {
                            WindowPose {
                                width_meters: new_width.clamp(MIN_WIDTH_METERS, MAX_WIDTH_METERS),
                                aspect_ratio: new_aspect.clamp(min_aspect, MAX_ASPECT_RATIO),
                                offset_z: start_pose.offset_z.clamp(-2.5, -0.25),
                                ..*start_pose
                            }
                        } else {
                            clamp_pose(WindowPose {
                                width_meters: new_width,
                                aspect_ratio: new_aspect,
                                ..*start_pose
                            })
                        };
                        *current_pose = next;
                        out.pose_update = Some((*hud, next));
                    }
                }
            }
        }

        out
    }
}

impl Default for InteractionController {
    fn default() -> Self {
        Self::new()
    }
}

fn ray_plane_intersection(
    ray_origin: Vec3,
    ray_dir: Vec3,
    plane_origin: Vec3,
    plane_normal: Vec3,
) -> Option<Vec3> {
    let denom = ray_dir.dot(plane_normal);
    if denom.abs() < 1e-5 {
        return None;
    }
    let t = (plane_origin - ray_origin).dot(plane_normal) / denom;
    if t <= 0.0 {
        return None;
    }
    Some(ray_origin + ray_dir * t)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HandInputState;

    #[test]
    fn remapped_v_math_matches_openvr_letterbox() {
        // Verify that for 960x400 (2.4:1), raw_v = 0.3333 maps to v = 0.10 (bottom buttons)
        let half_v = 0.5 * (400.0_f32 / 960.0_f32);
        let mapped = (0.333333 - (0.5 - half_v)) / (2.0 * half_v);
        assert!((mapped - 0.10).abs() < 1e-3);
    }

    fn sample_pose() -> WindowPose {
        WindowPose {
            offset_x: 0.0,
            offset_y: 0.0,
            offset_z: -1.0,
            pitch_deg: 0.0,
            yaw_deg: 0.0,
            width_meters: 0.40,
            aspect_ratio: 2.0,
        }
    }

    #[test]
    fn classify_hit_zones_accurately() {
        assert_eq!(
            classify_hit_zone(0.02, 0.5),
            HitZone::Resize(EdgeMask {
                left: true,
                right: false,
                top: false,
                bottom: false,
            })
        );
        assert_eq!(
            classify_hit_zone(0.98, 0.98),
            HitZone::Resize(EdgeMask {
                left: false,
                right: true,
                top: true,
                bottom: false,
            })
        );
        assert_eq!(classify_hit_zone(0.5, 0.90), HitZone::DragBar);
        assert_eq!(classify_hit_zone(0.5, 0.50), HitZone::Content);
    }

    #[test]
    fn drag_move_updates_pose_and_commits_on_release() {
        let mut ctrl = InteractionController::new();
        let pose = sample_pose();
        let hmd = Mat4::IDENTITY;

        let mut input = InputFrame::default();
        input.right = HandInputState {
            ui_click: true,
            ui_click_changed: true,
            pose_valid: true,
            origin: Vec3::ZERO,
            forward: Vec3::NEG_Z,
            ..Default::default()
        };
        let hit = IntersectionHit {
            hud: HudKind::Speak,
            hand: Hand::Right,
            u: 0.5,
            v: 0.5,
            distance: 1.0,
            world_point: Vec3::new(0.0, 0.0, -1.0),
            world_normal: Vec3::Z,
        };

        // Clicking non-edge interior forwards to Slint; Slint reports empty background via begin_move.
        let out1 = ctrl.update(&input, Some(&hit), Some(hmd), Some(hmd), Some(hmd), pose, pose, false, false);
        assert!(out1.forward_to_slint);
        assert!(ctrl.begin_move(&hit, Some(hmd), pose, false));
        assert!(ctrl.is_dragging());

        // Move hand ray to the right while holding ui_click
        input.right.ui_click_changed = false;
        input.right.forward = Vec3::new(0.2, 0.0, -1.0).normalize();
        let out2 = ctrl.update(&input, Some(&hit), Some(hmd), Some(hmd), Some(hmd), pose, pose, false, false);
        assert!(!out2.forward_to_slint);
        let (_, moved) = out2.pose_update.expect("expected live pose update");
        assert!(moved.offset_x > 0.15);

        // Release ui_click
        input.right.ui_click = false;
        input.right.ui_click_changed = true;
        let out3 = ctrl.update(&input, None, Some(hmd), Some(hmd), Some(hmd), moved, pose, false, false);
        let (hud, committed) = out3.committed_pose.expect("expected committed pose");
        assert_eq!(hud, HudKind::Speak);
        assert_eq!(committed.offset_x, moved.offset_x);
        assert!(!ctrl.is_dragging());
    }

    #[test]
    fn edge_resize_grows_width_and_commits() {
        let mut ctrl = InteractionController::new();
        let pose = sample_pose();
        let hmd = Mat4::IDENTITY;

        let mut input = InputFrame::default();
        input.right = HandInputState {
            ui_click: true,
            ui_click_changed: true,
            pose_valid: true,
            origin: Vec3::ZERO,
            forward: Vec3::new(0.2, 0.0, -1.0).normalize(),
            ..Default::default()
        };
        let hit = IntersectionHit {
            hud: HudKind::Speak,
            hand: Hand::Right,
            u: 0.98,
            v: 0.5,
            distance: 1.0,
            world_point: Vec3::new(0.2, 0.0, -1.0),
            world_normal: Vec3::Z,
        };

        let out1 = ctrl.update(&input, Some(&hit), Some(hmd), Some(hmd), Some(hmd), pose, pose, false, false);
        assert_eq!(out1.resize_highlight, Some(HudKind::Speak));
        assert!(!out1.forward_to_slint);

        // Drag right edge further right by +0.1m -> width grows by +0.2m (0.40 -> 0.60),
        // physical height stays constant at 0.20m -> aspect_ratio grows from 2.0 to 3.0.
        input.right.ui_click_changed = false;
        input.right.forward = Vec3::new(0.3, 0.0, -1.0).normalize();
        let out2 = ctrl.update(&input, None, Some(hmd), Some(hmd), Some(hmd), pose, pose, false, false);
        let (_, resized) = out2.pose_update.expect("expected resize update");
        assert!((resized.width_meters - 0.60).abs() < 0.01);
        assert!((resized.aspect_ratio - 3.0).abs() < 0.05);
        assert!(((resized.width_meters / resized.aspect_ratio) - 0.20).abs() < 0.005);

        // Drag right edge inward by -0.05m from start -> width narrows to 0.30m, height stays 0.20m.
        input.right.forward = Vec3::new(0.15, 0.0, -1.0).normalize();
        let out_narrow = ctrl.update(&input, None, Some(hmd), Some(hmd), Some(hmd), resized, pose, false, false);
        let (_, narrowed) = out_narrow.pose_update.expect("expected narrow update");
        assert!((narrowed.width_meters - 0.30).abs() < 0.01);
        assert!((narrowed.aspect_ratio - 1.5).abs() < 0.05);
        assert!(((narrowed.width_meters / narrowed.aspect_ratio) - 0.20).abs() < 0.005);

        input.right.ui_click = false;
        input.right.ui_click_changed = true;
        let out3 = ctrl.update(&input, None, Some(hmd), Some(hmd), Some(hmd), narrowed, pose, false, false);
        assert!(out3.committed_pose.is_some());
        assert_eq!(out3.resize_highlight, None);
    }

    #[test]
    fn top_edge_resize_changes_height_only() {
        let mut ctrl = InteractionController::new();
        let pose = sample_pose(); // 0.40m x 0.20m (aspect 2.0)
        let hmd = Mat4::IDENTITY;

        let mut input = InputFrame::default();
        input.right = HandInputState {
            ui_click: true,
            ui_click_changed: true,
            pose_valid: true,
            origin: Vec3::ZERO,
            forward: Vec3::new(0.0, 0.10, -1.0).normalize(),
            ..Default::default()
        };
        let hit = IntersectionHit {
            hud: HudKind::Speak,
            hand: Hand::Right,
            u: 0.5,
            v: 0.98,
            distance: 1.0,
            world_point: Vec3::new(0.0, 0.10, -1.0),
            world_normal: Vec3::Z,
        };

        let _ = ctrl.update(&input, Some(&hit), Some(hmd), Some(hmd), Some(hmd), pose, pose, false, false);
        // Drag top edge upward by +0.05m -> height grows from 0.20m to 0.30m, width stays 0.40m.
        input.right.ui_click_changed = false;
        input.right.forward = Vec3::new(0.0, 0.15, -1.0).normalize();
        let out = ctrl.update(&input, None, Some(hmd), Some(hmd), Some(hmd), pose, pose, false, false);
        let (_, resized) = out.pose_update.expect("expected vertical resize update");
        assert!((resized.width_meters - 0.40).abs() < 0.005);
        assert!(((resized.width_meters / resized.aspect_ratio) - 0.30).abs() < 0.01);
    }

    #[test]
    fn corner_resize_scales_uniformly() {
        let mut ctrl = InteractionController::new();
        let pose = sample_pose(); // 0.40m x 0.20m (aspect 2.0)
        let hmd = Mat4::IDENTITY;

        let mut input = InputFrame::default();
        input.right = HandInputState {
            ui_click: true,
            ui_click_changed: true,
            pose_valid: true,
            origin: Vec3::ZERO,
            forward: Vec3::new(0.20, 0.10, -1.0).normalize(),
            ..Default::default()
        };
        let hit = IntersectionHit {
            hud: HudKind::Speak,
            hand: Hand::Right,
            u: 0.98,
            v: 0.98,
            distance: 1.0,
            world_point: Vec3::new(0.20, 0.10, -1.0),
            world_normal: Vec3::Z,
        };

        let _ = ctrl.update(&input, Some(&hit), Some(hmd), Some(hmd), Some(hmd), pose, pose, false, false);
        // Drag top-right corner outward to 1.5x (0.30, 0.15) -> width 0.60m, aspect stays 2.0.
        input.right.ui_click_changed = false;
        input.right.forward = Vec3::new(0.30, 0.15, -1.0).normalize();
        let out = ctrl.update(&input, None, Some(hmd), Some(hmd), Some(hmd), pose, pose, false, false);
        let (_, resized) = out.pose_update.expect("expected corner resize update");
        assert!((resized.width_meters - 0.60).abs() < 0.01);
        assert!((resized.aspect_ratio - 2.0).abs() < 0.01);
    }

    #[test]
    fn locked_hud_ignores_drag_and_resize() {
        let mut ctrl = InteractionController::new();
        let pose = sample_pose();
        let mut input = InputFrame::default();
        input.right = HandInputState {
            ui_click: true,
            ui_click_changed: true,
            pose_valid: true,
            origin: Vec3::ZERO,
            forward: Vec3::NEG_Z,
            ..Default::default()
        };
        let hit = IntersectionHit {
            hud: HudKind::Speak,
            hand: Hand::Right,
            u: 0.98,
            v: 0.5,
            distance: 1.0,
            world_point: Vec3::new(0.2, 0.0, -1.0),
            world_normal: Vec3::Z,
        };

        let out = ctrl.update(
            &input,
            Some(&hit),
            Some(Mat4::IDENTITY),
            Some(Mat4::IDENTITY),
            Some(Mat4::IDENTITY),
            pose,
            pose,
            true,
            false,
        );
        assert!(out.forward_to_slint);
        assert_eq!(out.resize_highlight, None);
        assert!(!ctrl.is_dragging());
        assert!(!ctrl.begin_move(&hit, Some(Mat4::IDENTITY), pose, true));
    }

    #[test]
    fn world_anchored_drag_stays_stable_when_hmd_turns() {
        let mut ctrl = InteractionController::new();
        let pose = sample_pose();
        let world_anchor = Mat4::IDENTITY;
        // Player turned head 45 deg left, while the panel remains anchored at world_anchor.
        let turned_hmd = Mat4::from_rotation_y(45.0_f32.to_radians());

        let mut input = InputFrame::default();
        input.right = HandInputState {
            ui_click: true,
            ui_click_changed: false,
            pose_valid: true,
            origin: Vec3::ZERO,
            forward: Vec3::NEG_Z,
            ..Default::default()
        };
        let hit = IntersectionHit {
            hud: HudKind::Speak,
            hand: Hand::Right,
            u: 0.5,
            v: 0.9,
            distance: 1.0,
            world_point: Vec3::new(0.0, 0.0, -1.0),
            world_normal: Vec3::Z,
        };

        assert!(ctrl.begin_move(&hit, Some(world_anchor), pose, false));
        // Keeping hand pointing straight down -Z should keep offset_x near 0 despite HMD yaw.
        let out = ctrl.update(
            &input,
            None,
            Some(turned_hmd),
            Some(world_anchor),
            Some(world_anchor),
            pose,
            pose,
            false,
            false,
        );
        let (_, moved) = out.pose_update.expect("expected live pose update");
        assert!(moved.offset_x.abs() < 1e-4);
        assert!((moved.offset_z + 1.0).abs() < 1e-4);
    }

    #[test]
    fn moving_expanded_speak_hud_preserves_sub_unit_aspect_ratio() {
        let mut ctrl = InteractionController::new();
        let expanded_pose = WindowPose {
            offset_x: 0.0,
            offset_y: -0.1,
            offset_z: -1.0,
            pitch_deg: 0.0,
            yaw_deg: 0.0,
            width_meters: 0.28,
            aspect_ratio: 0.90, // tall expanded Speak + VR keyboard drawer
        };
        let hmd = Mat4::IDENTITY;
        let mut input = InputFrame::default();
        input.right = HandInputState {
            ui_click: true,
            ui_click_changed: false,
            pose_valid: true,
            origin: Vec3::ZERO,
            forward: Vec3::new(0.15, 0.0, -1.0).normalize(),
            ..Default::default()
        };
        let hit = IntersectionHit {
            hud: HudKind::Speak,
            hand: Hand::Right,
            u: 0.5,
            v: 0.9,
            distance: 1.0,
            world_point: Vec3::new(0.0, -0.1, -1.0),
            world_normal: Vec3::Z,
        };
        assert!(ctrl.begin_move(&hit, Some(hmd), expanded_pose, false));
        let out = ctrl.update(
            &input,
            None,
            Some(hmd),
            Some(hmd),
            Some(hmd),
            expanded_pose,
            expanded_pose,
            false,
            false,
        );
        let (_, moved) = out.pose_update.expect("expected live move update");
        assert!((moved.aspect_ratio - 0.90).abs() < 1e-5);
        assert!((moved.width_meters - 0.28).abs() < 1e-5);
    }
}
