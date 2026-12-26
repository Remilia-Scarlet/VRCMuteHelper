//! Procedural 32x32 anti-aliased laser cursor sprite uploaded once to `vrcmutehelper.cursor`.

/// Pixel dimensions of the shared VR laser cursor overlay (`vrcmutehelper.cursor`).
pub const CURSOR_SIZE_PX: u32 = 32;
/// Physical diameter of the cursor overlay in meters (1.6 cm).
pub const CURSOR_WIDTH_METERS: f32 = 0.016;

/// Generate a 32x32 anti-aliased RGBA8 cursor sprite (bright core + soft dark halo)
/// uploaded once to `vrcmutehelper.cursor` at startup.
pub fn generate_cursor_rgba() -> Vec<u8> {
    let size = CURSOR_SIZE_PX as usize;
    let mut rgba = vec![0u8; size * size * 4];
    let center = (size as f32 - 1.0) * 0.5;
    let outer_radius = 12.0_f32;
    let inner_radius = 8.0_f32;

    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 - center;
            let dy = y as f32 - center;
            let dist = (dx * dx + dy * dy).sqrt();
            let idx = (y * size + x) * 4;

            if dist <= inner_radius {
                // Bright cyan-white core
                rgba[idx] = 235;
                rgba[idx + 1] = 248;
                rgba[idx + 2] = 255;
                rgba[idx + 3] = 245;
            } else if dist <= outer_radius {
                // Smooth outer halo ring for contrast against both bright & dark VR worlds
                let t = 1.0 - ((dist - inner_radius) / (outer_radius - inner_radius));
                let alpha = (t.clamp(0.0, 1.0) * 210.0) as u8;
                rgba[idx] = 56;
                rgba[idx + 1] = 189;
                rgba[idx + 2] = 248;
                rgba[idx + 3] = alpha;
            }
        }
    }
    rgba
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_sprite_has_expected_size_and_opaque_center() {
        let rgba = generate_cursor_rgba();
        assert_eq!(rgba.len(), (CURSOR_SIZE_PX * CURSOR_SIZE_PX * 4) as usize);
        let center_idx = ((16 * CURSOR_SIZE_PX + 16) * 4) as usize;
        assert!(rgba[center_idx + 3] > 200);
    }
}
