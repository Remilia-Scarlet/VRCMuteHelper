//! Safe Win32 off-screen IME host window, TSF UILess sink, IMM32 queries, and `SendInput`.

mod imm;
mod tsf;

use std::mem::size_of;

use anyhow::{anyhow, Result};
use tracing::debug;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::Ime::{
    ImmGetContext, ImmGetConversionStatus, ImmGetDefaultIMEWnd, ImmGetOpenStatus, ImmNotifyIME,
    ImmReleaseContext, ImmSetConversionStatus, ImmSetOpenStatus, CPS_CANCEL, CPS_COMPLETE,
    GCS_COMPSTR, GCS_RESULTSTR, IMC_SETCONVERSIONMODE, IMC_SETOPENSTATUS, IME_CMODE_NATIVE,
    IME_CONVERSION_MODE, IME_SENTENCE_MODE, IMN_CHANGECANDIDATE, IMN_CLOSECANDIDATE,
    IMN_OPENCANDIDATE, IMN_SETCONVERSIONMODE, IMN_SETOPENSTATUS, ISC_SHOWUIALLCANDIDATEWINDOW,
    ISC_SHOWUICOMPOSITIONWINDOW, NI_COMPOSITIONSTR,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ActivateKeyboardLayout, GetKeyboardLayout, GetKeyboardLayoutList, MapVirtualKeyW, SendInput,
    SetFocus, ACTIVATE_KEYBOARD_LAYOUT_FLAGS, HKL, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT,
    KEYBD_EVENT_FLAGS, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, MAPVK_VK_TO_VSC, VIRTUAL_KEY,
    VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_HANGUL, VK_HOME, VK_KANJI, VK_LEFT, VK_LSHIFT,
    VK_LWIN, VK_MENU, VK_NEXT, VK_PRIOR, VK_PROCESSKEY, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_SPACE,
    VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, CreateWindowExW, DefWindowProcW, DispatchMessageW, GetForegroundWindow,
    GetWindowLongPtrW, IsWindow, IsWindowVisible, PeekMessageW, RegisterClassExW, SendMessageW,
    SetForegroundWindow, SetWindowLongPtrW, ShowWindow, TranslateMessage, CS_HREDRAW, CS_VREDRAW,
    GWL_EXSTYLE, MSG, PM_REMOVE, SW_HIDE, SW_SHOW, WM_ACTIVATE, WM_CHAR, WM_IME_COMPOSITION,
    WM_IME_CONTROL, WM_IME_ENDCOMPOSITION, WM_IME_NOTIFY, WM_IME_SETCONTEXT,
    WM_IME_STARTCOMPOSITION, WM_INPUTLANGCHANGE, WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS, WM_SETFOCUS,
    WNDCLASSEXW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
};

use super::common::{
    dispatch_wnd_proc, is_alt_down, is_ctrl_down, is_shift_down, read_ime_comp_string, to_wide,
    OwnedWindow,
};
use super::layered_window::OverlayTextEvent;
use imm::read_imm_candidate_list;
use tsf::compute_toggled_conversion;

pub use tsf::{ComApartment, TsfCapture, TsfInputMode, TsfRuntime};

/// Result of attempting to toggle CJK native vs alphanumeric mode on the active layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CjkToggleOutcome {
    /// Active keyboard layout is not Chinese/Japanese/Korean; caller should cycle layouts instead.
    NotCjkLayout,
    /// Native/alphanumeric state was updated synchronously via TSF/IMM32.
    Applied,
    /// Synchronous APIs were ignored by the IME, so a native toggle key was injected via `SendInput`.
    DispatchedHotkeyFallback,
    /// Synchronous APIs were ignored and hotkey fallback could not be dispatched (e.g. not foreground
    /// or modifier keys currently held).
    Unchanged,
}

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
    /// Create the 1x1 off-screen Win32 IME host window on the UI STA thread.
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

    /// Abort any active IMM32 composition string without committing it.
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

    /// Force-commit any active IMM32 composition string.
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

    /// Hide the off-screen IME host window, restore `WS_EX_NOACTIVATE`, and return foreground focus.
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

    /// Return `true` when this IME host window currently owns Win32 foreground focus.
    pub fn is_foreground(&self) -> bool {
        let Some(hwnd) = self.window.live_hwnd() else {
            return false;
        };
        // SAFETY: Reading foreground window handle.
        unsafe { GetForegroundWindow() == hwnd }
    }

    /// Pump queued messages for both this host window and the thread's default IMM32 window.
    pub fn pump_window_messages(&mut self) {
        self.pump_ime_messages();
    }

    fn pump_ime_messages(&self) {
        pump_messages_while(|| self.window.live_hwnd());
        if let Some(hwnd) = self.window.live_hwnd() {
            // SAFETY: `hwnd` was re-verified live on the current UI thread after pumping its queue.
            let def_ime = unsafe { ImmGetDefaultIMEWnd(hwnd) };
            if !def_ime.0.is_null() && def_ime != hwnd {
                pump_messages_while(|| {
                    // SAFETY: Re-validating the thread's default IME window before each `PeekMessageW`.
                    unsafe { IsWindow(Some(def_ime)).as_bool() }.then_some(def_ime)
                });
            }
        }
    }

    /// Snapshot the current foreground window (e.g. `VRChat.exe`) so focus can be restored later.
    pub fn capture_prev_foreground(&mut self) {
        // SAFETY: Reading foreground window handle.
        let fg = unsafe { GetForegroundWindow() };
        if !fg.0.is_null() && Some(fg) != self.window.live_hwnd() {
            self.prev_foreground = Some(fg);
        }
    }

    /// Temporarily activate and focus the off-screen IME host window so `SendInput` reaches its IME.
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

    /// Query whether the active CJK IME is currently in native mode (preferring TSF compartments
    /// over IMM32 and merging missing TSF fields with IMM32 so partial TSF states never misreport).
    fn is_cjk_native_active(&self, tsf: Option<&TsfRuntime>) -> bool {
        let tsf_mode = tsf.and_then(TsfRuntime::query_input_mode);
        if let Some(strict) = tsf_mode.and_then(TsfInputMode::is_native_strict) {
            return strict;
        }
        let imm_mode = self
            .window
            .live_hwnd()
            .and_then(query_imm_mode)
            .map(|(open, conv, _)| (open, conv));
        resolve_cjk_native_mode(tsf_mode, imm_mode)
    }

    /// Toggle between CJK native mode (e.g. 中文 / あ / 한) and alphanumeric mode (英 / A).
    ///
    /// Uses a layered strategy to handle both modern Windows 10/11 TSF IMEs (Microsoft Pinyin,
    /// Japanese/Korean IMEs) and legacy/third-party IMM32 IMEs:
    /// 1. Update TSF thread compartments (`GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION` and
    ///    `GUID_COMPARTMENT_KEYBOARD_OPENCLOSE`) plus IMM32/`WM_IME_CONTROL` when needed.
    /// 2. Pump IME messages and verify whether the observed native mode actually flipped.
    /// 3. If leaving native mode was ignored (common on certain Windows 11 Microsoft Pinyin builds
    ///    and Japanese IMEs), fall back to closing the IME open status (`OPENCLOSE = 0`).
    /// 4. If all synchronous APIs were rejected while foregrounded, inject the language's native
    ///    mode-toggle key (`LShift` for Chinese, `VK_KANJI` for Japanese, `VK_HANGUL` for Korean).
    pub fn toggle_cjk_native_mode(&self, tsf: Option<&TsfRuntime>) -> CjkToggleOutcome {
        // SAFETY: Reading active keyboard layout for the current thread.
        let hkl = unsafe { GetKeyboardLayout(0) };
        let primary_lang = (hkl.0 as usize & 0xFFFF) & 0x03FF;
        if !is_cjk_primary_lang(primary_lang) {
            return CjkToggleOutcome::NotCjkLayout;
        }

        if self.window.live_hwnd().is_none() {
            return CjkToggleOutcome::Unchanged;
        }

        let currently_native = self.is_cjk_native_active(tsf);
        let target_native = !currently_native;

        // Stage 1: Modern TSF compartment toggle (authoritative on Windows 10/11 Microsoft Pinyin).
        if let Some(tsf_rt) = tsf {
            let _ = tsf_rt.set_native_mode(target_native, primary_lang);
            self.pump_ime_messages();
        }

        // Synchronize IMM32 + DefaultIMEWnd when TSF is absent or IMM32 did not mirror the change.
        let Some(hwnd) = self.window.live_hwnd() else {
            return CjkToggleOutcome::Unchanged;
        };
        if let Some((imm_open, imm_conv, imm_sent)) = query_imm_mode(hwnd) {
            let imm_native = imm_open && (imm_conv & IME_CMODE_NATIVE.0) != 0;
            if tsf.is_none() || imm_native != target_native {
                let next_conv = compute_toggled_conversion(imm_conv, target_native, primary_lang);
                let open_override = target_native.then_some(true);
                apply_imm_mode(hwnd, open_override, Some((next_conv, imm_sent)));
                self.pump_ime_messages();
            }
        }

        if self.is_cjk_native_active(tsf) == target_native {
            debug!(
                hkl = format_args!("0x{:X}", hkl.0 as usize),
                target_native, "Toggled CJK IME native mode via TSF/IMM32 conversion state"
            );
            return CjkToggleOutcome::Applied;
        }

        // Stage 2: When transitioning to alphanumeric mode and the IME refused clearing only
        // `NATIVE`, close the IME open/close state so typing produces direct ASCII characters.
        if !target_native {
            if let Some(tsf_rt) = tsf {
                let _ = tsf_rt.set_open_status(false);
            }
            let Some(hwnd) = self.window.live_hwnd() else {
                return CjkToggleOutcome::Unchanged;
            };
            apply_imm_mode(hwnd, Some(false), None);
            self.pump_ime_messages();
            if !self.is_cjk_native_active(tsf) {
                debug!(
                    hkl = format_args!("0x{:X}", hkl.0 as usize),
                    "Switched CJK IME to alphanumeric via open/close fallback"
                );
                return CjkToggleOutcome::Applied;
            }
        }

        // Stage 3: Final fallback for stubborn third-party or modern Windows 11 IMEs that ignore
        // programmatic state writes — inject the layout's standard mode-toggle virtual key.
        if let Some(toggle_vk) = cjk_toggle_fallback_vk(primary_lang) {
            if self.is_foreground() && !is_ctrl_down() && !is_alt_down() && !is_shift_down() {
                debug!(
                    hkl = format_args!("0x{:X}", hkl.0 as usize),
                    target_native,
                    toggle_vk,
                    "Programmatic IME toggle was ignored; injecting native toggle key fallback"
                );
                self.send_virtual_key_input(toggle_vk, false);
                return CjkToggleOutcome::DispatchedHotkeyFallback;
            }
        }

        debug!(
            hkl = format_args!("0x{:X}", hkl.0 as usize),
            target_native,
            foreground = self.is_foreground(),
            "CJK IME toggle did not take effect and hotkey fallback was skipped"
        );
        CjkToggleOutcome::Unchanged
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
    pub fn query_ime_badge(&self, tsf: Option<&TsfRuntime>) -> (String, bool) {
        // SAFETY: Reading active HKL for current thread.
        let hkl = unsafe { GetKeyboardLayout(0) };
        let lang_id = (hkl.0 as usize) & 0xFFFF;
        let primary = lang_id & 0x03FF;
        // Skip TSF/IMM32 IPC entirely on non-CJK layouts whose badge is always `("EN", false)`.
        let is_native = is_cjk_primary_lang(primary) && self.is_cjk_native_active(tsf);
        let (label, native) = format_ime_badge(lang_id, is_native);
        (label.to_string(), native)
    }
}

fn is_cjk_primary_lang(primary_lang: usize) -> bool {
    matches!(primary_lang, 0x04 | 0x11 | 0x12)
}

/// Merge partial TSF compartment values with IMM32 open/conversion status.
///
/// Prefers authoritative TSF fields when populated, and fills any unset (`None`) TSF field from
/// IMM32 so a partial TSF compartment never fabricates a false `NATIVE` state.
fn resolve_cjk_native_mode(tsf: Option<TsfInputMode>, imm: Option<(bool, u32)>) -> bool {
    if let Some(strict) = tsf.and_then(TsfInputMode::is_native_strict) {
        return strict;
    }
    let open = tsf
        .and_then(|m| m.open)
        .or_else(|| imm.map(|(o, _)| o))
        .unwrap_or(false);
    let conv = tsf
        .and_then(|m| m.conversion)
        .or_else(|| imm.map(|(_, c)| c))
        .unwrap_or(0);
    open && (conv & IME_CMODE_NATIVE.0) != 0
}

/// Drain queued Win32 messages targeted at a live window on the current thread,
/// re-checking handle liveness before every `PeekMessageW` iteration.
fn pump_messages_while(mut live_hwnd: impl FnMut() -> Option<HWND>) {
    let mut msg = MSG::default();
    for _ in 0..256 {
        let Some(hwnd) = live_hwnd() else {
            break;
        };
        // SAFETY: `hwnd` was just verified live on the current UI thread and no `RefCell` borrow is held.
        let has_msg = unsafe { PeekMessageW(&mut msg, Some(hwnd), 0, 0, PM_REMOVE) }.as_bool();
        if !has_msg {
            break;
        }
        // SAFETY: Standard Win32 translation and dispatch for a message popped from this thread's queue.
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// Query `(open, conversion_mode, sentence_mode)` from `hwnd`'s transient IMM32 context.
fn query_imm_mode(hwnd: HWND) -> Option<(bool, u32, u32)> {
    // SAFETY: `hwnd` is a live window on this UI thread; released via `ImmReleaseContext` below.
    let himc = unsafe { ImmGetContext(hwnd) };
    if himc.is_invalid() {
        return None;
    }
    // SAFETY: `himc` is a valid IMM32 context acquired for `hwnd`.
    let open = unsafe { ImmGetOpenStatus(himc) }.as_bool();
    let mut conv = IME_CONVERSION_MODE(0);
    let mut sent = IME_SENTENCE_MODE(0);
    // SAFETY: `himc` is valid and `conv`/`sent` are writable stack outputs.
    let _ = unsafe { ImmGetConversionStatus(himc, Some(&mut conv), Some(&mut sent)) };
    // SAFETY: Paired with `ImmGetContext(hwnd)` above.
    unsafe {
        let _ = ImmReleaseContext(hwnd, himc);
    }
    Some((open, conv.0, sent.0))
}

/// Apply open/conversion mode updates to `hwnd`'s IMM32 context, falling back to `WM_IME_CONTROL`
/// on the default IME window only when the IMM32 context did not reflect the requested state.
fn apply_imm_mode(hwnd: HWND, open: Option<bool>, conv_and_sent: Option<(u32, u32)>) {
    // SAFETY: `hwnd` is a live window on this UI thread; released via `ImmReleaseContext` below.
    let himc = unsafe { ImmGetContext(hwnd) };
    if !himc.is_invalid() {
        if let Some(open_val) = open {
            // SAFETY: `himc` is a valid IMM32 context acquired for `hwnd`.
            let _ = unsafe { ImmSetOpenStatus(himc, open_val) };
        }
        if let Some((next_conv, sent)) = conv_and_sent {
            // SAFETY: `himc` is a valid IMM32 context acquired for `hwnd`.
            let _ = unsafe {
                ImmSetConversionStatus(himc, IME_CONVERSION_MODE(next_conv), IME_SENTENCE_MODE(sent))
            };
        }
        // SAFETY: Paired with `ImmGetContext(hwnd)` above.
        unsafe {
            let _ = ImmReleaseContext(hwnd, himc);
        }
    }

    // Check whether direct IMM32 writes already took effect before sending `WM_IME_CONTROL`,
    // avoiding duplicate IME notifications on standard layouts while still supporting IMEs
    // that hook the thread's default IME window.
    let after = query_imm_mode(hwnd);
    let need_open_msg = open.is_some_and(|want| after.is_none_or(|(cur_open, _, _)| cur_open != want));
    let need_conv_msg = conv_and_sent.is_some_and(|(want_conv, _)| {
        after.is_none_or(|(_, cur_conv, _)| {
            (cur_conv & IME_CMODE_NATIVE.0) != (want_conv & IME_CMODE_NATIVE.0)
        })
    });
    if !need_open_msg && !need_conv_msg {
        return;
    }

    // SAFETY: `hwnd` is a live window owned by the current UI thread.
    let def_ime = unsafe { ImmGetDefaultIMEWnd(hwnd) };
    if !def_ime.0.is_null() {
        if need_open_msg {
            if let Some(open_val) = open {
                // SAFETY: `def_ime` is a live IME window on this thread; `IMC_SETOPENSTATUS` takes 0/1.
                unsafe {
                    let _ = SendMessageW(
                        def_ime,
                        WM_IME_CONTROL,
                        Some(WPARAM(IMC_SETOPENSTATUS as usize)),
                        Some(LPARAM(isize::from(open_val))),
                    );
                }
            }
        }
        if need_conv_msg {
            if let Some((next_conv, _)) = conv_and_sent {
                // SAFETY: `def_ime` is a live IME window on this thread; `IMC_SETCONVERSIONMODE` takes a bitmask.
                unsafe {
                    let _ = SendMessageW(
                        def_ime,
                        WM_IME_CONTROL,
                        Some(WPARAM(IMC_SETCONVERSIONMODE as usize)),
                        Some(LPARAM(next_conv as isize)),
                    );
                }
            }
        }
    }
}

/// Map a Windows `LANGID` and native-mode flag to the compact VR keyboard badge text and highlight state.
fn format_ime_badge(lang_id: usize, is_native: bool) -> (&'static str, bool) {
    let primary = lang_id & 0x03FF;
    let sub = (lang_id >> 10) & 0x3F;
    match primary {
        0x04 => {
            if is_native {
                let label = if sub == 0x02 { "中" } else { "繁" };
                (label, true)
            } else {
                ("英", false)
            }
        }
        0x11 => {
            if is_native {
                ("あ", true)
            } else {
                ("A", false)
            }
        }
        0x12 => {
            if is_native {
                ("한", true)
            } else {
                ("A", false)
            }
        }
        _ => ("EN", false),
    }
}

/// Standard virtual-key fallback used only when an IME ignores programmatic TSF/IMM32 mode writes.
fn cjk_toggle_fallback_vk(primary_lang: usize) -> Option<u16> {
    match primary_lang {
        0x04 => Some(VK_LSHIFT.0),
        0x11 => Some(VK_KANJI.0),
        0x12 => Some(VK_HANGUL.0),
        _ => None,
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
            } else if cmd == IMN_SETCONVERSIONMODE || cmd == IMN_SETOPENSTATUS {
                // Refresh the VR keyboard badge immediately when the IME switches native/English
                // mode (whether triggered by the UI button or physical Shift key).
                if let Ok(mut s) = cell.try_borrow_mut() {
                    s.lang_changed = true;
                }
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

    #[test]
    fn format_ime_badge_handles_cjk_sublanguages_and_latin_fallback() {
        assert_eq!(format_ime_badge(0x0804, true), ("中", true));
        assert_eq!(format_ime_badge(0x0804, false), ("英", false));
        assert_eq!(format_ime_badge(0x0404, true), ("繁", true));
        assert_eq!(format_ime_badge(0x0404, false), ("英", false));
        assert_eq!(format_ime_badge(0x0411, true), ("あ", true));
        assert_eq!(format_ime_badge(0x0411, false), ("A", false));
        assert_eq!(format_ime_badge(0x0412, true), ("한", true));
        assert_eq!(format_ime_badge(0x0412, false), ("A", false));
        assert_eq!(format_ime_badge(0x0409, true), ("EN", false));
        assert_eq!(format_ime_badge(0x0409, false), ("EN", false));
    }

    #[test]
    fn cjk_toggle_fallback_vk_maps_only_cjk_primary_languages() {
        assert_eq!(cjk_toggle_fallback_vk(0x04), Some(VK_LSHIFT.0));
        assert_eq!(cjk_toggle_fallback_vk(0x11), Some(VK_KANJI.0));
        assert_eq!(cjk_toggle_fallback_vk(0x12), Some(VK_HANGUL.0));
        assert_eq!(cjk_toggle_fallback_vk(0x09), None);
    }

    #[test]
    fn resolve_cjk_native_mode_merges_partial_tsf_with_imm32_without_guessing() {
        // Full TSF beats stale IMM32.
        assert!(!resolve_cjk_native_mode(
            Some(TsfInputMode {
                open: Some(true),
                conversion: Some(0),
            }),
            Some((true, IME_CMODE_NATIVE.0)),
        ));
        assert!(resolve_cjk_native_mode(
            Some(TsfInputMode {
                open: Some(true),
                conversion: Some(IME_CMODE_NATIVE.0),
            }),
            Some((false, 0)),
        ));
        // Partial TSF (open=true, conversion=None) must consult IMM32 conversion instead of
        // assuming native mode.
        assert!(!resolve_cjk_native_mode(
            Some(TsfInputMode {
                open: Some(true),
                conversion: None,
            }),
            Some((true, 0)),
        ));
        assert!(resolve_cjk_native_mode(
            Some(TsfInputMode {
                open: Some(true),
                conversion: None,
            }),
            Some((false, IME_CMODE_NATIVE.0)),
        ));
        // Partial TSF (open=None, conversion=NATIVE) must consult IMM32 open status.
        assert!(!resolve_cjk_native_mode(
            Some(TsfInputMode {
                open: None,
                conversion: Some(IME_CMODE_NATIVE.0),
            }),
            Some((false, IME_CMODE_NATIVE.0)),
        ));
        assert!(resolve_cjk_native_mode(
            Some(TsfInputMode {
                open: None,
                conversion: Some(IME_CMODE_NATIVE.0),
            }),
            Some((true, 0)),
        ));
        // Neither TSF nor IMM32 available -> non-native.
        assert!(!resolve_cjk_native_mode(None, None));
    }

    #[test]
    fn toggle_cjk_native_mode_flips_state_and_round_trips_with_tsf() {
        let _com = ComApartment::initialize();
        let mut win = ImeHostWindow::create().expect("create IME host window");
        let capture = win.tsf_capture();
        let tsf = TsfRuntime::create(&capture).ok();

        // Only assert native toggling when the current test thread has a CJK layout active.
        // SAFETY: Querying active keyboard layout for this test thread.
        let hkl = unsafe { GetKeyboardLayout(0) };
        let primary = (hkl.0 as usize & 0xFFFF) & 0x03FF;
        if matches!(primary, 0x04 | 0x11 | 0x12) {
            let before = win.query_ime_badge(tsf.as_ref()).1;
            let first = win.toggle_cjk_native_mode(tsf.as_ref());
            assert_ne!(first, CjkToggleOutcome::NotCjkLayout);
            if first == CjkToggleOutcome::Applied {
                let after_first = win.query_ime_badge(tsf.as_ref()).1;
                assert_ne!(
                    before, after_first,
                    "first toggle must flip CJK native mode"
                );
                let second = win.toggle_cjk_native_mode(tsf.as_ref());
                assert_eq!(second, CjkToggleOutcome::Applied);
                let after_second = win.query_ime_badge(tsf.as_ref()).1;
                assert_eq!(
                    before, after_second,
                    "second toggle must restore original CJK native mode"
                );
            }
        } else {
            assert_eq!(
                win.toggle_cjk_native_mode(tsf.as_ref()),
                CjkToggleOutcome::NotCjkLayout
            );
        }
        win.hide_and_restore();
    }
}
