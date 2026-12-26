//! Safe Win32 message-only global hotkey window and foreground process lookup.

use std::ffi::c_void;

use anyhow::{anyhow, Result};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT,
    MOD_SHIFT, MOD_WIN,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, GetForegroundWindow, GetWindowThreadProcessId, RegisterClassExW, HWND_MESSAGE,
    WINDOW_EX_STYLE, WM_HOTKEY, WNDCLASSEXW, WS_POPUP,
};

use super::common::{dispatch_wnd_proc, to_wide, OwnedWindow};

/// Modifier key flags mapped to Win32 `MOD_*` bits (always paired with `MOD_NOREPEAT`).
#[derive(Debug, Clone, Copy, Default)]
pub struct HotkeyModifiers {
    pub alt: bool,
    pub ctrl: bool,
    pub shift: bool,
    pub win: bool,
}

fn to_win32_mods(mods: HotkeyModifiers) -> HOT_KEY_MODIFIERS {
    let mut out = MOD_NOREPEAT;
    if mods.alt {
        out |= MOD_ALT;
    }
    if mods.ctrl {
        out |= MOD_CONTROL;
    }
    if mods.shift {
        out |= MOD_SHIFT;
    }
    if mods.win {
        out |= MOD_WIN;
    }
    out
}

unsafe extern "system" fn hotkey_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    dispatch_wnd_proc::<Vec<i32>>(hwnd, msg, wparam, lparam, |cell| {
        if msg == WM_HOTKEY {
            if let Ok(mut ids) = cell.try_borrow_mut() {
                ids.push(wparam.0 as i32);
            }
            Some(LRESULT(0))
        } else {
            None
        }
    })
}

/// Returns the raw HWND of the current foreground window (`0` if none).
pub fn foreground_hwnd_raw() -> isize {
    // SAFETY: `GetForegroundWindow` is safe to call from any thread.
    unsafe { GetForegroundWindow() }.0 as isize
}

/// Returns `true` if `hwnd_raw` belongs to a process whose executable filename equals `exe_name`
/// (case-insensitive, e.g. `"VRChat.exe"`).
pub fn is_hwnd_process(hwnd_raw: isize, exe_name: &str) -> bool {
    if hwnd_raw == 0 {
        return false;
    }
    let hwnd = HWND(hwnd_raw as *mut c_void);
    let mut pid: u32 = 0;
    // SAFETY: Querying owning PID of `hwnd`.
    unsafe {
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid == 0 {
        return false;
    }
    // SAFETY: Opening process handle with limited query rights; closed immediately below.
    let Ok(handle) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }) else {
        return false;
    };
    let mut buf = [0u16; 512];
    let mut len = buf.len() as u32;
    // SAFETY: `handle` is valid and `buf` holds `len` writable UTF-16 code units.
    let ok = unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
    }
    .is_ok();
    // SAFETY: Closing the owned process handle from `OpenProcess`.
    unsafe {
        let _ = CloseHandle(handle);
    }
    if !ok || len == 0 {
        return false;
    }
    let used = (len as usize).min(buf.len());
    let path = String::from_utf16_lossy(&buf[..used]);
    let exe = path.rsplit(['\\', '/']).next().unwrap_or("");
    exe.eq_ignore_ascii_case(exe_name)
}

/// Message-only Win32 window owning `RegisterHotKey` registrations.
pub struct HotkeyWindow {
    window: OwnedWindow<Vec<i32>>,
}

impl HotkeyWindow {
    /// Create a hidden `HWND_MESSAGE` window on the UI thread to receive `WM_HOTKEY` notifications.
    pub fn create() -> Result<Self> {
        // SAFETY: Retrieving the current executable's module handle.
        let hmodule = unsafe { GetModuleHandleW(None)? };
        let hinstance: HINSTANCE = hmodule.into();
        let class_name = to_wide("VRCMuteHelperHotkeyHostClass");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(hotkey_wnd_proc),
            hInstance: hinstance,
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        // SAFETY: Registering our message-only window class.
        unsafe {
            let _ = RegisterClassExW(&wc);
        }

        // SAFETY: Creating a message-only window (`HWND_MESSAGE`) on the UI thread.
        let hwnd = unsafe {
            CreateWindowExW(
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
            )?
        };
        if hwnd.0.is_null() {
            return Err(anyhow!(
                "Failed to create message-only window for global hotkeys"
            ));
        }

        // SAFETY: `hwnd` is a freshly created window on this thread whose `hotkey_wnd_proc`
        // dispatches through `dispatch_wnd_proc::<Vec<i32>>` and whose `GWLP_USERDATA` is 0.
        let window = unsafe { OwnedWindow::attach(hwnd, Vec::new()) };
        Ok(Self { window })
    }

    /// Register system-wide hotkey `id` with `(mods, vk)`.
    pub fn register(&self, id: i32, mods: HotkeyModifiers, vk: u32) -> Result<(), String> {
        let Some(hwnd) = self.window.live_hwnd() else {
            return Err("hotkey window has been destroyed".to_string());
        };
        // SAFETY: `hwnd` is guaranteed live by `OwnedWindow::live_hwnd`.
        unsafe { RegisterHotKey(Some(hwnd), id, to_win32_mods(mods), vk) }
            .map_err(|e| e.to_string())
    }

    /// Unregister previously registered hotkey `id` (no-op if window was already destroyed).
    pub fn unregister(&self, id: i32) {
        let Some(hwnd) = self.window.live_hwnd() else {
            return;
        };
        // SAFETY: `hwnd` is guaranteed live by `OwnedWindow::live_hwnd`.
        unsafe {
            let _ = UnregisterHotKey(Some(hwnd), id);
        }
    }

    /// Drain all hotkey IDs received since the previous poll.
    pub fn drain_fired_ids(&self) -> Vec<i32> {
        std::mem::take(&mut *self.window.state().borrow_mut())
    }

    /// Discard any queued hotkey IDs without processing them.
    pub fn clear_fired_ids(&self) {
        self.window.state().borrow_mut().clear();
    }
}
