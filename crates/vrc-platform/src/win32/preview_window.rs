//! Safe Win32 host window for the desktop 3D preview mode (`--preview`).

use anyhow::{anyhow, Result};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{BeginPaint, EndPaint, PAINTSTRUCT};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_ESCAPE, VK_SPACE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRectEx, CreateWindowExW, DispatchMessageW, GetClientRect, LoadCursorW,
    PeekMessageW, PostQuitMessage, RegisterClassExW, SetCursor, ShowWindow, TranslateMessage,
    CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, HCURSOR, HTCLIENT, IDC_ARROW, IDC_SIZEALL,
    IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE, MA_NOACTIVATE, MSG, PM_NOREMOVE,
    PM_REMOVE, SW_SHOW, WINDOW_EX_STYLE, WM_CAPTURECHANGED, WM_CLOSE, WM_DESTROY, WM_ERASEBKGND,
    WM_KEYDOWN, WM_KILLFOCUS, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE,
    WM_MOUSEWHEEL, WM_PAINT, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR, WM_SIZE, WNDCLASSEXW,
    WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};

use super::common::{
    dispatch_wnd_proc, present_bgra_to_hwnd, to_wide, OwnedWindow, WheelAccumulator, WM_MOUSELEAVE,
};

/// Win32 cursor shape displayed inside the 3D desktop preview window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewCursorShape {
    Arrow,
    SizeWE,
    SizeNS,
    SizeNWSE,
    SizeNESW,
    SizeAll,
}

/// Raw pointer, resize, and keyboard shortcut events emitted by [`PreviewHostWindow`].
#[derive(Debug, Clone, Copy)]
pub enum PreviewRawEvent {
    Quit,
    NeedsRepaint,
    Resized(u32, u32),
    MouseMove(f32, f32),
    MouseLeave,
    LeftButton { x: f32, y: f32, down: bool },
    RightButton { x: f32, y: f32, down: bool },
    /// Accumulated whole vertical wheel notches, positive for upward scrolling.
    Wheel(i32),
    ToggleSpeak,
    ToggleTranslate,
    PushSubtitle,
    ToggleOriginal,
    ResetPoses,
}

struct PreviewWndState {
    events: Vec<PreviewRawEvent>,
    left_down: bool,
    right_down: bool,
    last_mouse: (f32, f32),
    wheel: WheelAccumulator,
    ime_focus_passthrough: bool,
    cursor_shape: PreviewCursorShape,
    tracking_leave: bool,
}

impl PreviewWndState {
    fn new() -> Self {
        Self {
            events: Vec::with_capacity(32),
            left_down: false,
            right_down: false,
            last_mouse: (0.0, 0.0),
            wheel: WheelAccumulator::default(),
            ime_focus_passthrough: false,
            cursor_shape: PreviewCursorShape::Arrow,
            tracking_leave: false,
        }
    }

    fn release_held_buttons(&mut self) {
        let (x, y) = self.last_mouse;
        if self.left_down {
            self.left_down = false;
            self.events
                .push(PreviewRawEvent::LeftButton { x, y, down: false });
        }
        if self.right_down {
            self.right_down = false;
            self.events
                .push(PreviewRawEvent::RightButton { x, y, down: false });
        }
    }
}

/// Native Win32 window hosting the interactive 3D desktop preview compositor.
pub struct PreviewHostWindow {
    window: OwnedWindow<PreviewWndState>,
}

fn client_position(lparam: LPARAM) -> (f32, f32) {
    // Captured mouse coordinates can be negative outside the client area.
    (lparam.0 as i16 as f32, (lparam.0 >> 16) as i16 as f32)
}

fn load_cursor(shape: PreviewCursorShape) -> HCURSOR {
    let id = match shape {
        PreviewCursorShape::Arrow => IDC_ARROW,
        PreviewCursorShape::SizeWE => IDC_SIZEWE,
        PreviewCursorShape::SizeNS => IDC_SIZENS,
        PreviewCursorShape::SizeNWSE => IDC_SIZENWSE,
        PreviewCursorShape::SizeNESW => IDC_SIZENESW,
        PreviewCursorShape::SizeAll => IDC_SIZEALL,
    };
    // SAFETY: Loading a built-in system cursor resource (`None` hInstance).
    unsafe { LoadCursorW(None, id).unwrap_or_default() }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    dispatch_wnd_proc::<PreviewWndState>(hwnd, msg, wparam, lparam, |cell| match msg {
        WM_CLOSE | WM_DESTROY => {
            if let Ok(mut s) = cell.try_borrow_mut() {
                s.events.push(PreviewRawEvent::Quit);
            }
            // SAFETY: Posting WM_QUIT to this UI thread's message queue.
            unsafe { PostQuitMessage(0) };
            Some(LRESULT(0))
        }
        WM_ERASEBKGND => Some(LRESULT(1)),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            // SAFETY: Standard BeginPaint/EndPaint pair inside WM_PAINT.
            unsafe {
                let _ = BeginPaint(hwnd, &mut ps);
                let _ = EndPaint(hwnd, &ps);
            }
            if let Ok(mut s) = cell.try_borrow_mut() {
                s.events.push(PreviewRawEvent::NeedsRepaint);
            }
            Some(LRESULT(0))
        }
        WM_SIZE => {
            let w = (lparam.0 & 0xFFFF) as u32;
            let h = ((lparam.0 >> 16) & 0xFFFF) as u32;
            if w > 0 && h > 0 {
                if let Ok(mut s) = cell.try_borrow_mut() {
                    s.events.push(PreviewRawEvent::Resized(w, h));
                    s.events.push(PreviewRawEvent::NeedsRepaint);
                }
            }
            Some(LRESULT(0))
        }
        WM_MOUSEACTIVATE => {
            let passthrough = cell
                .try_borrow()
                .map(|s| s.ime_focus_passthrough)
                .unwrap_or(false);
            if passthrough && (lparam.0 & 0xFFFF) as u32 == HTCLIENT {
                Some(LRESULT(MA_NOACTIVATE as isize))
            } else {
                None
            }
        }
        WM_MOUSEMOVE => {
            let (x, y) = client_position(lparam);
            let need_track = if let Ok(mut s) = cell.try_borrow_mut() {
                s.last_mouse = (x, y);
                s.events.push(PreviewRawEvent::MouseMove(x, y));
                !s.tracking_leave
            } else {
                false
            };
            if need_track {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                // SAFETY: `tme` is properly sized and targets our valid `hwnd`.
                if unsafe { TrackMouseEvent(&mut tme) }.is_ok() {
                    if let Ok(mut s) = cell.try_borrow_mut() {
                        s.tracking_leave = true;
                    }
                }
            }
            Some(LRESULT(0))
        }
        WM_MOUSELEAVE => {
            if let Ok(mut s) = cell.try_borrow_mut() {
                s.tracking_leave = false;
                if !s.left_down && !s.right_down {
                    s.events.push(PreviewRawEvent::MouseLeave);
                }
            }
            Some(LRESULT(0))
        }
        WM_LBUTTONDOWN | WM_LBUTTONUP => {
            let down = msg == WM_LBUTTONDOWN;
            let (x, y) = client_position(lparam);
            let release = if let Ok(mut s) = cell.try_borrow_mut() {
                s.last_mouse = (x, y);
                s.left_down = down;
                s.events.push(PreviewRawEvent::LeftButton { x, y, down });
                !down && !s.right_down
            } else {
                false
            };
            if down {
                // SAFETY: Capturing mouse input for our own window.
                unsafe {
                    let _ = SetCapture(hwnd);
                }
            } else if release {
                // SAFETY: Releasing mouse capture on this thread.
                unsafe {
                    let _ = ReleaseCapture();
                }
            }
            Some(LRESULT(0))
        }
        WM_RBUTTONDOWN | WM_RBUTTONUP => {
            let down = msg == WM_RBUTTONDOWN;
            let (x, y) = client_position(lparam);
            let release = if let Ok(mut s) = cell.try_borrow_mut() {
                s.last_mouse = (x, y);
                s.right_down = down;
                s.events.push(PreviewRawEvent::RightButton { x, y, down });
                !down && !s.left_down
            } else {
                false
            };
            if down {
                // SAFETY: Capturing mouse input for our own window.
                unsafe {
                    let _ = SetCapture(hwnd);
                }
            } else if release {
                // SAFETY: Releasing mouse capture on this thread.
                unsafe {
                    let _ = ReleaseCapture();
                }
            }
            Some(LRESULT(0))
        }
        WM_CAPTURECHANGED | WM_KILLFOCUS => {
            if let Ok(mut s) = cell.try_borrow_mut() {
                s.release_held_buttons();
            }
            Some(LRESULT(0))
        }
        WM_MOUSEWHEEL => {
            if let Ok(mut s) = cell.try_borrow_mut() {
                let steps = s.wheel.push(wparam);
                if steps != 0 {
                    s.events.push(PreviewRawEvent::Wheel(steps));
                }
            }
            Some(LRESULT(0))
        }
        WM_SETCURSOR => {
            if (lparam.0 & 0xFFFF) as u32 == HTCLIENT {
                let shape = cell
                    .try_borrow()
                    .map(|s| s.cursor_shape)
                    .unwrap_or(PreviewCursorShape::Arrow);
                // SAFETY: Setting a loaded system cursor handle.
                unsafe {
                    SetCursor(Some(load_cursor(shape)));
                }
                Some(LRESULT(1))
            } else {
                None
            }
        }
        WM_KEYDOWN => {
            let vk = wparam.0 as u16;
            let quit = vk == VK_ESCAPE.0;
            if let Ok(mut s) = cell.try_borrow_mut() {
                if quit {
                    s.events.push(PreviewRawEvent::Quit);
                } else if vk == b'1' as u16 {
                    s.events.push(PreviewRawEvent::ToggleSpeak);
                } else if vk == b'2' as u16 {
                    s.events.push(PreviewRawEvent::ToggleTranslate);
                } else if vk == VK_SPACE.0 || vk == 0xBB {
                    s.events.push(PreviewRawEvent::PushSubtitle);
                } else if vk == b'O' as u16 {
                    s.events.push(PreviewRawEvent::ToggleOriginal);
                } else if vk == b'R' as u16 {
                    s.events.push(PreviewRawEvent::ResetPoses);
                }
            }
            if quit {
                // SAFETY: Posting WM_QUIT to this UI thread's message queue.
                unsafe { PostQuitMessage(0) };
            }
            Some(LRESULT(0))
        }
        _ => None,
    })
}

impl PreviewHostWindow {
    pub fn create(client_w: u32, client_h: u32, title: &str) -> Result<Self> {
        // SAFETY: Retrieving the current executable's module handle.
        let hmodule = unsafe { GetModuleHandleW(None)? };
        let hinstance: HINSTANCE = hmodule.into();
        let class_name = to_wide("VRCMuteHelperDesktopPreviewClass");
        let title_w = to_wide(title);

        // SAFETY: Loading standard arrow cursor.
        let hcursor = unsafe { LoadCursorW(None, IDC_ARROW)? };
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinstance,
            hCursor: hcursor,
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        // SAFETY: `wc` is valid and `class_name` stays alive across registration.
        unsafe {
            let _ = RegisterClassExW(&wc);
        }

        let mut rect = RECT {
            left: 0,
            top: 0,
            right: client_w as i32,
            bottom: client_h as i32,
        };
        let style = WS_OVERLAPPEDWINDOW | WS_VISIBLE;
        // SAFETY: Adjusting client rect to full window dimensions.
        unsafe {
            let _ = AdjustWindowRectEx(&mut rect, style, false, WINDOW_EX_STYLE(0));
        }
        let win_w = rect.right - rect.left;
        let win_h = rect.bottom - rect.top;

        // SAFETY: Creating a top-level window with our registered class and valid UTF-16 strings.
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(class_name.as_ptr()),
                PCWSTR(title_w.as_ptr()),
                style,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                win_w,
                win_h,
                None,
                None,
                Some(hinstance),
                None,
            )?
        };
        if hwnd.0.is_null() {
            return Err(anyhow!("CreateWindowExW returned null HWND"));
        }

        // SAFETY: `hwnd` is a freshly created window on this thread whose `wnd_proc` dispatches
        // through `dispatch_wnd_proc::<PreviewWndState>` and whose `GWLP_USERDATA` is 0.
        let window = unsafe { OwnedWindow::attach(hwnd, PreviewWndState::new()) };
        if let Some(live) = window.live_hwnd() {
            // SAFETY: Showing our newly created live window.
            unsafe {
                let _ = ShowWindow(live, SW_SHOW);
            }
        }

        Ok(Self { window })
    }

    pub fn client_size(&self) -> (u32, u32) {
        let Some(hwnd) = self.window.live_hwnd() else {
            return (1, 1);
        };
        let mut rc = RECT::default();
        // SAFETY: `hwnd` is guaranteed live by `OwnedWindow::live_hwnd`.
        unsafe {
            let _ = GetClientRect(hwnd, &mut rc);
        }
        (
            (rc.right - rc.left).max(1) as u32,
            (rc.bottom - rc.top).max(1) as u32,
        )
    }

    pub fn pump_events(&mut self) -> Vec<PreviewRawEvent> {
        let mut msg = MSG::default();
        let mut has_pointer_edges = false;
        for _ in 0..256 {
            // Settings and IME share this thread's queue. Keep a click batch
            // together, but do not let a later layout hotkey overtake it.
            // SAFETY: Peeking messages on the current UI thread without borrowing `self.window.state()`.
            let peek_stop = has_pointer_edges
                && unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE) }.as_bool()
                && Some(msg.hwnd) == self.window.live_hwnd()
                && matches!(msg.message, WM_KEYDOWN | WM_SIZE);
            if peek_stop {
                break;
            }
            // SAFETY: Removing and dispatching the next queued message on this UI thread.
            let has_msg = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool();
            if !has_msg {
                break;
            }
            // SAFETY: Standard Win32 message translation and dispatch (no `RefCell` borrow held).
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            has_pointer_edges |= Some(msg.hwnd) == self.window.live_hwnd()
                && matches!(msg.message, WM_LBUTTONDOWN | WM_LBUTTONUP | WM_MOUSEWHEEL);
        }
        std::mem::take(&mut self.window.state().borrow_mut().events)
    }

    pub fn set_ime_focus_passthrough(&mut self, passthrough: bool) {
        self.window.state().borrow_mut().ime_focus_passthrough = passthrough;
    }

    pub fn set_cursor_shape(&mut self, shape: PreviewCursorShape) {
        let changed = {
            let mut s = self.window.state().borrow_mut();
            if s.cursor_shape != shape {
                s.cursor_shape = shape;
                true
            } else {
                false
            }
        };
        if changed {
            // SAFETY: Setting a loaded system cursor handle.
            unsafe {
                SetCursor(Some(load_cursor(shape)));
            }
        }
    }

    pub fn present_bgra(&self, width: u32, height: u32, bgra: &[u8]) {
        let Some(hwnd) = self.window.live_hwnd() else {
            return;
        };
        present_bgra_to_hwnd(hwnd, width, height, bgra);
    }
}
