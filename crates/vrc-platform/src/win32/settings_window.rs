//! Safe Win32 host window for the desktop settings console.

use anyhow::{anyhow, Result};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{BeginPaint, EndPaint, PAINTSTRUCT};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_F4,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRectEx, CreateWindowExW, DestroyWindow, DispatchMessageW, GetClientRect,
    GetSystemMetrics, IsIconic, LoadCursorW, LoadImageW, PeekMessageW, RegisterClassExW,
    SetForegroundWindow, ShowWindow, TranslateMessage, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT,
    HICON, IDC_ARROW, IMAGE_ICON, LR_SHARED, MSG, PM_REMOVE, SM_CXICON, SM_CXSMICON, SM_CYICON,
    SM_CYSMICON, SW_RESTORE, SW_SHOW, WINDOW_EX_STYLE, WM_CHAR, WM_CLOSE, WM_DESTROY,
    WM_ERASEBKGND, WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE,
    WM_MOUSEWHEEL, WM_PAINT, WM_SETFOCUS, WM_SIZE, WM_SYSKEYDOWN, WM_SYSKEYUP, WNDCLASSEXW,
    WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};

use super::common::{
    dispatch_wnd_proc, is_alt_down, is_ctrl_down, is_shift_down, is_win_down, present_bgra_to_hwnd,
    to_wide, OwnedWindow, WheelAccumulator, WM_MOUSELEAVE,
};

/// Pointer, keyboard, resize, and focus events emitted by [`NativeSettingsWindow`].
#[derive(Debug, Clone)]
pub enum SettingsInputEvent {
    Resized(u32, u32),
    MouseMoved(f32, f32),
    MouseLeftDown(f32, f32),
    MouseLeftUp(f32, f32),
    MouseLeave,
    /// Last client pointer position and accumulated whole vertical wheel notches.
    MouseWheel(f32, f32, i32),
    KeyDown {
        vk: u16,
        ctrl_down: bool,
        alt_down: bool,
        shift_down: bool,
        win_down: bool,
    },
    KeyUp {
        vk: u16,
        ctrl_down: bool,
    },
    CharInput {
        ch: char,
        ctrl_down: bool,
    },
    FocusChanged(bool),
}

struct SettingsWndState {
    closed: bool,
    needs_repaint: bool,
    recording_hotkey: bool,
    pending_high_surrogate: Option<u16>,
    events: Vec<SettingsInputEvent>,
    last_mouse: (f32, f32),
    wheel: WheelAccumulator,
    tracking_leave: bool,
}

impl SettingsWndState {
    fn new() -> Self {
        Self {
            closed: false,
            needs_repaint: true,
            recording_hotkey: false,
            pending_high_surrogate: None,
            events: Vec::with_capacity(32),
            last_mouse: (0.0, 0.0),
            wheel: WheelAccumulator::default(),
            tracking_leave: false,
        }
    }
}

/// Decode a Win32 `WM_CHAR` UTF-16 code unit, combining high/low surrogate pairs so
/// supplementary Unicode characters (Emoji, CJK Extension B+, etc.) are preserved intact.
fn decode_wm_char(pending_high_surrogate: &mut Option<u16>, code: u32) -> Option<char> {
    if (0xD800..=0xDBFF).contains(&code) {
        *pending_high_surrogate = Some(code as u16);
        None
    } else if (0xDC00..=0xDFFF).contains(&code) {
        pending_high_surrogate.take().and_then(|hi| {
            let combined = 0x10000 + (((hi as u32 - 0xD800) << 10) | (code - 0xDC00));
            char::from_u32(combined)
        })
    } else {
        *pending_high_surrogate = None;
        char::from_u32(code)
    }
}

/// Native Win32 control window hosting the software-rendered Slint settings UI.
pub struct NativeSettingsWindow {
    window: OwnedWindow<SettingsWndState>,
    bgra_buf: Vec<u8>,
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    dispatch_wnd_proc::<SettingsWndState>(hwnd, msg, wparam, lparam, |cell| match msg {
        WM_CLOSE => {
            if let Ok(mut s) = cell.try_borrow_mut() {
                s.closed = true;
            }
            // Release borrow before `DestroyWindow` synchronously re-enters `WM_DESTROY`.
            // SAFETY: Destroying our own window in response to WM_CLOSE.
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            Some(LRESULT(0))
        }
        WM_DESTROY => {
            if let Ok(mut s) = cell.try_borrow_mut() {
                s.closed = true;
            }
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
                s.needs_repaint = true;
            }
            Some(LRESULT(0))
        }
        WM_SIZE => {
            let w = (lparam.0 & 0xFFFF) as u32;
            let h = ((lparam.0 >> 16) & 0xFFFF) as u32;
            if w > 0 && h > 0 {
                if let Ok(mut s) = cell.try_borrow_mut() {
                    s.events.push(SettingsInputEvent::Resized(w, h));
                    s.needs_repaint = true;
                }
            }
            Some(LRESULT(0))
        }
        WM_SETFOCUS => {
            if let Ok(mut s) = cell.try_borrow_mut() {
                s.events.push(SettingsInputEvent::FocusChanged(true));
            }
            Some(LRESULT(0))
        }
        WM_KILLFOCUS => {
            if let Ok(mut s) = cell.try_borrow_mut() {
                s.events.push(SettingsInputEvent::FocusChanged(false));
            }
            Some(LRESULT(0))
        }
        WM_MOUSEMOVE => {
            let x = (lparam.0 & 0xFFFF) as i16 as f32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            let need_track = if let Ok(mut s) = cell.try_borrow_mut() {
                s.last_mouse = (x, y);
                s.events.push(SettingsInputEvent::MouseMoved(x, y));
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
                // SAFETY: `tme` is initialized and targets our valid `hwnd`.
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
                s.events.push(SettingsInputEvent::MouseLeave);
            }
            Some(LRESULT(0))
        }
        WM_LBUTTONDOWN => {
            let x = (lparam.0 & 0xFFFF) as i16 as f32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            if let Ok(mut s) = cell.try_borrow_mut() {
                s.last_mouse = (x, y);
                s.events.push(SettingsInputEvent::MouseLeftDown(x, y));
            }
            // SAFETY: Capturing mouse input for our own window.
            unsafe {
                let _ = SetCapture(hwnd);
            }
            Some(LRESULT(0))
        }
        WM_LBUTTONUP => {
            let x = (lparam.0 & 0xFFFF) as i16 as f32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            if let Ok(mut s) = cell.try_borrow_mut() {
                s.last_mouse = (x, y);
                s.events.push(SettingsInputEvent::MouseLeftUp(x, y));
            }
            // SAFETY: Releasing mouse capture on this thread.
            unsafe {
                let _ = ReleaseCapture();
            }
            Some(LRESULT(0))
        }
        WM_MOUSEWHEEL => {
            if let Ok(mut s) = cell.try_borrow_mut() {
                let steps = s.wheel.push(wparam);
                if steps != 0 {
                    let (mx, my) = s.last_mouse;
                    s.events.push(SettingsInputEvent::MouseWheel(mx, my, steps));
                }
            }
            Some(LRESULT(0))
        }
        WM_KEYDOWN => {
            let vk = wparam.0 as u16;
            if let Ok(mut s) = cell.try_borrow_mut() {
                s.events.push(SettingsInputEvent::KeyDown {
                    vk,
                    ctrl_down: is_ctrl_down(),
                    alt_down: is_alt_down(),
                    shift_down: is_shift_down(),
                    win_down: is_win_down(),
                });
            }
            Some(LRESULT(0))
        }
        WM_SYSKEYDOWN => {
            let vk = wparam.0 as u16;
            let alt_down = is_alt_down() || ((lparam.0 & (1 << 29)) != 0);
            if vk == VK_F4.0 && alt_down {
                return None;
            }
            let handled = if let Ok(mut s) = cell.try_borrow_mut() {
                if s.recording_hotkey {
                    s.events.push(SettingsInputEvent::KeyDown {
                        vk,
                        ctrl_down: is_ctrl_down(),
                        alt_down,
                        shift_down: is_shift_down(),
                        win_down: is_win_down(),
                    });
                    true
                } else {
                    false
                }
            } else {
                false
            };
            handled.then_some(LRESULT(0))
        }
        WM_KEYUP | WM_SYSKEYUP => {
            let vk = wparam.0 as u16;
            let recording = if let Ok(mut s) = cell.try_borrow_mut() {
                s.events.push(SettingsInputEvent::KeyUp {
                    vk,
                    ctrl_down: is_ctrl_down(),
                });
                s.recording_hotkey
            } else {
                false
            };
            if msg == WM_SYSKEYUP && !recording {
                None
            } else {
                Some(LRESULT(0))
            }
        }
        WM_CHAR => {
            let code = wparam.0 as u32;
            if let Ok(mut s) = cell.try_borrow_mut() {
                if s.recording_hotkey {
                    // Suppress translated WM_CHAR emitted synchronously for the key combo that
                    // completes hotkey recording so it cannot leak into focused Slint inputs.
                    s.pending_high_surrogate = None;
                } else if let Some(ch) = decode_wm_char(&mut s.pending_high_surrogate, code) {
                    s.events.push(SettingsInputEvent::CharInput {
                        ch,
                        ctrl_down: is_ctrl_down(),
                    });
                }
            }
            Some(LRESULT(0))
        }
        _ => None,
    })
}

impl NativeSettingsWindow {
    pub fn create(width: u32, height: u32, title: &str) -> Result<Self> {
        // SAFETY: Retrieving the current module handle.
        let hmodule = unsafe { GetModuleHandleW(None)? };
        let hinstance: HINSTANCE = hmodule.into();
        let class_name = to_wide("VRCMuteHelperDesktopSettingsClass");
        let title_w = to_wide(title);

        // Win32 MAKEINTRESOURCEW(1): integer resource ID 1 encoded as a pointer
        // (cannot use `ptr::dangling::<u16>()` which evaluates to align_of::<u16>() == 2).
        #[allow(clippy::manual_dangling_ptr)]
        let icon_res = PCWSTR(1usize as *const u16);
        // SAFETY: Loading optional embedded shared icon resource #1 from our own module.
        let hicon_big = unsafe {
            LoadImageW(
                Some(hinstance),
                icon_res,
                IMAGE_ICON,
                GetSystemMetrics(SM_CXICON),
                GetSystemMetrics(SM_CYICON),
                LR_SHARED,
            )
        }
        .map(|h| HICON(h.0))
        .unwrap_or_default();
        // SAFETY: Loading optional small icon resource #1 from our own module.
        let hicon_small = unsafe {
            LoadImageW(
                Some(hinstance),
                icon_res,
                IMAGE_ICON,
                GetSystemMetrics(SM_CXSMICON),
                GetSystemMetrics(SM_CYSMICON),
                LR_SHARED,
            )
        }
        .map(|h| HICON(h.0))
        .unwrap_or(hicon_big);

        // SAFETY: Loading built-in arrow cursor.
        let hcursor = unsafe { LoadCursorW(None, IDC_ARROW)? };
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinstance,
            hIcon: hicon_big,
            hIconSm: hicon_small,
            hCursor: hcursor,
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        // SAFETY: Registering our window class; re-registration error is harmlessly ignored.
        unsafe {
            let _ = RegisterClassExW(&wc);
        }

        let mut rect = RECT {
            left: 0,
            top: 0,
            right: width as i32,
            bottom: height as i32,
        };
        let style = WS_OVERLAPPEDWINDOW | WS_VISIBLE;
        // SAFETY: Computing outer window size for the requested client dimensions.
        unsafe {
            let _ = AdjustWindowRectEx(&mut rect, style, false, WINDOW_EX_STYLE(0));
        }
        let win_w = rect.right - rect.left;
        let win_h = rect.bottom - rect.top;

        // SAFETY: Creating the desktop settings window on the UI thread.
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
            return Err(anyhow!(
                "CreateWindowExW returned null HWND for settings window"
            ));
        }

        // SAFETY: `hwnd` is a freshly created window on this thread whose `wnd_proc` dispatches
        // through `dispatch_wnd_proc::<SettingsWndState>` and whose `GWLP_USERDATA` is 0.
        let window = unsafe { OwnedWindow::attach(hwnd, SettingsWndState::new()) };
        if let Some(live) = window.live_hwnd() {
            // SAFETY: Displaying our newly created live window.
            unsafe {
                let _ = ShowWindow(live, SW_SHOW);
            }
        }

        Ok(Self {
            window,
            bgra_buf: Vec::new(),
        })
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

    pub fn pump_events(&mut self) {
        let mut msg = MSG::default();
        for _ in 0..256 {
            // SAFETY: Draining thread messages with no `RefCell` borrow held.
            let has_msg = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool();
            if !has_msg {
                break;
            }
            // SAFETY: Standard Win32 message translation and dispatch.
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    pub fn is_closed(&self) -> bool {
        self.window.is_destroyed() || self.window.state().borrow().closed
    }

    pub fn set_recording_hotkey(&mut self, recording: bool) {
        self.window.state().borrow_mut().recording_hotkey = recording;
    }

    pub fn bring_to_front(&self) {
        if self.is_closed() {
            return;
        }
        let Some(hwnd) = self.window.live_hwnd() else {
            return;
        };
        // SAFETY: `hwnd` is guaranteed live and no `RefCell` borrow is held.
        unsafe {
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            } else {
                let _ = ShowWindow(hwnd, SW_SHOW);
            }
            let _ = SetForegroundWindow(hwnd);
        }
    }

    pub fn take_needs_repaint(&mut self) -> bool {
        let mut s = self.window.state().borrow_mut();
        let v = s.needs_repaint;
        s.needs_repaint = false;
        v
    }

    pub fn drain_events(&mut self) -> Vec<SettingsInputEvent> {
        std::mem::take(&mut self.window.state().borrow_mut().events)
    }

    pub fn present_rgba(&mut self, width: u32, height: u32, rgba: &[u8]) {
        let Some(expected) = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(4))
        else {
            return;
        };
        if width == 0 || height == 0 || rgba.len() < expected || self.is_closed() {
            return;
        }
        let Some(hwnd) = self.window.live_hwnd() else {
            return;
        };
        if self.bgra_buf.len() != expected {
            self.bgra_buf.resize(expected, 255);
        }
        // Convert premultiplied RGBA8 to opaque BGRA8 for GDI SetDIBitsToDevice.
        for (src, dst) in rgba[..expected]
            .chunks_exact(4)
            .zip(self.bgra_buf.chunks_exact_mut(4))
        {
            dst[0] = src[2];
            dst[1] = src[1];
            dst[2] = src[0];
            dst[3] = 255;
        }

        present_bgra_to_hwnd(hwnd, width, height, &self.bgra_buf);
    }
}

#[cfg(test)]
mod tests {
    use super::decode_wm_char;

    #[test]
    fn decode_wm_char_handles_utf16_surrogate_pairs_and_bmp() {
        let mut hi = None;
        // Normal BMP ASCII & CJK
        assert_eq!(decode_wm_char(&mut hi, 'A' as u32), Some('A'));
        assert_eq!(decode_wm_char(&mut hi, '你' as u32), Some('你'));

        // Emoji U+1F600 😀 = high 0xD83D, low 0xDE00
        assert_eq!(decode_wm_char(&mut hi, 0xD83D), None);
        assert_eq!(decode_wm_char(&mut hi, 0xDE00), Some('😀'));
        assert_eq!(hi, None);

        // CJK Extension B U+20000 𠀀 = high 0xD840, low 0xDC00
        assert_eq!(decode_wm_char(&mut hi, 0xD840), None);
        assert_eq!(decode_wm_char(&mut hi, 0xDC00), Some('𠀀'));

        // Stray low surrogate produces None without panicking
        assert_eq!(decode_wm_char(&mut hi, 0xDC00), None);

        // Interrupted high surrogate followed by BMP resets pending state cleanly
        assert_eq!(decode_wm_char(&mut hi, 0xD83D), None);
        assert_eq!(decode_wm_char(&mut hi, 'x' as u32), Some('x'));
        assert_eq!(hi, None);
    }
}
