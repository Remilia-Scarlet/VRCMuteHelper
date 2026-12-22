//! Native Win32 transparent layered floating overlays and global hotkeys for VRChat Desktop Mode.
//!
//! Renders Slint `OffscreenSurface` premultiplied RGBA8 frames directly onto `WS_EX_LAYERED`
//! borderless topmost windows via `UpdateLayeredWindow` (`ULW_ALPHA` + `AC_SRC_ALPHA`), with:
//! - `WS_EX_NOACTIVATE` + `SW_SHOWNOACTIVATE` so toggling or clicking never steals VRChat focus;
//! - `WS_EX_TRANSPARENT` when locked for full mouse click-through during gameplay;
//! - Smooth header/right-button drag-move and 8-direction edge/corner live resize when unlocked;
//! - System-wide `RegisterHotKey` support (with temporary suspend while recording new bindings).

#![cfg(windows)]

use std::cell::Cell;
use std::ffi::c_void;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use tracing::{debug, info, warn};
use vrc_core::{DesktopModeConfig, DesktopWindowRect, HotkeySpec, HudKind};
use vrc_render::OffscreenSurface;
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, ScreenToClient, SelectObject,
    AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION,
    DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Input::Ime::{
    ImmGetCompositionStringW, ImmGetContext, ImmNotifyIME, ImmReleaseContext,
    ImmSetCandidateWindow, ImmSetCompositionWindow, CANDIDATEFORM, CFS_EXCLUDE, CFS_POINT,
    COMPOSITIONFORM, CPS_CANCEL, GCS_COMPSTR, GCS_RESULTSTR, HIMC, IME_COMPOSITION_STRING,
    ISC_SHOWUICOMPOSITIONWINDOW, NI_COMPOSITIONSTR,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, RegisterHotKey, ReleaseCapture, SetCapture, SetFocus, TrackMouseEvent,
    UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN,
    TME_LEAVE, TRACKMOUSEEVENT, VK_BACK, VK_CONTROL, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE,
    VK_HOME, VK_LEFT, VK_MENU, VK_PROCESSKEY, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_TAB, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetCursorPos, GetForegroundWindow,
    GetWindowLongPtrW, GetWindowLongW, GetWindowThreadProcessId, IsWindow, IsWindowVisible,
    LoadCursorW, RegisterClassExW, SetCursor, SetForegroundWindow, SetWindowLongPtrW,
    SetWindowLongW, SetWindowPos, ShowWindow, SystemParametersInfoW, UpdateLayeredWindow,
    CS_HREDRAW, CS_VREDRAW, GWLP_USERDATA, GWL_EXSTYLE, HCURSOR, HTCLIENT, HWND_MESSAGE,
    HWND_NOTOPMOST, HWND_TOPMOST, IDC_ARROW, IDC_IBEAM, IDC_SIZEALL, IDC_SIZENESW, IDC_SIZENS,
    IDC_SIZENWSE, IDC_SIZEWE, MA_ACTIVATE, MA_NOACTIVATE, SPI_GETWORKAREA, SWP_FRAMECHANGED,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SW_HIDE, SW_SHOWNOACTIVATE,
    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, ULW_ALPHA, WINDOW_EX_STYLE, WM_CHAR, WM_CLOSE,
    WM_DESTROY, WM_HOTKEY, WM_IME_COMPOSITION, WM_IME_ENDCOMPOSITION, WM_IME_SETCONTEXT,
    WM_IME_STARTCOMPOSITION, WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR,
    WM_SETFOCUS, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};

const WM_MOUSELEAVE: u32 = 0x02A3;

const RESIZE_BORDER_PX: f32 = 10.0;
const MIN_SPEAK_W: u32 = 560;
const MIN_SPEAK_H: u32 = 230;
const MIN_TRANSLATE_W: u32 = 420;
const MIN_TRANSLATE_H: u32 = 220;
const MAX_OVERLAY_W: u32 = 1600;
const MAX_OVERLAY_H: u32 = 1000;
const OVERLAY_LIVE_RESIZE_INTERVAL: Duration = Duration::from_millis(50);

const HOTKEY_ID_SPEAK: i32 = 0x4101;
const HOTKEY_ID_TRANSLATE: i32 = 0x4102;
const HOTKEY_ID_CLICK_THROUGH: i32 = 0x4103;
const HOTKEY_ID_SEND_CHATBOX: i32 = 0x4104;
const HOTKEY_ID_CLEAR_DRAFT: i32 = 0x4105;

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Primary monitor usable work area (excluding Windows taskbar).
pub fn primary_work_area() -> (i32, i32, i32, i32) {
    unsafe {
        let mut rc = RECT::default();
        if SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some((&mut rc as *mut RECT).cast::<c_void>()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
        .is_ok()
        {
            return (rc.left, rc.top, rc.right, rc.bottom);
        }
    }
    (0, 0, 1920, 1040)
}

/// Compute default auto-placement rectangle for Speak or Translate on the primary monitor.
pub fn resolve_desktop_rect(hud: HudKind, saved: &DesktopWindowRect) -> (i32, i32, u32, u32) {
    let (wl, wt, wr, wb) = primary_work_area();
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

    let x = saved.x.unwrap_or(default_x);
    let y = saved.y.unwrap_or(default_y);

    // Keep at least a grab-able margin inside a reasonable multi-monitor virtual desktop range.
    let clamped_x = x.clamp(wl - 3840, wr + 3840 - 80);
    let clamped_y = y.clamp(wt - 2160, wb + 2160 - 60);
    (clamped_x, clamped_y, w, h)
}

fn min_size_for_hud(hud: HudKind) -> (u32, u32) {
    match hud {
        HudKind::Speak => (MIN_SPEAK_W, MIN_SPEAK_H),
        HudKind::Translate => (MIN_TRANSLATE_W, MIN_TRANSLATE_H),
        HudKind::Settings => (720, 440),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct EdgeFlags {
    left: bool,
    right: bool,
    top: bool,
    bottom: bool,
}

impl EdgeFlags {
    fn any(self) -> bool {
        self.left || self.right || self.top || self.bottom
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CursorKind {
    Arrow,
    IBeam,
    SizeAll,
    SizeWE,
    SizeNS,
    SizeNWSE,
    SizeNESW,
}

fn classify_edges(lx: f32, ly: f32, w: f32, h: f32) -> EdgeFlags {
    EdgeFlags {
        left: lx < RESIZE_BORDER_PX,
        right: lx >= (w - RESIZE_BORDER_PX).max(0.0),
        top: ly < RESIZE_BORDER_PX,
        bottom: ly >= (h - RESIZE_BORDER_PX).max(0.0),
    }
}

fn cursor_for_edges(e: EdgeFlags) -> CursorKind {
    match (e.left, e.right, e.top, e.bottom) {
        (true, false, true, false) | (false, true, false, true) => CursorKind::SizeNWSE,
        (false, true, true, false) | (true, false, false, true) => CursorKind::SizeNESW,
        (true, _, false, false) | (_, true, false, false) => CursorKind::SizeWE,
        (false, false, true, _) | (false, false, _, true) => CursorKind::SizeNS,
        _ => CursorKind::Arrow,
    }
}

/// Returns `true` when `(lx, ly)` lies on the non-button title/status portion of the HUD header bar,
/// allowing intuitive left-button drag-move without blocking any header button clicks.
fn is_in_header_drag_zone(hud: HudKind, lx: f32, ly: f32, w: f32) -> bool {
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

/// High-level text editing, keyboard, and IME events produced by a focusable desktop overlay
/// in strict Win32 arrival (FIFO) order so rapid IME commits followed by punctuation/navigation
/// keys never reorder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverlayTextEvent {
    FocusChanged(bool),
    SubmitRequested,
    EscapeRequested,
    NewlineRequested,
    KeyDown {
        vk: u16,
        ctrl_down: bool,
    },
    KeyUp {
        vk: u16,
        ctrl_down: bool,
    },
    CharInput(char),
    ImeStart,
    ImePreedit(String),
    ImeCommit(String),
    ImeEnd,
    EditorPointerDown,
}

#[derive(Debug, Clone)]
enum OverlayEvent {
    MouseMoved(f32, f32),
    MouseLeftDown(f32, f32),
    MouseLeftUp(f32, f32),
    MouseRightDown,
    MouseRightUp,
    MouseLeave,
    MouseWheel(f32, f32, i32),
    FocusChanged(bool),
    KeyDown {
        vk: u16,
        ctrl_down: bool,
        alt_down: bool,
        shift_down: bool,
    },
    KeyUp {
        vk: u16,
        ctrl_down: bool,
    },
    CharInput {
        ch: char,
        ctrl_down: bool,
    },
    ImeStart,
    ImePreedit(String),
    ImeCommit(String),
    ImeEnd,
}

struct OverlayWndState {
    events: Vec<OverlayEvent>,
    last_mouse: (f32, f32),
    tracking_leave: bool,
    cursor: CursorKind,
    width: u32,
    height: u32,
    allow_text_edit: bool,
    /// Client-area rectangle `(x, y, w, h)` of the editable text input box.
    edit_rect: (f32, f32, f32, f32),
    /// Caret top-left coordinate `(x, y)` in client pixels for positioning the Windows IME candidate box.
    ime_caret_pos: (i32, i32),
    has_focus: bool,
    ime_composing: bool,
    prev_foreground: isize,
    pending_high_surrogate: Option<u16>,
}

impl OverlayWndState {
    fn new(width: u32, height: u32) -> Self {
        Self {
            events: Vec::with_capacity(32),
            last_mouse: (0.0, 0.0),
            tracking_leave: false,
            cursor: CursorKind::Arrow,
            width,
            height,
            allow_text_edit: false,
            edit_rect: (0.0, 0.0, 0.0, 0.0),
            ime_caret_pos: (24, 96),
            has_focus: false,
            ime_composing: false,
            prev_foreground: 0,
            pending_high_surrogate: None,
        }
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

fn is_vk_down(vk: i32) -> bool {
    unsafe { (GetKeyState(vk) as u16 & 0x8000) != 0 }
}

fn is_ctrl_down() -> bool {
    is_vk_down(VK_CONTROL.0 as i32)
}

fn is_alt_down() -> bool {
    is_vk_down(VK_MENU.0 as i32)
}

fn is_shift_down() -> bool {
    is_vk_down(VK_SHIFT.0 as i32)
}

unsafe fn update_ime_window_pos(hwnd: HWND, caret: (i32, i32)) {
    let himc = ImmGetContext(hwnd);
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
    let _ = ImmSetCompositionWindow(himc, &comp);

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
    let _ = ImmSetCandidateWindow(himc, &cand);
    let _ = ImmReleaseContext(hwnd, himc);
}

unsafe fn read_ime_comp_string(himc: HIMC, index: IME_COMPOSITION_STRING) -> Option<String> {
    let byte_len = ImmGetCompositionStringW(himc, index, None, 0);
    if byte_len < 0 {
        return None;
    }
    if byte_len == 0 {
        return Some(String::new());
    }
    let u16_cap = (byte_len as usize + 1) / 2;
    let mut buf = vec![0u16; u16_cap];
    let copied = ImmGetCompositionStringW(
        himc,
        index,
        Some(buf.as_mut_ptr().cast::<c_void>()),
        byte_len as u32,
    );
    if copied < 0 {
        return None;
    }
    let u16_len = (copied as usize / 2).min(buf.len());
    Some(String::from_utf16_lossy(&buf[..u16_len]))
}

unsafe fn cancel_active_ime(hwnd: HWND) {
    let himc = ImmGetContext(hwnd);
    if !himc.is_invalid() {
        let _ = ImmNotifyIME(himc, NI_COMPOSITIONSTR, CPS_CANCEL, 0);
        let _ = ImmReleaseContext(hwnd, himc);
    }
}

unsafe fn set_win32_cursor(kind: CursorKind) {
    let id = match kind {
        CursorKind::Arrow => IDC_ARROW,
        CursorKind::IBeam => IDC_IBEAM,
        CursorKind::SizeAll => IDC_SIZEALL,
        CursorKind::SizeWE => IDC_SIZEWE,
        CursorKind::SizeNS => IDC_SIZENS,
        CursorKind::SizeNWSE => IDC_SIZENWSE,
        CursorKind::SizeNESW => IDC_SIZENESW,
    };
    if let Ok(hcursor) = LoadCursorW(None, id) {
        let _ = SetCursor(Some(HCURSOR(hcursor.0)));
    }
}

unsafe extern "system" fn overlay_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut OverlayWndState;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let state = &mut *ptr;

    match msg {
        WM_MOUSEACTIVATE => {
            if state.allow_text_edit {
                let mut pt = POINT::default();
                if GetCursorPos(&mut pt).is_ok() && ScreenToClient(hwnd, &mut pt).as_bool() {
                    let cx = pt.x as f32;
                    let cy = pt.y as f32;
                    let edges =
                        classify_edges(cx, cy, state.width as f32, state.height as f32);
                    if !edges.any() && state.point_in_edit_rect(cx, cy) {
                        if !state.has_focus {
                            let fg = GetForegroundWindow();
                            let fg_raw = fg.0 as isize;
                            if fg_raw != 0 && fg_raw != hwnd.0 as isize {
                                state.prev_foreground = fg_raw;
                            }
                        }
                        return LRESULT(MA_ACTIVATE as isize);
                    }
                }
            }
            LRESULT(MA_NOACTIVATE as isize)
        }
        WM_SETFOCUS => {
            state.has_focus = true;
            state.pending_high_surrogate = None;
            update_ime_window_pos(hwnd, state.ime_caret_pos);
            state.events.push(OverlayEvent::FocusChanged(true));
            LRESULT(0)
        }
        WM_KILLFOCUS => {
            state.has_focus = false;
            state.ime_composing = false;
            state.pending_high_surrogate = None;
            state.events.push(OverlayEvent::FocusChanged(false));
            LRESULT(0)
        }
        WM_IME_SETCONTEXT => {
            // Suppress legacy OS floating composition window so preedit renders inline in Slint,
            // while keeping the native IME candidate list popup positioned next to the caret.
            let filtered = LPARAM(lparam.0 & !(ISC_SHOWUICOMPOSITIONWINDOW as isize));
            DefWindowProcW(hwnd, msg, wparam, filtered)
        }
        WM_IME_STARTCOMPOSITION => {
            if !state.allow_text_edit {
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            state.ime_composing = true;
            update_ime_window_pos(hwnd, state.ime_caret_pos);
            state.events.push(OverlayEvent::ImeStart);
            LRESULT(0)
        }
        WM_IME_COMPOSITION => {
            if !state.allow_text_edit {
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            update_ime_window_pos(hwnd, state.ime_caret_pos);
            let flags = lparam.0 as u32;
            let himc = ImmGetContext(hwnd);
            if !himc.is_invalid() {
                if (flags & GCS_RESULTSTR.0) != 0 {
                    if let Some(committed) = read_ime_comp_string(himc, GCS_RESULTSTR) {
                        if !committed.is_empty() {
                            state.events.push(OverlayEvent::ImeCommit(committed));
                        }
                    }
                }
                if (flags & GCS_COMPSTR.0) != 0 {
                    if let Some(preedit) = read_ime_comp_string(himc, GCS_COMPSTR) {
                        state.events.push(OverlayEvent::ImePreedit(preedit));
                    }
                } else if flags == 0 {
                    state.events.push(OverlayEvent::ImePreedit(String::new()));
                }
                let _ = ImmReleaseContext(hwnd, himc);
            }
            LRESULT(0)
        }
        WM_IME_ENDCOMPOSITION => {
            state.ime_composing = false;
            if state.allow_text_edit {
                state.events.push(OverlayEvent::ImeEnd);
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_KEYDOWN => {
            if !state.has_focus || !state.allow_text_edit {
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            let vk = wparam.0 as u16;
            if vk == VK_PROCESSKEY.0 || state.ime_composing {
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            state.events.push(OverlayEvent::KeyDown {
                vk,
                ctrl_down: is_ctrl_down(),
                alt_down: is_alt_down(),
                shift_down: is_shift_down(),
            });
            LRESULT(0)
        }
        WM_KEYUP => {
            if !state.has_focus || !state.allow_text_edit {
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            let vk = wparam.0 as u16;
            if vk == VK_PROCESSKEY.0 || state.ime_composing {
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            state.events.push(OverlayEvent::KeyUp {
                vk,
                ctrl_down: is_ctrl_down(),
            });
            LRESULT(0)
        }
        WM_CHAR => {
            if !state.has_focus || !state.allow_text_edit || state.ime_composing {
                return LRESULT(0);
            }
            let code = wparam.0 as u32;
            // Recombine UTF-16 surrogate pairs (e.g. Win+. emoji picker).
            if (0xD800..=0xDBFF).contains(&code) {
                state.pending_high_surrogate = Some(code as u16);
                return LRESULT(0);
            }
            let decoded_char = if (0xDC00..=0xDFFF).contains(&code) {
                if let Some(hi) = state.pending_high_surrogate.take() {
                    let pair = [hi, code as u16];
                    char::decode_utf16(pair.into_iter()).next().and_then(Result::ok)
                } else {
                    None
                }
            } else {
                state.pending_high_surrogate = None;
                char::from_u32(code)
            };
            if let Some(ch) = decoded_char {
                state.events.push(OverlayEvent::CharInput {
                    ch,
                    ctrl_down: is_ctrl_down(),
                });
            }
            LRESULT(0)
        }
        WM_CLOSE => LRESULT(0),
        WM_DESTROY => LRESULT(0),
        WM_SETCURSOR => {
            if (lparam.0 & 0xFFFF) as u32 == HTCLIENT {
                set_win32_cursor(state.cursor);
                return LRESULT(1);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_MOUSEMOVE => {
            let x = (lparam.0 & 0xFFFF) as i16 as f32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            state.last_mouse = (x, y);
            state.events.push(OverlayEvent::MouseMoved(x, y));
            if !state.tracking_leave {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                if TrackMouseEvent(&mut tme).is_ok() {
                    state.tracking_leave = true;
                }
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            state.tracking_leave = false;
            state.events.push(OverlayEvent::MouseLeave);
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let x = (lparam.0 & 0xFFFF) as i16 as f32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            state.last_mouse = (x, y);
            let _ = SetCapture(hwnd);
            state.events.push(OverlayEvent::MouseLeftDown(x, y));
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let x = (lparam.0 & 0xFFFF) as i16 as f32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            state.last_mouse = (x, y);
            let _ = ReleaseCapture();
            state.events.push(OverlayEvent::MouseLeftUp(x, y));
            LRESULT(0)
        }
        WM_RBUTTONDOWN => {
            let _ = SetCapture(hwnd);
            state.events.push(OverlayEvent::MouseRightDown);
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            let _ = ReleaseCapture();
            state.events.push(OverlayEvent::MouseRightUp);
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) & 0xFFFF) as i16;
            let steps = (delta / 120) as i32;
            if steps != 0 {
                let (mx, my) = state.last_mouse;
                state.events.push(OverlayEvent::MouseWheel(mx, my, steps));
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

#[derive(Debug, Clone, Copy)]
enum ActiveDrag {
    Move {
        start_cursor: (i32, i32),
        start_pos: (i32, i32),
    },
    Resize {
        edges: EdgeFlags,
        start_cursor: (i32, i32),
        start_x: i32,
        start_y: i32,
        start_w: u32,
        start_h: u32,
    },
}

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
    hwnd: HWND,
    state: Box<OverlayWndState>,
    mem_dc: HDC,
    dib_bitmap: HBITMAP,
    old_bitmap: HGDIOBJ,
    dib_bits: *mut u8,
    dib_size: (u32, u32),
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
    force_present: bool,
}

impl LayeredHudWindow {
    pub fn create(
        hud: HudKind,
        rect: &DesktopWindowRect,
        opacity: f32,
        always_on_top: bool,
    ) -> Result<Self> {
        let (x, y, width, height) = resolve_desktop_rect(hud, rect);
        unsafe {
            let hmodule = GetModuleHandleW(None)?;
            let hinstance: HINSTANCE = hmodule.into();
            let class_name = to_wide("VRCMuteHelperDesktopOverlayClass");
            let title = to_wide(match hud {
                HudKind::Speak => "VRCMuteHelper Speak Overlay",
                HudKind::Translate => "VRCMuteHelper Translate Overlay",
                HudKind::Settings => "VRCMuteHelper Settings Overlay",
            });

            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(overlay_wnd_proc),
                hInstance: hinstance,
                hCursor: LoadCursorW(None, IDC_ARROW)?,
                lpszClassName: PCWSTR(class_name.as_ptr()),
                ..Default::default()
            };
            let _ = RegisterClassExW(&wc);

            let mut ex_style = WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
            if always_on_top {
                ex_style |= WS_EX_TOPMOST;
            }
            if rect.locked {
                ex_style |= WS_EX_TRANSPARENT;
            }

            let hwnd = CreateWindowExW(
                ex_style,
                PCWSTR(class_name.as_ptr()),
                PCWSTR(title.as_ptr()),
                WS_POPUP,
                x,
                y,
                width as i32,
                height as i32,
                None,
                None,
                Some(hinstance),
                None,
            )?;
            if hwnd.0.is_null() {
                return Err(anyhow!("CreateWindowExW returned null HWND for desktop overlay"));
            }

            let mut state = Box::new(OverlayWndState::new(width, height));
            let state_ptr = (&mut *state) as *mut OverlayWndState;
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);

            let mem_dc = CreateCompatibleDC(None);
            if mem_dc.0.is_null() {
                let _ = DestroyWindow(hwnd);
                return Err(anyhow!("CreateCompatibleDC failed for desktop overlay"));
            }

            let mut me = Self {
                hud,
                hwnd,
                state,
                mem_dc,
                dib_bitmap: HBITMAP::default(),
                old_bitmap: HGDIOBJ::default(),
                dib_bits: std::ptr::null_mut(),
                dib_size: (0, 0),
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
                force_present: true,
            };
            me.ensure_dib(width, height)?;
            Ok(me)
        }
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn set_visible(&mut self, visible: bool) {
        if self.visible == visible {
            return;
        }
        self.visible = visible;
        unsafe {
            if visible {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                self.apply_z_order();
                self.force_present = true;
            } else {
                self.drag = None;
                self.state.tracking_leave = false;
                if self.state.has_focus {
                    self.exit_text_edit_and_restore_focus();
                }
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
        }
    }

    pub fn set_always_on_top(&mut self, topmost: bool) {
        if self.always_on_top == topmost {
            return;
        }
        self.always_on_top = topmost;
        unsafe {
            self.apply_z_order();
        }
    }

    unsafe fn apply_z_order(&self) {
        let insert_after = if self.always_on_top {
            HWND_TOPMOST
        } else {
            HWND_NOTOPMOST
        };
        let _ = SetWindowPos(
            self.hwnd,
            Some(insert_after),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }

    pub fn hwnd_raw(&self) -> isize {
        self.hwnd.0 as isize
    }

    /// Returns `true` when the overlay is visible, unlocked, and the cursor is currently over it.
    pub fn is_hovered(&self) -> bool {
        self.visible && !self.click_through && self.state.tracking_leave
    }

    /// Returns `true` when this desktop overlay currently owns Win32 keyboard focus.
    pub fn has_focus(&self) -> bool {
        self.visible && !self.click_through && self.state.has_focus
    }

    /// Enable or disable click-to-activate text editing on this overlay (used by desktop Speak HUD
    /// when `auto_send` is off and the window is unlocked).
    pub fn set_text_edit_enabled(&mut self, enabled: bool) {
        let effective = enabled && self.hud == HudKind::Speak && !self.click_through;
        if self.state.allow_text_edit == effective {
            return;
        }
        if !effective && self.state.has_focus {
            self.exit_text_edit_and_restore_focus();
        }
        self.state.allow_text_edit = effective;
        unsafe {
            let cur = GetWindowLongW(self.hwnd, GWL_EXSTYLE);
            let next = if effective {
                cur & !(WS_EX_NOACTIVATE.0 as i32)
            } else {
                cur | (WS_EX_NOACTIVATE.0 as i32)
            };
            if next != cur {
                SetWindowLongW(self.hwnd, GWL_EXSTYLE, next);
                let _ = SetWindowPos(
                    self.hwnd,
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

    /// Update the client-area rectangle `(x, y, w, h)` of the editable text box so only clicks
    /// inside this region activate the overlay and display an I-beam cursor.
    pub fn set_edit_rect(&mut self, x: f32, y: f32, w: f32, h: f32) {
        self.state.edit_rect = (x, y, w, h);
    }

    /// Update the caret position in client-area logical pixels for positioning the Windows IME
    /// composition/candidate popup next to the active text cursor.
    pub fn set_ime_caret_pos(&mut self, x: i32, y: i32) {
        let clamped_x = x.clamp(8, (self.width as i32 - 16).max(8));
        let clamped_y = y.clamp(8, (self.height as i32 - 16).max(8));
        if self.state.ime_caret_pos == (clamped_x, clamped_y) {
            return;
        }
        self.state.ime_caret_pos = (clamped_x, clamped_y);
        if self.state.has_focus {
            unsafe {
                update_ime_window_pos(self.hwnd, self.state.ime_caret_pos);
            }
        }
    }

    /// Exit text editing cleanly, cancel any active IME composition, and return foreground focus
    /// to the previously active application window (typically VRChat).
    pub fn exit_text_edit_and_restore_focus(&mut self) {
        unsafe {
            cancel_active_ime(self.hwnd);
            self.state.ime_composing = false;
            self.state.pending_high_surrogate = None;
            let prev_raw = self.state.prev_foreground;
            self.state.prev_foreground = 0;
            if prev_raw != 0 && prev_raw != self.hwnd.0 as isize {
                let prev = HWND(prev_raw as *mut c_void);
                if IsWindow(Some(prev)).as_bool() && IsWindowVisible(prev).as_bool() {
                    let _ = SetForegroundWindow(prev);
                    return;
                }
            }
            if self.state.has_focus {
                // Fallback when no previous foreground window is available: release Win32 keyboard
                // focus explicitly so WM_KILLFOCUS fires and subsequent clicks trigger WM_SETFOCUS.
                let _ = SetFocus(None);
                self.state.has_focus = false;
            }
        }
    }

    pub fn set_click_through(&mut self, click_through: bool, surface: &OffscreenSurface) {
        if self.click_through == click_through {
            return;
        }
        self.click_through = click_through;
        if click_through {
            if self.state.has_focus {
                self.exit_text_edit_and_restore_focus();
            }
            self.state.allow_text_edit = false;
            self.drag = None;
            self.resize_highlight = false;
            self.state.cursor = CursorKind::Arrow;
            self.state.tracking_leave = false;
            surface.inject_pointer_exited();
        }
        unsafe {
            let cur = GetWindowLongW(self.hwnd, GWL_EXSTYLE);
            let next = if click_through {
                cur | (WS_EX_TRANSPARENT.0 as i32) | (WS_EX_NOACTIVATE.0 as i32)
            } else {
                cur & !(WS_EX_TRANSPARENT.0 as i32)
            };
            SetWindowLongW(self.hwnd, GWL_EXSTYLE, next);
            let _ = SetWindowPos(
                self.hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
    }

    pub fn set_opacity(&mut self, opacity: f32) {
        let clamped = opacity.clamp(0.25, 1.0);
        if (self.opacity - clamped).abs() > 0.001 {
            self.opacity = clamped;
            self.force_present = true;
        }
    }

    pub fn set_rect(&mut self, x: i32, y: i32, width: u32, height: u32, surface: &mut OffscreenSurface) {
        let (min_w, min_h) = min_size_for_hud(self.hud);
        self.x = x;
        self.y = y;
        self.width = width.clamp(min_w, MAX_OVERLAY_W);
        self.height = height.clamp(min_h, MAX_OVERLAY_H);
        self.state.width = self.width;
        self.state.height = self.height;
        surface.resize(self.width, self.height);
        self.force_present = true;
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                None,
                self.x,
                self.y,
                self.width as i32,
                self.height as i32,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }

    /// Process Win32 input events, handle drag-move / edge-resize / Slint pointer forwarding,
    /// and upload dirty Slint frames via `UpdateLayeredWindow`.
    ///
    /// Unified single-button interaction: clicking an edge resizes, clicking an interactive Slint
    /// control clicks/drags that control, and clicking any empty background area (signaled via
    /// `drag_surface_flag`) moves the overlay.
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

        let events = std::mem::take(&mut self.state.events);
        if !self.visible {
            return out;
        }

        if !self.click_through {
            for ev in events {
                match ev {
                    OverlayEvent::MouseMoved(lx, ly) => {
                        if let Some(drag) = self.drag {
                            self.update_drag(drag, surface);
                        } else {
                            let edges =
                                classify_edges(lx, ly, self.width as f32, self.height as f32);
                            if edges.any() {
                                self.state.cursor = cursor_for_edges(edges);
                                self.resize_highlight = true;
                            } else if is_in_header_drag_zone(self.hud, lx, ly, self.width as f32) {
                                self.state.cursor = CursorKind::SizeAll;
                                self.resize_highlight = false;
                            } else if self.state.point_in_edit_rect(lx, ly) {
                                self.state.cursor = CursorKind::IBeam;
                                self.resize_highlight = false;
                            } else {
                                self.state.cursor = CursorKind::Arrow;
                                self.resize_highlight = false;
                            }
                            surface.inject_pointer_moved(lx, ly);
                        }
                    }
                    OverlayEvent::MouseLeftDown(lx, ly) => {
                        let edges = classify_edges(lx, ly, self.width as f32, self.height as f32);
                        if edges.any() {
                            if let Some(cur) = cursor_screen_pos() {
                                self.drag = Some(ActiveDrag::Resize {
                                    edges,
                                    start_cursor: cur,
                                    start_x: self.x,
                                    start_y: self.y,
                                    start_w: self.width,
                                    start_h: self.height,
                                });
                                self.resize_highlight = true;
                                surface.inject_pointer_exited();
                            }
                        } else {
                            if self.state.point_in_edit_rect(lx, ly) {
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
                                    });
                                    self.state.cursor = CursorKind::SizeAll;
                                    surface.inject_pointer_exited();
                                }
                            }
                        }
                    }
                    OverlayEvent::MouseLeftUp(lx, ly) => {
                        if let Some(drag) = self.drag.take() {
                            self.finish_drag(drag, surface, &mut out);
                        } else {
                            surface.inject_pointer_moved(lx, ly);
                            surface.inject_pointer_released(lx, ly);
                        }
                    }
                    OverlayEvent::MouseRightDown => {
                        if self.drag.is_none() {
                            if let Some(cur) = cursor_screen_pos() {
                                self.drag = Some(ActiveDrag::Move {
                                    start_cursor: cur,
                                    start_pos: (self.x, self.y),
                                });
                                self.state.cursor = CursorKind::SizeAll;
                                surface.inject_pointer_exited();
                            }
                        }
                    }
                    OverlayEvent::MouseRightUp => {
                        if let Some(drag) = self.drag.take() {
                            self.finish_drag(drag, surface, &mut out);
                        }
                    }
                    OverlayEvent::MouseLeave => {
                        if self.drag.is_none() {
                            self.resize_highlight = false;
                            self.state.cursor = CursorKind::Arrow;
                            surface.inject_pointer_exited();
                        }
                    }
                    OverlayEvent::MouseWheel(lx, ly, steps) => {
                        if self.drag.is_none() {
                            surface.inject_pointer_scrolled(lx, ly, 0.0, steps as f32 * 40.0);
                        }
                    }
                    OverlayEvent::FocusChanged(active) => {
                        surface.inject_window_active(active);
                        if !active {
                            surface.inject_key_released(vrc_render::SharedString::from(
                                vrc_render::Key::Control,
                            ));
                            surface.inject_key_released(vrc_render::SharedString::from(
                                vrc_render::Key::Shift,
                            ));
                        }
                        out.text_events.push(OverlayTextEvent::FocusChanged(active));
                    }
                    OverlayEvent::KeyDown {
                        vk,
                        ctrl_down,
                        alt_down,
                        shift_down,
                    } => {
                        if vk == VK_ESCAPE.0 && !ctrl_down && !alt_down {
                            out.text_events.push(OverlayTextEvent::EscapeRequested);
                        } else if vk == VK_RETURN.0 && !ctrl_down && !alt_down {
                            if shift_down {
                                out.text_events.push(OverlayTextEvent::NewlineRequested);
                            } else {
                                out.text_events.push(OverlayTextEvent::SubmitRequested);
                            }
                        } else {
                            out.text_events.push(OverlayTextEvent::KeyDown { vk, ctrl_down });
                        }
                    }
                    OverlayEvent::KeyUp { vk, ctrl_down } => {
                        if vk != VK_RETURN.0 && vk != VK_ESCAPE.0 {
                            out.text_events.push(OverlayTextEvent::KeyUp { vk, ctrl_down });
                        }
                    }
                    OverlayEvent::CharInput { ch, ctrl_down } => {
                        if !ctrl_down && !ch.is_control() {
                            out.text_events.push(OverlayTextEvent::CharInput(ch));
                        }
                    }
                    OverlayEvent::ImeStart => {
                        out.text_events.push(OverlayTextEvent::ImeStart);
                    }
                    OverlayEvent::ImePreedit(text) => {
                        out.text_events.push(OverlayTextEvent::ImePreedit(text));
                    }
                    OverlayEvent::ImeCommit(text) => {
                        out.text_events.push(OverlayTextEvent::ImeCommit(text));
                    }
                    OverlayEvent::ImeEnd => {
                        out.text_events.push(OverlayTextEvent::ImeEnd);
                    }
                }
            }
        }

        // Present whenever Slint redrew or opacity/visibility/rect forced a layered upload.
        let (sw, sh) = (surface.width(), surface.height());
        if let Some(rgba) = surface.render_if_needed() {
            self.present_rgba(sw, sh, rgba);
            self.force_present = false;
        } else if self.force_present {
            let rgba = surface.rgba_bytes();
            self.present_rgba(sw, sh, rgba);
            self.force_present = false;
        }

        out.resize_highlight = self.resize_highlight;
        out
    }

    /// Re-render and upload the layered window immediately if post-tick UI updates (such as
    /// inline IME preedit/commit or speech insertion) marked the Slint surface dirty.
    pub fn present_if_dirty(&mut self, surface: &mut OffscreenSurface) {
        if !self.visible {
            return;
        }
        let (sw, sh) = (surface.width(), surface.height());
        if let Some(rgba) = surface.render_if_needed() {
            self.present_rgba(sw, sh, rgba);
            self.force_present = false;
        }
    }

    fn update_drag(&mut self, drag: ActiveDrag, surface: &mut OffscreenSurface) {
        let Some((cx, cy)) = cursor_screen_pos() else {
            return;
        };
        match drag {
            ActiveDrag::Move {
                start_cursor: (sx, sy),
                start_pos: (ox, oy),
            } => {
                let nx = ox + (cx - sx);
                let ny = oy + (cy - sy);
                if nx != self.x || ny != self.y {
                    self.x = nx;
                    self.y = ny;
                    unsafe {
                        let _ = SetWindowPos(
                            self.hwnd,
                            None,
                            self.x,
                            self.y,
                            0,
                            0,
                            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                        );
                    }
                }
            }
            ActiveDrag::Resize {
                edges,
                start_cursor: (sx, sy),
                start_x,
                start_y,
                start_w,
                start_h,
            } => {
                let (min_w, min_h) = min_size_for_hud(self.hud);
                let dx = cx - sx;
                let dy = cy - sy;

                let mut nx = start_x;
                let mut ny = start_y;
                let mut nw = start_w as i32;
                let mut nh = start_h as i32;

                if edges.right {
                    nw = (start_w as i32 + dx).clamp(min_w as i32, MAX_OVERLAY_W as i32);
                }
                if edges.left {
                    let max_shift = start_w as i32 - min_w as i32;
                    let min_shift = start_w as i32 - MAX_OVERLAY_W as i32;
                    let shift = dx.clamp(min_shift, max_shift);
                    nx = start_x + shift;
                    nw = start_w as i32 - shift;
                }
                if edges.bottom {
                    nh = (start_h as i32 + dy).clamp(min_h as i32, MAX_OVERLAY_H as i32);
                }
                if edges.top {
                    let max_shift = start_h as i32 - min_h as i32;
                    let min_shift = start_h as i32 - MAX_OVERLAY_H as i32;
                    let shift = dy.clamp(min_shift, max_shift);
                    ny = start_y + shift;
                    nh = start_h as i32 - shift;
                }

                let nw = nw.max(min_w as i32) as u32;
                let nh = nh.max(min_h as i32) as u32;
                self.x = nx;
                self.y = ny;
                self.width = nw;
                self.height = nh;
                self.state.width = nw;
                self.state.height = nh;

                if self.last_live_resize.elapsed() >= OVERLAY_LIVE_RESIZE_INTERVAL {
                    surface.resize(nw, nh);
                    self.force_present = true;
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
            self.force_present = true;
        }
        self.resize_highlight = false;
        self.state.cursor = CursorKind::Arrow;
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

    unsafe fn ensure_dib(&mut self, width: u32, height: u32) -> Result<()> {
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
        let hbm = CreateDIBSection(Some(self.mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)?;
        if hbm.0.is_null() || bits.is_null() {
            return Err(anyhow!("CreateDIBSection returned null for desktop overlay"));
        }
        let old = SelectObject(self.mem_dc, HGDIOBJ(hbm.0));
        self.dib_bitmap = hbm;
        self.old_bitmap = old;
        self.dib_bits = bits as *mut u8;
        self.dib_size = (width, height);
        Ok(())
    }

    unsafe fn release_dib(&mut self) {
        if !self.dib_bitmap.0.is_null() {
            if !self.old_bitmap.0.is_null() {
                let _ = SelectObject(self.mem_dc, self.old_bitmap);
                self.old_bitmap = HGDIOBJ::default();
            }
            let _ = DeleteObject(HGDIOBJ(self.dib_bitmap.0));
            self.dib_bitmap = HBITMAP::default();
            self.dib_bits = std::ptr::null_mut();
            self.dib_size = (0, 0);
        }
    }

    fn present_rgba(&mut self, width: u32, height: u32, rgba: &[u8]) {
        let expected = (width as usize) * (height as usize) * 4;
        if width == 0 || height == 0 || rgba.len() < expected {
            return;
        }
        unsafe {
            if let Err(err) = self.ensure_dib(width, height) {
                warn!(?self.hud, %err, "Failed to allocate layered DIB");
                return;
            }
            let dst = std::slice::from_raw_parts_mut(self.dib_bits, expected);
            // Slint outputs premultiplied RGBA8; UpdateLayeredWindow expects premultiplied BGRA8.
            for (src, px) in rgba[..expected].chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
                px[0] = src[2];
                px[1] = src[1];
                px[2] = src[0];
                px[3] = src[3];
            }

            let pt_dst = POINT {
                x: self.x,
                y: self.y,
            };
            let size = SIZE {
                cx: width as i32,
                cy: height as i32,
            };
            let pt_src = POINT { x: 0, y: 0 };
            let alpha = (self.opacity.clamp(0.25, 1.0) * 255.0).round() as u8;
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: alpha,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let _ = UpdateLayeredWindow(
                self.hwnd,
                None,
                Some(&pt_dst),
                Some(&size),
                Some(self.mem_dc),
                Some(&pt_src),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
        }
    }
}

impl Drop for LayeredHudWindow {
    fn drop(&mut self) {
        unsafe {
            SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
            self.release_dib();
            if !self.mem_dc.0.is_null() {
                let _ = DeleteDC(self.mem_dc);
                self.mem_dc = HDC::default();
            }
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

pub fn map_vk_to_slint_key(vk: u16, ctrl_down: bool) -> Option<vrc_render::SharedString> {
    use vrc_render::{Key, SharedString};

    let special = match vk {
        x if x == VK_CONTROL.0 => Some(Key::Control),
        x if x == VK_SHIFT.0 => Some(Key::Shift),
        x if x == VK_BACK.0 => Some(Key::Backspace),
        x if x == VK_DELETE.0 => Some(Key::Delete),
        x if x == VK_RETURN.0 => Some(Key::Return),
        x if x == VK_ESCAPE.0 => Some(Key::Escape),
        x if x == VK_TAB.0 => Some(Key::Tab),
        x if x == VK_LEFT.0 => Some(Key::LeftArrow),
        x if x == VK_RIGHT.0 => Some(Key::RightArrow),
        x if x == VK_UP.0 => Some(Key::UpArrow),
        x if x == VK_DOWN.0 => Some(Key::DownArrow),
        x if x == VK_HOME.0 => Some(Key::Home),
        x if x == VK_END.0 => Some(Key::End),
        _ => None,
    };
    if let Some(k) = special {
        return Some(SharedString::from(k));
    }
    if ctrl_down && (0x41..=0x5A).contains(&vk) {
        let lower = (vk as u8 + 32) as char;
        return Some(SharedString::from(lower.to_string()));
    }
    None
}

pub fn is_nav_or_edit_vk(vk: u16, ctrl_down: bool) -> bool {
    matches!(
        vk,
        x if x == VK_BACK.0
            || x == VK_DELETE.0
            || x == VK_LEFT.0
            || x == VK_RIGHT.0
            || x == VK_UP.0
            || x == VK_DOWN.0
            || x == VK_HOME.0
            || x == VK_END.0
    ) || (ctrl_down && matches!(vk, 0x41 | 0x43 | 0x56 | 0x58 | 0x5A | 0x59))
}

fn cursor_screen_pos() -> Option<(i32, i32)> {
    unsafe {
        let mut pt = POINT::default();
        if GetCursorPos(&mut pt).is_ok() {
            Some((pt.x, pt.y))
        } else {
            None
        }
    }
}

/// Global and contextual hotkey triggers emitted by `GlobalHotkeyHost`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesktopHotkeyEvent {
    ToggleSpeak,
    ToggleTranslate,
    ToggleClickThrough,
    SendChatbox,
    ClearDraft,
}

struct HotkeyWndState {
    events: Vec<DesktopHotkeyEvent>,
}

unsafe extern "system" fn hotkey_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut HotkeyWndState;
    if !ptr.is_null() && msg == WM_HOTKEY {
        let state = &mut *ptr;
        match wparam.0 as i32 {
            HOTKEY_ID_SPEAK => state.events.push(DesktopHotkeyEvent::ToggleSpeak),
            HOTKEY_ID_TRANSLATE => state.events.push(DesktopHotkeyEvent::ToggleTranslate),
            HOTKEY_ID_CLICK_THROUGH => state.events.push(DesktopHotkeyEvent::ToggleClickThrough),
            HOTKEY_ID_SEND_CHATBOX => state.events.push(DesktopHotkeyEvent::SendChatbox),
            HOTKEY_ID_CLEAR_DRAFT => state.events.push(DesktopHotkeyEvent::ClearDraft),
            _ => {}
        }
        return LRESULT(0);
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

fn spec_to_win32_mods(spec: HotkeySpec) -> HOT_KEY_MODIFIERS {
    let mut mods = MOD_NOREPEAT;
    if spec.alt {
        mods |= MOD_ALT;
    }
    if spec.ctrl {
        mods |= MOD_CONTROL;
    }
    if spec.shift {
        mods |= MOD_SHIFT;
    }
    if spec.win {
        mods |= MOD_WIN;
    }
    mods
}

fn query_hwnd_is_vrchat(hwnd: HWND) -> bool {
    if hwnd.0.is_null() {
        return false;
    }
    unsafe {
        let mut pid: u32 = 0;
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return false;
        }
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(handle);
        if !ok || len == 0 {
            return false;
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        let exe = path.rsplit(['\\', '/']).next().unwrap_or("");
        exe.eq_ignore_ascii_case("VRChat.exe")
    }
}

/// Message-only Win32 window owning system-wide `RegisterHotKey` registrations
/// plus dynamically-bound contextual draft hotkeys (active only while VRChat is foreground).
pub struct GlobalHotkeyHost {
    hwnd: HWND,
    state: Box<HotkeyWndState>,
    registered_ids: Vec<i32>,
    draft_registered_ids: Vec<i32>,
    suspended: bool,
    draft_active: bool,
    last_specs: [Option<HotkeySpec>; 3],
    draft_specs: [Option<HotkeySpec>; 2],
    last_fg_hwnd: isize,
    last_fg_is_vrchat: bool,
}

impl GlobalHotkeyHost {
    pub fn create() -> Result<Self> {
        unsafe {
            let hmodule = GetModuleHandleW(None)?;
            let hinstance: HINSTANCE = hmodule.into();
            let class_name = to_wide("VRCMuteHelperHotkeyHostClass");
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(hotkey_wnd_proc),
                hInstance: hinstance,
                lpszClassName: PCWSTR(class_name.as_ptr()),
                ..Default::default()
            };
            let _ = RegisterClassExW(&wc);

            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(class_name.as_ptr()),
                PCWSTR::null(),
                WS_POPUP,
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                Some(hinstance),
                None,
            )?;
            if hwnd.0.is_null() {
                return Err(anyhow!("Failed to create message-only window for global hotkeys"));
            }

            let mut state = Box::new(HotkeyWndState { events: Vec::new() });
            let ptr = (&mut *state) as *mut HotkeyWndState;
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);

            Ok(Self {
                hwnd,
                state,
                registered_ids: Vec::new(),
                draft_registered_ids: Vec::new(),
                suspended: false,
                draft_active: false,
                last_specs: [None, None, None],
                draft_specs: [None, None],
                last_fg_hwnd: 0,
                last_fg_is_vrchat: false,
            })
        }
    }

    /// Returns `true` when `VRChat.exe` or `extra_hwnd` (e.g. Speak HUD) currently owns the
    /// foreground window (process lookup cached per HWND).
    pub fn is_vrchat_or_hwnd_foreground(&mut self, extra_hwnd: isize) -> bool {
        let fg = unsafe { GetForegroundWindow() };
        let raw = fg.0 as isize;
        if raw != 0 && raw == extra_hwnd {
            return true;
        }
        if raw != self.last_fg_hwnd {
            self.last_fg_hwnd = raw;
            self.last_fg_is_vrchat = query_hwnd_is_vrchat(fg);
        }
        self.last_fg_is_vrchat
    }

    /// Dynamically register or unregister the contextual Send / Clear draft hotkeys so bare keys
    /// like `Enter` and `Backspace` are only intercepted while VRChat is focused with pending text.
    pub fn sync_draft_hotkeys(&mut self, should_be_active: bool) {
        let target = should_be_active && !self.suspended;
        if target == self.draft_active {
            return;
        }
        self.draft_active = target;
        if target {
            self.register_draft_all();
        } else {
            self.unregister_draft();
        }
    }

    /// Apply hotkey strings from `DesktopModeConfig`. Returns warning descriptions for any
    /// hotkeys that could not be parsed or were already claimed by another application.
    pub fn apply_config(&mut self, cfg: &DesktopModeConfig) -> Vec<String> {
        let mut warnings = Vec::new();
        let entries = [
            ("开关语音转文字", &cfg.hotkey_toggle_speak),
            ("开关翻译窗口", &cfg.hotkey_toggle_translate),
            ("切换鼠标穿透", &cfg.hotkey_toggle_click_through),
        ];

        let mut parsed = [None, None, None];
        for (i, (label, raw)) in entries.iter().enumerate() {
            match HotkeySpec::parse(raw) {
                Ok(spec) => parsed[i] = spec,
                Err(err) => warnings.push(format!("{label}: {err}")),
            }
        }
        self.last_specs = parsed;

        let draft_entries = [
            ("发送到 Chatbox", &cfg.hotkey_send_chatbox),
            ("清空", &cfg.hotkey_clear_draft),
        ];
        let mut parsed_draft = [None, None];
        for (i, (label, raw)) in draft_entries.iter().enumerate() {
            match HotkeySpec::parse_contextual(raw) {
                Ok(spec) => parsed_draft[i] = spec,
                Err(err) => warnings.push(format!("{label}: {err}")),
            }
        }
        self.draft_specs = parsed_draft;

        if self.suspended {
            return warnings;
        }
        warnings.extend(self.reregister_all());
        if self.draft_active {
            self.register_draft_all();
        } else {
            self.unregister_draft();
        }
        warnings
    }

    /// Temporarily unregister all global & contextual hotkeys while recording a new binding in the Settings UI.
    pub fn set_suspended(&mut self, suspended: bool) -> Vec<String> {
        if self.suspended == suspended {
            return Vec::new();
        }
        self.suspended = suspended;
        if suspended {
            self.unregister_all();
            self.unregister_draft();
            self.draft_active = false;
            self.state.events.clear();
            Vec::new()
        } else {
            self.reregister_all()
        }
    }

    pub fn drain_events(&mut self) -> Vec<DesktopHotkeyEvent> {
        if self.suspended {
            self.state.events.clear();
            return Vec::new();
        }
        std::mem::take(&mut self.state.events)
    }

    fn unregister_all(&mut self) {
        unsafe {
            for id in self.registered_ids.drain(..) {
                let _ = UnregisterHotKey(Some(self.hwnd), id);
            }
        }
    }

    fn unregister_draft(&mut self) {
        unsafe {
            for id in self.draft_registered_ids.drain(..) {
                let _ = UnregisterHotKey(Some(self.hwnd), id);
            }
        }
    }

    fn register_draft_all(&mut self) {
        self.unregister_draft();
        let slots = [
            (HOTKEY_ID_SEND_CHATBOX, "发送到 Chatbox", self.draft_specs[0]),
            (HOTKEY_ID_CLEAR_DRAFT, "清空", self.draft_specs[1]),
        ];
        for (id, label, spec_opt) in slots {
            let Some(spec) = spec_opt else {
                continue;
            };
            unsafe {
                match RegisterHotKey(Some(self.hwnd), id, spec_to_win32_mods(spec), spec.vk) {
                    Ok(()) => {
                        self.draft_registered_ids.push(id);
                        debug!(action = label, hotkey = %spec, "Activated contextual desktop hotkey");
                    }
                    Err(err) => {
                        warn!(action = label, hotkey = %spec, %err, "Failed to activate contextual hotkey");
                    }
                }
            }
        }
    }

    fn reregister_all(&mut self) -> Vec<String> {
        self.unregister_all();
        let mut warnings = Vec::new();
        let slots = [
            (HOTKEY_ID_SPEAK, "开关语音转文字", self.last_specs[0]),
            (HOTKEY_ID_TRANSLATE, "开关翻译窗口", self.last_specs[1]),
            (HOTKEY_ID_CLICK_THROUGH, "切换鼠标穿透", self.last_specs[2]),
        ];
        for (id, label, spec_opt) in slots {
            let Some(spec) = spec_opt else {
                continue;
            };
            unsafe {
                match RegisterHotKey(Some(self.hwnd), id, spec_to_win32_mods(spec), spec.vk) {
                    Ok(()) => {
                        self.registered_ids.push(id);
                        info!(action = label, hotkey = %spec, "Registered global desktop hotkey");
                    }
                    Err(err) => {
                        warn!(action = label, hotkey = %spec, %err, "Failed to register global hotkey");
                        warnings.push(format!("{} ({}) 注册失败，可能与其他软件冲突", label, spec));
                    }
                }
            }
        }
        warnings
    }
}

impl Drop for GlobalHotkeyHost {
    fn drop(&mut self) {
        self.unregister_draft();
        self.unregister_all();
        unsafe {
            SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edge_classification_and_cursors_cover_all_8_directions() {
        let tl = classify_edges(2.0, 3.0, 700.0, 300.0);
        assert!(tl.left && tl.top && !tl.right && !tl.bottom);
        assert_eq!(cursor_for_edges(tl), CursorKind::SizeNWSE);

        let tr = classify_edges(695.0, 2.0, 700.0, 300.0);
        assert!(tr.right && tr.top);
        assert_eq!(cursor_for_edges(tr), CursorKind::SizeNESW);

        let right = classify_edges(698.0, 150.0, 700.0, 300.0);
        assert!(right.right && !right.top && !right.bottom);
        assert_eq!(cursor_for_edges(right), CursorKind::SizeWE);

        let bottom = classify_edges(350.0, 295.0, 700.0, 300.0);
        assert!(bottom.bottom && !bottom.left && !bottom.right);
        assert_eq!(cursor_for_edges(bottom), CursorKind::SizeNS);

        let interior = classify_edges(350.0, 150.0, 700.0, 300.0);
        assert!(!interior.any());
        assert_eq!(cursor_for_edges(interior), CursorKind::Arrow);
    }

    #[test]
    fn header_drag_zone_leaves_right_buttons_clickable() {
        // Speak HUD: left title is draggable, right lock button is clickable
        assert!(is_in_header_drag_zone(HudKind::Speak, 120.0, 36.0, 700.0));
        assert!(!is_in_header_drag_zone(HudKind::Speak, 640.0, 36.0, 700.0));
        assert!(!is_in_header_drag_zone(HudKind::Speak, 120.0, 180.0, 700.0));

        // Translate HUD: left title is draggable, 4 right buttons are clickable
        assert!(is_in_header_drag_zone(HudKind::Translate, 100.0, 26.0, 760.0));
        assert!(!is_in_header_drag_zone(HudKind::Translate, 560.0, 26.0, 760.0));
    }
}
