//! Three-state VR HUD interaction controller (`Idle`, `Moving`, `Resizing`) and hit-zone classifier.
//!
//! Coordinates unified single-button (`UiClick`) pointer interaction across Speak, Translate,
//! and Settings overlays: border hits resize (preserving aspect on corners and on Settings),
//! empty-surface hits move at fixed distance, and control hits forward cleanly to Slint.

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

/// Bitmask of HUD quad edges currently hit or actively being resized.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EdgeMask {
    pub left: bool,
    pub right: bool,
    pub top: bool,
    pub bottom: bool,
}

impl EdgeMask {
    /// Returns `true` if at least one border edge is set.
    pub fn any(self) -> bool {
        self.left || self.right || self.top || self.bottom
    }
}

/// Functional region of a HUD panel corresponding to a normalized `(u, v)` ray hit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitZone {
    /// Outer border or corner hotzone initiating resize.
    Resize(EdgeMask),
    /// Upper header strip reserved for dragging.
    DragBar,
    /// Interior UI area forwarded to Slint controls.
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
        start_local: Vec3,
        current_pose: WindowPose,
    },
}

/// Per-frame output from [`InteractionController::update`].
#[derive(Debug, Default)]
pub struct InteractionOutput {
    /// Live pose update while moving or resizing (apply to OpenVR overlay immediately).
    pub pose_update: Option<(HudKind, WindowPose)>,
    /// Final pose emitted once when `UiClick` is released (persist to `config.json`).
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
    /// Create a new controller starting in the `Idle` state.
    pub fn new() -> Self {
        Self {
            mode: InteractionMode::Idle,
        }
    }

    /// Returns `true` while a HUD is actively being moved or resized.
    pub fn is_dragging(&self) -> bool {
        !matches!(self.mode, InteractionMode::Idle)
    }

    /// Abort any active drag or resize without committing a stale pose (e.g. when re-centering
    /// or changing anchor mode while a button is held).
    pub fn cancel_all(&mut self) {
        self.mode = InteractionMode::Idle;
    }

    /// Abort an active drag or resize only if it targets `target` (e.g. when hiding or resetting
    /// a single HUD while it is being dragged).
    pub fn cancel_hud(&mut self, target: HudKind) {
        let matches_target = match &self.mode {
            InteractionMode::Idle => false,
            InteractionMode::Moving { hud, .. } | InteractionMode::Resizing { hud, .. } => {
                *hud == target
            }
        };
        if matches_target {
            self.mode = InteractionMode::Idle;
        }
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

        // Retain the exact ray intersection distance so the grabbed point matches `hit.world_point`
        // on the very next frame even when grabbing closer than 0.25m or farther than 2.5m.
        let grab_distance = if hit.distance.is_finite() {
            hit.distance.clamp(0.01, 5.0)
        } else {
            return false;
        };

        self.mode = InteractionMode::Moving {
            hud: hit.hud,
            hand: hit.hand,
            grab_distance,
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
                        let start_local = world_to_hud(anchor, &current).transform_point3(hit.world_point);

                        self.mode = InteractionMode::Resizing {
                            hud: hit.hud,
                            hand: hit.hand,
                            edges,
                            start_pose: current,
                            start_local,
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
                        let raw_offset = target_anchor - *grab_offset_hmd;
                        let eye_in_anchor = hmd_world
                            .map(|hmd| anchor_inv.transform_point3(hmd.transform_point3(Vec3::ZERO)))
                            .unwrap_or(Vec3::ZERO);

                        if raw_offset.is_finite() && eye_in_anchor.is_finite() {
                            // Constrain HUD distance relative to the user's current eye position
                            // (not the static world anchor origin) so walking/turning in World mode
                            // never snaps the panel back into an old HMD-local box.
                            let from_eye = raw_offset - eye_in_anchor;
                            let dist = from_eye.length();
                            let new_offset = if dist > 4.0 {
                                eye_in_anchor + from_eye * (4.0 / dist)
                            } else if dist > 1e-5 && dist < 0.20 {
                                eye_in_anchor + from_eye * (0.20 / dist)
                            } else {
                                raw_offset
                            };

                            // Orient HUD front (+Z) toward the user's current HMD origin using full
                            // 360-degree yaw so stepping past the panel depth never flips orientation.
                            let to_eye = eye_in_anchor - new_offset;
                            let horiz = (to_eye.x * to_eye.x + to_eye.z * to_eye.z).sqrt();
                            let yaw_deg = if horiz > 1e-4 {
                                to_eye.x.atan2(to_eye.z).to_degrees()
                            } else {
                                current_pose.yaw_deg
                            };
                            let pitch_deg = (-to_eye.y)
                                .atan2(horiz.max(0.05))
                                .to_degrees()
                                .clamp(-45.0, 45.0);

                            // Preserve `width_meters` and `aspect_ratio` verbatim during pure move so
                            // expanded HUD layouts (e.g. VR keyboard drawer with aspect_ratio < 1.0)
                            // are never inadvertently clamped/reshaped while dragging.
                            let next = WindowPose {
                                offset_x: new_offset.x,
                                offset_y: new_offset.y,
                                offset_z: new_offset.z,
                                pitch_deg,
                                yaw_deg,
                                ..*current_pose
                            };
                            *current_pose = next;
                            out.pose_update = Some((*hud, next));
                        }
                    }
                }
            }

            InteractionMode::Resizing {
                hud,
                hand,
                edges,
                start_pose,
                start_local,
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
                    // Compare in HUD space: the anchor may have moved with the HMD since press.
                    let Some(anchor) = anchor_for(*hud) else {
                        return out;
                    };
                    let to_local = world_to_hud(anchor, start_pose);
                    let origin = to_local.transform_point3(hand_state.origin);
                    let forward = to_local.transform_vector3(hand_state.forward);
                    if let Some(hit_pt) = intersect_local_plane(origin, forward) {
                        let dx = hit_pt.x - start_local.x;
                        let dy = hit_pt.y - start_local.y;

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

fn world_to_hud(anchor: Mat4, pose: &WindowPose) -> Mat4 {
    (anchor * matrix34_to_mat4(&pose_to_hmd_matrix34(pose))).inverse()
}

/// Intersect the unbounded z=0 plane so a drag can continue outside the visible quad.
fn intersect_local_plane(ray_origin: Vec3, ray_dir: Vec3) -> Option<Vec3> {
    if ray_dir.z.abs() < 1e-5 {
        return None;
    }
    let t = -ray_origin.z / ray_dir.z;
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
    fn resize_tracks_the_current_anchor_and_pauses_when_tracking_is_lost() {
        let pose = sample_pose();
        let hit = IntersectionHit {
            hud: HudKind::Speak,
            hand: Hand::Right,
            u: 1.0,
            v: 0.5,
            distance: 1.0,
            world_point: Vec3::new(0.2, 0.0, -1.0),
            world_normal: Vec3::Z,
        };
        let moved_hmd = Mat4::from_translation(Vec3::new(0.1, 0.2, 0.05))
            * Mat4::from_rotation_y(0.45);
        for anchor in [moved_hmd, Mat4::IDENTITY] {
            let mut ctrl = InteractionController::new();
            let mut input = InputFrame {
                right: HandInputState {
                    ui_click: true,
                    ui_click_changed: true,
                    pose_valid: true,
                    forward: hit.world_point.normalize(),
                    ..Default::default()
                },
                ..Default::default()
            };
            let start = Some(Mat4::IDENTITY);
            ctrl.update(&input, Some(&hit), start, start, None, pose, pose, false, false);
            input.right.ui_click_changed = false;
            let lost = ctrl.update(&input, None, None, None, None, pose, pose, false, false);
            assert!(lost.pose_update.is_none());
            assert!(ctrl.is_dragging());

            // HMD mode follows head motion; world mode keeps the original plane.
            input.right.origin = anchor.transform_point3(Vec3::ZERO);
            for (local_x, width) in [(0.2, 0.4), (0.3, 0.6)] {
                let ray = Vec3::new(local_x, 0.0, -1.0).normalize();
                input.right.forward = anchor.transform_vector3(ray);
                let out = ctrl.update(
                    &input, None, Some(moved_hmd), Some(anchor), None, pose, pose, false, false,
                );
                let (_, resized) = out.pose_update.unwrap();
                assert!((resized.width_meters - width).abs() < 1e-5);
            }
            input.right.ui_click = false;
            let release = ctrl.update(&input, None, None, None, None, pose, pose, false, false);
            assert!((release.committed_pose.unwrap().1.width_meters - 0.6).abs() < 1e-5);
        }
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

    /// Bug #2 (a): World-anchored drag must not clamp the HUD back into an HMD-local
    /// `[-1.5, 1.5]` box or `±60°` yaw range after the player walks/turns in the room.
    #[test]
    fn world_anchored_drag_allows_moving_beyond_origin_hmd_box_and_yaw_limit() {
        let mut ctrl = InteractionController::new();
        let pose = sample_pose();
        let world_anchor = Mat4::IDENTITY;
        // Player walked 3.0m to the right of the original anchor and turned 90° right (+X).
        let player_pos = Vec3::new(3.0, 0.0, 0.0);
        let hmd = Mat4::from_translation(player_pos)
            * Mat4::from_rotation_y(-90.0_f32.to_radians());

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

        // Drag panel to 1.0m in front of the player along +X -> world (4.0, 0.0, 0.0).
        let mut input = InputFrame::default();
        input.right = HandInputState {
            ui_click: true,
            ui_click_changed: false,
            pose_valid: true,
            origin: player_pos,
            forward: Vec3::X,
            ..Default::default()
        };
        let out = ctrl.update(
            &input,
            None,
            Some(hmd),
            Some(world_anchor),
            Some(world_anchor),
            pose,
            pose,
            false,
            false,
        );
        let (_, moved) = out.pose_update.expect("expected live pose update");
        assert!(
            moved.offset_x > 3.5,
            "world-anchored drag should follow player beyond 1.5m box, got offset_x={}",
            moved.offset_x
        );
        assert!(
            moved.yaw_deg.abs() > 70.0,
            "world-anchored drag should orient toward turned player (>60 deg), got yaw_deg={}",
            moved.yaw_deg
        );
    }

    /// Bug #2 (b): Stepping past the HUD's depth (`to_eye.z < 0` in anchor space) must not
    /// clamp `to_eye.z` to `+0.05` and flip the panel's yaw away from the user.
    #[test]
    fn world_anchored_drag_faces_eye_when_player_steps_past_panel_depth() {
        let mut ctrl = InteractionController::new();
        let pose = sample_pose();
        let world_anchor = Mat4::IDENTITY;
        // Player stepped to z = -2.0 (behind the panel at z = -1.0) and looks back toward +Z.
        let player_pos = Vec3::new(0.2, 0.0, -2.0);
        let hmd = Mat4::from_translation(player_pos);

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

        // Hold the panel at (0.0, 0.0, -1.0) while player stands at (0.2, 0.0, -2.0).
        let mut input = InputFrame::default();
        input.right = HandInputState {
            ui_click: true,
            ui_click_changed: false,
            pose_valid: true,
            origin: player_pos,
            forward: (Vec3::new(0.0, 0.0, -1.0) - player_pos).normalize(),
            ..Default::default()
        };
        let out = ctrl.update(
            &input,
            None,
            Some(hmd),
            Some(world_anchor),
            Some(world_anchor),
            pose,
            pose,
            false,
            false,
        );
        let (_, moved) = out.pose_update.expect("expected live pose update");
        // Vector from panel (0,0,-1) to eye (0.2,0,-2) points toward -Z (+168.7° yaw),
        // so the HUD's +Z front normal must have a positive dot product with `to_eye`.
        let to_eye = (player_pos - Vec3::new(moved.offset_x, moved.offset_y, moved.offset_z)).normalize();
        let hud_front = (Mat4::from_rotation_y(moved.yaw_deg.to_radians())
            * Mat4::from_rotation_x(moved.pitch_deg.to_radians()))
        .transform_vector3(Vec3::Z);
        assert!(
            hud_front.dot(to_eye) > 0.5,
            "HUD front normal should face player behind panel, got yaw_deg={} dot={}",
            moved.yaw_deg,
            hud_front.dot(to_eye)
        );
    }

    /// Bug #12: Grabbing a HUD closer than 0.25m or farther than 2.5m must not jump the
    /// panel on the very next frame while the hand stays stationary.
    #[test]
    fn begin_move_near_and_far_grabs_do_not_jump_on_stationary_hand() {
        for (label, origin_z, dist) in [("near", -0.88_f32, 0.12_f32), ("far", 2.2_f32, 3.2_f32)] {
            let mut ctrl = InteractionController::new();
            let pose = sample_pose(); // center at (0, 0, -1.0)
            let anchor = Mat4::IDENTITY;
            let hand_origin = Vec3::new(0.0, 0.0, origin_z);

            let hit = IntersectionHit {
                hud: HudKind::Speak,
                hand: Hand::Right,
                u: 0.5,
                v: 0.5,
                distance: dist,
                world_point: Vec3::new(0.0, 0.0, -1.0),
                world_normal: Vec3::Z,
            };
            assert!(ctrl.begin_move(&hit, Some(anchor), pose, false));

            let mut input = InputFrame::default();
            input.right = HandInputState {
                ui_click: true,
                ui_click_changed: false,
                pose_valid: true,
                origin: hand_origin,
                forward: Vec3::NEG_Z,
                ..Default::default()
            };
            let out = ctrl.update(
                &input,
                None,
                Some(anchor),
                Some(anchor),
                Some(anchor),
                pose,
                pose,
                false,
                false,
            );
            let (_, moved) = out.pose_update.expect("expected pose update");
            assert!(
                (moved.offset_z - pose.offset_z).abs() < 1e-4,
                "{label} grab jumped from z={} to z={} with stationary hand",
                pose.offset_z,
                moved.offset_z
            );
        }
    }

    #[test]
    fn cancel_hud_discards_active_drag_so_release_does_not_overwrite_reset_pose() {
        let mut ctrl = InteractionController::new();
        let anchor = Mat4::IDENTITY;
        let pose = sample_pose();
        let hit = IntersectionHit {
            hud: HudKind::Speak,
            hand: Hand::Right,
            u: 0.5,
            v: 0.5,
            distance: 1.0,
            world_point: Vec3::new(0.0, 0.0, -1.0),
            world_normal: Vec3::Z,
        };
        assert!(ctrl.begin_move(&hit, Some(anchor), pose, false));
        assert!(ctrl.is_dragging());

        // Cancelling Translate must not disturb an active Speak drag.
        ctrl.cancel_hud(HudKind::Translate);
        assert!(ctrl.is_dragging());

        // Cancelling Speak (e.g. hide or reset pose) aborts the drag cleanly.
        ctrl.cancel_hud(HudKind::Speak);
        assert!(!ctrl.is_dragging());

        // Releasing the trigger afterwards must NOT commit the stale pre-reset pose.
        let out = ctrl.update(
            &InputFrame::default(),
            None,
            Some(anchor),
            Some(anchor),
            Some(anchor),
            pose,
            pose,
            false,
            false,
        );
        assert!(out.committed_pose.is_none());
        assert!(out.pose_update.is_none());
    }
}
