//! Safe native Windows Unicode clipboard helpers with bounded reads and RAII cleanup.

#[cfg(windows)]
mod imp {
    use std::ptr;

    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{
        GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
    };
    use windows::Win32::System::Ole::CF_UNICODETEXT;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, HWND_MESSAGE, WINDOW_EX_STYLE, WINDOW_STYLE,
    };

    /// Static NUL-terminated UTF-16 class name for Win32's built-in `"STATIC"` window class.
    const STATIC_CLASS_UTF16: &[u16] = &[b'S' as u16, b'T' as u16, b'A' as u16, b'T' as u16, b'I' as u16, b'C' as u16, 0];

    /// RAII hidden message-only window (`HWND_MESSAGE`) used as a valid clipboard owner.
    ///
    /// Per Microsoft's `EmptyClipboard` documentation, calling `OpenClipboard(NULL)` followed by
    /// `EmptyClipboard()` sets the clipboard owner to `NULL`, which causes `SetClipboardData` to
    /// fail under RDP or certain clipboard-history managers.
    struct MessageWindowGuard(HWND);

    impl MessageWindowGuard {
        fn create() -> Option<Self> {
            // SAFETY: `STATIC_CLASS_UTF16` is a valid static NUL-terminated UTF-16 string naming
            // the built-in system class `"STATIC"`. `HWND_MESSAGE` creates a hidden message-only
            // window owned by the calling thread with no custom WndProc or user-data pointer.
            let hwnd = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    PCWSTR(STATIC_CLASS_UTF16.as_ptr()),
                    PCWSTR::null(),
                    WINDOW_STYLE(0),
                    0,
                    0,
                    0,
                    0,
                    Some(HWND_MESSAGE),
                    None,
                    None,
                    None,
                )
            }
            .ok()?;
            if hwnd.0.is_null() {
                None
            } else {
                Some(Self(hwnd))
            }
        }
    }

    impl Drop for MessageWindowGuard {
        fn drop(&mut self) {
            // SAFETY: `self.0` is an owned message-only window created on this same thread by
            // `MessageWindowGuard::create` and is destroyed only after `ClipboardGuard` closes.
            unsafe {
                let _ = DestroyWindow(self.0);
            }
        }
    }

    /// RAII clipboard lock that guarantees `CloseClipboard()` runs before the owner HWND is destroyed.
    struct ClipboardGuard {
        // Field declaration order defines drop order: close clipboard first, then destroy owner HWND.
        _open_token: ClipboardOpenToken,
        _owner: Option<MessageWindowGuard>,
    }

    struct ClipboardOpenToken;

    impl Drop for ClipboardOpenToken {
        fn drop(&mut self) {
            // SAFETY: Paired with a successful `OpenClipboard` in `ClipboardGuard::open`.
            unsafe {
                let _ = CloseClipboard();
            }
        }
    }

    impl ClipboardGuard {
        fn open() -> Option<Self> {
            let owner = MessageWindowGuard::create();
            let owner_hwnd = owner.as_ref().map(|g| g.0);
            // SAFETY: `owner_hwnd`, when `Some`, is a live message-only `HWND` owned by this thread
            // and kept alive until after `ClipboardOpenToken` drops and calls `CloseClipboard`.
            unsafe { OpenClipboard(owner_hwnd) }.ok().map(|()| Self {
                _open_token: ClipboardOpenToken,
                _owner: owner,
            })
        }
    }

    struct GlobalLockGuard {
        hglobal: HGLOBAL,
        ptr: *mut std::ffi::c_void,
    }

    impl GlobalLockGuard {
        fn lock(hglobal: HGLOBAL) -> Option<Self> {
            // SAFETY: `hglobal` is a valid global memory handle from clipboard or `GlobalAlloc`.
            let ptr = unsafe { GlobalLock(hglobal) };
            if ptr.is_null() {
                None
            } else {
                Some(Self { hglobal, ptr })
            }
        }
    }

    impl Drop for GlobalLockGuard {
        fn drop(&mut self) {
            // SAFETY: Balances the successful `GlobalLock` in `GlobalLockGuard::lock`.
            unsafe {
                let _ = GlobalUnlock(self.hglobal);
            }
        }
    }

    pub fn get_text() -> Option<String> {
        let _clipboard = ClipboardGuard::open()?;
        // SAFETY: Clipboard is open on the current thread.
        let handle = unsafe { GetClipboardData(CF_UNICODETEXT.0 as u32) }.ok()?;
        let hglobal = HGLOBAL(handle.0);

        // SAFETY: `hglobal` is owned by the clipboard while it remains open.
        let max_u16 = unsafe { GlobalSize(hglobal) } / std::mem::size_of::<u16>();
        if max_u16 == 0 {
            return Some(String::new());
        }

        let lock = GlobalLockGuard::lock(hglobal)?;
        let raw_bytes = lock.ptr.cast::<u8>();
        let ptr_u16 = lock.ptr.cast::<u16>();

        // Bound the NUL scan strictly by `GlobalSize` so a malformed non-terminated
        // clipboard block from another process can never read out of bounds.
        if ptr_u16.is_aligned() {
            // SAFETY: `ptr_u16` is non-null, 2-byte aligned, locked, and valid for `max_u16` u16s.
            let slice = unsafe { std::slice::from_raw_parts(ptr_u16, max_u16) };
            let len = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
            Some(String::from_utf16_lossy(&slice[..len]))
        } else {
            // SAFETY: `raw_bytes` is valid for `max_u16 * 2` bytes while `lock` is held.
            let bytes = unsafe { std::slice::from_raw_parts(raw_bytes, max_u16 * 2) };
            let mut units = Vec::new();
            for chunk in bytes.chunks_exact(2) {
                let u = u16::from_ne_bytes([chunk[0], chunk[1]]);
                if u == 0 {
                    break;
                }
                units.push(u);
            }
            Some(String::from_utf16_lossy(&units))
        }
    }

    pub fn try_set_text(text: &str) -> bool {
        let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let Some(byte_len) = wide.len().checked_mul(std::mem::size_of::<u16>()) else {
            return false;
        };

        let Some(_clipboard) = ClipboardGuard::open() else {
            return false;
        };
        // SAFETY: Clipboard is open on the current thread.
        if unsafe { EmptyClipboard() }.is_err() {
            return false;
        }
        // SAFETY: Allocates a moveable global memory object of `byte_len` bytes.
        let Ok(hglobal) = (unsafe { GlobalAlloc(GMEM_MOVEABLE, byte_len) }) else {
            return false;
        };

        let copied = {
            if let Some(lock) = GlobalLockGuard::lock(hglobal) {
                // SAFETY: `lock.ptr` points to `byte_len` writable bytes; `wide` has `wide.len()` u16s.
                unsafe {
                    ptr::copy_nonoverlapping(wide.as_ptr().cast::<u8>(), lock.ptr.cast::<u8>(), byte_len);
                }
                true
            } else {
                false
            }
        };

        if !copied {
            // SAFETY: `hglobal` was never transferred to the clipboard, so we must free it.
            unsafe {
                let _ = GlobalFree(Some(hglobal));
            }
            return false;
        }

        // SAFETY: `hglobal` is unlocked and contains a NUL-terminated UTF-16 string.
        // Ownership transfers to the system ONLY if `SetClipboardData` succeeds.
        if unsafe { SetClipboardData(CF_UNICODETEXT.0 as u32, Some(HANDLE(hglobal.0))) }.is_err() {
            // SAFETY: `SetClipboardData` failed, so the caller still owns `hglobal`.
            unsafe {
                let _ = GlobalFree(Some(hglobal));
            }
            return false;
        }

        true
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn get_text() -> Option<String> {
        None
    }

    pub fn try_set_text(_text: &str) -> bool {
        false
    }
}

/// Read UTF-16 text from the system clipboard (`CF_UNICODETEXT`).
pub fn get_text() -> Option<String> {
    imp::get_text()
}

/// Write UTF-16 text to the system clipboard (`CF_UNICODETEXT`), returning whether it succeeded.
///
/// Returns `false` if the clipboard cannot be opened (e.g. locked by another process), allocation
/// fails, or `SetClipboardData` rejects the handle.
pub fn try_set_text(text: &str) -> bool {
    imp::try_set_text(text)
}

/// Write UTF-16 text to the system clipboard (`CF_UNICODETEXT`), ignoring transient failures.
pub fn set_text(text: &str) {
    let _ = imp::try_set_text(text);
}
