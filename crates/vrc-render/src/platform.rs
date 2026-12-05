use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Clipboard, Platform, PlatformError, WindowAdapter};

thread_local! {
    static LAST_CREATED_WINDOW: RefCell<Option<Rc<MinimalSoftwareWindow>>> = const { RefCell::new(None) };
}

/// Unified single-process Slint `Platform` backed by `MinimalSoftwareWindow`.
///
/// Hosts both offscreen VR HUD windows and the desktop settings console window
/// through the same pure-CPU `SoftwareRenderer` with native Windows clipboard support.
pub struct VrcSlintPlatform {
    start_time: Instant,
}

impl VrcSlintPlatform {
    pub fn new() -> Self {
        Self {
            start_time: Instant::now(),
        }
    }

    /// Install the global Slint platform once per process.
    pub fn install() -> Result<(), PlatformError> {
        slint::platform::set_platform(Box::new(Self::new()))
            .map_err(|err| PlatformError::from(err.to_string()))
    }

    /// Take the most recently created `MinimalSoftwareWindow` from the current thread.
    pub fn take_last_window() -> Option<Rc<MinimalSoftwareWindow>> {
        LAST_CREATED_WINDOW.with(|slot| slot.borrow_mut().take())
    }
}

impl Default for VrcSlintPlatform {
    fn default() -> Self {
        Self::new()
    }
}

impl Platform for VrcSlintPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        LAST_CREATED_WINDOW.with(|slot| {
            *slot.borrow_mut() = Some(window.clone());
        });
        Ok(window)
    }

    fn duration_since_start(&self) -> Duration {
        self.start_time.elapsed()
    }

    fn set_clipboard_text(&self, text: &str, clipboard: Clipboard) {
        if clipboard != Clipboard::DefaultClipboard {
            return;
        }
        #[cfg(windows)]
        win32_clipboard::set_text(text);
    }

    fn clipboard_text(&self, clipboard: Clipboard) -> Option<String> {
        if clipboard != Clipboard::DefaultClipboard {
            return None;
        }
        #[cfg(windows)]
        {
            win32_clipboard::get_text()
        }
        #[cfg(not(windows))]
        {
            None
        }
    }
}

#[cfg(windows)]
mod win32_clipboard {
    use std::ptr;

    use windows::Win32::Foundation::{HANDLE, HGLOBAL};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    use windows::Win32::System::Ole::CF_UNICODETEXT;

    pub fn get_text() -> Option<String> {
        unsafe {
            if OpenClipboard(None).is_err() {
                return None;
            }
            let result = (|| -> Option<String> {
                let handle = GetClipboardData(CF_UNICODETEXT.0 as u32).ok()?;
                let hglobal = HGLOBAL(handle.0);
                let ptr_u16 = GlobalLock(hglobal) as *const u16;
                if ptr_u16.is_null() {
                    return None;
                }
                let mut len = 0usize;
                while *ptr_u16.add(len) != 0 {
                    len += 1;
                }
                let slice = std::slice::from_raw_parts(ptr_u16, len);
                let text = String::from_utf16_lossy(slice);
                let _ = GlobalUnlock(hglobal);
                Some(text)
            })();
            let _ = CloseClipboard();
            result
        }
    }

    pub fn set_text(text: &str) {
        let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let byte_len = wide.len() * std::mem::size_of::<u16>();
        unsafe {
            if OpenClipboard(None).is_err() {
                return;
            }
            if EmptyClipboard().is_ok() {
                if let Ok(hglobal) = GlobalAlloc(GMEM_MOVEABLE, byte_len) {
                    let dst = GlobalLock(hglobal) as *mut u16;
                    if !dst.is_null() {
                        ptr::copy_nonoverlapping(wide.as_ptr(), dst, wide.len());
                        let _ = GlobalUnlock(hglobal);
                        let _ = SetClipboardData(CF_UNICODETEXT.0 as u32, Some(HANDLE(hglobal.0)));
                    }
                }
            }
            let _ = CloseClipboard();
        }
    }
}
