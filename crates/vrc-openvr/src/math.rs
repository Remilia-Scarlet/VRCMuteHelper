use glam::{EulerRot, Mat4, Quat, Vec3};
use vrc_core::WindowPose;

/// Row-major 3x4 affine matrix matching OpenVR's `HmdMatrix34_t`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Matrix34 {
    pub m: [[f32; 4]; 3],
}

pub const MIN_WIDTH_METERS: f32 = 0.15;
pub const MAX_WIDTH_METERS: f32 = 0.90;
pub const MIN_ASPECT_RATIO: f32 = 1.0;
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
