//! Native Win32 transparent layered floating overlays and global hotkeys for VRChat Desktop Mode.
//!
//! All Win32/GDI/IMM32 FFI calls are delegated to `vrc-platform::win32`.

#![cfg(windows)]

use std::cell::Cell;
use std::time::{Duration, Instant};

use anyhow::Result;
use tracing::debug;
use vrc_core::{DesktopWindowRect, HudKind};
use vrc_platform::win32::layered_window::{
    cursor_screen_pos, LayeredCursorKind, LayeredWindowEvent, NativeLayeredWindow,
};
use vrc_render::OffscreenSurface;

mod geometry;
mod hotkeys;
mod input;
mod presentation;

pub use geometry::resolve_desktop_rect;
pub use hotkeys::{DesktopHotkeyEvent, GlobalHotkeyHost};
pub use input::{is_nav_or_edit_vk, map_vk_to_slint_key, OverlayTextEvent};
pub use vrc_platform::win32::layered_window::primary_work_area;

use geometry::{
    anchored_present_pos, classify_edges, cursor_for_edges, is_in_header_drag_zone,
    min_size_for_hud, ActiveDrag, MAX_OVERLAY_H, MAX_OVERLAY_W, RESIZE_BORDER_PX,
};
use presentation::PresentState;

const OVERLAY_LIVE_RESIZE_INTERVAL: Duration = Duration::from_millis(50);

/// Outcome of a single desktop overlay tick so the caller can sync UI / persist config.
#[derive(Debug, Default)]
pub struct OverlayTickResult {
    /// Set when a move/resize drag finishes and the updated rectangle should be saved.
    pub committed_rect: Option<(i32, i32, u32, u32)>,
    /// Current resize-border highlight state (`true` when hovering or dragging a resize edge).
    pub resize_highlight: bool,
    /// Ordered text-editing / IME / focus events captured during this tick.
    pub text_events: Vec<OverlayTextEvent>,
}

/// A borderless, per-pixel alpha transparent floating Win32 window hosting a Slint HUD.
pub struct LayeredHudWindow {
    hud: HudKind,
    native: NativeLayeredWindow,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    visible: bool,
    always_on_top: bool,
    click_through: bool,
    opacity: f32,
    drag: Option<ActiveDrag>,
    resize_highlight: bool,
    last_live_resize: Instant,
    present_state: PresentState,
}

impl LayeredHudWindow {
    pub fn create(
        hud: HudKind,
        rect: &DesktopWindowRect,
        opacity: f32,
        always_on_top: bool,
    ) -> Result<Self> {
        let (x, y, width, height) = resolve_desktop_rect(hud, rect);
        let title = match hud {
            HudKind::Speak => "VRCMuteHelper Speak Overlay",
            HudKind::Translate => "VRCMuteHelper Translate Overlay",
            HudKind::Settings => "VRCMuteHelper Settings Overlay",
        };
        let native = NativeLayeredWindow::create(
            title,
            x,
            y,
            width,
            height,
            RESIZE_BORDER_PX,
            always_on_top,
            rect.locked,
        )?;

        Ok(Self {
            hud,
            native,
            x,
            y,
            width,
            height,
            visible: false,
            always_on_top,
            click_through: rect.locked,
            opacity: opacity.clamp(0.25, 1.0),
            drag: None,
            resize_highlight: false,
            last_live_resize: Instant::now() - OVERLAY_LIVE_RESIZE_INTERVAL,
            present_state: PresentState::Forced,
        })
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn set_visible(&mut self, visible: bool) {
        if self.visible == visible {
            return;
        }
        self.visible = visible;
        if visible {
            self.native.show_no_activate(self.always_on_top);
            self.present_state = PresentState::Forced;
        } else {
            self.drag = None;
            if self.native.has_focus() {
                self.exit_text_edit_and_restore_focus();
            }
            self.native.hide();
        }
    }

    pub fn set_always_on_top(&mut self, topmost: bool) {
        if self.always_on_top == topmost {
            return;
        }
        self.always_on_top = topmost;
        self.native.apply_z_order(topmost);
    }

    pub fn hwnd_raw(&self) -> isize {
        self.native.hwnd_raw()
    }

    /// Returns `true` when the overlay is visible, unlocked, and the cursor is currently over it.
    pub fn is_hovered(&self) -> bool {
        self.visible && !self.click_through && self.native.is_tracking_leave()
    }

    /// Returns `true` when this desktop overlay currently owns Win32 keyboard focus.
    pub fn has_focus(&self) -> bool {
        self.visible && !self.click_through && self.native.has_focus()
    }

    /// Enable or disable click-to-activate text editing on this overlay (used by desktop Speak HUD
    /// when `auto_send` is off and the window is unlocked).
    pub fn set_text_edit_enabled(&mut self, enabled: bool) {
        let effective = enabled && self.hud == HudKind::Speak && !self.click_through;
        if self.native.allow_text_edit() == effective {
            return;
        }
        if !effective && self.native.has_focus() {
            self.exit_text_edit_and_restore_focus();
        }
        self.native.set_text_edit_style(effective);
    }

    /// Update the client-area rectangle `(x, y, w, h)` of the editable text box so only clicks
    /// inside this region activate the overlay and display an I-beam cursor.
    pub fn set_edit_rect(&mut self, x: f32, y: f32, w: f32, h: f32) {
        self.native.set_edit_rect((x, y, w, h));
    }

    /// Update the caret position in client-area logical pixels for positioning the Windows IME
    /// composition/candidate popup next to the active text cursor.
    pub fn set_ime_caret_pos(&mut self, x: i32, y: i32) {
        self.native.set_ime_caret_pos(x, y);
    }

    /// Exit text editing cleanly, cancel any active IME composition, and return foreground focus
    /// to the previously active application window (typically VRChat).
    pub fn exit_text_edit_and_restore_focus(&mut self) {
        self.native.exit_text_edit_and_restore_focus();
    }

    pub fn set_click_through(&mut self, click_through: bool, surface: &OffscreenSurface) {
        if self.click_through == click_through {
            return;
        }
        self.click_through = click_through;
        if click_through {
            if self.native.has_focus() {
                self.exit_text_edit_and_restore_focus();
            }
            self.drag = None;
            self.resize_highlight = false;
            surface.inject_pointer_exited();
        }
        self.native.set_click_through_style(click_through);
    }

    pub fn set_opacity(&mut self, opacity: f32) {
        let clamped = opacity.clamp(0.25, 1.0);
        if (self.opacity - clamped).abs() > 0.001 {
            self.opacity = clamped;
            self.present_state = PresentState::Forced;
        }
    }

    pub fn set_rect(
        &mut self,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        surface: &mut OffscreenSurface,
    ) {
        let (min_w, min_h) = min_size_for_hud(self.hud);
        self.x = x;
        self.y = y;
        self.width = width.clamp(min_w, MAX_OVERLAY_W);
        self.height = height.clamp(min_h, MAX_OVERLAY_H);
        surface.resize(self.width, self.height);
        self.present_state = PresentState::Forced;
        self.native
            .set_bounds(self.x, self.y, self.width, self.height);
    }

    /// Process Win32 input events, handle drag-move / edge-resize / Slint pointer forwarding,
    /// and upload dirty Slint frames via `UpdateLayeredWindow`.
    pub fn tick(
        &mut self,
        surface: &mut OffscreenSurface,
        drag_surface_flag: &Cell<bool>,
    ) -> OverlayTickResult {
        let mut out = OverlayTickResult {
            committed_rect: None,
            resize_highlight: self.resize_highlight,
            text_events: Vec::new(),
        };

        let events = self.native.drain_events();
        if !self.visible {
            return out;
        }

        if !self.click_through {
            for ev in events {
                match ev {
                    LayeredWindowEvent::MouseMoved(lx, ly) => {
                        if let Some(drag) = self.drag {
                            self.update_drag(drag, surface);
                        } else {
                            let edges =
                                classify_edges(lx, ly, self.width as f32, self.height as f32);
                            if edges.any() {
                                self.native.set_cursor(cursor_for_edges(edges));
                                self.resize_highlight = true;
                            } else if is_in_header_drag_zone(self.hud, lx, ly, self.width as f32) {
                                self.native.set_cursor(LayeredCursorKind::SizeAll);
                                self.resize_highlight = false;
                            } else if self.native.point_in_edit_rect(lx, ly) {
                                self.native.set_cursor(LayeredCursorKind::IBeam);
                                self.resize_highlight = false;
                            } else {
                                self.native.set_cursor(LayeredCursorKind::Arrow);
                                self.resize_highlight = false;
                            }
                            surface.inject_pointer_moved(lx, ly);
                        }
                    }
                    LayeredWindowEvent::MouseLeftDown(lx, ly) => {
                        if self.drag.is_some() {
                            continue;
                        }
                        let edges = classify_edges(lx, ly, self.width as f32, self.height as f32);
                        if edges.any() {
                            if let Some(cur) = cursor_screen_pos() {
                                self.drag = Some(ActiveDrag::Resize {
                                    edges,
                                    start_cursor: cur,
                                    start_rect: (self.x, self.y, self.width, self.height),
                                });
                                self.resize_highlight = true;
                                surface.inject_pointer_exited();
                            }
                        } else {
                            if self.native.point_in_edit_rect(lx, ly) {
                                out.text_events.push(OverlayTextEvent::EditorPointerDown);
                            }
                            drag_surface_flag.set(false);
                            surface.inject_pointer_moved(lx, ly);
                            surface.inject_pointer_pressed(lx, ly);
                            if drag_surface_flag.replace(false) {
                                if let Some(cur) = cursor_screen_pos() {
                                    self.drag = Some(ActiveDrag::Move {
                                        start_cursor: cur,
                                        start_pos: (self.x, self.y),
                                        by_right_button: false,
                                    });
                                    self.native.set_cursor(LayeredCursorKind::SizeAll);
                                    surface.inject_pointer_exited();
                                }
                            }
                        }
                    }
                    LayeredWindowEvent::MouseLeftUp(lx, ly) => {
                        if self.drag.is_some_and(|d| !d.is_right_button()) {
                            if let Some(drag) = self.drag.take() {
                                self.finish_drag(drag, surface, &mut out);
                            }
                        } else if self.drag.is_none() {
                            surface.inject_pointer_moved(lx, ly);
                            surface.inject_pointer_released(lx, ly);
                        }
                    }
                    LayeredWindowEvent::MouseRightDown => {
                        if self.drag.is_none() {
                            if let Some(cur) = cursor_screen_pos() {
                                self.drag = Some(ActiveDrag::Move {
                                    start_cursor: cur,
                                    start_pos: (self.x, self.y),
                                    by_right_button: true,
                                });
                                self.native.set_cursor(LayeredCursorKind::SizeAll);
                                surface.inject_pointer_exited();
                            }
                        }
                    }
                    LayeredWindowEvent::MouseRightUp => {
                        if self.drag.is_some_and(ActiveDrag::is_right_button) {
                            if let Some(drag) = self.drag.take() {
                                self.finish_drag(drag, surface, &mut out);
                            }
                        }
                    }
                    LayeredWindowEvent::MouseLeave => {
                        if self.drag.is_none() {
                            self.resize_highlight = false;
                            self.native.set_cursor(LayeredCursorKind::Arrow);
                            surface.inject_pointer_exited();
                        }
                    }
                    LayeredWindowEvent::MouseWheel(lx, ly, steps) => {
                        if self.drag.is_none() {
                            surface.inject_pointer_scrolled(lx, ly, 0.0, steps as f32 * 40.0);
                        }
                    }
                    LayeredWindowEvent::Text(event) => {
                        if let OverlayTextEvent::FocusChanged(active) = &event {
                            surface.inject_window_active(*active);
                            if !active {
                                surface.inject_key_released(vrc_render::Key::Control.into());
                                surface.inject_key_released(vrc_render::Key::Shift.into());
                            }
                        }
                        out.text_events.push(event);
                    }
                }
            }
        }

        self.present_if_dirty(surface);

        out.resize_highlight = self.resize_highlight;
        out
    }

    /// Re-render and upload the layered window immediately if post-tick UI updates (such as
    /// inline IME preedit/commit or speech insertion) marked the Slint surface dirty.
    pub fn present_if_dirty(&mut self, surface: &mut OffscreenSurface) {
        if !self.visible {
            return;
        }
        let redrawn = surface.render_if_needed().is_some();
        let present_pos = anchored_present_pos(
            (self.x, self.y, self.width, self.height),
            (surface.width(), surface.height()),
            self.drag,
        );
        self.present_state.present_if_needed(self.hud, redrawn, || {
            self.native.present_rgba(
                present_pos,
                surface.width(),
                surface.height(),
                self.opacity,
                surface.rgba_bytes(),
            )
        });
    }

    fn update_drag(&mut self, drag: ActiveDrag, surface: &mut OffscreenSurface) {
        let Some((cx, cy)) = cursor_screen_pos() else {
            return;
        };
        match drag {
            ActiveDrag::Move {
                start_cursor: (sx, sy),
                start_pos: (ox, oy),
                ..
            } => {
                let nx = ox + (cx - sx);
                let ny = oy + (cy - sy);
                if nx != self.x || ny != self.y {
                    self.x = nx;
                    self.y = ny;
                    self.native.set_position(self.x, self.y);
                }
            }
            ActiveDrag::Resize {
                edges,
                start_cursor: (sx, sy),
                start_rect,
            } => {
                (self.x, self.y, self.width, self.height) =
                    edges.resize(self.hud, start_rect, (cx - sx, cy - sy));
                self.native.set_logical_size(self.width, self.height);
                if self.last_live_resize.elapsed() >= OVERLAY_LIVE_RESIZE_INTERVAL {
                    surface.resize(self.width, self.height);
                    self.present_state = PresentState::Forced;
                    self.last_live_resize = Instant::now();
                }
            }
        }
    }

    fn finish_drag(
        &mut self,
        drag: ActiveDrag,
        surface: &mut OffscreenSurface,
        out: &mut OverlayTickResult,
    ) {
        self.update_drag(drag, surface);
        if matches!(drag, ActiveDrag::Resize { .. }) {
            surface.resize(self.width, self.height);
            self.present_state = PresentState::Forced;
        }
        self.resize_highlight = false;
        self.native.set_cursor(LayeredCursorKind::Arrow);
        out.committed_rect = Some((self.x, self.y, self.width, self.height));
        debug!(
            hud = ?self.hud,
            x = self.x,
            y = self.y,
            w = self.width,
            h = self.height,
            "Committed desktop overlay rect"
        );
    }
}
