//! Safe Win32 off-screen IME host window, TSF UILess sink, IMM32 queries, and `SendInput`.

mod imm;
mod tsf;

use std::mem::size_of;

use anyhow::{anyhow, Result};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::Ime::{
    ImmGetContext, ImmGetConversionStatus, ImmGetOpenStatus, ImmNotifyIME, ImmReleaseContext,
    ImmSetConversionStatus, ImmSetOpenStatus, CPS_CANCEL, CPS_COMPLETE, GCS_COMPSTR, GCS_RESULTSTR,
    IME_CMODE_FULLSHAPE, IME_CMODE_NATIVE, IME_CONVERSION_MODE, IME_SENTENCE_MODE,
    IMN_CHANGECANDIDATE, IMN_CLOSECANDIDATE, IMN_OPENCANDIDATE, ISC_SHOWUIALLCANDIDATEWINDOW,
    ISC_SHOWUICOMPOSITIONWINDOW, NI_COMPOSITIONSTR,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ActivateKeyboardLayout, GetKeyboardLayout, GetKeyboardLayoutList, MapVirtualKeyW, SendInput,
    SetFocus, ACTIVATE_KEYBOARD_LAYOUT_FLAGS, HKL, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT,
    KEYBD_EVENT_FLAGS, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, MAPVK_VK_TO_VSC, VIRTUAL_KEY,
    VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_HOME, VK_LEFT, VK_LWIN, VK_MENU, VK_NEXT, VK_PRIOR,
    VK_PROCESSKEY, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_SPACE, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, CreateWindowExW, DefWindowProcW, DispatchMessageW, GetForegroundWindow,
    GetWindowLongPtrW, IsWindow, IsWindowVisible, PeekMessageW, RegisterClassExW,
    SetForegroundWindow, SetWindowLongPtrW, ShowWindow, TranslateMessage, CS_HREDRAW, CS_VREDRAW,
    GWL_EXSTYLE, MSG, PM_REMOVE, SW_HIDE, SW_SHOW, WM_ACTIVATE, WM_CHAR, WM_IME_COMPOSITION,
    WM_IME_ENDCOMPOSITION, WM_IME_NOTIFY, WM_IME_SETCONTEXT, WM_IME_STARTCOMPOSITION,
    WM_INPUTLANGCHANGE, WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS, WM_SETFOCUS, WNDCLASSEXW,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
};

use super::common::{
    dispatch_wnd_proc, is_alt_down, is_ctrl_down, is_shift_down, read_ime_comp_string, to_wide,
    OwnedWindow,
};
use super::layered_window::OverlayTextEvent;
use imm::read_imm_candidate_list;

pub use tsf::{ComApartment, TsfCapture, TsfRuntime};

const OFFSCREEN_POS: i32 = -32000;

/// Raw current-page candidate data captured read-only from TSF/IMM32 (up to 9 items per IME page).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RawImePage {
    pub items: Vec<String>,
    pub selected_in_ime_page: i32,
    pub ime_page_index: u32,
    pub ime_page_count: u32,
    pub reading: String,
}

#[derive(Default)]
struct VrImeWndState {
    ime_composing: bool,
    high_surrogate: Option<u16>,
    events: Vec<OverlayTextEvent>,
    imm_update: Option<RawImePage>,
    lang_changed: bool,
    capture: TsfCapture,
}

/// Safe off-screen Win32 window hosting VR keyboard/IME input and foreground handoff.
pub struct ImeHostWindow {
    window: OwnedWindow<VrImeWndState>,
    prev_foreground: Option<HWND>,
}

impl ImeHostWindow {
    pub fn create() -> Result<Self> {
        // SAFETY: Retrieving the current executable's module handle.
        let hinstance: HINSTANCE = unsafe { GetModuleHandleW(None)? }.into();
        let class_name = to_wide("VRCMuteHelperVrImeHostClass");
        let title_w = to_wide("VRCMuteHelper VR IME Host");

        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(vr_ime_wnd_proc),
            hInstance: hinstance,
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        // SAFETY: Registering our off-screen IME window class.
        let atom = unsafe { RegisterClassExW(&wc) };
        if atom == 0 {
            // SAFETY: Reading last Win32 error immediately after `RegisterClassExW`.
            let err = unsafe { GetLastError() };
            if err.0 != 1410 {
                // ERROR_CLASS_ALREADY_EXISTS
                return Err(anyhow!("RegisterClassExW(VR IME) failed: {err:?}"));
            }
        }

        // SAFETY: Creating a 1x1 off-screen tool popup window on the UI STA thread.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                PCWSTR(class_name.as_ptr()),
                PCWSTR(title_w.as_ptr()),
                WS_POPUP,
                OFFSCREEN_POS,
                OFFSCREEN_POS,
                1,
                1,
                None,
                None,
                Some(hinstance),
                None,
            )?
        };
        if hwnd.0.is_null() {
            return Err(anyhow!("CreateWindowExW(VR IME) returned null HWND"));
        }

        // SAFETY: `hwnd` is a freshly created window on this thread whose `vr_ime_wnd_proc`
        // dispatches through `dispatch_wnd_proc::<VrImeWndState>` and whose `GWLP_USERDATA` is 0.
        let window = unsafe { OwnedWindow::attach(hwnd, VrImeWndState::default()) };

        Ok(Self {
            window,
            prev_foreground: None,
        })
    }

    pub fn tsf_capture(&self) -> TsfCapture {
        self.window.state().borrow().capture.clone()
    }

    pub fn set_capture_active(&self, active: bool) {
        self.window.state().borrow().capture.set_active(active);
    }

    pub fn clear_capture_and_imm(&self) {
        let mut s = self.window.state().borrow_mut();
        s.imm_update = None;
        s.capture.clear();
    }

    pub fn is_ime_composing(&self) -> bool {
        self.window.state().borrow().ime_composing
    }

    pub fn set_ime_composing(&self, composing: bool) {
        self.window.state().borrow_mut().ime_composing = composing;
    }

    pub fn push_event(&self, event: OverlayTextEvent) {
        self.window.state().borrow_mut().events.push(event);
    }

    pub fn take_lang_changed(&self) -> bool {
        self.window.state().borrow().lang_changed
    }

    pub fn clear_lang_changed(&self) {
        self.window.state().borrow_mut().lang_changed = false;
    }

    pub fn mark_lang_changed(&self) {
        self.window.state().borrow_mut().lang_changed = true;
    }

    pub fn drain_tick_updates(&self) -> (Vec<OverlayTextEvent>, Option<RawImePage>) {
        let mut s = self.window.state().borrow_mut();
        let imm_update = s.imm_update.take();
        let update = s.capture.take_update(imm_update);
        let events = std::mem::take(&mut s.events);
        (events, update)
    }

    pub fn cancel_composition(&self) {
        let Some(hwnd) = self.window.live_hwnd() else {
            return;
        };
        // SAFETY: `hwnd` is guaranteed live; acquiring transient IMM32 context and cancelling composition.
        unsafe {
            let himc = ImmGetContext(hwnd);
            if !himc.is_invalid() {
                let _ = ImmNotifyIME(himc, NI_COMPOSITIONSTR, CPS_CANCEL, 0);
                let _ = ImmReleaseContext(hwnd, himc);
            }
        }
    }

    pub fn complete_composition(&self) {
        let Some(hwnd) = self.window.live_hwnd() else {
            return;
        };
        // SAFETY: `hwnd` is guaranteed live; acquiring transient IMM32 context and completing composition.
        unsafe {
            let himc = ImmGetContext(hwnd);
            if !himc.is_invalid() {
                let _ = ImmNotifyIME(himc, NI_COMPOSITIONSTR, CPS_COMPLETE, 0);
                let _ = ImmReleaseContext(hwnd, himc);
            }
        }
    }

    pub fn hide_and_restore(&mut self) {
        if let Some(hwnd) = self.window.live_hwnd() {
            // SAFETY: `hwnd` is guaranteed live and no `RefCell` borrow is held.
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
                let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex | (WS_EX_NOACTIVATE.0 as isize));
            }
        }
        self.restore_prev_foreground();
    }

    pub fn is_foreground(&self) -> bool {
        let Some(hwnd) = self.window.live_hwnd() else {
            return false;
        };
        // SAFETY: Reading foreground window handle.
        unsafe { GetForegroundWindow() == hwnd }
    }

    pub fn pump_window_messages(&mut self) {
        let mut msg = MSG::default();
        for _ in 0..256 {
            let Some(hwnd) = self.window.live_hwnd() else {
                break;
            };
            // SAFETY: `hwnd` is guaranteed live and no `RefCell` borrow is held.
            let has_msg =
                unsafe { PeekMessageW(&mut msg, Some(hwnd), 0, 0, PM_REMOVE) }.as_bool();
            if !has_msg {
                break;
            }
            // SAFETY: Translating and dispatching message for `hwnd`.
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    pub fn capture_prev_foreground(&mut self) {
        // SAFETY: Reading foreground window handle.
        let fg = unsafe { GetForegroundWindow() };
        if !fg.0.is_null() && Some(fg) != self.window.live_hwnd() {
            self.prev_foreground = Some(fg);
        }
    }

    pub fn acquire_focus(&mut self) {
        let Some(hwnd) = self.window.live_hwnd() else {
            return;
        };
        // SAFETY: `hwnd` is guaranteed live and no `RefCell` borrow is held.
        unsafe {
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            if (ex & (WS_EX_NOACTIVATE.0 as isize)) != 0 {
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex & !(WS_EX_NOACTIVATE.0 as isize));
            }
            let _ = ShowWindow(hwnd, SW_SHOW);
            force_foreground_window(hwnd);
            let _ = SetFocus(Some(hwnd));
        }
    }

    fn restore_prev_foreground(&mut self) {
        if let Some(prev) = self.prev_foreground.take() {
            // SAFETY: Verifying `prev` is still a valid visible window before restoring foreground.
            unsafe {
                if IsWindow(Some(prev)).as_bool() && IsWindowVisible(prev).as_bool() {
                    force_foreground_window(prev);
                }
            }
        }
    }

    /// Inject a virtual key press + release via `SendInput` (hardware scancode).
    pub fn send_virtual_key_input(&self, vk: u16, shift: bool) {
        let mut inputs: Vec<INPUT> = Vec::with_capacity(4);
        if shift {
            inputs.push(make_key_input(VK_SHIFT.0, false));
        }
        inputs.push(make_key_input(vk, false));
        inputs.push(make_key_input(vk, true));
        if shift {
            inputs.push(make_key_input(VK_SHIFT.0, true));
        }
        // SAFETY: `inputs` is a valid slice of initialized `INPUT` structs.
        unsafe {
            let _ = SendInput(&inputs, size_of::<INPUT>() as i32);
        }
    }

    /// Toggle between CJK native mode and alphanumeric mode, returning `false` if current layout
    /// is non-CJK (caller should cycle input language instead).
    pub fn toggle_cjk_native_mode(&self) -> bool {
        // SAFETY: Reading active keyboard layout for the current thread.
        let hkl = unsafe { GetKeyboardLayout(0) };
        let primary_lang = (hkl.0 as usize & 0xFFFF) & 0x03FF;
        let is_cjk = matches!(primary_lang, 0x04 | 0x11 | 0x12);
        if !is_cjk {
            return false;
        }

        let Some(hwnd) = self.window.live_hwnd() else {
            return true;
        };

        // SAFETY: `hwnd` is guaranteed live; acquiring transient IMM32 context and toggling native bit.
        unsafe {
            let himc = ImmGetContext(hwnd);
            if !himc.is_invalid() {
                let open = ImmGetOpenStatus(himc).as_bool();
                let mut conv = IME_CONVERSION_MODE(0);
                let mut sent = IME_SENTENCE_MODE(0);
                let _ = ImmGetConversionStatus(himc, Some(&mut conv), Some(&mut sent));
                let currently_native = open && (conv.0 & IME_CMODE_NATIVE.0) != 0;
                if currently_native {
                    let next_conv = IME_CONVERSION_MODE(
                        conv.0 & !(IME_CMODE_NATIVE.0 | IME_CMODE_FULLSHAPE.0),
                    );
                    let _ = ImmSetConversionStatus(himc, next_conv, sent);
                } else {
                    let _ = ImmSetOpenStatus(himc, true);
                    let next_conv = if primary_lang == 0x11 {
                        IME_CONVERSION_MODE(conv.0 | IME_CMODE_NATIVE.0 | IME_CMODE_FULLSHAPE.0)
                    } else {
                        IME_CONVERSION_MODE(conv.0 | IME_CMODE_NATIVE.0)
                    };
                    let _ = ImmSetConversionStatus(himc, next_conv, sent);
                }
                let _ = ImmReleaseContext(hwnd, himc);
            }
        }
        true
    }

    /// Cycle installed Windows input methods / keyboard languages (`Win + Space` with HKL fallback).
    pub fn cycle_input_language(&self) {
        let inputs = [
            make_key_input(VK_LWIN.0, false),
            make_key_input(VK_SPACE.0, false),
            make_key_input(VK_SPACE.0, true),
            make_key_input(VK_LWIN.0, true),
        ];
        // SAFETY: Injecting Win+Space via `SendInput`, with in-process HKL list fallback.
        let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
        if sent == 0 {
            let mut hkls = [HKL::default(); 16];
            // SAFETY: `hkls` provides 16 writable HKL slots.
            let count = unsafe { GetKeyboardLayoutList(Some(&mut hkls)) };
            if count > 1 {
                let count = (count as usize).min(hkls.len());
                // SAFETY: Reading active HKL for current thread.
                let cur = unsafe { GetKeyboardLayout(0) };
                let pos = hkls[..count].iter().position(|&h| h == cur).unwrap_or(0);
                let next = hkls[(pos + 1) % count];
                // SAFETY: `KLF_SETFORPROCESS = 0x00000100` activates a layout from `GetKeyboardLayoutList`.
                unsafe {
                    let _ = ActivateKeyboardLayout(next, ACTIVATE_KEYBOARD_LAYOUT_FLAGS(0x0100));
                }
            }
        }
    }

    /// Query the compact language/native-mode badge (e.g. `("中", true)` / `("英", false)`).
    pub fn query_ime_badge(&self) -> (String, bool) {
        // SAFETY: Reading active HKL for current thread.
        let hkl = unsafe { GetKeyboardLayout(0) };
        let lang_id = (hkl.0 as usize) & 0xFFFF;
        let primary = lang_id & 0x03FF;
        let sub = (lang_id >> 10) & 0x3F;

        let mut is_native = false;
        if let Some(hwnd) = self.window.live_hwnd() {
            // SAFETY: `hwnd` is guaranteed live; acquiring transient IMM32 context.
            unsafe {
                let himc = ImmGetContext(hwnd);
                if !himc.is_invalid() {
                    let open = ImmGetOpenStatus(himc).as_bool();
                    let mut conv = IME_CONVERSION_MODE(0);
                    let mut sent = IME_SENTENCE_MODE(0);
                    let _ = ImmGetConversionStatus(himc, Some(&mut conv), Some(&mut sent));
                    is_native = open && (conv.0 & IME_CMODE_NATIVE.0) != 0;
                    let _ = ImmReleaseContext(hwnd, himc);
                }
            }
        }

        match primary {
            0x04 => {
                if is_native {
                    let label = if sub == 0x02 { "中" } else { "繁" };
                    (label.to_string(), true)
                } else {
                    ("英".to_string(), false)
                }
            }
            0x11 => {
                if is_native {
                    ("あ".to_string(), true)
                } else {
                    ("A".to_string(), false)
                }
            }
            0x12 => {
                if is_native {
                    ("한".to_string(), true)
                } else {
                    ("A".to_string(), false)
                }
            }
            _ => ("EN".to_string(), false),
        }
    }
}

/// Safely bring `target` to foreground WITHOUT `AttachThreadInput`.
///
/// SAFETY: `target` must be a valid Win32 window handle.
unsafe fn force_foreground_window(target: HWND) {
    // SAFETY: Querying and attempting foreground transition for `target`.
    unsafe {
        if GetForegroundWindow() == target {
            return;
        }
        let _ = BringWindowToTop(target);
        let _ = SetForegroundWindow(target);
        if GetForegroundWindow() == target {
            return;
        }
    }
    let alt_tap = [
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VK_MENU,
                    wScan: 0,
                    dwFlags: KEYEVENTF_EXTENDEDKEY,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        },
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VK_MENU,
                    wScan: 0,
                    dwFlags: KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        },
    ];
    // SAFETY: Atomic Alt down+up lifts the Windows foreground lock before retrying `SetForegroundWindow`.
    unsafe {
        let _ = SendInput(&alt_tap, size_of::<INPUT>() as i32);
        let _ = BringWindowToTop(target);
        let _ = SetForegroundWindow(target);
    }
}

fn make_key_input(vk: u16, key_up: bool) -> INPUT {
    // SAFETY: Pure lookup of virtual-key to hardware scan code.
    let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) } as u16;
    let mut flags = KEYBD_EVENT_FLAGS(0);
    if is_extended_vk(vk) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if key_up {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

pub fn is_extended_vk(vk: u16) -> bool {
    matches!(
        vk,
        x if x == VK_LEFT.0
            || x == VK_RIGHT.0
            || x == VK_UP.0
            || x == VK_DOWN.0
            || x == VK_HOME.0
            || x == VK_END.0
            || x == VK_PRIOR.0
            || x == VK_NEXT.0
            || x == VK_DELETE.0
            || x == VK_LWIN.0
    )
}

unsafe extern "system" fn vr_ime_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    dispatch_wnd_proc::<VrImeWndState>(hwnd, msg, wparam, lparam, |cell| match msg {
        WM_ACTIVATE => {
            let active = (wparam.0 & 0xFFFF) != 0;
            if active {
                // No `RefCell` borrow is held here, so synchronous `WM_SETFOCUS` re-entry is sound.
                // SAFETY: Focusing our own active IME host window.
                unsafe {
                    let _ = SetFocus(Some(hwnd));
                }
            }
            Some(LRESULT(0))
        }
        WM_SETFOCUS => {
            if let Ok(mut s) = cell.try_borrow_mut() {
                s.lang_changed = true;
                s.capture.set_focused(true);
                s.events.push(OverlayTextEvent::FocusChanged(true));
            }
            Some(LRESULT(0))
        }
        WM_KILLFOCUS => {
            if let Ok(mut s) = cell.try_borrow_mut() {
                s.ime_composing = false;
                s.high_surrogate = None;
                s.imm_update = Some(RawImePage::default());
                s.capture.set_focused(false);
                s.events.push(OverlayTextEvent::FocusChanged(false));
            }
            Some(LRESULT(0))
        }
        WM_INPUTLANGCHANGE => {
            if let Ok(mut s) = cell.try_borrow_mut() {
                s.lang_changed = true;
            }
            None
        }
        WM_IME_SETCONTEXT => {
            let mask = (ISC_SHOWUICOMPOSITIONWINDOW | ISC_SHOWUIALLCANDIDATEWINDOW) as isize;
            let filtered = LPARAM(lparam.0 & !mask);
            // SAFETY: Forwarding filtered WM_IME_SETCONTEXT to DefWindowProcW.
            Some(unsafe { DefWindowProcW(hwnd, msg, wparam, filtered) })
        }
        WM_IME_STARTCOMPOSITION => {
            if let Ok(mut s) = cell.try_borrow_mut() {
                s.ime_composing = true;
                s.events.push(OverlayTextEvent::ImeStart);
            }
            Some(LRESULT(0))
        }
        WM_IME_COMPOSITION => {
            let flags = lparam.0 as u32;
            // SAFETY: Acquiring transient IMM32 context for `hwnd`; released below.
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
                    s.events.extend(pending);
                }
            }
            Some(LRESULT(0))
        }
        WM_IME_ENDCOMPOSITION => {
            if let Ok(mut s) = cell.try_borrow_mut() {
                s.ime_composing = false;
                s.imm_update = Some(RawImePage::default());
                s.events.push(OverlayTextEvent::ImeEnd);
            }
            Some(LRESULT(0))
        }
        WM_IME_NOTIFY => {
            let cmd = wparam.0 as u32;
            if cmd == IMN_OPENCANDIDATE || cmd == IMN_CHANGECANDIDATE {
                // SAFETY: Acquiring transient IMM32 context for `hwnd`; released below.
                let himc = unsafe { ImmGetContext(hwnd) };
                if !himc.is_invalid() {
                    // SAFETY: `himc` is valid on this thread.
                    let page = unsafe { read_imm_candidate_list(himc) }.unwrap_or_default();
                    // SAFETY: Paired with `ImmGetContext`.
                    unsafe {
                        let _ = ImmReleaseContext(hwnd, himc);
                    }
                    if let Ok(mut s) = cell.try_borrow_mut() {
                        s.imm_update = Some(page);
                    }
                }
                return Some(LRESULT(0));
            } else if cmd == IMN_CLOSECANDIDATE {
                if let Ok(mut s) = cell.try_borrow_mut() {
                    s.imm_update = Some(RawImePage::default());
                }
                return Some(LRESULT(0));
            }
            None
        }
        WM_KEYDOWN => {
            let vk = wparam.0 as u16;
            if let Ok(mut s) = cell.try_borrow_mut() {
                if vk == VK_PROCESSKEY.0 || s.ime_composing {
                    return None;
                }
                let ctrl = is_ctrl_down();
                let alt = is_alt_down();
                let shift = is_shift_down();

                if vk == VK_ESCAPE.0 && !ctrl && !alt {
                    s.events.push(OverlayTextEvent::EscapeRequested);
                    return Some(LRESULT(0));
                }
                if vk == VK_RETURN.0 && !ctrl && !alt {
                    if shift {
                        s.events.push(OverlayTextEvent::NewlineRequested);
                    } else {
                        s.events.push(OverlayTextEvent::SubmitRequested);
                    }
                    return Some(LRESULT(0));
                }
                s.events.push(OverlayTextEvent::KeyDown {
                    vk,
                    ctrl_down: ctrl,
                });
                Some(LRESULT(0))
            } else {
                None
            }
        }
        WM_KEYUP => {
            let vk = wparam.0 as u16;
            if let Ok(mut s) = cell.try_borrow_mut() {
                if vk == VK_PROCESSKEY.0 || s.ime_composing {
                    return None;
                }
                s.events.push(OverlayTextEvent::KeyUp {
                    vk,
                    ctrl_down: is_ctrl_down(),
                });
                Some(LRESULT(0))
            } else {
                None
            }
        }
        WM_CHAR => {
            if let Ok(mut s) = cell.try_borrow_mut() {
                if s.ime_composing {
                    return Some(LRESULT(0));
                }
                let code = wparam.0 as u32;
                if (0xD800..=0xDBFF).contains(&code) {
                    s.high_surrogate = Some(code as u16);
                    return Some(LRESULT(0));
                }
                let ch_opt = if (0xDC00..=0xDFFF).contains(&code) {
                    if let Some(hi) = s.high_surrogate.take() {
                        let pair = [hi, code as u16];
                        char::decode_utf16(pair).next().and_then(|r| r.ok())
                    } else {
                        None
                    }
                } else {
                    s.high_surrogate = None;
                    char::from_u32(code)
                };

                if let Some(ch) = ch_opt {
                    if !is_ctrl_down() && !ch.is_control() {
                        s.events.push(OverlayTextEvent::CharInput(ch));
                    }
                }
            }
            Some(LRESULT(0))
        }
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extended_vk_classification_covers_navigation_and_paging() {
        assert!(is_extended_vk(VK_LEFT.0));
        assert!(is_extended_vk(VK_RIGHT.0));
        assert!(is_extended_vk(VK_PRIOR.0));
        assert!(is_extended_vk(VK_NEXT.0));
        assert!(is_extended_vk(VK_DELETE.0));
        assert!(!is_extended_vk(b'A' as u16));
        assert!(!is_extended_vk(VK_SPACE.0));
    }
}
