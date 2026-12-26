//! Safe Win32 per-pixel alpha layered floating window (`UpdateLayeredWindow` + DIBSection + IMM32).

use std::ffi::c_void;

use anyhow::{anyhow, ensure, Context, Result};
use windows::core::{BOOL, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, EnumDisplayMonitors,
    GetMonitorInfoW, ScreenToClient, SelectObject, AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ, HMONITOR,
    MONITORINFO,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::Ime::{
    ImmGetContext, ImmNotifyIME, ImmReleaseContext, ImmSetCandidateWindow,
    ImmSetCompositionWindow, CANDIDATEFORM, CFS_EXCLUDE, CFS_POINT, COMPOSITIONFORM, CPS_CANCEL,
    GCS_COMPSTR, GCS_RESULTSTR, ISC_SHOWUICOMPOSITIONWINDOW, NI_COMPOSITIONSTR,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, ReleaseCapture, SetCapture, SetFocus, TrackMouseEvent, TME_LEAVE,
    TRACKMOUSEEVENT, VK_ESCAPE, VK_LBUTTON, VK_MBUTTON, VK_PROCESSKEY, VK_RBUTTON, VK_RETURN,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, GetCursorPos, GetForegroundWindow, GetWindowLongW, IsWindow,
    IsWindowVisible, LoadCursorW, RegisterClassExW, SetCursor, SetForegroundWindow, SetWindowLongW,
    SetWindowPos, ShowWindow, SystemParametersInfoW, UpdateLayeredWindow, CS_HREDRAW, CS_VREDRAW,
    GWL_EXSTYLE, HCURSOR, HTCLIENT, HWND_NOTOPMOST, HWND_TOPMOST, IDC_ARROW, IDC_IBEAM,
    IDC_SIZEALL, IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE, MA_ACTIVATE, MA_NOACTIVATE,
    SPI_GETWORKAREA, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
    SW_HIDE, SW_SHOWNOACTIVATE, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, ULW_ALPHA, WM_CAPTURECHANGED,
    WM_CHAR, WM_CLOSE, WM_DESTROY, WM_IME_COMPOSITION, WM_IME_ENDCOMPOSITION, WM_IME_SETCONTEXT,
    WM_IME_STARTCOMPOSITION, WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR,
    WM_SETFOCUS, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};

use super::common::{
    dispatch_wnd_proc, is_alt_down, is_ctrl_down, is_shift_down, read_ime_comp_string, to_wide,
    OwnedWindow, WheelAccumulator, WM_MOUSELEAVE,
};

/// Win32 cursor shape displayed over a desktop layered HUD overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayeredCursorKind {
    Arrow,
    IBeam,
    SizeAll,
    SizeWE,
    SizeNS,
    SizeNWSE,
    SizeNESW,
}

/// High-level text editing, keyboard, and IME events in strict Win32 arrival (FIFO) order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverlayTextEvent {
    FocusChanged(bool),
    SubmitRequested,
    EscapeRequested,
    NewlineRequested,
    KeyDown { vk: u16, ctrl_down: bool },
    KeyUp { vk: u16, ctrl_down: bool },
    CharInput(char),
    ImeStart,
    ImePreedit(String),
    ImeCommit(String),
    ImeEnd,
    EditorPointerDown,
}

/// Pointer and keyboard/IME events emitted by a [`NativeLayeredWindow`].
#[derive(Debug, Clone)]
pub enum LayeredWindowEvent {
    MouseMoved(f32, f32),
    MouseLeftDown(f32, f32),
    MouseLeftUp(f32, f32),
    MouseRightDown,
    MouseRightUp,
    MouseLeave,
    /// Last client pointer position and accumulated whole vertical wheel notches.
    MouseWheel(f32, f32, i32),
    Text(OverlayTextEvent),
}

struct LayeredWndState {
    events: Vec<LayeredWindowEvent>,
    last_mouse: (f32, f32),
    wheel: WheelAccumulator,
    left_down: bool,
    right_down: bool,
    tracking_leave: bool,
    cursor: LayeredCursorKind,
    width: u32,
    height: u32,
    resize_border_px: f32,
    allow_text_edit: bool,
    edit_rect: (f32, f32, f32, f32),
    ime_caret_pos: (i32, i32),
    has_focus: bool,
    ime_composing: bool,
    prev_foreground: isize,
    pending_high_surrogate: Option<u16>,
}

impl LayeredWndState {
    fn new(width: u32, height: u32, resize_border_px: f32) -> Self {
        Self {
            events: Vec::with_capacity(32),
            last_mouse: (0.0, 0.0),
            wheel: WheelAccumulator::default(),
            left_down: false,
            right_down: false,
            tracking_leave: false,
            cursor: LayeredCursorKind::Arrow,
            width,
            height,
            resize_border_px,
            allow_text_edit: false,
            edit_rect: (0.0, 0.0, 0.0, 0.0),
            ime_caret_pos: (24, 96),
            has_focus: false,
            ime_composing: false,
            prev_foreground: 0,
            pending_high_surrogate: None,
        }
    }

    fn push_text(&mut self, event: OverlayTextEvent) {
        self.events.push(LayeredWindowEvent::Text(event));
    }

    fn point_on_resize_edge(&self, x: f32, y: f32) -> bool {
        let w = self.width as f32;
        let h = self.height as f32;
        let b = self.resize_border_px;
        x < b || x >= (w - b).max(0.0) || y < b || y >= (h - b).max(0.0)
    }

    fn point_in_edit_rect(&self, x: f32, y: f32) -> bool {
        if !self.allow_text_edit {
            return false;
        }
        let (rx, ry, rw, rh) = self.edit_rect;
        if rw <= 0.0 || rh <= 0.0 {
            return false;
        }
        x >= rx && x <= rx + rw && y >= ry && y <= ry + rh
    }
}

/// Primary monitor usable work area (excluding Windows taskbar).
pub fn primary_work_area() -> (i32, i32, i32, i32) {
    let mut rc = RECT::default();
    // SAFETY: `rc` is a valid `RECT` output parameter for `SPI_GETWORKAREA`.
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some((&mut rc as *mut RECT).cast::<c_void>()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .is_ok();
    if ok {
        (rc.left, rc.top, rc.right, rc.bottom)
    } else {
        (0, 0, 1920, 1040)
    }
}

/// Enumerate usable work areas (`(left, top, right, bottom)`) for all currently connected
/// display monitors. Falls back to `[primary_work_area()]` if enumeration yields no entries.
pub fn monitor_work_areas() -> Vec<(i32, i32, i32, i32)> {
    unsafe extern "system" fn enum_proc(
        monitor: HMONITOR,
        _hdc: HDC,
        _clip: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if data.0 == 0 {
                return;
            }
            let mut info = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            // SAFETY: `monitor` is supplied by Windows during `EnumDisplayMonitors`, and
            // `info` is stack-allocated with `cbSize` initialized to `size_of::<MONITORINFO>()`.
            let ok = unsafe { GetMonitorInfoW(monitor, &mut info).as_bool() };
            if ok {
                // SAFETY: `data.0` carries the `&mut Vec<_>` pointer created on the caller's
                // stack inside `monitor_work_areas()`, which outlives this synchronous callback
                // and has no aliasing references while `EnumDisplayMonitors` runs on this thread.
                let out = unsafe { &mut *(data.0 as *mut Vec<(i32, i32, i32, i32)>) };
                let rc = info.rcWork;
                out.push((rc.left, rc.top, rc.right, rc.bottom));
            }
        }));
        BOOL(1)
    }

    let mut areas: Vec<(i32, i32, i32, i32)> = Vec::new();
    let ptr = (&mut areas as *mut Vec<(i32, i32, i32, i32)>) as isize;
    // SAFETY: `enum_proc` is a valid `MONITORENUMPROC` that catches panics, and `areas`
    // remains alive and exclusively borrowed for the synchronous `EnumDisplayMonitors` call.
    let _ = unsafe { EnumDisplayMonitors(None, None, Some(enum_proc), LPARAM(ptr)) };
    if areas.is_empty() {
        areas.push(primary_work_area());
    }
    areas
}

/// Current cursor position in screen pixels.
pub fn cursor_screen_pos() -> Option<(i32, i32)> {
    let mut pt = POINT::default();
    // SAFETY: `pt` is a valid output `POINT`.
    unsafe { GetCursorPos(&mut pt) }.ok().map(|()| (pt.x, pt.y))
}

/// Returns `true` if any primary physical mouse button (left, right, or middle) is currently held.
///
/// Used by locked desktop overlays to avoid disarming click-through when the user sweeps across
/// the unlock button while holding a mouse button in an underlying game (e.g., turning the camera).
pub fn any_mouse_button_down() -> bool {
    let is_down = |vk: i32| -> bool {
        // SAFETY: `GetAsyncKeyState` is thread-safe and valid for any virtual-key code; it reads
        // global async key state without dereferencing caller memory.
        let state = unsafe { GetAsyncKeyState(vk) };
        (state as u16 & 0x8000) != 0
    };
    is_down(VK_LBUTTON.0 as i32) || is_down(VK_RBUTTON.0 as i32) || is_down(VK_MBUTTON.0 as i32)
}

fn key_down_event(vk: u16, ctrl_down: bool, alt_down: bool, shift_down: bool) -> OverlayTextEvent {
    if !ctrl_down && !alt_down {
        if vk == VK_ESCAPE.0 {
            return OverlayTextEvent::EscapeRequested;
        }
        if vk == VK_RETURN.0 {
            return if shift_down {
                OverlayTextEvent::NewlineRequested
            } else {
                OverlayTextEvent::SubmitRequested
            };
        }
    }
    OverlayTextEvent::KeyDown { vk, ctrl_down }
}

fn update_ime_window_pos(hwnd: HWND, caret: (i32, i32)) {
    // SAFETY: Acquiring transient IMM32 context for `hwnd`; released before return.
    let himc = unsafe { ImmGetContext(hwnd) };
    if himc.is_invalid() {
        return;
    }
    let comp = COMPOSITIONFORM {
        dwStyle: CFS_POINT,
        ptCurrentPos: POINT {
            x: caret.0,
            y: caret.1,
        },
        rcArea: RECT::default(),
    };
    let cand = CANDIDATEFORM {
        dwIndex: 0,
        dwStyle: CFS_EXCLUDE,
        ptCurrentPos: POINT {
            x: caret.0,
            y: caret.1 + 26,
        },
        rcArea: RECT {
            left: caret.0,
            top: caret.1,
            right: caret.0 + 2,
            bottom: caret.1 + 28,
        },
    };
    // SAFETY: `himc` is valid and `comp`/`cand` are properly initialized Win32 structs.
    unsafe {
        let _ = ImmSetCompositionWindow(himc, &comp);
        let _ = ImmSetCandidateWindow(himc, &cand);
        let _ = ImmReleaseContext(hwnd, himc);
    }
}

fn cancel_active_ime(hwnd: HWND) {
    // SAFETY: Acquiring transient IMM32 context for `hwnd`; released immediately after cancel.
    let himc = unsafe { ImmGetContext(hwnd) };
    if !himc.is_invalid() {
        // SAFETY: `himc` is valid on this thread.
        unsafe {
            let _ = ImmNotifyIME(himc, NI_COMPOSITIONSTR, CPS_CANCEL, 0);
            let _ = ImmReleaseContext(hwnd, himc);
        }
    }
}

fn set_win32_cursor(kind: LayeredCursorKind) {
    let id = match kind {
        LayeredCursorKind::Arrow => IDC_ARROW,
        LayeredCursorKind::IBeam => IDC_IBEAM,
        LayeredCursorKind::SizeAll => IDC_SIZEALL,
        LayeredCursorKind::SizeWE => IDC_SIZEWE,
        LayeredCursorKind::SizeNS => IDC_SIZENS,
        LayeredCursorKind::SizeNWSE => IDC_SIZENWSE,
        LayeredCursorKind::SizeNESW => IDC_SIZENESW,
    };
    // SAFETY: Loading built-in system cursor resource and applying it.
    if let Ok(hcursor) = unsafe { LoadCursorW(None, id) } {
        // SAFETY: `hcursor` is a valid system cursor handle.
        unsafe {
            let _ = SetCursor(Some(HCURSOR(hcursor.0)));
        }
    }
}

unsafe extern "system" fn overlay_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    dispatch_wnd_proc::<LayeredWndState>(hwnd, msg, wparam, lparam, |cell| match msg {
        WM_MOUSEACTIVATE => {
            let allow = cell.try_borrow().map(|s| s.allow_text_edit).unwrap_or(false);
            if allow {
                let mut pt = POINT::default();
                // SAFETY: Reading cursor screen coordinates and converting to `hwnd` client space.
                let hit_ok = unsafe {
                    GetCursorPos(&mut pt).is_ok() && ScreenToClient(hwnd, &mut pt).as_bool()
                };
                if hit_ok {
                    let cx = pt.x as f32;
                    let cy = pt.y as f32;
                    let (activate, need_fg) = cell
                        .try_borrow()
                        .map(|s| {
                            let ok = !s.point_on_resize_edge(cx, cy) && s.point_in_edit_rect(cx, cy);
                            (ok, ok && !s.has_focus)
                        })
                        .unwrap_or((false, false));
                    if activate {
                        if need_fg {
                            // SAFETY: Reading current foreground HWND.
                            let fg = unsafe { GetForegroundWindow() };
                            let fg_raw = fg.0 as isize;
                            if fg_raw != 0 && fg_raw != hwnd.0 as isize {
                                if let Ok(mut s) = cell.try_borrow_mut() {
                                    s.prev_foreground = fg_raw;
                                }
                            }
                        }
                        return Some(LRESULT(MA_ACTIVATE as isize));
                    }
                }
            }
            Some(LRESULT(MA_NOACTIVATE as isize))
        }
        WM_SETFOCUS => {
            let caret = if let Ok(mut s) = cell.try_borrow_mut() {
                s.has_focus = true;
                s.pending_high_surrogate = None;
                s.push_text(OverlayTextEvent::FocusChanged(true));
                Some(s.ime_caret_pos)
            } else {
                None
            };
            if let Some(c) = caret {
                update_ime_window_pos(hwnd, c);
            }
            Some(LRESULT(0))
        }
        WM_KILLFOCUS => {
            if let Ok(mut s) = cell.try_borrow_mut() {
                s.has_focus = false;
                s.ime_composing = false;
                s.pending_high_surrogate = None;
                s.push_text(OverlayTextEvent::FocusChanged(false));
            }
            Some(LRESULT(0))
        }
        WM_IME_SETCONTEXT => {
            let filtered = LPARAM(lparam.0 & !(ISC_SHOWUICOMPOSITIONWINDOW as isize));
            // SAFETY: Forwarding filtered WM_IME_SETCONTEXT to DefWindowProcW.
            Some(unsafe {
                windows::Win32::UI::WindowsAndMessaging::DefWindowProcW(hwnd, msg, wparam, filtered)
            })
        }
        WM_IME_STARTCOMPOSITION => {
            let caret = if let Ok(mut s) = cell.try_borrow_mut() {
                if !s.allow_text_edit {
                    return None;
                }
                s.ime_composing = true;
                s.push_text(OverlayTextEvent::ImeStart);
                Some(s.ime_caret_pos)
            } else {
                return None;
            };
            if let Some(c) = caret {
                update_ime_window_pos(hwnd, c);
            }
            Some(LRESULT(0))
        }
        WM_IME_COMPOSITION => {
            let caret = match cell.try_borrow() {
                Ok(s) if s.allow_text_edit => s.ime_caret_pos,
                _ => return None,
            };
            update_ime_window_pos(hwnd, caret);
            let flags = lparam.0 as u32;
            // SAFETY: Acquiring IMM32 context for `hwnd`; released below.
            let himc = unsafe { ImmGetContext(hwnd) };
            if !himc.is_invalid() {
                let mut pending = Vec::new();
                if (flags & GCS_RESULTSTR.0) != 0 {
                    // SAFETY: `himc` is valid on this thread.
                    if let Some(committed) = unsafe { read_ime_comp_string(himc, GCS_RESULTSTR) } {
                        if !committed.is_empty() {
                            pending.push(OverlayTextEvent::ImeCommit(committed));
                        }
                    }
                }
                if (flags & GCS_COMPSTR.0) != 0 {
                    // SAFETY: `himc` is valid on this thread.
                    if let Some(preedit) = unsafe { read_ime_comp_string(himc, GCS_COMPSTR) } {
                        pending.push(OverlayTextEvent::ImePreedit(preedit));
                    }
                } else if flags == 0 {
                    pending.push(OverlayTextEvent::ImePreedit(String::new()));
                }
                // SAFETY: Paired with `ImmGetContext`.
                unsafe {
                    let _ = ImmReleaseContext(hwnd, himc);
                }
                if let Ok(mut s) = cell.try_borrow_mut() {
                    for ev in pending {
                        s.push_text(ev);
                    }
                }
            }
            Some(LRESULT(0))
        }
        WM_IME_ENDCOMPOSITION => {
            if let Ok(mut s) = cell.try_borrow_mut() {
                s.ime_composing = false;
                if s.allow_text_edit {
                    s.push_text(OverlayTextEvent::ImeEnd);
                    return Some(LRESULT(0));
                }
            }
            None
        }
        WM_KEYDOWN => {
            let vk = wparam.0 as u16;
            if let Ok(mut s) = cell.try_borrow_mut() {
                if !s.has_focus || !s.allow_text_edit || vk == VK_PROCESSKEY.0 || s.ime_composing {
                    return None;
                }
                s.push_text(key_down_event(
                    vk,
                    is_ctrl_down(),
                    is_alt_down(),
                    is_shift_down(),
                ));
                Some(LRESULT(0))
            } else {
                None
            }
        }
        WM_KEYUP => {
            let vk = wparam.0 as u16;
            if let Ok(mut s) = cell.try_borrow_mut() {
                if !s.has_focus || !s.allow_text_edit || vk == VK_PROCESSKEY.0 || s.ime_composing {
                    return None;
                }
                if vk != VK_RETURN.0 && vk != VK_ESCAPE.0 {
                    s.push_text(OverlayTextEvent::KeyUp {
                        vk,
                        ctrl_down: is_ctrl_down(),
                    });
                }
                Some(LRESULT(0))
            } else {
                None
            }
        }
        WM_CHAR => {
            if let Ok(mut s) = cell.try_borrow_mut() {
                if !s.has_focus || !s.allow_text_edit || s.ime_composing {
                    return Some(LRESULT(0));
                }
                let code = wparam.0 as u32;
                if (0xD800..=0xDBFF).contains(&code) {
                    s.pending_high_surrogate = Some(code as u16);
                    return Some(LRESULT(0));
                }
                let decoded_char = if (0xDC00..=0xDFFF).contains(&code) {
                    if let Some(hi) = s.pending_high_surrogate.take() {
                        let pair = [hi, code as u16];
                        char::decode_utf16(pair).next().and_then(Result::ok)
                    } else {
                        None
                    }
                } else {
                    s.pending_high_surrogate = None;
                    char::from_u32(code)
                };
                if let Some(ch) = decoded_char {
                    if !is_ctrl_down() && !ch.is_control() {
                        s.push_text(OverlayTextEvent::CharInput(ch));
                    }
                }
            }
            Some(LRESULT(0))
        }
        WM_CLOSE | WM_DESTROY => Some(LRESULT(0)),
        WM_SETCURSOR => {
            if (lparam.0 & 0xFFFF) as u32 == HTCLIENT {
                let kind = cell
                    .try_borrow()
                    .map(|s| s.cursor)
                    .unwrap_or(LayeredCursorKind::Arrow);
                set_win32_cursor(kind);
                Some(LRESULT(1))
            } else {
                None
            }
        }
        WM_MOUSEMOVE => {
            let x = (lparam.0 & 0xFFFF) as i16 as f32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            let need_track = if let Ok(mut s) = cell.try_borrow_mut() {
                s.last_mouse = (x, y);
                s.events.push(LayeredWindowEvent::MouseMoved(x, y));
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
                // SAFETY: `tme` targets our valid `hwnd`.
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
                s.events.push(LayeredWindowEvent::MouseLeave);
            }
            Some(LRESULT(0))
        }
        WM_LBUTTONDOWN => {
            let x = (lparam.0 & 0xFFFF) as i16 as f32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            if let Ok(mut s) = cell.try_borrow_mut() {
                s.last_mouse = (x, y);
                s.left_down = true;
                s.events.push(LayeredWindowEvent::MouseLeftDown(x, y));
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
            let release = if let Ok(mut s) = cell.try_borrow_mut() {
                s.last_mouse = (x, y);
                s.left_down = false;
                s.events.push(LayeredWindowEvent::MouseLeftUp(x, y));
                !s.right_down
            } else {
                true
            };
            if release {
                // SAFETY: Releasing mouse capture on this thread only when no mouse button remains held.
                unsafe {
                    let _ = ReleaseCapture();
                }
            }
            Some(LRESULT(0))
        }
        WM_RBUTTONDOWN => {
            if let Ok(mut s) = cell.try_borrow_mut() {
                s.right_down = true;
                s.events.push(LayeredWindowEvent::MouseRightDown);
            }
            // SAFETY: Capturing mouse input for our own window.
            unsafe {
                let _ = SetCapture(hwnd);
            }
            Some(LRESULT(0))
        }
        WM_RBUTTONUP => {
            let release = if let Ok(mut s) = cell.try_borrow_mut() {
                s.right_down = false;
                s.events.push(LayeredWindowEvent::MouseRightUp);
                !s.left_down
            } else {
                true
            };
            if release {
                // SAFETY: Releasing mouse capture on this thread only when no mouse button remains held.
                unsafe {
                    let _ = ReleaseCapture();
                }
            }
            Some(LRESULT(0))
        }
        WM_CAPTURECHANGED => {
            if let Ok(mut s) = cell.try_borrow_mut() {
                let (x, y) = s.last_mouse;
                if s.left_down {
                    s.left_down = false;
                    s.events.push(LayeredWindowEvent::MouseLeftUp(x, y));
                }
                if s.right_down {
                    s.right_down = false;
                    s.events.push(LayeredWindowEvent::MouseRightUp);
                }
            }
            Some(LRESULT(0))
        }
        WM_MOUSEWHEEL => {
            if let Ok(mut s) = cell.try_borrow_mut() {
                let steps = s.wheel.push(wparam);
                if steps != 0 {
                    let (mx, my) = s.last_mouse;
                    s.events.push(LayeredWindowEvent::MouseWheel(mx, my, steps));
                }
            }
            Some(LRESULT(0))
        }
        _ => None,
    })
}

/// Owns a Win32 memory DC and top-down 32bpp DIB section for `UpdateLayeredWindow`.
struct LayeredBuffer {
    mem_dc: HDC,
    dib_bitmap: HBITMAP,
    old_bitmap: HGDIOBJ,
    dib_bits: *mut u8,
    dib_size: (u32, u32),
}

impl LayeredBuffer {
    fn new(width: u32, height: u32) -> Result<Self> {
        // SAFETY: Creating a screen-compatible memory DC.
        let mem_dc = unsafe { CreateCompatibleDC(None) };
        if mem_dc.0.is_null() {
            return Err(anyhow!("CreateCompatibleDC failed for desktop overlay"));
        }
        let mut buffer = Self {
            mem_dc,
            dib_bitmap: HBITMAP::default(),
            old_bitmap: HGDIOBJ::default(),
            dib_bits: std::ptr::null_mut(),
            dib_size: (0, 0),
        };
        buffer.ensure_dib(width, height)?;
        Ok(buffer)
    }

    fn ensure_dib(&mut self, width: u32, height: u32) -> Result<()> {
        ensure!(
            width > 0 && height > 0 && width <= i32::MAX as u32 && height <= i32::MAX as u32,
            "Invalid DIB dimensions: {width}x{height}"
        );
        if self.dib_size == (width, height) && !self.dib_bits.is_null() {
            return Ok(());
        }
        self.release_dib();

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32), // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        // SAFETY: `self.mem_dc` is valid and `bmi` describes a 32bpp top-down DIB.
        let hbm = unsafe {
            CreateDIBSection(Some(self.mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)?
        };
        if hbm.0.is_null() {
            return Err(anyhow!(
                "CreateDIBSection returned null for desktop overlay"
            ));
        }
        if bits.is_null() {
            // SAFETY: Freeing `hbm` on error before returning.
            unsafe {
                let _ = DeleteObject(HGDIOBJ(hbm.0));
            }
            return Err(anyhow!("CreateDIBSection returned null pixel data"));
        }
        // SAFETY: Selecting `hbm` into `self.mem_dc`; previous bitmap saved in `old_bitmap`.
        let old = unsafe { SelectObject(self.mem_dc, HGDIOBJ(hbm.0)) };
        if old.0.is_null() {
            // SAFETY: Freeing `hbm` after failed `SelectObject`.
            unsafe {
                let _ = DeleteObject(HGDIOBJ(hbm.0));
            }
            return Err(anyhow!("SelectObject failed for desktop overlay"));
        }
        self.dib_bitmap = hbm;
        self.old_bitmap = old;
        self.dib_bits = bits.cast::<u8>();
        self.dib_size = (width, height);
        Ok(())
    }

    fn release_dib(&mut self) {
        if !self.dib_bitmap.0.is_null() {
            if !self.old_bitmap.0.is_null() {
                // SAFETY: Restoring the original GDI bitmap before deleting our DIB.
                unsafe {
                    let _ = SelectObject(self.mem_dc, self.old_bitmap);
                }
                self.old_bitmap = HGDIOBJ::default();
            }
            // SAFETY: `self.dib_bitmap` is deselected and owned by `self`.
            unsafe {
                let _ = DeleteObject(HGDIOBJ(self.dib_bitmap.0));
            }
            self.dib_bitmap = HBITMAP::default();
            self.dib_bits = std::ptr::null_mut();
            self.dib_size = (0, 0);
        }
    }

    fn present(
        &mut self,
        hwnd: HWND,
        (x, y): (i32, i32),
        width: u32,
        height: u32,
        opacity: f32,
        rgba: &[u8],
    ) -> Result<()> {
        let expected = (width as usize)
            .checked_mul(height as usize)
            .and_then(|pixels| pixels.checked_mul(4))
            .context("Layered frame size overflow")?;
        ensure!(
            expected > 0 && rgba.len() >= expected,
            "Invalid layered frame"
        );
        self.ensure_dib(width, height)
            .context("Failed to allocate layered DIB")?;

        // SAFETY: `ensure_dib` guarantees `self.dib_bits` is non-null and holds `width * height * 4` bytes.
        let dst = unsafe { std::slice::from_raw_parts_mut(self.dib_bits, expected) };
        // Convert premultiplied RGBA8 to premultiplied BGRA8 for UpdateLayeredWindow.
        for (src, px) in rgba[..expected]
            .chunks_exact(4)
            .zip(dst.chunks_exact_mut(4))
        {
            px[0] = src[2];
            px[1] = src[1];
            px[2] = src[0];
            px[3] = src[3];
        }

        let pt_dst = POINT { x, y };
        let size = SIZE {
            cx: width as i32,
            cy: height as i32,
        };
        let pt_src = POINT { x: 0, y: 0 };
        let alpha = (opacity.clamp(0.25, 1.0) * 255.0).round() as u8;
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: alpha,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        // SAFETY: `hwnd` and `self.mem_dc` (with selected DIB of `size`) are valid on this thread.
        unsafe {
            UpdateLayeredWindow(
                hwnd,
                None,
                Some(&pt_dst),
                Some(&size),
                Some(self.mem_dc),
                Some(&pt_src),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            )
        }
        .context("UpdateLayeredWindow failed")
    }
}

impl Drop for LayeredBuffer {
    fn drop(&mut self) {
        self.release_dib();
        if !self.mem_dc.0.is_null() {
            // SAFETY: `self.mem_dc` is an owned memory DC whose DIB has already been released.
            unsafe {
                let _ = DeleteDC(self.mem_dc);
            }
            self.mem_dc = HDC::default();
        }
    }
}

/// Safe wrapper over a transparent Win32 layered overlay window and its backing DIB buffer.
pub struct NativeLayeredWindow {
    window: OwnedWindow<LayeredWndState>,
    buffer: LayeredBuffer,
}

impl NativeLayeredWindow {
    #[allow(clippy::too_many_arguments)]
    pub fn create(
        title: &str,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        resize_border_px: f32,
        always_on_top: bool,
        click_through: bool,
    ) -> Result<Self> {
        let buffer = LayeredBuffer::new(width, height)?;

        // SAFETY: Retrieving the current module handle.
        let hmodule = unsafe { GetModuleHandleW(None)? };
        let hinstance: HINSTANCE = hmodule.into();
        let class_name = to_wide("VRCMuteHelperDesktopOverlayClass");
        let title_w = to_wide(title);

        // SAFETY: Loading standard arrow cursor.
        let hcursor = unsafe { LoadCursorW(None, IDC_ARROW)? };
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(overlay_wnd_proc),
            hInstance: hinstance,
            hCursor: hcursor,
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        // SAFETY: Registering our window class; re-registration error is harmless.
        unsafe {
            let _ = RegisterClassExW(&wc);
        }

        let mut ex_style = WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
        if always_on_top {
            ex_style |= WS_EX_TOPMOST;
        }
        if click_through {
            ex_style |= WS_EX_TRANSPARENT;
        }

        // SAFETY: Creating a borderless layered popup window on this UI thread.
        let hwnd = unsafe {
            CreateWindowExW(
                ex_style,
                PCWSTR(class_name.as_ptr()),
                PCWSTR(title_w.as_ptr()),
                WS_POPUP,
                x,
                y,
                width as i32,
                height as i32,
                None,
                None,
                Some(hinstance),
                None,
            )?
        };
        if hwnd.0.is_null() {
            return Err(anyhow!(
                "CreateWindowExW returned null HWND for desktop overlay"
            ));
        }

        // SAFETY: `hwnd` is a freshly created window on this thread whose `overlay_wnd_proc`
        // dispatches through `dispatch_wnd_proc::<LayeredWndState>` and whose `GWLP_USERDATA` is 0.
        let window = unsafe {
            OwnedWindow::attach(
                hwnd,
                LayeredWndState::new(width, height, resize_border_px),
            )
        };

        Ok(Self { window, buffer })
    }

    pub fn hwnd_raw(&self) -> isize {
        self.window.live_hwnd().map(|h| h.0 as isize).unwrap_or(0)
    }

    pub fn show_no_activate(&self, always_on_top: bool) {
        let Some(hwnd) = self.window.live_hwnd() else {
            return;
        };
        // SAFETY: `hwnd` is guaranteed live and no `RefCell` borrow is held.
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
        self.apply_z_order(always_on_top);
    }

    pub fn hide(&self) {
        self.window.state().borrow_mut().tracking_leave = false;
        let Some(hwnd) = self.window.live_hwnd() else {
            return;
        };
        // SAFETY: `hwnd` is guaranteed live and no `RefCell` borrow is held.
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }

    pub fn apply_z_order(&self, always_on_top: bool) {
        let Some(hwnd) = self.window.live_hwnd() else {
            return;
        };
        let insert_after = if always_on_top {
            HWND_TOPMOST
        } else {
            HWND_NOTOPMOST
        };
        // SAFETY: `hwnd` is guaranteed live; updating Z-order without activating it.
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                Some(insert_after),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }

    pub fn set_position(&self, x: i32, y: i32) {
        let Some(hwnd) = self.window.live_hwnd() else {
            return;
        };
        // SAFETY: `hwnd` is guaranteed live; moving without resizing or activating it.
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                None,
                x,
                y,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }

    pub fn set_bounds(&self, x: i32, y: i32, width: u32, height: u32) {
        {
            let mut s = self.window.state().borrow_mut();
            s.width = width;
            s.height = height;
        }
        let Some(hwnd) = self.window.live_hwnd() else {
            return;
        };
        // SAFETY: `hwnd` is guaranteed live; updating position and size without activating it.
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                None,
                x,
                y,
                width as i32,
                height as i32,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }

    pub fn set_logical_size(&self, width: u32, height: u32) {
        let mut s = self.window.state().borrow_mut();
        s.width = width;
        s.height = height;
    }

    pub fn is_tracking_leave(&self) -> bool {
        self.window.state().borrow().tracking_leave
    }

    pub fn has_focus(&self) -> bool {
        self.window.state().borrow().has_focus
    }

    pub fn allow_text_edit(&self) -> bool {
        self.window.state().borrow().allow_text_edit
    }

    pub fn set_cursor(&self, cursor: LayeredCursorKind) {
        self.window.state().borrow_mut().cursor = cursor;
    }

    pub fn set_edit_rect(&self, rect: (f32, f32, f32, f32)) {
        self.window.state().borrow_mut().edit_rect = rect;
    }

    pub fn point_in_edit_rect(&self, x: f32, y: f32) -> bool {
        self.window.state().borrow().point_in_edit_rect(x, y)
    }

    pub fn set_text_edit_style(&self, enabled: bool) {
        self.window.state().borrow_mut().allow_text_edit = enabled;
        let Some(hwnd) = self.window.live_hwnd() else {
            return;
        };
        // SAFETY: `hwnd` is guaranteed live and no `RefCell` borrow is held.
        unsafe {
            let cur = GetWindowLongW(hwnd, GWL_EXSTYLE);
            let next = if enabled {
                cur & !(WS_EX_NOACTIVATE.0 as i32)
            } else {
                cur | (WS_EX_NOACTIVATE.0 as i32)
            };
            if next != cur {
                SetWindowLongW(hwnd, GWL_EXSTYLE, next);
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                );
            }
        }
    }

    pub fn set_click_through_style(&self, click_through: bool) {
        if click_through {
            let mut s = self.window.state().borrow_mut();
            s.allow_text_edit = false;
            s.cursor = LayeredCursorKind::Arrow;
            s.tracking_leave = false;
        }
        let Some(hwnd) = self.window.live_hwnd() else {
            return;
        };
        // SAFETY: `hwnd` is guaranteed live; toggling `WS_EX_TRANSPARENT` / `WS_EX_NOACTIVATE`.
        unsafe {
            let cur = GetWindowLongW(hwnd, GWL_EXSTYLE);
            let next = if click_through {
                cur | (WS_EX_TRANSPARENT.0 as i32) | (WS_EX_NOACTIVATE.0 as i32)
            } else {
                cur & !(WS_EX_TRANSPARENT.0 as i32)
            };
            SetWindowLongW(hwnd, GWL_EXSTYLE, next);
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
    }

    pub fn set_ime_caret_pos(&self, x: i32, y: i32) {
        let should_update = {
            let mut s = self.window.state().borrow_mut();
            let clamped_x = x.clamp(8, (s.width as i32 - 16).max(8));
            let clamped_y = y.clamp(8, (s.height as i32 - 16).max(8));
            if s.ime_caret_pos == (clamped_x, clamped_y) {
                None
            } else {
                s.ime_caret_pos = (clamped_x, clamped_y);
                s.has_focus.then_some(s.ime_caret_pos)
            }
        };
        if let (Some(hwnd), Some(pos)) = (self.window.live_hwnd(), should_update) {
            update_ime_window_pos(hwnd, pos);
        }
    }

    pub fn exit_text_edit_and_restore_focus(&self) {
        let live_hwnd = self.window.live_hwnd();
        if let Some(hwnd) = live_hwnd {
            cancel_active_ime(hwnd);
        }
        let (prev_raw, had_focus) = {
            let mut s = self.window.state().borrow_mut();
            s.ime_composing = false;
            s.pending_high_surrogate = None;
            let prev = s.prev_foreground;
            s.prev_foreground = 0;
            (prev, s.has_focus)
        };

        let self_raw = live_hwnd.map(|h| h.0 as isize).unwrap_or(0);
        if prev_raw != 0 && prev_raw != self_raw {
            let prev = HWND(prev_raw as *mut c_void);
            // SAFETY: Verifying `prev` is still a valid visible window before restoring foreground.
            let valid = unsafe { IsWindow(Some(prev)).as_bool() && IsWindowVisible(prev).as_bool() };
            if valid {
                // SAFETY: Restoring foreground focus with no `RefCell` borrow held.
                unsafe {
                    let _ = SetForegroundWindow(prev);
                }
                return;
            }
        }
        if had_focus {
            // SAFETY: Releasing keyboard focus on this thread (no `RefCell` borrow held).
            unsafe {
                let _ = SetFocus(None);
            }
            self.window.state().borrow_mut().has_focus = false;
        }
    }

    pub fn drain_events(&self) -> Vec<LayeredWindowEvent> {
        std::mem::take(&mut self.window.state().borrow_mut().events)
    }

    pub fn present_rgba(
        &mut self,
        pos: (i32, i32),
        width: u32,
        height: u32,
        opacity: f32,
        rgba: &[u8],
    ) -> Result<()> {
        let Some(hwnd) = self.window.live_hwnd() else {
            return Ok(());
        };
        self.buffer
            .present(hwnd, pos, width, height, opacity, rgba)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editor_hit_testing_requires_an_enabled_nonempty_rect() {
        let mut state = LayeredWndState::new(700, 300, 10.0);
        state.edit_rect = (24.0, 96.0, 300.0, 80.0);
        assert!(!state.point_in_edit_rect(24.0, 96.0));
        state.allow_text_edit = true;
        assert!(state.point_in_edit_rect(24.0, 96.0));
        assert!(state.point_in_edit_rect(324.0, 176.0));
        assert!(!state.point_in_edit_rect(325.0, 176.0));
        state.edit_rect.2 = 0.0;
        assert!(!state.point_in_edit_rect(24.0, 96.0));
    }

    #[test]
    fn editor_actions_respect_modifiers() {
        use OverlayTextEvent::*;
        let enter = VK_RETURN.0;
        let esc = VK_ESCAPE.0;
        assert_eq!(key_down_event(enter, false, false, false), SubmitRequested);
        assert_eq!(key_down_event(enter, false, false, true), NewlineRequested);
        assert_eq!(key_down_event(esc, false, false, false), EscapeRequested);
        for vk in [enter, esc] {
            for (ctrl_down, alt) in [(true, false), (false, true)] {
                assert_eq!(
                    key_down_event(vk, ctrl_down, alt, false),
                    KeyDown { vk, ctrl_down }
                );
            }
        }
    }
}
