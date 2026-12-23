//! Windows TSF UILess + IMM32 virtual/physical IME bridge for VR Mode.
//!
//! Hosts an off-screen tool window on the main STA thread and registers an
//! `ITfUIElementSink` under `TF_TMAE_UIELEMENTENABLEDONLY` so modern Windows TSF
//! IMEs (Microsoft Pinyin, Microsoft Japanese IME, Microsoft Korean IME, etc.)
//! deliver composition strings and structured candidate lists straight into the
//! VR Speak HUD without popping up desktop candidate windows.
//!
//! Virtual keyboard clicks inject real hardware-scancode keystrokes via
//! `SendInput`, which also makes seated physical-keyboard typing work through
//! the exact same pipeline.

#![cfg(windows)]

use std::ffi::c_void;
use std::mem::size_of;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use tracing::{debug, info, warn};
use windows::core::{implement, Interface, BOOL, PCWSTR};
use windows::Win32::Foundation::{GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::Ime::{
    ImmGetCandidateListW, ImmGetCompositionStringW, ImmGetContext, ImmGetConversionStatus,
    ImmGetOpenStatus, ImmNotifyIME, ImmReleaseContext, ImmSetConversionStatus, ImmSetOpenStatus,
    CANDIDATELIST, CPS_CANCEL, CPS_COMPLETE, GCS_COMPSTR, GCS_RESULTSTR, HIMC,
    IME_CMODE_FULLSHAPE, IME_CMODE_NATIVE, IME_COMPOSITION_STRING, IME_CONVERSION_MODE,
    IME_SENTENCE_MODE, IMN_CHANGECANDIDATE, IMN_CLOSECANDIDATE, IMN_OPENCANDIDATE,
    ISC_SHOWUIALLCANDIDATEWINDOW, ISC_SHOWUICOMPOSITIONWINDOW, NI_COMPOSITIONSTR,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ActivateKeyboardLayout, GetKeyState, GetKeyboardLayout, GetKeyboardLayoutList, MapVirtualKeyW,
    SendInput, SetFocus, ACTIVATE_KEYBOARD_LAYOUT_FLAGS, HKL, INPUT, INPUT_0, INPUT_KEYBOARD,
    KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, MAPVK_VK_TO_VSC,
    VIRTUAL_KEY, VK_CONTROL, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_HOME, VK_LEFT, VK_LWIN,
    VK_MENU, VK_NEXT, VK_PRIOR, VK_PROCESSKEY, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_SPACE, VK_UP,
};
use windows::Win32::UI::TextServices::{
    CLSID_TF_ThreadMgr, ITfCandidateListUIElement, ITfReadingInformationUIElement, ITfSource,
    ITfThreadMgrEx, ITfUIElementMgr, ITfUIElementSink, ITfUIElementSink_Impl,
    TF_TMAE_UIELEMENTENABLEDONLY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GetForegroundWindow, GetWindowLongPtrW, IsWindow, IsWindowVisible, PeekMessageW,
    RegisterClassExW, SetForegroundWindow, SetWindowLongPtrW, ShowWindow, TranslateMessage,
    CS_HREDRAW, CS_VREDRAW, GWLP_USERDATA, GWL_EXSTYLE, MSG, PM_REMOVE, SW_HIDE, SW_SHOW,
    WM_ACTIVATE, WM_CHAR, WM_IME_COMPOSITION, WM_IME_ENDCOMPOSITION, WM_IME_NOTIFY,
    WM_IME_SETCONTEXT, WM_IME_STARTCOMPOSITION, WM_INPUTLANGCHANGE, WM_KEYDOWN, WM_KEYUP,
    WM_KILLFOCUS, WM_SETFOCUS, WNDCLASSEXW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
};

use crate::desktop_overlay::OverlayTextEvent;

const MAX_VISIBLE_CANDIDATES: usize = 5;
const OFFSCREEN_POS: i32 = -32000;
const IME_BADGE_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Raw current-page candidate data captured read-only from TSF/IMM32 (up to 9 items per IME page).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct RawImePage {
    items: Vec<String>,
    selected_in_ime_page: i32,
    ime_page_index: u32,
    ime_page_count: u32,
    reading: String,
}

/// Structured 5-item candidate bar slice rendered inside the VR Speak keyboard drawer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CandidateBarState {
    /// Pre-numbered labels matching the IME's 1..9 shortcut digits (e.g. `"1.你好"`, `"6.拟好"`).
    pub candidates: Vec<String>,
    /// Corresponding 0-based digit slot within the active IME page (`0..9` -> keys `'1'..'9'`).
    pub ime_digit_slots: Vec<u8>,
    pub selected_in_page: i32,
    pub reading: String,
    pub has_prev_page: bool,
    pub has_next_page: bool,
}

impl CandidateBarState {
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.candidates.is_empty() && self.reading.is_empty()
    }
}

fn slice_raw_page_for_vr(raw: &RawImePage, sub_page: usize) -> (CandidateBarState, usize) {
    if raw.items.is_empty() {
        return (
            CandidateBarState {
                reading: raw.reading.clone(),
                ..Default::default()
            },
            0,
        );
    }
    let total_sub_pages = raw.items.len().div_ceil(MAX_VISIBLE_CANDIDATES).max(1);
    let clamped_sub = sub_page.min(total_sub_pages - 1);
    let start = clamped_sub * MAX_VISIBLE_CANDIDATES;
    let end = (start + MAX_VISIBLE_CANDIDATES).min(raw.items.len());

    let mut labels = Vec::with_capacity(end - start);
    let mut digit_slots = Vec::with_capacity(end - start);
    for (offset, text) in raw.items[start..end].iter().enumerate() {
        let ime_slot = start + offset;
        labels.push(format!("{}.{}", ime_slot + 1, text));
        digit_slots.push(ime_slot as u8);
    }

    let sel = if raw.selected_in_ime_page >= start as i32
        && raw.selected_in_ime_page < end as i32
    {
        raw.selected_in_ime_page - start as i32
    } else {
        -1
    };

    let has_prev = clamped_sub > 0 || raw.ime_page_index > 0;
    let has_next = (clamped_sub + 1 < total_sub_pages)
        || (raw.ime_page_index + 1 < raw.ime_page_count);

    (
        CandidateBarState {
            candidates: labels,
            ime_digit_slots: digit_slots,
            selected_in_page: sel,
            reading: raw.reading.clone(),
            has_prev_page: has_prev,
            has_next_page: has_next,
        },
        clamped_sub,
    )
}

/// Per-frame output from [`VrImeBridge::tick`].
#[derive(Debug, Default)]
pub struct VrImeTickResult {
    pub text_events: Vec<OverlayTextEvent>,
    pub candidates_changed: bool,
    pub ime_badge_changed: bool,
}

#[derive(Default)]
struct TsfSharedState {
    /// Only suppress native desktop IME candidate popups while the VR keyboard bridge is active
    /// AND our off-screen host window actually holds Win32 focus, so typing in the Desktop
    /// Settings window on the monitor still behaves normally.
    suppress_desktop_ui: bool,
    host_focused: bool,
    active_candidate_elem_id: Option<u32>,
    active_reading_elem_id: Option<u32>,
    raw_page: RawImePage,
    dirty: bool,
}

impl TsfSharedState {
    fn should_capture(&self) -> bool {
        self.suppress_desktop_ui && self.host_focused
    }
}

#[implement(ITfUIElementSink)]
struct TsfUiElementSink {
    ui_mgr: ITfUIElementMgr,
    shared: Arc<Mutex<TsfSharedState>>,
}

impl TsfUiElementSink {
    fn refresh_candidate_element(&self, elem_id: u32) -> bool {
        let elem = match unsafe { self.ui_mgr.GetUIElement(elem_id) } {
            Ok(e) => e,
            Err(_) => return false,
        };

        if let Ok(cand) = elem.cast::<ITfCandidateListUIElement>() {
            let snapshot = extract_tsf_raw_page(&cand);
            if let Ok(mut guard) = self.shared.lock() {
                guard.active_candidate_elem_id = Some(elem_id);
                let reading = guard.raw_page.reading.clone();
                guard.raw_page = snapshot;
                guard.raw_page.reading = reading;
                guard.dirty = true;
            }
            return true;
        }

        if let Ok(reading_el) = elem.cast::<ITfReadingInformationUIElement>() {
            let reading = unsafe { reading_el.GetString() }
                .map(|b| b.to_string())
                .unwrap_or_default();
            if let Ok(mut guard) = self.shared.lock() {
                guard.active_reading_elem_id = Some(elem_id);
                guard.raw_page.reading = reading;
                guard.dirty = true;
            }
            return true;
        }

        false
    }
}

impl ITfUIElementSink_Impl for TsfUiElementSink_Impl {
    fn BeginUIElement(&self, dwuielementid: u32, pbshow: *mut BOOL) -> windows::core::Result<()> {
        let capture = self
            .shared
            .lock()
            .map(|g| g.should_capture())
            .unwrap_or(false);
        if !capture {
            if !pbshow.is_null() {
                unsafe {
                    *pbshow = BOOL(1);
                }
            }
            return Ok(());
        }
        let handled = self.refresh_candidate_element(dwuielementid);
        if handled && !pbshow.is_null() {
            // Suppress native desktop IME popup so VR renders candidates cleanly in-headset.
            unsafe {
                *pbshow = BOOL(0);
            }
        } else if !pbshow.is_null() {
            unsafe {
                *pbshow = BOOL(1);
            }
        }
        Ok(())
    }

    fn UpdateUIElement(&self, dwuielementid: u32) -> windows::core::Result<()> {
        let capture = self
            .shared
            .lock()
            .map(|g| g.should_capture())
            .unwrap_or(false);
        if capture {
            let _ = self.refresh_candidate_element(dwuielementid);
        }
        Ok(())
    }

    fn EndUIElement(&self, dwuielementid: u32) -> windows::core::Result<()> {
        if let Ok(mut guard) = self.shared.lock() {
            let mut changed = false;
            if guard.active_candidate_elem_id == Some(dwuielementid) {
                guard.active_candidate_elem_id = None;
                let reading = guard.raw_page.reading.clone();
                guard.raw_page = RawImePage {
                    reading,
                    ..Default::default()
                };
                changed = true;
            }
            if guard.active_reading_elem_id == Some(dwuielementid) {
                guard.active_reading_elem_id = None;
                if !guard.raw_page.reading.is_empty() {
                    guard.raw_page.reading.clear();
                    changed = true;
                }
            }
            if changed {
                guard.dirty = true;
            }
        }
        Ok(())
    }
}

/// Strictly read-only extraction of the active TSF candidate page (up to 9 items per IME page).
/// Never invokes mutating TSF methods so Microsoft Pinyin cannot deadlock or re-enter.
fn extract_tsf_raw_page(cand: &ITfCandidateListUIElement) -> RawImePage {
    let total = unsafe { cand.GetCount() }.unwrap_or(0);
    if total == 0 {
        return RawImePage::default();
    }

    let selection = unsafe { cand.GetSelection() }.unwrap_or(0).min(total - 1);
    let current_page = unsafe { cand.GetCurrentPage() }.unwrap_or(0);

    let mut page_starts_stack = [0u32; 256];
    let mut page_starts_heap: Vec<u32>;
    let mut page_count: u32 = 0;
    let first_ok = unsafe { cand.GetPageIndex(&mut page_starts_stack, &mut page_count) }.is_ok();
    let page_starts: &[u32] = if first_ok && page_count > 0 && (page_count as usize) <= page_starts_stack.len() {
        &page_starts_stack[..page_count as usize]
    } else if page_count > 0 {
        let alloc_len = (page_count as usize).min(2048);
        page_starts_heap = vec![0u32; alloc_len];
        let mut retry_count: u32 = 0;
        if unsafe { cand.GetPageIndex(&mut page_starts_heap, &mut retry_count) }.is_ok()
            && retry_count > 0
        {
            page_count = retry_count;
            let valid = (retry_count as usize).min(page_starts_heap.len());
            &page_starts_heap[..valid]
        } else {
            &[]
        }
    } else {
        &[]
    };
    let has_pages = !page_starts.is_empty();

    let (page_idx, page_cnt, start_idx, end_idx) = if has_pages {
        let valid_len = page_starts.len();
        let p = (current_page as usize).min(valid_len.saturating_sub(1));
        let start = page_starts[p].min(total);
        let next_start = if p + 1 < valid_len {
            page_starts[p + 1].min(total)
        } else {
            total
        };
        let end = next_start.max(start).min(start + 9).min(total);
        (p as u32, page_count, start, end)
    } else {
        let per_page = 9u32;
        let p_cnt = total.div_ceil(per_page).max(1);
        let p = (selection / per_page).min(p_cnt - 1);
        let start = p * per_page;
        let end = (start + per_page).min(total);
        (p, p_cnt, start, end)
    };

    let mut items = Vec::with_capacity((end_idx - start_idx) as usize);
    for idx in start_idx..end_idx {
        let label = unsafe { cand.GetString(idx) }
            .map(|b| b.to_string())
            .unwrap_or_default();
        items.push(label);
    }

    let selected_in_ime_page = if selection >= start_idx && selection < end_idx {
        (selection - start_idx) as i32
    } else {
        -1
    };

    RawImePage {
        items,
        selected_in_ime_page,
        ime_page_index: page_idx,
        ime_page_count: page_cnt,
        reading: String::new(),
    }
}

struct VrImeWndState {
    has_focus: bool,
    ime_composing: bool,
    high_surrogate: Option<u16>,
    events: Vec<OverlayTextEvent>,
    imm_raw_page: Option<RawImePage>,
    imm_candidates_dirty: bool,
    lang_changed: bool,
    tsf_shared: Option<Arc<Mutex<TsfSharedState>>>,
}

impl Default for VrImeWndState {
    fn default() -> Self {
        Self {
            has_focus: false,
            ime_composing: false,
            high_surrogate: None,
            events: Vec::new(),
            imm_raw_page: None,
            imm_candidates_dirty: false,
            lang_changed: false,
            tsf_shared: None,
        }
    }
}

struct TsfRuntime {
    thread_mgr: ITfThreadMgrEx,
    source: ITfSource,
    sink_cookie: u32,
    shared: Arc<Mutex<TsfSharedState>>,
}

impl Drop for TsfRuntime {
    fn drop(&mut self) {
        unsafe {
            let _ = self.source.UnadviseSink(self.sink_cookie);
            let _ = self.thread_mgr.Deactivate();
        }
    }
}

/// Hosts the hidden Win32 IME window and TSF UILess sink for VR Mode.
pub struct VrImeBridge {
    hwnd: HWND,
    state: Box<VrImeWndState>,
    tsf: Option<TsfRuntime>,
    active: bool,
    prev_foreground: Option<HWND>,
    raw_page: RawImePage,
    vr_sub_page: usize,
    pending_last_sub_page: bool,
    local_sub_page_dirty: bool,
    cached_candidates: CandidateBarState,
    cached_badge: String,
    cached_native_mode: bool,
    last_badge_poll: Instant,
}

impl VrImeBridge {
    pub fn create() -> Result<Self> {
        unsafe {
            // Initialize STA COM on the main UI thread (tolerate already-initialized STA/MTA).
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);

            let hinstance: HINSTANCE = GetModuleHandleW(None)?.into();
            let class_name = to_wide("VRCMuteHelperVrImeHostClass");

            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(vr_ime_wnd_proc),
                hInstance: hinstance,
                lpszClassName: PCWSTR(class_name.as_ptr()),
                ..Default::default()
            };
            let atom = RegisterClassExW(&wc);
            if atom == 0 {
                let err = GetLastError();
                if err.0 != 1410 {
                    // ERROR_CLASS_ALREADY_EXISTS
                    return Err(anyhow!("RegisterClassExW(VR IME) failed: {err:?}"));
                }
            }

            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                PCWSTR(class_name.as_ptr()),
                PCWSTR(to_wide("VRCMuteHelper VR IME Host").as_ptr()),
                WS_POPUP,
                OFFSCREEN_POS,
                OFFSCREEN_POS,
                1,
                1,
                None,
                None,
                Some(hinstance),
                None,
            )?;

            let mut state = Box::new(VrImeWndState::default());
            SetWindowLongPtrW(
                hwnd,
                GWLP_USERDATA,
                (&mut *state as *mut VrImeWndState) as isize,
            );

            let tsf = match init_tsf_uiless() {
                Ok(rt) => {
                    info!("Initialized Windows TSF UILess candidate bridge for VR keyboard");
                    Some(rt)
                }
                Err(err) => {
                    warn!(%err, "TSF UILess unavailable; falling back to IMM32 candidate queries");
                    None
                }
            };
            if let Some(rt) = &tsf {
                state.tsf_shared = Some(Arc::clone(&rt.shared));
            }

            let (badge, native_mode) = query_ime_badge_for_hwnd(hwnd);

            Ok(Self {
                hwnd,
                state,
                tsf,
                active: false,
                prev_foreground: None,
                raw_page: RawImePage::default(),
                vr_sub_page: 0,
                pending_last_sub_page: false,
                local_sub_page_dirty: false,
                cached_candidates: CandidateBarState::default(),
                cached_badge: badge,
                cached_native_mode: native_mode,
                last_badge_poll: Instant::now(),
            })
        }
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn is_ime_composing(&self) -> bool {
        self.state.ime_composing
    }

    pub fn candidates(&self) -> &CandidateBarState {
        &self.cached_candidates
    }

    pub fn ime_badge(&self) -> (&str, bool) {
        (&self.cached_badge, self.cached_native_mode)
    }

    /// Activate or deactivate Win32 foreground focus borrowing for VR typing.
    ///
    /// - `active = true`: remembers the previous foreground window (typically `VRChat.exe`)
    ///   and focuses our off-screen host window so Windows TSF IME processes both virtual
    ///   keyboard `SendInput` keys and physical keyboard typing.
    /// - `active = false`: cancels any in-progress IME composition, hides the host window,
    ///   and restores Win32 foreground focus back to `prev_foreground`.
    pub fn set_active(&mut self, active: bool) {
        if self.active == active {
            return;
        }
        self.active = active;
        if let Some(tsf) = &self.tsf {
            if let Ok(mut guard) = tsf.shared.lock() {
                guard.suppress_desktop_ui = active;
                if !active {
                    guard.host_focused = false;
                }
            }
        }
        if active {
            self.capture_prev_foreground();
            self.acquire_focus();
        } else {
            self.cancel_composition();
            self.clear_candidates();
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
                let ex = GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE);
                SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, ex | (WS_EX_NOACTIVATE.0 as isize));
            }
            self.state.has_focus = false;
            self.restore_prev_foreground();
        }
    }

    /// Ensure our off-screen IME host holds Win32 foreground focus (e.g. right before injecting a VR key).
    /// Returns `true` only if `self.hwnd` is confirmed to be the foreground window.
    pub fn ensure_focus(&mut self) -> bool {
        if !self.active {
            self.set_active(true);
        }
        unsafe {
            let fg = GetForegroundWindow();
            if fg != self.hwnd {
                self.capture_prev_foreground();
                self.acquire_focus();
            }
            GetForegroundWindow() == self.hwnd
        }
    }

    pub fn cancel_composition(&mut self) {
        unsafe {
            let himc = ImmGetContext(self.hwnd);
            if !himc.is_invalid() {
                let _ = ImmNotifyIME(himc, NI_COMPOSITIONSTR, CPS_CANCEL, 0);
                let _ = ImmReleaseContext(self.hwnd, himc);
            }
        }
        self.state.ime_composing = false;
        self.clear_candidates();
    }

    fn clear_candidates(&mut self) {
        self.raw_page = RawImePage::default();
        self.vr_sub_page = 0;
        self.pending_last_sub_page = false;
        // Mark local slice dirty WITHOUT prematurely wiping `cached_candidates`, so the next
        // `tick()` detects the transition back to empty and emits `candidates_changed = true`
        // to clear the Slint candidate bar cleanly.
        self.local_sub_page_dirty = true;
        self.state.imm_raw_page = None;
        self.state.imm_candidates_dirty = false;
        if let Some(tsf) = &self.tsf {
            if let Ok(mut guard) = tsf.shared.lock() {
                guard.active_candidate_elem_id = None;
                guard.active_reading_elem_id = None;
                guard.raw_page = RawImePage::default();
                guard.dirty = false;
            }
        }
    }

    unsafe fn pump_window_messages(&self) {
        let mut msg = MSG::default();
        for _ in 0..256 {
            if !PeekMessageW(&mut msg, Some(self.hwnd), 0, 0, PM_REMOVE).as_bool() {
                break;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    fn capture_prev_foreground(&mut self) {
        unsafe {
            let fg = GetForegroundWindow();
            if !fg.0.is_null() && fg != self.hwnd {
                self.prev_foreground = Some(fg);
            }
        }
    }

    fn acquire_focus(&mut self) {
        unsafe {
            let ex = GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE);
            if (ex & (WS_EX_NOACTIVATE.0 as isize)) != 0 {
                SetWindowLongPtrW(
                    self.hwnd,
                    GWL_EXSTYLE,
                    ex & !(WS_EX_NOACTIVATE.0 as isize),
                );
            }
            let _ = ShowWindow(self.hwnd, SW_SHOW);
            force_foreground_window(self.hwnd);
            let _ = SetFocus(Some(self.hwnd));
        }
    }

    fn restore_prev_foreground(&mut self) {
        if let Some(prev) = self.prev_foreground.take() {
            unsafe {
                if IsWindow(Some(prev)).as_bool() && IsWindowVisible(prev).as_bool() {
                    force_foreground_window(prev);
                }
            }
        }
    }

    /// Inject a virtual key press + release via `SendInput` (hardware scancode) so Windows TSF
    /// IME processes it identically to a physical keyboard press.
    pub fn send_virtual_key(&mut self, vk: u16, shift: bool) {
        if vk != VK_PRIOR.0 {
            self.pending_last_sub_page = false;
        }
        if !self.ensure_focus() {
            warn!(
                vk,
                "Skipped VR virtual key SendInput because IME host could not acquire foreground focus"
            );
            return;
        }
        let mut inputs: Vec<INPUT> = Vec::with_capacity(4);
        if shift {
            inputs.push(make_key_input(VK_SHIFT.0, false));
        }
        inputs.push(make_key_input(vk, false));
        inputs.push(make_key_input(vk, true));
        if shift {
            inputs.push(make_key_input(VK_SHIFT.0, true));
        }
        unsafe {
            let _ = SendInput(&inputs, size_of::<INPUT>() as i32);
        }
    }

    fn complete_composition_before_direct_event(&mut self) {
        if self.state.ime_composing {
            // Complete any active IME composition and drain queued Win32 messages first so
            // `ImeCommit` + `ImeEnd` arrive strictly ahead of the appended direct event.
            unsafe {
                let himc = ImmGetContext(self.hwnd);
                if !himc.is_invalid() {
                    let _ = ImmNotifyIME(himc, NI_COMPOSITIONSTR, CPS_COMPLETE, 0);
                    let _ = ImmReleaseContext(self.hwnd, himc);
                }
                self.pump_window_messages();
            }
            self.state.ime_composing = false;
            self.clear_candidates();
        }
    }

    /// Commit direct Unicode text (e.g. from the VR keyboard's punctuation/symbol layer)
    /// without going through IME pinyin interpretation.
    pub fn send_direct_text(&mut self, text: &str) {
        self.pending_last_sub_page = false;
        self.complete_composition_before_direct_event();
        for ch in text.chars() {
            self.state.events.push(OverlayTextEvent::CharInput(ch));
        }
    }

    /// Insert a newline in FIFO order after cleanly completing any active IME composition.
    pub fn send_newline(&mut self) {
        self.pending_last_sub_page = false;
        self.complete_composition_before_direct_event();
        self.state.events.push(OverlayTextEvent::NewlineRequested);
    }

    /// Commit the candidate at 0-based `page_slot` in the visible 5-item VR candidate bar.
    ///
    /// Uses `SendInput` with the candidate's exact 1..9 digit slot inside the active IME page
    /// (completely avoiding synchronous TSF `ITfCandidateListUIElementBehavior::Finalize` COM
    /// deadlocks on Windows 11 Microsoft Pinyin).
    pub fn select_candidate(&mut self, page_slot: usize) {
        self.pending_last_sub_page = false;
        let digit_slot = self
            .cached_candidates
            .ime_digit_slots
            .get(page_slot)
            .copied()
            .unwrap_or(page_slot as u8);
        if digit_slot < 9 {
            debug!(page_slot, digit_slot, "Selecting VR IME candidate via digit key");
            let digit_vk = 0x31u16 + digit_slot as u16;
            self.send_virtual_key(digit_vk, false);
        }
    }

    /// Flip the active IME candidate list to the previous or next 5-item page.
    ///
    /// Navigates locally between sub-pages of the current IME page (zero COM calls), and sends
    /// `PageDown` / `PageUp` via `SendInput` when crossing IME page boundaries.
    pub fn page_candidates(&mut self, next: bool) {
        let total_sub_pages = self.raw_page.items.len().div_ceil(MAX_VISIBLE_CANDIDATES).max(1);
        if next {
            if self.vr_sub_page + 1 < total_sub_pages {
                self.vr_sub_page += 1;
                self.local_sub_page_dirty = true;
                return;
            }
            if self.raw_page.ime_page_index + 1 < self.raw_page.ime_page_count {
                self.vr_sub_page = 0;
                self.pending_last_sub_page = false;
                self.send_virtual_key(VK_NEXT.0, false);
            }
        } else {
            if self.vr_sub_page > 0 {
                self.vr_sub_page -= 1;
                self.local_sub_page_dirty = true;
                return;
            }
            if self.raw_page.ime_page_index > 0 {
                self.pending_last_sub_page = true;
                self.send_virtual_key(VK_PRIOR.0, false);
            }
        }
    }

    /// Toggle between CJK native mode (e.g. 中文 / あ / 한) and alphanumeric mode (英 / A).
    /// If the current layout is pure English, cycles to the next installed layout instead.
    pub fn toggle_ime_native_mode(&mut self) {
        self.ensure_focus();
        let hkl = unsafe { GetKeyboardLayout(0) };
        let primary_lang = (hkl.0 as usize & 0xFFFF) & 0x03FF;
        let is_cjk = matches!(primary_lang, 0x04 | 0x11 | 0x12);
        if !is_cjk {
            self.cycle_input_language();
            return;
        }

        unsafe {
            let himc = ImmGetContext(self.hwnd);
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
                        // Japanese: Hiragana + full-width kana
                        IME_CONVERSION_MODE(conv.0 | IME_CMODE_NATIVE.0 | IME_CMODE_FULLSHAPE.0)
                    } else {
                        IME_CONVERSION_MODE(conv.0 | IME_CMODE_NATIVE.0)
                    };
                    let _ = ImmSetConversionStatus(himc, next_conv, sent);
                }
                let _ = ImmReleaseContext(self.hwnd, himc);
            }
        }
        self.state.lang_changed = true;
    }

    /// Cycle installed Windows input methods / keyboard languages (`Win + Space` with HKL fallback).
    pub fn cycle_input_language(&mut self) {
        self.ensure_focus();
        // Send Win + Space so Windows 10/11 cycles all TSF input profiles (including multiple
        // Chinese/Japanese IMEs under the same or different languages).
        let inputs = [
            make_key_input(VK_LWIN.0, false),
            make_key_input(VK_SPACE.0, false),
            make_key_input(VK_SPACE.0, true),
            make_key_input(VK_LWIN.0, true),
        ];
        unsafe {
            let sent = SendInput(&inputs, size_of::<INPUT>() as i32);
            if sent == 0 {
                // Fallback: cycle HKL list directly within process
                let mut hkls = [HKL::default(); 16];
                let count = GetKeyboardLayoutList(Some(&mut hkls));
                if count > 1 {
                    let cur = GetKeyboardLayout(0);
                    let pos = hkls[..count as usize]
                        .iter()
                        .position(|&h| h == cur)
                        .unwrap_or(0);
                    let next = hkls[(pos + 1) % (count as usize)];
                    // KLF_SETFORPROCESS = 0x00000100
                    let _ = ActivateKeyboardLayout(next, ACTIVATE_KEYBOARD_LAYOUT_FLAGS(0x0100));
                }
            }
        }
        self.state.lang_changed = true;
    }

    /// Pump pending Win32 messages for the IME host window and collect FIFO events + candidate updates.
    pub fn tick(&mut self) -> VrImeTickResult {
        unsafe {
            self.pump_window_messages();
        }

        let mut out = VrImeTickResult::default();
        if !self.state.events.is_empty() {
            out.text_events = std::mem::take(&mut self.state.events);
        }

        // Sync candidate bar from TSF UILess (preferred), IMM32 fallback, or local 5-item sub-page flip.
        let mut next_raw: Option<RawImePage> = None;
        if let Some(tsf) = &self.tsf {
            if let Ok(mut guard) = tsf.shared.lock() {
                if guard.dirty {
                    guard.dirty = false;
                    next_raw = Some(guard.raw_page.clone());
                }
            }
        }
        if self.state.imm_candidates_dirty {
            self.state.imm_candidates_dirty = false;
            if next_raw.is_none() {
                let tsf_has_active = self.tsf.as_ref().is_some_and(|t| {
                    t.shared
                        .lock()
                        .ok()
                        .is_some_and(|g| g.active_candidate_elem_id.is_some())
                });
                if !tsf_has_active {
                    next_raw = Some(self.state.imm_raw_page.clone().unwrap_or_default());
                }
            }
        }
        if let Some(raw) = next_raw {
            let page_changed = raw.ime_page_index != self.raw_page.ime_page_index
                || raw.items != self.raw_page.items;
            if page_changed {
                if self.pending_last_sub_page && !raw.items.is_empty() {
                    self.pending_last_sub_page = false;
                    self.vr_sub_page = raw
                        .items
                        .len()
                        .div_ceil(MAX_VISIBLE_CANDIDATES)
                        .saturating_sub(1);
                } else if raw.selected_in_ime_page >= 0 {
                    self.vr_sub_page = (raw.selected_in_ime_page as usize) / MAX_VISIBLE_CANDIDATES;
                } else {
                    self.vr_sub_page = 0;
                }
            } else if raw.selected_in_ime_page >= 0 {
                // Follow physical arrow-key selection across sub-pages
                self.vr_sub_page = (raw.selected_in_ime_page as usize) / MAX_VISIBLE_CANDIDATES;
            }
            self.raw_page = raw;
            self.local_sub_page_dirty = true;
        }
        if self.local_sub_page_dirty {
            self.local_sub_page_dirty = false;
            let (cand, clamped_sub) = slice_raw_page_for_vr(&self.raw_page, self.vr_sub_page);
            self.vr_sub_page = clamped_sub;
            if cand != self.cached_candidates {
                self.cached_candidates = cand;
                out.candidates_changed = true;
            }
        }

        // Refresh live IME language/mode badge at low frequency (or immediately on WM_INPUTLANGCHANGE)
        // to avoid hammering TSF/IMM32 COM IPC at 60Hz.
        if self.state.lang_changed
            || (self.active && self.last_badge_poll.elapsed() >= IME_BADGE_POLL_INTERVAL)
        {
            self.last_badge_poll = Instant::now();
            let (badge, native_mode) = query_ime_badge_for_hwnd(self.hwnd);
            if self.state.lang_changed
                || badge != self.cached_badge
                || native_mode != self.cached_native_mode
            {
                self.state.lang_changed = false;
                self.cached_badge = badge;
                self.cached_native_mode = native_mode;
                out.ime_badge_changed = true;
            }
        }

        out
    }
}

impl Drop for VrImeBridge {
    fn drop(&mut self) {
        self.set_active(false);
        self.tsf = None;
        unsafe {
            SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

unsafe fn init_tsf_uiless() -> Result<TsfRuntime> {
    let thread_mgr: ITfThreadMgrEx =
        CoCreateInstance(&CLSID_TF_ThreadMgr, None, CLSCTX_INPROC_SERVER)
            .map_err(|e| anyhow!("CoCreateInstance(CLSID_TF_ThreadMgr) failed: {e}"))?;

    let mut client_id: u32 = 0;
    thread_mgr
        .ActivateEx(&mut client_id, TF_TMAE_UIELEMENTENABLEDONLY)
        .map_err(|e| anyhow!("ITfThreadMgrEx::ActivateEx(UILess) failed: {e}"))?;

    let ui_mgr: ITfUIElementMgr = thread_mgr
        .cast()
        .map_err(|e| anyhow!("QueryInterface(ITfUIElementMgr) failed: {e}"))?;
    let source: ITfSource = thread_mgr
        .cast()
        .map_err(|e| anyhow!("QueryInterface(ITfSource) failed: {e}"))?;

    let shared = Arc::new(Mutex::new(TsfSharedState::default()));
    let sink: ITfUIElementSink = TsfUiElementSink {
        ui_mgr: ui_mgr.clone(),
        shared: Arc::clone(&shared),
    }
    .into();

    let sink_cookie = source
        .AdviseSink(&ITfUIElementSink::IID, &sink)
        .map_err(|e| {
            let _ = thread_mgr.Deactivate();
            anyhow!("ITfSource::AdviseSink(ITfUIElementSink) failed: {e}")
        })?;

    Ok(TsfRuntime {
        thread_mgr,
        source,
        sink_cookie,
        shared,
    })
}

/// Safely bring `target` to foreground WITHOUT `AttachThreadInput`.
///
/// Calling `AttachThreadInput` against a foreign thread that has a Windows 11 TSF IME active
/// can deadlock both message queues inside `win32u.dll` / `SetForegroundWindow`.
/// If the initial `SetForegroundWindow` is blocked by Windows' foreground lock (typical when
/// `VRChat.exe` is in the foreground), sends a single atomic `Alt` down+up pair via `SendInput`
/// (which Windows documents as lifting the foreground lock) and retries once.
unsafe fn force_foreground_window(target: HWND) {
    if GetForegroundWindow() == target {
        return;
    }
    let _ = BringWindowToTop(target);
    let _ = SetForegroundWindow(target);
    if GetForegroundWindow() == target {
        return;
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
    let _ = SendInput(&alt_tap, size_of::<INPUT>() as i32);
    let _ = BringWindowToTop(target);
    let _ = SetForegroundWindow(target);
}

fn make_key_input(vk: u16, key_up: bool) -> INPUT {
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

fn is_extended_vk(vk: u16) -> bool {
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

fn query_ime_badge_for_hwnd(hwnd: HWND) -> (String, bool) {
    unsafe {
        let hkl = GetKeyboardLayout(0);
        let lang_id = (hkl.0 as usize) & 0xFFFF;
        let primary = lang_id & 0x03FF;
        let sub = (lang_id >> 10) & 0x3F;

        let mut is_native = false;
        let himc = ImmGetContext(hwnd);
        if !himc.is_invalid() {
            let open = ImmGetOpenStatus(himc).as_bool();
            let mut conv = IME_CONVERSION_MODE(0);
            let mut sent = IME_SENTENCE_MODE(0);
            let _ = ImmGetConversionStatus(himc, Some(&mut conv), Some(&mut sent));
            is_native = open && (conv.0 & IME_CMODE_NATIVE.0) != 0;
            let _ = ImmReleaseContext(hwnd, himc);
        }

        match primary {
            0x04 => {
                // Chinese (0x02 = Simplified PRC, 0x01/0x03 = Traditional)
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

unsafe fn read_imm_candidate_list(himc: HIMC) -> Option<RawImePage> {
    let byte_len = ImmGetCandidateListW(himc, 0, None, 0);
    if byte_len < size_of::<CANDIDATELIST>() as u32 {
        return None;
    }
    let word_len = (byte_len as usize).div_ceil(size_of::<u32>());
    let mut aligned_buf = vec![0u32; word_len];
    let buf_bytes_cap = aligned_buf.len() * size_of::<u32>();
    let copied = ImmGetCandidateListW(
        himc,
        0,
        Some(aligned_buf.as_mut_ptr().cast::<CANDIDATELIST>()),
        buf_bytes_cap as u32,
    ) as usize;
    if copied < size_of::<CANDIDATELIST>() || copied > buf_bytes_cap {
        return None;
    }

    let raw_bytes = aligned_buf.as_ptr().cast::<u8>();
    let list = &*(aligned_buf.as_ptr().cast::<CANDIDATELIST>());
    let total = list.dwCount;
    if total == 0 {
        return None;
    }
    let page_size = list.dwPageSize.clamp(1, 9);
    let start = list.dwPageStart.min(total);
    let end = start.saturating_add(page_size).min(total);
    let offsets_base = &list.dwOffset[0] as *const u32;
    let offsets_byte_off = (offsets_base as usize).saturating_sub(raw_bytes as usize);
    let max_offset_entries = copied
        .saturating_sub(offsets_byte_off)
        / size_of::<u32>();

    let mut items = Vec::with_capacity((end - start) as usize);
    for idx in start..end {
        if (idx as usize) >= max_offset_entries {
            break;
        }
        let off = *offsets_base.add(idx as usize) as usize;
        if off % 2 == 0 && off + 2 <= copied {
            let ptr = raw_bytes.add(off).cast::<u16>();
            let max_u16 = (copied - off) / 2;
            let mut len = 0usize;
            while len < max_u16 && *ptr.add(len) != 0 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(ptr, len);
            items.push(String::from_utf16_lossy(slice));
        }
    }

    let sel = list.dwSelection;
    let selected_in_ime_page = if sel >= start && sel < end {
        (sel - start) as i32
    } else {
        -1
    };
    let page_index = start / page_size;
    let page_count = total.div_ceil(page_size).max(1);

    Some(RawImePage {
        items,
        selected_in_ime_page,
        ime_page_index: page_index,
        ime_page_count: page_count,
        reading: String::new(),
    })
}

fn is_ctrl_down() -> bool {
    unsafe { (GetKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000) != 0 }
}

fn is_alt_down() -> bool {
    unsafe { (GetKeyState(VK_MENU.0 as i32) as u16 & 0x8000) != 0 }
}

fn is_shift_down() -> bool {
    unsafe { (GetKeyState(VK_SHIFT.0 as i32) as u16 & 0x8000) != 0 }
}

unsafe extern "system" fn vr_ime_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut VrImeWndState;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let state = &mut *ptr;

    match msg {
        WM_ACTIVATE => {
            let active = (wparam.0 & 0xFFFF) != 0;
            if active {
                let _ = SetFocus(Some(hwnd));
            }
            LRESULT(0)
        }
        WM_SETFOCUS => {
            state.has_focus = true;
            state.lang_changed = true;
            if let Some(shared) = &state.tsf_shared {
                if let Ok(mut guard) = shared.lock() {
                    guard.host_focused = true;
                }
            }
            state.events.push(OverlayTextEvent::FocusChanged(true));
            LRESULT(0)
        }
        WM_KILLFOCUS => {
            state.has_focus = false;
            state.ime_composing = false;
            state.high_surrogate = None;
            state.imm_raw_page = None;
            state.imm_candidates_dirty = true;
            if let Some(shared) = &state.tsf_shared {
                if let Ok(mut guard) = shared.lock() {
                    guard.host_focused = false;
                }
            }
            state.events.push(OverlayTextEvent::FocusChanged(false));
            LRESULT(0)
        }
        WM_INPUTLANGCHANGE => {
            state.lang_changed = true;
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_IME_SETCONTEXT => {
            // Suppress legacy IMM32 composition & candidate windows on desktop.
            let mask = (ISC_SHOWUICOMPOSITIONWINDOW | ISC_SHOWUIALLCANDIDATEWINDOW) as isize;
            let filtered = LPARAM(lparam.0 & !mask);
            DefWindowProcW(hwnd, msg, wparam, filtered)
        }
        WM_IME_STARTCOMPOSITION => {
            state.ime_composing = true;
            state.events.push(OverlayTextEvent::ImeStart);
            LRESULT(0)
        }
        WM_IME_COMPOSITION => {
            let flags = lparam.0 as u32;
            let himc = ImmGetContext(hwnd);
            if !himc.is_invalid() {
                if (flags & GCS_RESULTSTR.0) != 0 {
                    if let Some(committed) = read_ime_comp_string(himc, GCS_RESULTSTR) {
                        if !committed.is_empty() {
                            state.events.push(OverlayTextEvent::ImeCommit(committed));
                        }
                    }
                }
                if (flags & GCS_COMPSTR.0) != 0 {
                    if let Some(preedit) = read_ime_comp_string(himc, GCS_COMPSTR) {
                        state.events.push(OverlayTextEvent::ImePreedit(preedit));
                    }
                } else if flags == 0 {
                    state.events.push(OverlayTextEvent::ImePreedit(String::new()));
                }
                let _ = ImmReleaseContext(hwnd, himc);
            }
            LRESULT(0)
        }
        WM_IME_ENDCOMPOSITION => {
            state.ime_composing = false;
            state.imm_raw_page = None;
            state.imm_candidates_dirty = true;
            state.events.push(OverlayTextEvent::ImeEnd);
            LRESULT(0)
        }
        WM_IME_NOTIFY => {
            let cmd = wparam.0 as u32;
            if cmd == IMN_OPENCANDIDATE || cmd == IMN_CHANGECANDIDATE {
                let himc = ImmGetContext(hwnd);
                if !himc.is_invalid() {
                    state.imm_raw_page = read_imm_candidate_list(himc);
                    state.imm_candidates_dirty = true;
                    let _ = ImmReleaseContext(hwnd, himc);
                }
                return LRESULT(0);
            } else if cmd == IMN_CLOSECANDIDATE {
                state.imm_raw_page = None;
                state.imm_candidates_dirty = true;
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_KEYDOWN => {
            let vk = wparam.0 as u16;
            if vk == VK_PROCESSKEY.0 || state.ime_composing {
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            let ctrl = is_ctrl_down();
            let alt = is_alt_down();
            let shift = is_shift_down();

            if vk == VK_ESCAPE.0 && !ctrl && !alt {
                state.events.push(OverlayTextEvent::EscapeRequested);
                return LRESULT(0);
            }
            if vk == VK_RETURN.0 && !ctrl && !alt {
                if shift {
                    state.events.push(OverlayTextEvent::NewlineRequested);
                } else {
                    state.events.push(OverlayTextEvent::SubmitRequested);
                }
                return LRESULT(0);
            }
            state.events.push(OverlayTextEvent::KeyDown {
                vk,
                ctrl_down: ctrl,
            });
            LRESULT(0)
        }
        WM_KEYUP => {
            let vk = wparam.0 as u16;
            if vk == VK_PROCESSKEY.0 || state.ime_composing {
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            state.events.push(OverlayTextEvent::KeyUp {
                vk,
                ctrl_down: is_ctrl_down(),
            });
            LRESULT(0)
        }
        WM_CHAR => {
            if state.ime_composing {
                return LRESULT(0);
            }
            let code = wparam.0 as u32;
            if (0xD800..=0xDBFF).contains(&code) {
                state.high_surrogate = Some(code as u16);
                return LRESULT(0);
            }
            let ch_opt = if (0xDC00..=0xDFFF).contains(&code) {
                if let Some(hi) = state.high_surrogate.take() {
                    let pair = [hi, code as u16];
                    char::decode_utf16(pair).next().and_then(|r| r.ok())
                } else {
                    None
                }
            } else {
                state.high_surrogate = None;
                char::from_u32(code)
            };

            if let Some(ch) = ch_opt {
                if !is_ctrl_down() && !ch.is_control() {
                    state.events.push(OverlayTextEvent::CharInput(ch));
                }
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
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
    fn candidate_bar_state_default_is_empty() {
        let state = CandidateBarState::default();
        assert!(state.is_empty());
        assert!(!state.has_prev_page);
        assert!(!state.has_next_page);
    }

    #[test]
    fn nine_item_ime_page_slices_cleanly_into_five_and_four_with_exact_digit_slots() {
        let raw = RawImePage {
            items: (1..=9).map(|i| format!("词{i}")).collect(),
            selected_in_ime_page: 0,
            ime_page_index: 0,
            ime_page_count: 2,
            reading: String::new(),
        };

        let (p0, s0) = slice_raw_page_for_vr(&raw, 0);
        assert_eq!(s0, 0);
        assert_eq!(
            p0.candidates,
            vec!["1.词1", "2.词2", "3.词3", "4.词4", "5.词5"]
        );
        assert_eq!(p0.ime_digit_slots, vec![0, 1, 2, 3, 4]);
        assert_eq!(p0.selected_in_page, 0);
        assert!(!p0.has_prev_page);
        assert!(p0.has_next_page);

        let (p1, s1) = slice_raw_page_for_vr(&raw, 1);
        assert_eq!(s1, 1);
        assert_eq!(p1.candidates, vec!["6.词6", "7.词7", "8.词8", "9.词9"]);
        assert_eq!(p1.ime_digit_slots, vec![5, 6, 7, 8]);
        assert_eq!(p1.selected_in_page, -1);
        assert!(p1.has_prev_page);
        assert!(p1.has_next_page);
    }
}
