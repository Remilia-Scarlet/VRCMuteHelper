//! 3D pose transforms, roll-free world anchoring, ergonomic pose clamping, and ray-quad intersection.

use glam::{EulerRot, Mat4, Quat, Vec3};
use vrc_core::{HudKind, WindowPose};

use crate::{Hand, IntersectionHit};

/// Row-major 3x4 affine matrix matching OpenVR's `HmdMatrix34_t`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Matrix34 {
    pub m: [[f32; 4]; 3],
}

/// Minimum physical HUD width in meters (`15 cm`).
pub const MIN_WIDTH_METERS: f32 = 0.15;
/// Maximum physical HUD width in meters (`90 cm`).
pub const MAX_WIDTH_METERS: f32 = 0.90;
/// Minimum clamped HUD width-to-height aspect ratio (`1.0`).
pub const MIN_ASPECT_RATIO: f32 = 1.0;
/// Maximum clamped HUD width-to-height aspect ratio (`3.5`).
pub const MAX_ASPECT_RATIO: f32 = 3.5;

/// Clamp HUD width and aspect ratio to safe ergonomic bounds.
pub fn clamp_pose(mut pose: WindowPose) -> WindowPose {
    pose.width_meters = pose.width_meters.clamp(MIN_WIDTH_METERS, MAX_WIDTH_METERS);
    pose.aspect_ratio = pose.aspect_ratio.clamp(MIN_ASPECT_RATIO, MAX_ASPECT_RATIO);
    pose.offset_z = pose.offset_z.clamp(-2.5, -0.25);
    pose
}

/// Convert HMD-relative HUD pose into an OpenVR row-major 3x4 transform matrix.
pub fn pose_to_hmd_matrix34(pose: &WindowPose) -> Matrix34 {
    let rotation = Quat::from_euler(
        EulerRot::YXZ,
        pose.yaw_deg.to_radians(),
        pose.pitch_deg.to_radians(),
        0.0,
    );
    let translation = Vec3::new(pose.offset_x, pose.offset_y, pose.offset_z);
    mat4_to_matrix34(Mat4::from_rotation_translation(rotation, translation))
}

/// Convert a HUD pose anchored to `anchor_world` into an absolute OpenVR Standing-space 3x4 matrix.
pub fn pose_to_world_matrix34(anchor_world: Mat4, pose: &WindowPose) -> Matrix34 {
    let local = matrix34_to_mat4(&pose_to_hmd_matrix34(pose));
    mat4_to_matrix34(anchor_world * local)
}

/// Remove head roll from an HMD world transform while preserving position, yaw, and pitch.
///
/// This keeps world-anchored HUD panels horizontally level (matching VRChat's own menu behavior)
/// while still pitching naturally when looking up or down.
pub fn level_world_anchor(hmd_world: Mat4) -> Mat4 {
    let pos = hmd_world.transform_point3(Vec3::ZERO);
    let forward = hmd_world.transform_vector3(Vec3::NEG_Z).normalize_or_zero();
    if forward.length_squared() < 1e-6 {
        return Mat4::from_translation(pos);
    }
    let back = -forward;
    let mut right = Vec3::Y.cross(back);
    if right.length_squared() < 1e-6 {
        // Looking nearly straight up or down: fall back to HMD right projected onto XZ plane.
        let hmd_right = hmd_world.transform_vector3(Vec3::X);
        right = Vec3::new(hmd_right.x, 0.0, hmd_right.z);
        if right.length_squared() < 1e-6 {
            right = Vec3::X;
        }
    }
    let right = right.normalize();
    let up = back.cross(right).normalize_or_zero();
    Mat4::from_cols(
        right.extend(0.0),
        up.extend(0.0),
        back.extend(0.0),
        pos.extend(1.0),
    )
}

/// Build an absolute world transform for the independent 32x32 cursor overlay,
/// slightly offset along the HUD surface normal to prevent Z-fighting.
pub fn cursor_matrix34(world_point: Vec3, world_normal: Vec3) -> Matrix34 {
    let normal = world_normal.normalize_or_zero();
    let pos = world_point + normal * 0.002;
    let rotation = if normal.length_squared() > 0.0 {
        Quat::from_rotation_arc(Vec3::Z, normal)
    } else {
        Quat::IDENTITY
    };
    mat4_to_matrix34(Mat4::from_rotation_translation(rotation, pos))
}

/// Convert a column-major `glam::Mat4` affine transform into OpenVR's row-major 3x4 [`Matrix34`].
pub fn mat4_to_matrix34(mat: Mat4) -> Matrix34 {
    let cols = mat.to_cols_array_2d();
    Matrix34 {
        m: [
            [cols[0][0], cols[1][0], cols[2][0], cols[3][0]],
            [cols[0][1], cols[1][1], cols[2][1], cols[3][1]],
            [cols[0][2], cols[1][2], cols[2][2], cols[3][2]],
        ],
    }
}

/// Convert an OpenVR row-major 3x4 affine matrix into a `glam::Mat4`.
pub fn matrix34_to_mat4(m: &Matrix34) -> Mat4 {
    Mat4::from_cols_array_2d(&[
        [m.m[0][0], m.m[1][0], m.m[2][0], 0.0],
        [m.m[0][1], m.m[1][1], m.m[2][1], 0.0],
        [m.m[0][2], m.m[1][2], m.m[2][2], 0.0],
        [m.m[0][3], m.m[1][3], m.m[2][3], 1.0],
    ])
}

/// Analytically intersect a controller ray against an HMD-relative HUD quad using
/// the exact physical width and uploaded texture aspect ratio (`tex_w : tex_h`).
///
/// This guarantees pixel-accurate `[0, 1] x [0, 1]` UV coordinates (`u=0` left, `v=0` bottom)
/// regardless of whether the overlay uses `SetOverlayTexture` or `SetOverlayRaw`.
pub fn intersect_hud_quad(
    hud: HudKind,
    hand: Hand,
    ray_origin: Vec3,
    ray_forward: Vec3,
    hmd_world: Mat4,
    pose: &WindowPose,
    tex_size: (u32, u32),
) -> Option<IntersectionHit> {
    let hud_local = matrix34_to_mat4(&pose_to_hmd_matrix34(pose));
    let hud_world = hmd_world * hud_local;
    let plane_origin = hud_world.transform_point3(Vec3::ZERO);
    let plane_right = hud_world.transform_vector3(Vec3::X).normalize_or_zero();
    let plane_up = hud_world.transform_vector3(Vec3::Y).normalize_or_zero();
    let plane_normal = hud_world.transform_vector3(Vec3::Z).normalize_or_zero();

    // Only intersect the front face (+Z faces the HMD).
    let denom = ray_forward.dot(plane_normal);
    if denom >= -1e-5 {
        return None;
    }

    let t = (plane_origin - ray_origin).dot(plane_normal) / denom;
    if !(0.01..=5.0).contains(&t) {
        return None;
    }

    let world_point = ray_origin + ray_forward * t;
    let rel = world_point - plane_origin;
    let local_x = rel.dot(plane_right);
    let local_y = rel.dot(plane_up);

    let width = pose.width_meters.max(0.05);
    let height = if tex_size.0 > 0 && tex_size.1 > 0 {
        width * (tex_size.1 as f32 / tex_size.0 as f32)
    } else {
        width / pose.aspect_ratio.max(0.1)
    };

    let u = local_x / width + 0.5;
    let v = local_y / height + 0.5;
    if !(0.0..=1.0).contains(&u) || !(0.0..=1.0).contains(&v) {
        return None;
    }

    Some(IntersectionHit {
        hud,
        hand,
        u,
        v,
        distance: t,
        world_point,
        world_normal: plane_normal,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intersect_hud_quad_hits_center_and_rejects_outside() {
        let pose = WindowPose {
            offset_x: 0.0,
            offset_y: 0.0,
            offset_z: -1.0,
            pitch_deg: 0.0,
            yaw_deg: 0.0,
            width_meters: 0.40,
            aspect_ratio: 2.0,
        };
        let hit = intersect_hud_quad(
            HudKind::Speak,
            Hand::Right,
            Vec3::ZERO,
            Vec3::NEG_Z,
            Mat4::IDENTITY,
            &pose,
            (800, 400),
        )
        .expect("center ray should hit");
        assert!((hit.u - 0.5).abs() < 1e-5);
        assert!((hit.v - 0.5).abs() < 1e-5);
        assert!((hit.distance - 1.0).abs() < 1e-5);

        // Top-right inside edge: local_x = +0.18 (u=0.95), local_y = +0.09 (v=0.95)
        let hit_tr = intersect_hud_quad(
            HudKind::Speak,
            Hand::Right,
            Vec3::ZERO,
            Vec3::new(0.18, 0.09, -1.0).normalize(),
            Mat4::IDENTITY,
            &pose,
            (800, 400),
        )
        .expect("top-right ray should hit");
        assert!((hit_tr.u - 0.95).abs() < 1e-3);
        assert!((hit_tr.v - 0.95).abs() < 1e-3);

        // Above visual quad (local_y = +0.15 > half_h = 0.10): must miss!
        let miss = intersect_hud_quad(
            HudKind::Speak,
            Hand::Right,
            Vec3::ZERO,
            Vec3::new(0.0, 0.15, -1.0).normalize(),
            Mat4::IDENTITY,
            &pose,
            (800, 400),
        );
        assert!(miss.is_none());
    }

    #[test]
    fn pose_translation_maps_to_last_column() {
        let pose = WindowPose {
            offset_x: 0.1,
            offset_y: -0.2,
            offset_z: -0.85,
            pitch_deg: 0.0,
            yaw_deg: 0.0,
            width_meters: 0.42,
            aspect_ratio: 2.4,
        };
        let mat = pose_to_hmd_matrix34(&pose);
        assert!((mat.m[0][3] - 0.1).abs() < 1e-5);
        assert!((mat.m[1][3] + 0.2).abs() < 1e-5);
        assert!((mat.m[2][3] + 0.85).abs() < 1e-5);
    }

    #[test]
    fn clamp_pose_enforces_bounds() {
        let clamped = clamp_pose(WindowPose {
            offset_x: 0.0,
            offset_y: 0.0,
            offset_z: 1.0,
            pitch_deg: 0.0,
            yaw_deg: 0.0,
            width_meters: 5.0,
            aspect_ratio: 0.2,
        });
        assert_eq!(clamped.width_meters, MAX_WIDTH_METERS);
        assert_eq!(clamped.aspect_ratio, MIN_ASPECT_RATIO);
        assert_eq!(clamped.offset_z, -0.25);
    }

    #[test]
    fn level_world_anchor_strips_roll_and_preserves_yaw_pitch() {
        let pos = Vec3::new(1.2, 1.65, -0.4);
        let rot = Quat::from_euler(
            EulerRot::YXZ,
            40.0_f32.to_radians(),
            -20.0_f32.to_radians(),
            28.0_f32.to_radians(), // head roll that must be removed
        );
        let hmd = Mat4::from_rotation_translation(rot, pos);
        let leveled = level_world_anchor(hmd);

        // Position preserved
        assert!((leveled.transform_point3(Vec3::ZERO) - pos).length() < 1e-5);
        // Forward direction (yaw + pitch) preserved
        let orig_fwd = hmd.transform_vector3(Vec3::NEG_Z).normalize();
        let new_fwd = leveled.transform_vector3(Vec3::NEG_Z).normalize();
        assert!((orig_fwd - new_fwd).length() < 1e-5);
        // Right axis is strictly horizontal (zero roll)
        let right = leveled.transform_vector3(Vec3::X);
        assert!(right.y.abs() < 1e-5);
        assert!((right.length() - 1.0).abs() < 1e-5);
    }
}
