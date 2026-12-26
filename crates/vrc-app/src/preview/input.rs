//! Ordered preview pointer event queue synthesizing virtual VR `InputFrame` rays from mouse input.

use glam::Vec3;
use vrc_openvr::{HandInputState, InputFrame};

use super::compositor::DesktopCompositor;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct PointerSample {
    pub position: Option<(f32, f32)>,
    pub wheel_steps: i32,
    left_down: bool,
    left_changed: bool,
}

impl PointerSample {
    pub fn input(self, compositor: &DesktopCompositor) -> InputFrame {
        let forward = self
            .position
            .map(|(x, y)| compositor.camera_ray(x, y).normalize())
            .unwrap_or(Vec3::NEG_Z);
        InputFrame {
            right: HandInputState {
                ui_click_active: true,
                ui_click: self.left_down,
                ui_click_changed: self.left_changed,
                pose_valid: self.position.is_some(),
                forward,
                ..Default::default()
            },
            ..Default::default()
        }
    }
}

/// Snapshot each message at its own coordinates. The held state survives frame
/// boundaries, but button edges and wheel deltas are consumed exactly once.
#[derive(Default)]
pub(super) struct PointerQueue {
    held: PointerSample,
    pending: Vec<PointerSample>,
}

impl PointerQueue {
    pub fn left_down(&self) -> bool {
        self.held.left_down
    }

    pub fn move_to(&mut self, position: Option<(f32, f32)>) {
        self.held.position = position;
        self.pending.push(self.held);
    }

    pub fn left_button(&mut self, position: (f32, f32), down: bool) {
        let left_changed = self.held.left_down != down;
        self.held.position = Some(position);
        self.held.left_down = down;
        self.pending.push(PointerSample {
            left_changed,
            ..self.held
        });
    }

    pub fn wheel(&mut self, wheel_steps: i32) {
        self.pending.push(PointerSample {
            wheel_steps,
            ..self.held
        });
    }

    pub fn take_frame(&mut self) -> impl Iterator<Item = PointerSample> + use<> {
        // Hover and held drags must still be evaluated when the HUD changes
        // underneath a stationary mouse.
        let idle = self.pending.is_empty().then_some(self.held);
        std::mem::take(&mut self.pending).into_iter().chain(idle)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_frame_clicks_keep_each_edge_and_its_coordinates() {
        let mut queue = PointerQueue::default();
        let compositor = DesktopCompositor::new(100, 100);
        let edges = [
            ((10., 20.), true),
            ((12., 20.), false),
            ((50., 60.), true),
            ((51., 61.), false),
        ];
        for (position, down) in edges {
            queue.left_button(position, down);
        }

        let mut samples = queue.take_frame();
        for ((x, y), down) in edges {
            let hand = samples.next().unwrap().input(&compositor).right;
            assert!(hand.ui_click_changed && hand.pose_valid);
            assert_eq!(hand.ui_click, down);
            assert_eq!(hand.forward, compositor.camera_ray(x, y).normalize());
        }
        assert!(samples.next().is_none());
        let idle = queue.take_frame().next().unwrap().input(&compositor).right;
        assert!(!idle.ui_click && !idle.ui_click_changed);
    }

    #[test]
    fn held_drag_survives_idle_frame_without_replaying_edges_or_wheel() {
        let mut queue = PointerQueue::default();
        queue.left_button((1., 2.), true);
        queue.wheel(-1);
        assert!(queue.left_down());
        let first: Vec<_> = queue.take_frame().collect();
        assert_eq!(first.len(), 2);
        assert!(first[0].left_changed);
        assert_eq!(first[1].wheel_steps, -1);
        assert!(!first[1].left_changed);

        let idle: Vec<_> = queue.take_frame().collect();
        assert_eq!(idle.len(), 1);
        assert!(idle[0].left_down && !idle[0].left_changed);
        assert_eq!(idle[0].wheel_steps, 0);

        queue.move_to(Some((3., 4.)));
        queue.left_button((5., 6.), false);
        queue.move_to(None);
        let last: Vec<_> = queue.take_frame().collect();
        assert_eq!(last.len(), 3);
        assert!(last[0].left_down && !last[0].left_changed);
        assert_eq!(last[0].position, Some((3., 4.)));
        assert!(!last[1].left_down && last[1].left_changed);
        assert_eq!(last[1].position, Some((5., 6.)));
        assert_eq!(last[2], PointerSample::default());
    }
}
