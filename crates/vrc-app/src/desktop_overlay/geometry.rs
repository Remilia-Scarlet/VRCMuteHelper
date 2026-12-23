//! Placement, hit testing and drag geometry in desktop pixels.

use vrc_core::{DesktopWindowRect, HudKind};
use vrc_platform::win32::layered_window::{monitor_work_areas, LayeredCursorKind};

use super::primary_work_area;

pub(super) const RESIZE_BORDER_PX: f32 = 10.0;
const MIN_SPEAK_W: u32 = 560;
const MIN_SPEAK_H: u32 = 230;
const MIN_TRANSLATE_W: u32 = 420;
const MIN_TRANSLATE_H: u32 = 220;
pub(super) const MAX_OVERLAY_W: u32 = 1600;
pub(super) const MAX_OVERLAY_H: u32 = 1000;
/// Minimum visible overlap required on at least one online monitor so a saved overlay
/// position is never restored off-screen after unplugging a secondary monitor.
const MIN_VISIBLE_OVERLAP_W: i32 = 80;
const MIN_VISIBLE_OVERLAP_H: i32 = 48;

/// Compute default or restored placement rectangle for Speak or Translate against the
/// currently connected display monitors.
pub fn resolve_desktop_rect(hud: HudKind, saved: &DesktopWindowRect) -> (i32, i32, u32, u32) {
    let primary = primary_work_area();
    let monitors = monitor_work_areas();
    resolve_desktop_rect_in_monitors(hud, saved, primary, &monitors)
}

/// Pure placement solver decoupled from live Win32 monitor enumeration for deterministic testing.
fn resolve_desktop_rect_in_monitors(
    hud: HudKind,
    saved: &DesktopWindowRect,
    primary: (i32, i32, i32, i32),
    monitors: &[(i32, i32, i32, i32)],
) -> (i32, i32, u32, u32) {
    let (wl, wt, wr, wb) = primary;
    let work_w = (wr - wl).max(640) as u32;
    let work_h = (wb - wt).max(480) as u32;
    let (min_w, min_h) = min_size_for_hud(hud);
    let max_w = work_w.min(MAX_OVERLAY_W).max(min_w);
    let max_h = work_h.min(MAX_OVERLAY_H).max(min_h);

    let w = saved.width.clamp(min_w, max_w);
    let h = saved.height.clamp(min_h, max_h);

    let (default_x, default_y) = match hud {
        HudKind::Speak => (
            wl + ((work_w.saturating_sub(w)) / 2) as i32,
            wb - h as i32 - 36,
        ),
        HudKind::Translate | HudKind::Settings => (wl + 28, wt + 44),
    };

    let Some(x) = saved.x else {
        return (default_x, default_y, w, h);
    };
    let Some(y) = saved.y else {
        return (default_x, default_y, w, h);
    };

    let candidates = if monitors.is_empty() {
        std::slice::from_ref(&primary)
    } else {
        monitors
    };
    if is_rect_visible_on_any_monitor((x, y, w, h), candidates) {
        (x, y, w, h)
    } else {
        (default_x, default_y, w, h)
    }
}

fn is_rect_visible_on_any_monitor(
    (x, y, w, h): (i32, i32, u32, u32),
    monitors: &[(i32, i32, i32, i32)],
) -> bool {
    let right = x.saturating_add(w as i32);
    let bottom = y.saturating_add(h as i32);
    let min_w = (w as i32).min(MIN_VISIBLE_OVERLAP_W);
    let min_h = (h as i32).min(MIN_VISIBLE_OVERLAP_H);
    monitors.iter().any(|&(ml, mt, mr, mb)| {
        let overlap_w = right.min(mr).saturating_sub(x.max(ml));
        let overlap_h = bottom.min(mb).saturating_sub(y.max(mt));
        overlap_w >= min_w && overlap_h >= min_h
    })
}

/// Compute the top-left screen position to present a rendered buffer of size `buffer_size`
/// while resizing, keeping the opposite (anchored) corner stationary when `surface.resize`
/// is throttled behind live `(x, y, width, height)` updates.
pub(super) fn anchored_present_pos(
    (x, y, w, h): (i32, i32, u32, u32),
    (buf_w, buf_h): (u32, u32),
    drag: Option<ActiveDrag>,
) -> (i32, i32) {
    match drag {
        Some(ActiveDrag::Resize { edges, .. }) => {
            let px = if edges.left {
                x.saturating_add(w as i32 - buf_w as i32)
            } else {
                x
            };
            let py = if edges.top {
                y.saturating_add(h as i32 - buf_h as i32)
            } else {
                y
            };
            (px, py)
        }
        _ => (x, y),
    }
}

pub(super) fn min_size_for_hud(hud: HudKind) -> (u32, u32) {
    match hud {
        HudKind::Speak => (MIN_SPEAK_W, MIN_SPEAK_H),
        HudKind::Translate => (MIN_TRANSLATE_W, MIN_TRANSLATE_H),
        HudKind::Settings => (720, 440),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct EdgeFlags {
    left: bool,
    right: bool,
    top: bool,
    bottom: bool,
}

impl EdgeFlags {
    pub(super) fn any(self) -> bool {
        self.left || self.right || self.top || self.bottom
    }

    pub(super) fn resize(
        self,
        hud: HudKind,
        (x, y, w, h): (i32, i32, u32, u32),
        (dx, dy): (i32, i32),
    ) -> (i32, i32, u32, u32) {
        let (min_w, min_h) = min_size_for_hud(hud);
        let new_w = resize_axis(w, dx, self.left, self.right, min_w, MAX_OVERLAY_W);
        let new_h = resize_axis(h, dy, self.top, self.bottom, min_h, MAX_OVERLAY_H);
        // Anchor the opposite corner even after clamping to the HUD size limits.
        let x = if self.left {
            x + (w as i32 - new_w as i32)
        } else {
            x
        };
        let y = if self.top {
            y + (h as i32 - new_h as i32)
        } else {
            y
        };
        (x, y, new_w, new_h)
    }
}

fn resize_axis(size: u32, delta: i32, near: bool, far: bool, min: u32, max: u32) -> u32 {
    let size = size as i32;
    let resized = if near {
        size.saturating_sub(delta)
    } else if far {
        size.saturating_add(delta)
    } else {
        size
    };
    resized.clamp(min as i32, max as i32) as u32
}

pub(super) fn classify_edges(lx: f32, ly: f32, w: f32, h: f32) -> EdgeFlags {
    EdgeFlags {
        left: lx < RESIZE_BORDER_PX,
        right: lx >= (w - RESIZE_BORDER_PX).max(0.0),
        top: ly < RESIZE_BORDER_PX,
        bottom: ly >= (h - RESIZE_BORDER_PX).max(0.0),
    }
}

pub(super) fn cursor_for_edges(e: EdgeFlags) -> LayeredCursorKind {
    match (e.left, e.right, e.top, e.bottom) {
        (true, false, true, false) | (false, true, false, true) => LayeredCursorKind::SizeNWSE,
        (false, true, true, false) | (true, false, false, true) => LayeredCursorKind::SizeNESW,
        (true, _, false, false) | (_, true, false, false) => LayeredCursorKind::SizeWE,
        (false, false, true, _) | (false, false, _, true) => LayeredCursorKind::SizeNS,
        _ => LayeredCursorKind::Arrow,
    }
}

/// Returns `true` when `(lx, ly)` lies on the non-button title/status portion of the HUD header bar,
/// allowing intuitive left-button drag-move without blocking any header button clicks.
pub(super) fn is_in_header_drag_zone(hud: HudKind, lx: f32, ly: f32, w: f32) -> bool {
    match hud {
        HudKind::Speak => {
            // SpeakHud header: y in [16..60], right-side controls end ~172px from right edge (`锁定` + `设置`)
            (14.0..=62.0).contains(&ly) && lx >= 12.0 && lx < (w - 172.0).max(80.0)
        }
        HudKind::Translate => {
            // TranslateHud header: y in [10..46], 5 right-side buttons occupy ~318px
            (8.0..=48.0).contains(&ly) && lx >= 10.0 && lx < (w - 322.0).max(80.0)
        }
        HudKind::Settings => false,
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) enum ActiveDrag {
    Move {
        start_cursor: (i32, i32),
        start_pos: (i32, i32),
        by_right_button: bool,
    },
    Resize {
        edges: EdgeFlags,
        start_cursor: (i32, i32),
        start_rect: (i32, i32, u32, u32),
    },
}

impl ActiveDrag {
    pub(super) fn is_right_button(self) -> bool {
        matches!(self, Self::Move { by_right_button: true, .. })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resize_keeps_opposite_corner_fixed_at_both_limits() {
        let rect = (-100, 50, 700, 300);
        let tl = classify_edges(0.0, 0.0, 700.0, 300.0);
        assert_eq!(
            tl.resize(HudKind::Speak, rect, (500, 500)),
            (40, 120, 560, 230)
        );
        assert_eq!(
            tl.resize(HudKind::Speak, rect, (-2000, -2000)),
            (-1000, -650, 1600, 1000)
        );
        let br = classify_edges(699.0, 299.0, 700.0, 300.0);
        assert_eq!(
            br.resize(HudKind::Translate, rect, (-500, -500)),
            (-100, 50, 420, 220)
        );
        assert_eq!(
            br.resize(HudKind::Translate, rect, (2000, 2000)),
            (-100, 50, 1600, 1000)
        );
    }

    #[test]
    fn edge_classification_and_cursors_cover_all_8_directions() {
        let tl = classify_edges(2.0, 3.0, 700.0, 300.0);
        assert!(tl.left && tl.top && !tl.right && !tl.bottom);
        assert_eq!(cursor_for_edges(tl), LayeredCursorKind::SizeNWSE);

        let tr = classify_edges(695.0, 2.0, 700.0, 300.0);
        assert!(tr.right && tr.top);
        assert_eq!(cursor_for_edges(tr), LayeredCursorKind::SizeNESW);

        let right = classify_edges(698.0, 150.0, 700.0, 300.0);
        assert!(right.right && !right.top && !right.bottom);
        assert_eq!(cursor_for_edges(right), LayeredCursorKind::SizeWE);

        let bottom = classify_edges(350.0, 295.0, 700.0, 300.0);
        assert!(bottom.bottom && !bottom.left && !bottom.right);
        assert_eq!(cursor_for_edges(bottom), LayeredCursorKind::SizeNS);

        let interior = classify_edges(350.0, 150.0, 700.0, 300.0);
        assert!(!interior.any());
        assert_eq!(cursor_for_edges(interior), LayeredCursorKind::Arrow);
    }

    #[test]
    fn header_drag_zone_leaves_right_buttons_clickable() {
        // Speak HUD: left title is draggable, right lock button is clickable
        assert!(is_in_header_drag_zone(HudKind::Speak, 120.0, 36.0, 700.0));
        assert!(!is_in_header_drag_zone(HudKind::Speak, 640.0, 36.0, 700.0));
        assert!(!is_in_header_drag_zone(HudKind::Speak, 120.0, 180.0, 700.0));

        // Translate HUD: left title is draggable, 4 right buttons are clickable
        assert!(is_in_header_drag_zone(
            HudKind::Translate,
            100.0,
            26.0,
            760.0
        ));
        assert!(!is_in_header_drag_zone(
            HudKind::Translate,
            560.0,
            26.0,
            760.0
        ));
    }

    #[test]
    fn resolve_desktop_rect_recovers_offscreen_window_when_secondary_monitor_unplugged() {
        let primary = (0, 0, 1920, 1040);
        let secondary = (1920, 0, 3840, 1040);
        let saved = DesktopWindowRect {
            x: Some(2200),
            y: Some(120),
            width: 700,
            height: 290,
            locked: false,
        };

        // With both monitors connected, the saved position on the secondary display is preserved.
        assert_eq!(
            resolve_desktop_rect_in_monitors(HudKind::Speak, &saved, primary, &[primary, secondary]),
            (2200, 120, 700, 290)
        );

        // Once the secondary monitor is unplugged, the window falls back onto the primary display.
        let (x, y, w, h) =
            resolve_desktop_rect_in_monitors(HudKind::Speak, &saved, primary, &[primary]);
        assert!(
            x >= primary.0 && x + w as i32 <= primary.2 && y >= primary.1 && y + h as i32 <= primary.3,
            "expected fallback rect inside primary monitor, got ({x}, {y}, {w}, {h})"
        );
    }

    #[test]
    fn anchored_present_pos_keeps_opposite_corner_fixed_during_throttled_left_top_resize() {
        let start_rect = (300, 200, 700, 300); // fixed bottom-right corner at (1000, 500)
        let tl = classify_edges(0.0, 0.0, 700.0, 300.0);
        let resized = tl.resize(HudKind::Speak, start_rect, (-40, -25)); // (260, 175, 740, 325)
        let drag = Some(ActiveDrag::Resize {
            edges: tl,
            start_cursor: (300, 200),
            start_rect,
        });

        // While surface.resize is throttled, the rendered buffer is still 700x300.
        let (px, py) = anchored_present_pos(resized, (700, 300), drag);
        assert_eq!(px + 700, 1000, "right edge must stay anchored at 1000");
        assert_eq!(py + 300, 500, "bottom edge must stay anchored at 500");

        // Once surface.resize catches up to 740x325, present pos matches the new top-left.
        assert_eq!(anchored_present_pos(resized, (740, 325), drag), (260, 175));
    }
}
