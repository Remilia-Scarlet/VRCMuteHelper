//! Win32 preview window adapter wrapping [`PreviewHostWindow`] for event pumping and BGRA presentation.

use anyhow::Result;
use vrc_platform::win32::preview_window::{
    PreviewCursorShape, PreviewHostWindow, PreviewRawEvent,
};

use super::input::PointerQueue;
use super::pointer::CursorShape;

pub struct WindowEvents {
    pub quit: bool,
    pub resized: Option<(u32, u32)>,
    pub pointer: PointerQueue,
    right_down: bool,
    pub toggle_speak: bool,
    pub toggle_translate: bool,
    pub push_subtitle: bool,
    pub toggle_original: bool,
    pub reset_poses: bool,
    pub needs_repaint: bool,
    pub ime_focus_passthrough: bool,
}

impl WindowEvents {
    fn new() -> Self {
        Self {
            quit: false,
            resized: None,
            pointer: PointerQueue::default(),
            right_down: false,
            toggle_speak: false,
            toggle_translate: false,
            push_subtitle: false,
            toggle_original: false,
            reset_poses: false,
            needs_repaint: true,
            ime_focus_passthrough: false,
        }
    }
}

pub struct PreviewWindow {
    host: PreviewHostWindow,
    state: WindowEvents,
}

fn to_platform_cursor(shape: CursorShape) -> PreviewCursorShape {
    match shape {
        CursorShape::Arrow => PreviewCursorShape::Arrow,
        CursorShape::SizeWE => PreviewCursorShape::SizeWE,
        CursorShape::SizeNS => PreviewCursorShape::SizeNS,
        CursorShape::SizeNWSE => PreviewCursorShape::SizeNWSE,
        CursorShape::SizeNESW => PreviewCursorShape::SizeNESW,
        CursorShape::SizeAll => PreviewCursorShape::SizeAll,
    }
}

impl PreviewWindow {
    pub fn create(client_w: u32, client_h: u32, title: &str) -> Result<Self> {
        let host = PreviewHostWindow::create(client_w, client_h, title)?;
        Ok(Self {
            host,
            state: WindowEvents::new(),
        })
    }

    pub fn client_size(&self) -> (u32, u32) {
        self.host.client_size()
    }

    pub fn pump_events(&mut self) {
        self.host
            .set_ime_focus_passthrough(self.state.ime_focus_passthrough);
        for ev in self.host.pump_events() {
            match ev {
                PreviewRawEvent::Quit => self.state.quit = true,
                PreviewRawEvent::NeedsRepaint => self.state.needs_repaint = true,
                PreviewRawEvent::Resized(w, h) => self.state.resized = Some((w, h)),
                PreviewRawEvent::MouseMove(x, y) => self.state.pointer.move_to(Some((x, y))),
                PreviewRawEvent::MouseLeave => {
                    if !self.state.pointer.left_down() && !self.state.right_down {
                        self.state.pointer.move_to(None);
                    }
                }
                PreviewRawEvent::LeftButton { x, y, down } => {
                    self.state.pointer.left_button((x, y), down);
                }
                PreviewRawEvent::RightButton { x, y, down } => {
                    self.state.pointer.move_to(Some((x, y)));
                    self.state.right_down = down;
                }
                PreviewRawEvent::Wheel(steps) => self.state.pointer.wheel(steps),
                PreviewRawEvent::ToggleSpeak => self.state.toggle_speak = true,
                PreviewRawEvent::ToggleTranslate => self.state.toggle_translate = true,
                PreviewRawEvent::PushSubtitle => self.state.push_subtitle = true,
                PreviewRawEvent::ToggleOriginal => self.state.toggle_original = true,
                PreviewRawEvent::ResetPoses => self.state.reset_poses = true,
            }
        }
    }

    pub fn events(&mut self) -> &mut WindowEvents {
        &mut self.state
    }

    pub fn set_cursor_shape(&mut self, shape: CursorShape) {
        self.host.set_cursor_shape(to_platform_cursor(shape));
    }

    pub fn present_bgra(&self, width: u32, height: u32, bgra: &[u8]) {
        self.host.present_bgra(width, height, bgra);
    }
}
