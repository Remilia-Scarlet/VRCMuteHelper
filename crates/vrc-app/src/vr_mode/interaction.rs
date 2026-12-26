//! VR controller ray intersection, cursor overlay positioning, Slint event injection, and drag/resize handling.

use super::upload::apply_hud_transform;
use super::VrLoop;
use crate::hud_layout::{
    apply_pose_to_cfg, maybe_resize_speak_surface_for_layout, maybe_resize_surface_for_pose,
    recover_speak_base_pose, speak_display_layout, LIVE_RESIZE_INTERVAL, LIVE_RESIZE_MIN_DELTA_PX,
};
use anyhow::Result;
use glam::Mat4;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};
use vrc_core::{HudKind, WindowAnchorMode, WindowPose};
use vrc_openvr::{classify_hit_zone, Hand, InputFrame, IntersectionHit, OpenVrBackend};
use vrc_render::OffscreenSurface;

/// Convert VR thumbstick Y axis (`-1.0..=1.0`) to smooth Slint scroll delta (px per ~60Hz frame).
fn thumbstick_scroll_delta(raw_y: f32) -> f32 {
    const DEADZONE: f32 = 0.18;
    const MAX_PX_PER_FRAME: f32 = 22.0;
    let abs = raw_y.abs();
    if abs <= DEADZONE {
        return 0.0;
    }
    let norm = ((abs - DEADZONE) / (1.0 - DEADZONE)).clamp(0.0, 1.0);
    let curved = norm * (0.35 + 0.65 * norm);
    raw_y.signum() * curved * MAX_PX_PER_FRAME
}

impl VrLoop<'_> {
    pub(super) fn step_interaction(
        &mut self,
        input: &InputFrame,
        hmd_world: Option<Mat4>,
        cur_speak: bool,
        cur_translate: bool,
        speak_display_pose: &mut WindowPose,
    ) -> Result<()> {
        let (speak_anchor, translate_anchor, settings_anchor) = match self.cur_anchor_mode {
            WindowAnchorMode::Hmd => (hmd_world, hmd_world, hmd_world),
            WindowAnchorMode::World => (
                self.speak_world_anchor,
                self.translate_world_anchor,
                self.settings_world_anchor,
            ),
        };
        let hit = self.vr.compute_closest_intersection(
            input,
            speak_anchor,
            translate_anchor,
            settings_anchor,
            cur_speak,
            cur_translate,
            self.settings_vr_visible,
            speak_display_pose,
            &self.cur_translate_pose,
            &self.cur_settings_pose,
        );

        self.log_periodic_hit(input, hit);

        let speak_locked = self.speak_hud.ui.get_locked();
        let translate_locked = self.translate_hud.ui.get_locked();

        let inter = self.interaction.update_with_settings(
            input,
            hit.as_ref(),
            hmd_world,
            speak_anchor,
            translate_anchor,
            settings_anchor,
            *speak_display_pose,
            self.cur_translate_pose,
            Some(self.cur_settings_pose),
            speak_locked,
            translate_locked,
        );

        // Apply live drag-move / edge-resize transform immediately
        if let Some((hud, new_pose)) = inter.pose_update {
            self.apply_live_pose_update(hud, new_pose, speak_display_pose);
        }

        // Update border highlight only when state changes (avoids spurious redraws)
        self.sync_resize_highlight(inter.resize_highlight);

        // Commit final pose on drag release (snap offscreen buffer to final size + debounce save)
        if let Some((hud, committed)) = inter.committed_pose {
            self.commit_drag_pose(
                hud,
                committed,
                cur_speak,
                cur_translate,
                speak_display_pose,
            );
        }

        // Update cursor overlay and forward pointer + thumbstick scroll events when not dragging
        if inter.forward_to_slint {
            self.forward_pointer_and_scroll(
                input,
                hit,
                (speak_anchor, translate_anchor, settings_anchor),
                *speak_display_pose,
                (speak_locked, translate_locked),
            )?;
        } else {
            self.vr.update_cursor(None)?;
            self.clear_hover();
        }

        Ok(())
    }

    fn log_periodic_hit(&mut self, input: &InputFrame, hit: Option<IntersectionHit>) {
        if self.last_debug_log.elapsed() < Duration::from_millis(250) {
            return;
        }
        self.last_debug_log = Instant::now();
        if let Some(h) = hit {
            let (sw, sh) = self.hud_surface_size(h.hud);
            let sx = h.u * sw as f32;
            let sy = (1.0 - h.v) * sh as f32;
            let zone = classify_hit_zone(h.u, h.v);
            debug!(
                hud = ?h.hud,
                hand = ?h.hand,
                u = format_args!("{:.3}", h.u),
                v = format_args!("{:.3}", h.v),
                dist = format_args!("{:.2}m", h.distance),
                ?zone,
                slint_x = format_args!("{:.1}", sx),
                slint_y = format_args!("{:.1}", sy),
                surface_w = sw,
                surface_h = sh,
                l_click = format_args!("{}/{}", input.left.ui_click_active, input.left.ui_click),
                r_click = format_args!("{}/{}", input.right.ui_click_active, input.right.ui_click),
                "HUD ray hit"
            );
        } else {
            debug!(
                l_pose = input.left.pose_valid,
                r_pose = input.right.pose_valid,
                l_click = format_args!("{}/{}", input.left.ui_click_active, input.left.ui_click),
                r_click = format_args!("{}/{}", input.right.ui_click_active, input.right.ui_click),
                "No HUD ray hit"
            );
        }
    }

    fn apply_live_pose_update(
        &mut self,
        hud: HudKind,
        new_pose: WindowPose,
        speak_display_pose: &mut WindowPose,
    ) {
        let (applied_pose, opacity, world_anchor) = match hud {
            HudKind::Speak => {
                self.cur_speak_pose =
                    recover_speak_base_pose(&self.cur_speak_pose, &new_pose, self.vr_keyboard_open);
                let (_, next_disp) =
                    speak_display_layout(&self.cur_speak_pose, self.vr_keyboard_open);
                *speak_display_pose = next_disp;
                (
                    *speak_display_pose,
                    self.config_save.config().windows.speak.opacity,
                    self.speak_world_anchor,
                )
            }
            HudKind::Translate => {
                self.cur_translate_pose = new_pose;
                (
                    self.cur_translate_pose,
                    self.config_save.config().windows.translate.opacity,
                    self.translate_world_anchor,
                )
            }
            HudKind::Settings => {
                self.cur_settings_pose = new_pose;
                (
                    self.cur_settings_pose,
                    self.config_save.config().windows.settings.opacity,
                    self.settings_world_anchor,
                )
            }
        };
        if let Err(err) = apply_hud_transform(
            &mut self.vr,
            hud,
            self.cur_anchor_mode,
            world_anchor,
            &applied_pose,
            opacity,
        ) {
            warn!(?hud, %err, "Failed to update live HUD transform");
        }
        // Throttled live offscreen resize while dragging edges so narrowing/widening
        // visibly reflows in real time rather than jumping only on release.
        if self.last_live_resize.elapsed() >= LIVE_RESIZE_INTERVAL {
            let resized = match hud {
                HudKind::Speak => maybe_resize_speak_surface_for_layout(
                    &mut self.speak_hud.surface,
                    &self.cur_speak_pose,
                    self.vr_keyboard_open,
                    LIVE_RESIZE_MIN_DELTA_PX,
                ),
                HudKind::Translate => maybe_resize_surface_for_pose(
                    &mut self.translate_hud.surface,
                    &new_pose,
                    LIVE_RESIZE_MIN_DELTA_PX,
                ),
                HudKind::Settings => false,
            };
            if resized {
                self.last_live_resize = Instant::now();
            }
        }
    }

    fn sync_resize_highlight(&mut self, highlight: Option<HudKind>) {
        if highlight == self.active_resize_highlight {
            return;
        }
        self.active_resize_highlight = highlight;
        self.speak_hud
            .ui
            .set_resize_highlight(self.active_resize_highlight == Some(HudKind::Speak));
        self.translate_hud
            .ui
            .set_resize_highlight(self.active_resize_highlight == Some(HudKind::Translate));
        #[cfg(windows)]
        self.desktop_settings
            .set_vr_resize_highlight(self.active_resize_highlight == Some(HudKind::Settings));
    }

    fn commit_drag_pose(
        &mut self,
        hud: HudKind,
        committed: WindowPose,
        cur_speak: bool,
        cur_translate: bool,
        speak_display_pose: &mut WindowPose,
    ) {
        let committed_base = match hud {
            HudKind::Speak => {
                recover_speak_base_pose(&self.cur_speak_pose, &committed, self.vr_keyboard_open)
            }
            _ => committed,
        };
        self.config_save
            .edit(|cfg| apply_pose_to_cfg(cfg, hud, committed_base));
        let (w, h) = match hud {
            HudKind::Speak => {
                self.cur_speak_pose = committed_base;
                maybe_resize_speak_surface_for_layout(
                    &mut self.speak_hud.surface,
                    &self.cur_speak_pose,
                    self.vr_keyboard_open,
                    1,
                );
                let (_, next_disp) =
                    speak_display_layout(&self.cur_speak_pose, self.vr_keyboard_open);
                *speak_display_pose = next_disp;
                let _ = self.apply_speak_transform(speak_display_pose);
                (
                    self.speak_hud.surface.width(),
                    self.speak_hud.surface.height(),
                )
            }
            HudKind::Translate => {
                self.cur_translate_pose = committed_base;
                maybe_resize_surface_for_pose(
                    &mut self.translate_hud.surface,
                    &committed_base,
                    1,
                );
                (
                    self.translate_hud.surface.width(),
                    self.translate_hud.surface.height(),
                )
            }
            HudKind::Settings => {
                self.cur_settings_pose = committed_base;
                self.hud_surface_size(HudKind::Settings)
            }
        };
        #[cfg(windows)]
        self.desktop_settings
            .sync_pose_view(&self.config_save.config(), cur_speak, cur_translate);
        info!(
            ?hud,
            width = committed_base.width_meters,
            aspect = committed_base.aspect_ratio,
            tex_w = w,
            tex_h = h,
            "Committed HUD transform"
        );
    }

    fn forward_pointer_and_scroll(
        &mut self,
        input: &InputFrame,
        hit: Option<IntersectionHit>,
        anchors: (Option<Mat4>, Option<Mat4>, Option<Mat4>),
        speak_display_pose: WindowPose,
        locked_flags: (bool, bool),
    ) -> Result<()> {
        self.vr.update_cursor(hit.as_ref())?;

        let Some(h) = hit else {
            self.clear_hover();
            return Ok(());
        };

        if self.hovered_hud != Some(h.hud) {
            if let Some(prev) = self.hovered_hud {
                self.inject_pointer_exited(prev);
            }
            self.hovered_hud = Some(h.hud);
        }

        let (hand_state, other_hand) = match h.hand {
            Hand::Left => (input.left, input.right),
            Hand::Right => (input.right, input.left),
        };

        let Some((w, h_px)) = self.hud_surface(h.hud).map(|s| (s.width(), s.height())) else {
            return Ok(());
        };
        let x = h.u * w as f32;
        let y = (1.0 - h.v) * h_px as f32;
        if let Some(surface) = self.hud_surface(h.hud) {
            surface.inject_pointer_moved(x, y);
        }

        if hand_state.ui_click_changed {
            if hand_state.ui_click {
                debug!(hud = ?h.hud, hand = ?h.hand, x, y, "Inject Slint PointerPressed");
                match h.hud {
                    HudKind::Speak => {
                        self.signals.speak_drag_pressed.set(false);
                        #[cfg(windows)]
                        self.editor.pointer_down(&self.speak_hud, x, y);
                    }
                    HudKind::Translate => self.signals.translate_drag_pressed.set(false),
                    #[cfg(windows)]
                    HudKind::Settings => self.desktop_settings.clear_drag_surface_flag(),
                    #[cfg(not(windows))]
                    HudKind::Settings => {}
                }
                if let Some(surface) = self.hud_surface(h.hud) {
                    surface.inject_pointer_pressed(x, y);
                }

                // Unified click+drag: if Slint reports the press hit empty/non-interactive
                // background, smoothly transition to drag-move for this unlocked HUD.
                let hit_empty_bg = match h.hud {
                    HudKind::Speak => self.signals.speak_drag_pressed.replace(false),
                    HudKind::Translate => self.signals.translate_drag_pressed.replace(false),
                    #[cfg(windows)]
                    HudKind::Settings => self.desktop_settings.take_drag_surface_pressed(),
                    #[cfg(not(windows))]
                    HudKind::Settings => false,
                };
                if hit_empty_bg {
                    let (speak_anchor, translate_anchor, settings_anchor) = anchors;
                    let (speak_locked, translate_locked) = locked_flags;
                    let (anchor, pose, locked) = match h.hud {
                        HudKind::Speak => (speak_anchor, speak_display_pose, speak_locked),
                        HudKind::Translate => {
                            (translate_anchor, self.cur_translate_pose, translate_locked)
                        }
                        HudKind::Settings => (settings_anchor, self.cur_settings_pose, false),
                    };
                    if self.interaction.begin_move(&h, anchor, pose, locked) {
                        self.inject_pointer_exited(h.hud);
                        self.hovered_hud = None;
                        self.vr.update_cursor(None)?;
                    }
                }
            } else {
                debug!(hud = ?h.hud, hand = ?h.hand, x, y, "Inject Slint PointerReleased");
                if let Some(surface) = self.hud_surface(h.hud) {
                    surface.inject_pointer_released(x, y);
                }
            }
        }

        // Thumbstick smooth scrolling (prefer pointing hand's stick; fallback to other hand)
        if !self.interaction.is_dragging() {
            let mut scroll_dy = thumbstick_scroll_delta(hand_state.ui_scroll_y);
            if scroll_dy == 0.0 {
                scroll_dy = thumbstick_scroll_delta(other_hand.ui_scroll_y);
            }
            if scroll_dy != 0.0 {
                if let Some(surface) = self.hud_surface(h.hud) {
                    surface.inject_pointer_scrolled(x, y, 0.0, scroll_dy);
                }
            }
        }

        Ok(())
    }

    fn hud_surface(&self, hud: HudKind) -> Option<&OffscreenSurface> {
        match hud {
            HudKind::Speak => Some(&self.speak_hud.surface),
            HudKind::Translate => Some(&self.translate_hud.surface),
            #[cfg(windows)]
            HudKind::Settings => Some(self.desktop_settings.surface()),
            #[cfg(not(windows))]
            HudKind::Settings => None,
        }
    }

    fn hud_surface_size(&self, hud: HudKind) -> (u32, u32) {
        self.hud_surface(hud)
            .map(|s| (s.width(), s.height()))
            .unwrap_or((840, 720))
    }

    fn inject_pointer_exited(&self, hud: HudKind) {
        if let Some(surface) = self.hud_surface(hud) {
            surface.inject_pointer_exited();
        }
    }

    fn clear_hover(&mut self) {
        if let Some(prev) = self.hovered_hud.take() {
            self.inject_pointer_exited(prev);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thumbstick_scroll_applies_deadzone_and_smooth_curve() {
        assert_eq!(thumbstick_scroll_delta(0.0), 0.0);
        assert_eq!(thumbstick_scroll_delta(0.15), 0.0);
        assert_eq!(thumbstick_scroll_delta(-0.18), 0.0);
        let gentle = thumbstick_scroll_delta(0.5);
        let full = thumbstick_scroll_delta(1.0);
        assert!(gentle > 0.0 && full > gentle);
        assert!((thumbstick_scroll_delta(-1.0) + full).abs() < 1e-5);
    }
}
