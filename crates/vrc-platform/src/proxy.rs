//! Safe Windows Internet Settings registry proxy lookup.

#[cfg(windows)]
mod imp {
    use std::mem::size_of;

    use windows::core::PCWSTR;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, REG_DWORD,
        REG_EXPAND_SZ, REG_SZ, REG_VALUE_TYPE,
    };

    struct RegKeyGuard(HKEY);

    impl Drop for RegKeyGuard {
        fn drop(&mut self) {
            // SAFETY: `self.0` is an owned registry handle opened by `RegOpenKeyExW`.
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn read_windows_registry_proxy_raw() -> Option<String> {
        let subkey = to_wide(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings");
        let mut hkey = HKEY::default();
        // SAFETY: `subkey` is NUL-terminated UTF-16; `hkey` receives the opened handle.
        if unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey.as_ptr()),
                Some(0),
                KEY_READ,
                &mut hkey,
            )
        }
        .is_err()
        {
            return None;
        }
        let _key_guard = RegKeyGuard(hkey);

        let enable_name = to_wide("ProxyEnable");
        let mut val_type = REG_VALUE_TYPE::default();
        let mut enable_val: u32 = 0;
        let mut enable_len = size_of::<u32>() as u32;
        // SAFETY: `enable_val` provides `size_of::<u32>()` writable bytes matching `enable_len`.
        let enable_ok = unsafe {
            RegQueryValueExW(
                hkey,
                PCWSTR(enable_name.as_ptr()),
                None,
                Some(&mut val_type),
                Some((&mut enable_val as *mut u32).cast::<u8>()),
                Some(&mut enable_len),
            )
        }
        .is_ok();
        if !enable_ok || val_type != REG_DWORD || enable_val == 0 {
            return None;
        }

        let server_name = to_wide("ProxyServer");
        let mut buf_len: u32 = 0;
        // SAFETY: Passing `None` as data buffer queries only the required byte length.
        let size_ok = unsafe {
            RegQueryValueExW(
                hkey,
                PCWSTR(server_name.as_ptr()),
                None,
                Some(&mut val_type),
                None,
                Some(&mut buf_len),
            )
        }
        .is_ok();
        if !size_ok || (val_type != REG_SZ && val_type != REG_EXPAND_SZ) || buf_len < 2 {
            return None;
        }

        let mut buf = vec![0u16; (buf_len as usize).div_ceil(2)];
        let mut actual_len = (buf.len() * size_of::<u16>()) as u32;
        // SAFETY: `buf` provides `actual_len` writable bytes.
        let read_ok = unsafe {
            RegQueryValueExW(
                hkey,
                PCWSTR(server_name.as_ptr()),
                None,
                Some(&mut val_type),
                Some(buf.as_mut_ptr().cast::<u8>()),
                Some(&mut actual_len),
            )
        }
        .is_ok();
        if !read_ok {
            return None;
        }

        let written_u16 = ((actual_len as usize) / 2).min(buf.len());
        let slice = &buf[..written_u16];
        let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
        Some(String::from_utf16_lossy(&slice[..end]))
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn read_windows_registry_proxy_raw() -> Option<String> {
        None
    }
}

/// Read the raw `ProxyServer` value from Windows `HKCU\...\Internet Settings` if `ProxyEnable != 0`.
pub fn read_windows_registry_proxy_raw() -> Option<String> {
    imp::read_windows_registry_proxy_raw()
}
