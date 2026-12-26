//! Shared sound Win32 helpers: `OwnedWindow<T>` `GWLP_USERDATA` lifecycle, GDI blitting,
//! wheel input, keyboard modifiers, and IMM32 composition string queries.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::rc::Rc;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetDC, ReleaseDC, SetDIBitsToDevice, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
};
use windows::Win32::UI::Input::Ime::{
    ImmGetCompositionStringW, HIMC, IME_COMPOSITION_STRING,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, DestroyWindow, GetWindowLongPtrW, SetWindowLongPtrW, GWLP_USERDATA,
    WHEEL_DELTA, WM_NCDESTROY,
};

pub(super) const WM_MOUSELEAVE: u32 = 0x02A3;

/// Per-window vertical wheel remainder, in signed Win32 wheel units.
#[derive(Default)]
pub(super) struct WheelAccumulator {
    remainder: i32,
}

impl WheelAccumulator {
    /// Consume `WM_MOUSEWHEEL` and return whole notches (positive up, negative down).
    /// Opposite deltas cancel; a zero result leaves any partial notch for the next message.
    pub(super) fn push(&mut self, wparam: WPARAM) -> i32 {
        // The high word is signed; widen before adding the previous fractional notch.
        let delta = i32::from((wparam.0 >> 16) as i16);
        let total = self.remainder + delta;
        self.remainder = total % WHEEL_DELTA as i32;
        total / WHEEL_DELTA as i32
    }
}

/// Common Win32 virtual-key constants re-exported as plain `u16` values so callers
/// never need to depend on the `windows` crate directly.
pub mod vk {
    use windows::Win32::UI::Input::KeyboardAndMouse::*;

    pub const BACK: u16 = VK_BACK.0;
    pub const TAB: u16 = VK_TAB.0;
    pub const RETURN: u16 = VK_RETURN.0;
    pub const SHIFT: u16 = VK_SHIFT.0;
    pub const CONTROL: u16 = VK_CONTROL.0;
    pub const ESCAPE: u16 = VK_ESCAPE.0;
    pub const SPACE: u16 = VK_SPACE.0;
    pub const PRIOR: u16 = VK_PRIOR.0;
    pub const NEXT: u16 = VK_NEXT.0;
    pub const END: u16 = VK_END.0;
    pub const HOME: u16 = VK_HOME.0;
    pub const LEFT: u16 = VK_LEFT.0;
    pub const UP: u16 = VK_UP.0;
    pub const RIGHT: u16 = VK_RIGHT.0;
    pub const DOWN: u16 = VK_DOWN.0;
    pub const DELETE: u16 = VK_DELETE.0;
}

pub(super) fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub(super) fn is_vk_down(vk_code: i32) -> bool {
    // SAFETY: `GetKeyState` is safe to call from the UI thread for any virtual-key code.
    unsafe { (GetKeyState(vk_code) as u16 & 0x8000) != 0 }
}

pub(super) fn is_ctrl_down() -> bool {
    is_vk_down(VK_CONTROL.0 as i32)
}

pub(super) fn is_alt_down() -> bool {
    is_vk_down(VK_MENU.0 as i32)
}

pub(super) fn is_shift_down() -> bool {
    is_vk_down(VK_SHIFT.0 as i32)
}

pub(super) fn is_win_down() -> bool {
    is_vk_down(VK_LWIN.0 as i32) || is_vk_down(VK_RWIN.0 as i32)
}

/// Internal `GWLP_USERDATA` payload shared between an [`OwnedWindow`] and its `wnd_proc`.
///
/// `destroyed` is stored outside `RefCell<T>` so `WM_NCDESTROY` and `Drop` can always update
/// handle-liveness without colliding with any active borrow of `T`.
struct AttachedWindowState<T> {
    destroyed: Cell<bool>,
    state: RefCell<T>,
}

/// RAII owner for a UI-thread Win32 `HWND` paired with `GWLP_USERDATA` state `T`.
///
/// Guarantees two invariants across both `Drop`-initiated teardown and window-initiated teardown
/// (such as `DestroyWindow` in `WM_CLOSE` or external destruction):
/// 1. The strong `Rc` stored in `GWLP_USERDATA` is reclaimed via `Rc::from_raw` **exactly once**
///    (either on `WM_NCDESTROY` or in `Drop`, whichever runs first).
/// 2. Once `WM_NCDESTROY` has run, no Win32 API is ever invoked on the retired `HWND` again,
///    preventing stale-handle misuse and `HWND`-reuse type confusion.
pub(super) struct OwnedWindow<T> {
    hwnd: HWND,
    attached: Rc<AttachedWindowState<T>>,
}

impl<T> OwnedWindow<T> {
    /// Attach `state` to a freshly created, live `hwnd` owned by the current UI thread.
    ///
    /// # Safety
    /// - `hwnd` must be a valid, non-destroyed Win32 window created on the current thread.
    /// - `hwnd`'s window procedure must dispatch messages via [`dispatch_wnd_proc::<T>`] with
    ///   the exact same type `T` (so `GWLP_USERDATA` is never cast to a mismatched type).
    /// - `hwnd`'s `GWLP_USERDATA` slot must currently be `0` (not already attached).
    pub(super) unsafe fn attach(hwnd: HWND, state: T) -> Self {
        let attached = Rc::new(AttachedWindowState {
            destroyed: Cell::new(false),
            state: RefCell::new(state),
        });
        let raw = Rc::into_raw(Rc::clone(&attached));
        // SAFETY: Caller guarantees `hwnd` is a live window created on this thread with
        // empty `GWLP_USERDATA` and a matching `dispatch_wnd_proc::<T>`. Ownership of the
        // cloned strong count transfers into `GWLP_USERDATA` until `WM_NCDESTROY` or `Drop`.
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, raw as isize);
        }
        Self { hwnd, attached }
    }

    /// Returns `Some(hwnd)` while the Win32 window is still live, or `None` once
    /// `WM_NCDESTROY` or `Drop` has retired the handle.
    pub(super) fn live_hwnd(&self) -> Option<HWND> {
        (!self.attached.destroyed.get()).then_some(self.hwnd)
    }

    /// Returns `true` once the underlying Win32 window has received `WM_NCDESTROY` or been dropped.
    pub(super) fn is_destroyed(&self) -> bool {
        self.attached.destroyed.get()
    }

    /// Returns a reference to the attached window state `RefCell<T>`.
    pub(super) fn state(&self) -> &RefCell<T> {
        &self.attached.state
    }
}

impl<T> Drop for OwnedWindow<T> {
    fn drop(&mut self) {
        // If `WM_NCDESTROY` already ran (e.g. via `WM_CLOSE` -> `DestroyWindow` or external
        // destruction), `GWLP_USERDATA` was already reclaimed and `self.hwnd` is invalid.
        // Never touch `self.hwnd` again so a reused HWND in this process cannot be corrupted.
        if self.attached.destroyed.replace(true) {
            return;
        }
        // SAFETY: `destroyed` was `false`, so `WM_NCDESTROY` has not run yet and `self.hwnd`
        // is still the live window owned by this wrapper on the current UI thread. Clearing
        // `GWLP_USERDATA` before `DestroyWindow` ensures `wnd_proc` cannot clone or reclaim
        // the pointer during teardown, so `Rc::from_raw` executes at most once.
        let prev = unsafe { SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0) }
            as *const AttachedWindowState<T>;
        // SAFETY: `self.hwnd` is still live and owned by this wrapper on the current UI thread.
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
        if !prev.is_null() {
            // SAFETY: `prev` was produced by `Rc::into_raw` in `OwnedWindow::attach` for this
            // exact `AttachedWindowState<T>` and has not been reclaimed elsewhere.
            unsafe {
                drop(Rc::from_raw(prev));
            }
        }
    }
}

/// Dispatch a Win32 `wnd_proc` with panic safety, re-entrancy safety, and automatic
/// `WM_NCDESTROY` reclamation of the `GWLP_USERDATA` strong `Rc`.
pub(super) fn dispatch_wnd_proc<T>(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    handler: impl FnOnce(&RefCell<T>) -> Option<LRESULT>,
) -> LRESULT {
    // SAFETY: Reading `GWLP_USERDATA` for our own window class on its owning UI thread.
    // The slot holds either `0` or a pointer produced by `Rc::into_raw` for `AttachedWindowState<T>`.
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const AttachedWindowState<T>;
    if ptr.is_null() {
        // SAFETY: Standard Win32 default message processing for unattached/detached windows.
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }

    // SAFETY: `ptr` was stored by `OwnedWindow::attach` on this same thread and has not
    // yet been detached. Incrementing the strong count keeps `AttachedWindowState<T>` alive
    // across `handler` even if a synchronous re-entrant message (e.g. `DestroyWindow` inside
    // `WM_CLOSE`) triggers `WM_NCDESTROY` and clears `GWLP_USERDATA`.
    let attached: Rc<AttachedWindowState<T>> = unsafe {
        Rc::increment_strong_count(ptr);
        Rc::from_raw(ptr)
    };

    if msg == WM_NCDESTROY {
        // Mark the handle retired and reclaim the `GWLP_USERDATA` strong reference before
        // running `handler` so even a panicking handler cannot leak the `Rc` or leave a stale
        // handle visible to `OwnedWindow::drop`. Local `attached` keeps strong count >= 1 for
        // the remainder of this call.
        attached.destroyed.set(true);
        // SAFETY: `hwnd` is still valid during `WM_NCDESTROY` on its owning thread. Swapping
        // `GWLP_USERDATA` to `0` guarantees `Rc::from_raw` executes at most once.
        let prev = unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) }
            as *const AttachedWindowState<T>;
        if !prev.is_null() {
            // SAFETY: `prev` was produced by `Rc::into_raw` in `OwnedWindow::attach` for this
            // exact `AttachedWindowState<T>` and is reclaimed here exactly once.
            unsafe {
                drop(Rc::from_raw(prev));
            }
        }
    }

    match catch_unwind(AssertUnwindSafe(|| handler(&attached.state))) {
        Ok(Some(res)) => res,
        Ok(None) | Err(_) => {
            // SAFETY: Fallback to standard Win32 default message processing.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }
}

/// Blit a top-down 32bpp BGRA8 buffer onto `hwnd`'s client area via GDI `SetDIBitsToDevice`.
pub(super) fn present_bgra_to_hwnd(hwnd: HWND, width: u32, height: u32, bgra: &[u8]) {
    let Some(expected) = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
    else {
        return;
    };
    if width == 0
        || height == 0
        || width > i32::MAX as u32
        || height > i32::MAX as u32
        || bgra.len() < expected
    {
        return;
    }

    // SAFETY: Acquiring a transient window client DC for `hwnd`; released below.
    let hdc = unsafe { GetDC(Some(hwnd)) };
    if hdc.0.is_null() {
        return;
    }

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            biHeight: -(height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    // SAFETY: `bgra` has at least `width * height * 4` bytes matching `bmi`, and `hdc` is valid.
    unsafe {
        let _ = SetDIBitsToDevice(
            hdc,
            0,
            0,
            width,
            height,
            0,
            0,
            0,
            height,
            bgra.as_ptr().cast::<c_void>(),
            &bmi,
            DIB_RGB_COLORS,
        );
        let _ = ReleaseDC(Some(hwnd), hdc);
    }
}

/// Read a UTF-16 IMM32 composition or result string from a valid `HIMC`.
///
/// SAFETY: Caller must supply a valid, non-released `HIMC` obtained on the current thread.
pub(super) unsafe fn read_ime_comp_string(
    himc: HIMC,
    index: IME_COMPOSITION_STRING,
) -> Option<String> {
    // SAFETY: Querying required byte length with `None` buffer.
    let byte_len = unsafe { ImmGetCompositionStringW(himc, index, None, 0) };
    if byte_len < 0 {
        return None;
    }
    if byte_len == 0 {
        return Some(String::new());
    }
    let u16_cap = (byte_len as usize).div_ceil(2);
    let mut buf = vec![0u16; u16_cap];
    let buf_bytes = (buf.len() * std::mem::size_of::<u16>()) as u32;
    let req_bytes = (byte_len as u32).min(buf_bytes);
    // SAFETY: `buf` provides at least `req_bytes` writable bytes.
    let copied = unsafe {
        ImmGetCompositionStringW(
            himc,
            index,
            Some(buf.as_mut_ptr().cast::<c_void>()),
            req_bytes,
        )
    };
    if copied < 0 {
        return None;
    }
    let u16_len = (copied as usize / 2).min(buf.len());
    Some(String::from_utf16_lossy(&buf[..u16_len]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::HINSTANCE;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, IsWindow, RegisterClassExW, SendMessageW, HWND_MESSAGE, WINDOW_EX_STYLE,
        WM_APP, WM_CLOSE, WM_DESTROY, WNDCLASSEXW, WS_POPUP,
    };

    const WM_TEST_PING: u32 = WM_APP + 1;

    fn wheel_message(delta: i16) -> WPARAM {
        // The low word contains key/button flags and must not affect scrolling.
        WPARAM(((delta as u16 as usize) << 16) | 0x000c)
    }

    #[test]
    fn high_resolution_wheel_accumulates_independently_per_window() {
        let mut a = WheelAccumulator::default();
        let mut b = WheelAccumulator::default();
        for _ in 0..3 {
            assert_eq!(a.push(wheel_message(30)), 0);
            assert_eq!(b.push(wheel_message(-30)), 0);
        }
        assert_eq!(a.push(wheel_message(30)), 1);
        assert_eq!(b.push(wheel_message(-30)), -1);
        assert_eq!(a.push(wheel_message(120)), 1);
        assert_eq!(b.push(wheel_message(-120)), -1);
    }

    #[test]
    fn wheel_preserves_signed_remainders_across_reversals_and_large_deltas() {
        let mut wheel = WheelAccumulator::default();
        assert_eq!(wheel.push(wheel_message(270)), 2);
        assert_eq!(wheel.push(wheel_message(-120)), 0);
        assert_eq!(wheel.push(wheel_message(-30)), -1);
        assert_eq!(wheel.push(wheel_message(-119)), 0);
        assert_eq!(wheel.push(wheel_message(i16::MIN)), -274);
        assert_eq!(wheel.push(wheel_message(7)), 0);
        assert_eq!(wheel.push(wheel_message(119)), 0);
        assert_eq!(wheel.push(wheel_message(i16::MAX)), 274);
        assert_eq!(wheel.push(wheel_message(114)), 1);
    }

    struct TestState {
        drops: Rc<Cell<usize>>,
        closed: bool,
        saw_destroy: bool,
        saw_ncdestroy: bool,
    }

    impl Drop for TestState {
        fn drop(&mut self) {
            self.drops.set(self.drops.get() + 1);
        }
    }

    struct OtherState {
        drops: Rc<Cell<usize>>,
        pings: usize,
    }

    impl Drop for OtherState {
        fn drop(&mut self) {
            self.drops.set(self.drops.get() + 1);
        }
    }

    unsafe extern "system" fn close_destroying_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        dispatch_wnd_proc::<TestState>(hwnd, msg, wparam, lparam, |cell| match msg {
            WM_CLOSE => {
                if let Ok(mut s) = cell.try_borrow_mut() {
                    s.closed = true;
                }
                // SAFETY: Mirrors `NativeSettingsWindow`'s `WM_CLOSE` handler destroying its own hwnd.
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
                Some(LRESULT(0))
            }
            WM_DESTROY => {
                if let Ok(mut s) = cell.try_borrow_mut() {
                    s.saw_destroy = true;
                }
                Some(LRESULT(0))
            }
            WM_NCDESTROY => {
                if let Ok(mut s) = cell.try_borrow_mut() {
                    s.saw_ncdestroy = true;
                }
                None
            }
            _ => None,
        })
    }

    unsafe extern "system" fn other_type_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        dispatch_wnd_proc::<OtherState>(hwnd, msg, wparam, lparam, |cell| match msg {
            WM_TEST_PING => {
                if let Ok(mut s) = cell.try_borrow_mut() {
                    s.pings += 1;
                }
                Some(LRESULT(42))
            }
            _ => None,
        })
    }

    unsafe extern "system" fn panicking_ncdestroy_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        dispatch_wnd_proc::<TestState>(hwnd, msg, wparam, lparam, |cell| match msg {
            WM_NCDESTROY => {
                if let Ok(mut s) = cell.try_borrow_mut() {
                    s.saw_ncdestroy = true;
                }
                panic!("simulated panic during WM_NCDESTROY");
            }
            _ => None,
        })
    }

    /// Creates a hidden message-only window (`HWND_MESSAGE`) for deterministic headless tests.
    fn create_message_window(
        class_name: &str,
        wnd_proc: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT,
    ) -> HWND {
        // SAFETY: Retrieving the current test executable's module handle.
        let hinstance: HINSTANCE = unsafe { GetModuleHandleW(None).expect("GetModuleHandleW") }.into();
        let wide_name = to_wide(class_name);
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinstance,
            lpszClassName: PCWSTR(wide_name.as_ptr()),
            ..Default::default()
        };
        // SAFETY: Registering our test window class; `ERROR_CLASS_ALREADY_EXISTS` is harmless.
        unsafe {
            let _ = RegisterClassExW(&wc);
        }
        // SAFETY: Creating an invisible `HWND_MESSAGE` window on the current test thread.
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(wide_name.as_ptr()),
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
            )
            .expect("CreateWindowExW")
        };
        assert!(!hwnd.0.is_null());
        hwnd
    }

    #[test]
    fn owned_window_normal_drop_destroys_hwnd_and_drops_state_once() {
        let drops = Rc::new(Cell::new(0));
        let hwnd = create_message_window(
            "VRCMuteHelperTestNormalDropClass",
            close_destroying_wnd_proc,
        );
        // SAFETY: `hwnd` was just created on this thread with `close_destroying_wnd_proc`.
        let win = unsafe {
            OwnedWindow::attach(
                hwnd,
                TestState {
                    drops: Rc::clone(&drops),
                    closed: false,
                    saw_destroy: false,
                    saw_ncdestroy: false,
                },
            )
        };
        assert_eq!(win.live_hwnd(), Some(hwnd));
        assert!(!win.is_destroyed());
        assert_eq!(Rc::strong_count(&win.attached), 2);

        drop(win);

        assert_eq!(drops.get(), 1, "state must be dropped exactly once with no Rc leak");
        // SAFETY: Querying window validity after `Drop`.
        assert!(!unsafe { IsWindow(Some(hwnd)).as_bool() });
    }

    #[test]
    fn owned_window_wm_close_destroy_reclaims_rc_and_retires_hwnd() {
        let drops = Rc::new(Cell::new(0));
        let hwnd = create_message_window(
            "VRCMuteHelperTestWmCloseClass",
            close_destroying_wnd_proc,
        );
        // SAFETY: `hwnd` was just created on this thread with `close_destroying_wnd_proc`.
        let win = unsafe {
            OwnedWindow::attach(
                hwnd,
                TestState {
                    drops: Rc::clone(&drops),
                    closed: false,
                    saw_destroy: false,
                    saw_ncdestroy: false,
                },
            )
        };

        // SAFETY: Sending synchronous `WM_CLOSE` to our live test window on this thread.
        unsafe {
            let _ = SendMessageW(hwnd, WM_CLOSE, Some(WPARAM(0)), Some(LPARAM(0)));
        }

        // Window has been destroyed inside `WM_CLOSE`; `WM_NCDESTROY` must have already
        // retired the handle and reclaimed the `GWLP_USERDATA` strong count.
        assert!(win.is_destroyed());
        assert_eq!(win.live_hwnd(), None);
        assert_eq!(Rc::strong_count(&win.attached), 1);
        assert!(win.state().borrow().closed);
        assert!(win.state().borrow().saw_destroy);
        assert!(win.state().borrow().saw_ncdestroy);
        assert_eq!(drops.get(), 0, "wrapper still owns the final Rc until Drop");
        // SAFETY: Querying window validity after `WM_CLOSE` destroyed it.
        assert!(!unsafe { IsWindow(Some(hwnd)).as_bool() });

        drop(win);
        assert_eq!(
            drops.get(),
            1,
            "dropping wrapper after WM_CLOSE must free TestState without leaking Rc"
        );
    }

    #[test]
    fn owned_window_drop_after_external_destroy_does_not_corrupt_new_window() {
        let test_drops = Rc::new(Cell::new(0));
        let other_drops = Rc::new(Cell::new(0));

        // Repeat across several rounds so even if the OS recycles an HWND handle slot,
        // dropping the retired `OwnedWindow<TestState>` never touches the new `OtherState` window.
        for _ in 0..8 {
            let hwnd_a = create_message_window(
                "VRCMuteHelperTestExternalDestroyClass",
                close_destroying_wnd_proc,
            );
            // SAFETY: `hwnd_a` was just created on this thread with `close_destroying_wnd_proc`.
            let win_a = unsafe {
                OwnedWindow::attach(
                    hwnd_a,
                    TestState {
                        drops: Rc::clone(&test_drops),
                        closed: false,
                        saw_destroy: false,
                        saw_ncdestroy: false,
                    },
                )
            };

            // Simulate destruction prior to `Drop`.
            // SAFETY: Destroying our own live test window on this thread.
            unsafe {
                let _ = DestroyWindow(hwnd_a);
            }
            assert!(win_a.is_destroyed());
            assert_eq!(win_a.live_hwnd(), None);
            assert_eq!(Rc::strong_count(&win_a.attached), 1);

            // Create a window of a completely different state type before dropping `win_a`.
            let hwnd_b = create_message_window(
                "VRCMuteHelperTestOtherTypeClass",
                other_type_wnd_proc,
            );
            // SAFETY: `hwnd_b` was just created on this thread with `other_type_wnd_proc`.
            let win_b = unsafe {
                OwnedWindow::attach(
                    hwnd_b,
                    OtherState {
                        drops: Rc::clone(&other_drops),
                        pings: 0,
                    },
                )
            };

            // Dropping the already-destroyed `win_a` must be a complete Win32 no-op.
            drop(win_a);

            // `win_b` must remain completely intact and dispatch messages to `OtherState`.
            assert_eq!(win_b.live_hwnd(), Some(hwnd_b));
            // SAFETY: Sending a test message to our live `hwnd_b` on this thread.
            let res = unsafe {
                SendMessageW(hwnd_b, WM_TEST_PING, Some(WPARAM(0)), Some(LPARAM(0)))
            };
            assert_eq!(res, LRESULT(42));
            assert_eq!(win_b.state().borrow().pings, 1);

            drop(win_b);
        }

        assert_eq!(test_drops.get(), 8);
        assert_eq!(other_drops.get(), 8);
    }

    #[test]
    fn owned_window_panic_in_ncdestroy_still_reclaims_rc_and_retires_hwnd() {
        let drops = Rc::new(Cell::new(0));
        let hwnd = create_message_window(
            "VRCMuteHelperTestPanicNcDestroyClass",
            panicking_ncdestroy_wnd_proc,
        );
        // SAFETY: `hwnd` was just created on this thread with `panicking_ncdestroy_wnd_proc`.
        let win = unsafe {
            OwnedWindow::attach(
                hwnd,
                TestState {
                    drops: Rc::clone(&drops),
                    closed: false,
                    saw_destroy: false,
                    saw_ncdestroy: false,
                },
            )
        };

        // SAFETY: Destroying our own live test window on this thread; panic in `WM_NCDESTROY`
        // must be caught by `dispatch_wnd_proc` after `GWLP_USERDATA` has already been reclaimed.
        unsafe {
            let _ = DestroyWindow(hwnd);
        }

        assert!(win.is_destroyed());
        assert_eq!(win.live_hwnd(), None);
        assert_eq!(Rc::strong_count(&win.attached), 1);
        assert!(win.state().borrow().saw_ncdestroy);

        drop(win);
        assert_eq!(drops.get(), 1);
    }
}
