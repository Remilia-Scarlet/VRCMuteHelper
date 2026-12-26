//! Preview window hit-testing, hover/click forwarding, and 3D drag/resize pointer dispatch.

use std::cell::{Cell, RefCell};
use std::time::Instant;

use glam::Mat4;
use tracing::info;
use vrc_core::{HudKind, WindowPose};
use vrc_openvr::math::clamp_pose;
use vrc_openvr::{
    classify_hit_zone, EdgeMask, HandInputState, HitZone, InteractionController, IntersectionHit,
};
use vrc_render::{OffscreenSurface, SpeakHudHost, TranslateHudHost};

use super::compositor::{pick_closest_hud, DesktopCompositor};
use super::input::PointerSample;
use crate::hud_layout::{
    maybe_resize_speak_surface_for_layout, maybe_resize_surface_for_pose, recover_speak_base_pose,
    speak_display_layout, LIVE_RESIZE_INTERVAL, LIVE_RESIZE_MIN_DELTA_PX,
};
use crate::speak_input::SpeakInput;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CursorShape {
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

pub(super) struct PreviewHuds<'a> {
    pub keyboard_open: bool,
    pub editor: &'a mut SpeakInput,
    pub speak: &'a mut SpeakHudHost,
    pub translate: &'a mut TranslateHudHost,
    pub speak_pose: &'a mut WindowPose,
    pub translate_pose: &'a mut WindowPose,
    pub speak_visible: &'a RefCell<bool>,
    pub translate_visible: &'a RefCell<bool>,
    pub speak_drag_pressed: &'a Cell<bool>,
    pub translate_drag_pressed: &'a Cell<bool>,
}

struct Target<'a> {
    pose: &'a mut WindowPose,
    surface: &'a mut OffscreenSurface,
    drag_pressed: &'a Cell<bool>,
    locked: bool,
}

impl PreviewHuds<'_> {
    fn display_pose(&self, hud: HudKind) -> WindowPose {
        match hud {
            HudKind::Speak => speak_display_layout(self.speak_pose, self.keyboard_open).1,
            HudKind::Translate => *self.translate_pose,
            HudKind::Settings => unreachable!(),
        }
    }

    // The interaction controller works on the expanded surface, but config only stores
    // the collapsed pose. Convert at this boundary on both live and final updates.
    fn apply_pose(&mut self, hud: HudKind, pose: WindowPose, resize: Option<u32>) -> bool {
        if hud == HudKind::Speak {
            *self.speak_pose = recover_speak_base_pose(self.speak_pose, &pose, self.keyboard_open);
            resize.is_some_and(|delta| {
                maybe_resize_speak_surface_for_layout(
                    &mut self.speak.surface,
                    self.speak_pose,
                    self.keyboard_open,
                    delta,
                )
            })
        } else {
            *self.translate_pose = pose;
            resize.is_some_and(|delta| {
                maybe_resize_surface_for_pose(&mut self.translate.surface, &pose, delta)
            })
        }
    }

    fn target(&mut self, hud: HudKind) -> Target<'_> {
        match hud {
            HudKind::Speak => Target {
                pose: self.speak_pose,
                surface: &mut self.speak.surface,
                drag_pressed: self.speak_drag_pressed,
                locked: self.speak.ui.get_locked(),
            },
            HudKind::Translate => Target {
                pose: self.translate_pose,
                surface: &mut self.translate.surface,
                drag_pressed: self.translate_drag_pressed,
                locked: self.translate.ui.get_locked(),
            },
            HudKind::Settings => unreachable!("Settings is not a projected preview HUD"),
        }
    }

    fn pick(&self, hand: HandInputState) -> Option<IntersectionHit> {
        if !hand.pose_valid {
            return None;
        }
        // A preceding click in this same batch may already have closed a HUD.
        pick_closest_hud(
            hand.forward,
            *self.speak_visible.borrow(),
            *self.translate_visible.borrow(),
            &self.display_pose(HudKind::Speak),
            self.translate_pose,
            (self.speak.surface.width(), self.speak.surface.height()),
            (
                self.translate.surface.width(),
                self.translate.surface.height(),
            ),
        )
    }
}

pub(super) struct PointerUpdate {
    pub committed_pose: Option<(HudKind, WindowPose)>,
    pub dirty: bool,
    pub cursor: CursorShape,
    pub cursor_hit: Option<IntersectionHit>,
}

pub(super) struct PreviewPointer {
    interaction: InteractionController,
    hovered_hud: Option<HudKind>,
    resize_highlight: Option<HudKind>,
    last_live_resize: Instant,
    last_position: Option<(f32, f32)>,
}

impl PreviewPointer {
    pub fn new() -> Self {
        Self {
            interaction: InteractionController::new(),
            hovered_hud: None,
            resize_highlight: None,
            last_live_resize: Instant::now() - LIVE_RESIZE_INTERVAL,
            last_position: None,
        }
    }

    pub fn cancel_all(&mut self) {
        self.interaction.cancel_all();
        self.resize_highlight = None;
    }

    pub fn cancel_hud(&mut self, hud: HudKind) {
        self.interaction.cancel_hud(hud);
        if self.resize_highlight == Some(hud) {
            self.resize_highlight = None;
        }
    }

    pub fn dispatch(
        &mut self,
        sample: PointerSample,
        compositor: &DesktopCompositor,
        huds: &mut PreviewHuds<'_>,
    ) -> PointerUpdate {
        let input = sample.input(compositor);
        let hit = huds.pick(input.right);
        let mut dirty = sample.position != self.last_position;
        self.last_position = sample.position;
        let mut committed_pose = None;

        if let Some(h) = hit.filter(|_| sample.wheel_steps != 0) {
            let target = huds.target(h.hud);
            if !target.locked {
                target.pose.offset_z += sample.wheel_steps as f32 * 0.05;
                *target.pose = clamp_pose(*target.pose);
                committed_pose = Some((h.hud, *target.pose));
            }
        }

        let inter = self.interaction.update(
            &input,
            hit.as_ref(),
            Some(Mat4::IDENTITY),
            Some(Mat4::IDENTITY),
            Some(Mat4::IDENTITY),
            huds.display_pose(HudKind::Speak),
            *huds.translate_pose,
            huds.speak.ui.get_locked(),
            huds.translate.ui.get_locked(),
        );

        if let Some((hud, pose)) = inter.pose_update {
            let resize = (self.last_live_resize.elapsed() >= LIVE_RESIZE_INTERVAL)
                .then_some(LIVE_RESIZE_MIN_DELTA_PX);
            if huds.apply_pose(hud, pose, resize) {
                self.last_live_resize = Instant::now();
            }
            dirty = true;
        }
        if let Some((hud, pose)) = inter.committed_pose {
            huds.apply_pose(hud, pose, Some(1));
            let target = huds.target(hud);
            committed_pose = Some((hud, *target.pose));
            info!(
                ?hud,
                width = pose.width_meters,
                aspect = pose.aspect_ratio,
                tex_w = target.surface.width(),
                tex_h = target.surface.height(),
                "Preview committed HUD transform"
            );
        }
        if inter.resize_highlight != self.resize_highlight {
            self.resize_highlight = inter.resize_highlight;
            huds.speak
                .ui
                .set_resize_highlight(self.resize_highlight == Some(HudKind::Speak));
            huds.translate
                .ui
                .set_resize_highlight(self.resize_highlight == Some(HudKind::Translate));
            dirty = true;
        }

        let prev_hover = self.hovered_hud;
        let forwarded = hit.filter(|_| inter.forward_to_slint);
        self.forward_to_slint(huds, forwarded, input.right);
        PointerUpdate {
            committed_pose,
            dirty: dirty || committed_pose.is_some() || prev_hover != self.hovered_hud,
            cursor: self.cursor_shape(hit),
            cursor_hit: forwarded.filter(|_| !self.interaction.is_dragging()),
        }
    }

    fn cursor_shape(&self, hit: Option<IntersectionHit>) -> CursorShape {
        if let Some(h) = hit.filter(|_| self.resize_highlight.is_some()) {
            if let HitZone::Resize(edges) = classify_hit_zone(h.u, h.v) {
                return cursor_shape_for_edges(edges);
            }
        }
        if self.interaction.is_dragging() {
            CursorShape::SizeAll
        } else {
            CursorShape::Arrow
        }
    }

    fn forward_to_slint(
        &mut self,
        huds: &mut PreviewHuds<'_>,
        hit: Option<IntersectionHit>,
        hand: HandInputState,
    ) {
        let hovered = hit.map(|h| h.hud);
        if self.hovered_hud != hovered {
            if let Some(prev) = self.hovered_hud {
                huds.target(prev).surface.inject_pointer_exited();
            }
            self.hovered_hud = hovered;
        }
        let Some(h) = hit else { return };
        if h.hud == HudKind::Speak && hand.ui_click_changed && hand.ui_click {
            huds.editor.pointer_down(
                huds.speak,
                h.u * huds.speak.surface.width() as f32,
                (1.0 - h.v) * huds.speak.surface.height() as f32,
            );
        }
        let pose = huds.display_pose(h.hud);
        let target = huds.target(h.hud);
        let surface = target.surface;
        let sx = h.u * surface.width() as f32;
        let sy = (1.0 - h.v) * surface.height() as f32;
        surface.inject_pointer_moved(sx, sy);
        if !hand.ui_click_changed {
            return;
        }
        if !hand.ui_click {
            surface.inject_pointer_released(sx, sy);
            return;
        }
        target.drag_pressed.set(false);
        surface.inject_pointer_pressed(sx, sy);
        if target.drag_pressed.replace(false)
            && self
                .interaction
                .begin_move(&h, Some(Mat4::IDENTITY), pose, target.locked)
        {
            surface.inject_pointer_exited();
            self.hovered_hud = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::input::PointerQueue;
    use super::*;
    use glam::Vec3;
    use std::rc::Rc;
    use vrc_render::VrcSlintPlatform;

    #[test]
    fn same_frame_click_reaches_slint_before_pointer_leaves() {
        let _ = VrcSlintPlatform::install();
        let mut speak = SpeakHudHost::new(840, 350).unwrap();
        let mut translate = TranslateHudHost::new(960, 534).unwrap();
        let closes = Rc::new(Cell::new(0));
        let count = Rc::clone(&closes);
        speak
            .ui
            .on_close_clicked(move || count.set(count.get() + 1));
        let _ = speak.surface.render_if_needed();

        let compositor = DesktopCompositor::new(640, 360);
        let pose = WindowPose {
            offset_x: 0.0,
            offset_y: 0.0,
            offset_z: -1.0,
            pitch_deg: 0.0,
            yaw_deg: 0.0,
            width_meters: 0.84,
            aspect_ratio: 840.0 / 350.0,
        };
        let mut speak_pose = pose;
        let mut translate_pose = pose;
        let mut editor = SpeakInput::for_test(&speak);
        let mut huds = PreviewHuds {
            keyboard_open: false,
            editor: &mut editor,
            speak: &mut speak,
            translate: &mut translate,
            speak_pose: &mut speak_pose,
            translate_pose: &mut translate_pose,
            speak_visible: &RefCell::new(true),
            translate_visible: &RefCell::new(false),
            speak_drag_pressed: &Cell::new(false),
            translate_drag_pressed: &Cell::new(false),
        };
        // Speak HUD's bottom-right close button at surface pixel (720, 310).
        let button = compositor
            .project_point(Vec3::new(0.300, -0.135, -1.0))
            .unwrap();
        let mut pointer = PreviewPointer::new();
        let mut queue = PointerQueue::default();
        queue.left_button(button, true);
        queue.left_button(button, false);
        queue.move_to(None);
        for sample in queue.take_frame() {
            pointer.dispatch(sample, &compositor, &mut huds);
        }
        assert_eq!(closes.get(), 1);
        assert_eq!(pointer.hovered_hud, None);
        assert!(!pointer.interaction.is_dragging());
    }
}
