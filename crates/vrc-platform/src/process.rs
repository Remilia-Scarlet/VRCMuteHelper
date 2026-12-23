//! Safe Windows process inspection helpers (Toolhelp32 & process exit status).

#[cfg(windows)]
mod imp {
    use std::mem::size_of;

    use windows::Win32::Foundation::{CloseHandle, HANDLE, STILL_ACTIVE};
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    struct HandleGuard(HANDLE);

    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: `self.0` is an owned Win32 kernel handle opened in this module.
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    pub fn find_process_ids_by_name(exe_name: &str) -> Vec<u32> {
        let target = exe_name.trim();
        if target.is_empty() {
            return Vec::new();
        }

        // SAFETY: `TH32CS_SNAPPROCESS` with pid 0 takes a read-only process snapshot handle.
        let Ok(snapshot) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
            return Vec::new();
        };
        let _guard = HandleGuard(snapshot);

        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };

        // SAFETY: `snapshot` is a valid Toolhelp32 handle and `entry.dwSize` is initialized.
        if unsafe { Process32FirstW(snapshot, &mut entry) }.is_err() {
            return Vec::new();
        }

        let mut pids = Vec::new();
        loop {
            let len = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
            if name.eq_ignore_ascii_case(target)
                && is_process_entry_live(entry.th32ProcessID, entry.cntThreads)
            {
                pids.push(entry.th32ProcessID);
            }
            // SAFETY: `snapshot` and `entry` remain valid throughout enumeration.
            if unsafe { Process32NextW(snapshot, &mut entry) }.is_err() {
                break;
            }
        }
        pids
    }

    pub fn find_process_id_by_name(exe_name: &str) -> Option<u32> {
        find_process_ids_by_name(exe_name).into_iter().next()
    }

    /// Filter out zombie processes whose handles are still held by third-party tools after exit.
    /// When `OpenProcess` succeeds, require `STILL_ACTIVE`; if access is denied (e.g. elevated
    /// process), fall back to checking that the snapshot reports at least one live thread.
    fn is_process_entry_live(pid: u32, thread_count: u32) -> bool {
        // SAFETY: `OpenProcess` with `PROCESS_QUERY_LIMITED_INFORMATION` returns an owned handle.
        match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
            Ok(handle) => {
                let _guard = HandleGuard(handle);
                let mut exit_code: u32 = 0;
                // SAFETY: `handle` is valid and `exit_code` is writable.
                let ok = unsafe { GetExitCodeProcess(handle, &mut exit_code) }.is_ok();
                ok && exit_code == STILL_ACTIVE.0 as u32
            }
            Err(_) => thread_count > 0,
        }
    }

    pub fn is_process_alive(pid: u32) -> bool {
        // SAFETY: `OpenProcess` with `PROCESS_QUERY_LIMITED_INFORMATION` returns an owned handle.
        let Ok(handle) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) })
        else {
            return false;
        };
        let _guard = HandleGuard(handle);

        let mut exit_code: u32 = 0;
        // SAFETY: `handle` is valid and `exit_code` is writable.
        let ok = unsafe { GetExitCodeProcess(handle, &mut exit_code) }.is_ok();
        ok && exit_code == STILL_ACTIVE.0 as u32
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn find_process_ids_by_name(_exe_name: &str) -> Vec<u32> {
        Vec::new()
    }

    pub fn find_process_id_by_name(_exe_name: &str) -> Option<u32> {
        None
    }

    pub fn is_process_alive(_pid: u32) -> bool {
        false
    }
}

/// Find all live (non-zombie) running process PIDs matching `exe_name` (case-insensitive).
pub fn find_process_ids_by_name(exe_name: &str) -> Vec<u32> {
    imp::find_process_ids_by_name(exe_name)
}

/// Find the first live (non-zombie) running process PID matching `exe_name` (case-insensitive, e.g. `"VRChat.exe"`).
pub fn find_process_id_by_name(exe_name: &str) -> Option<u32> {
    imp::find_process_id_by_name(exe_name)
}

/// Returns `true` if any running process matches `exe_name` (case-insensitive).
pub fn is_process_running(exe_name: &str) -> bool {
    find_process_id_by_name(exe_name).is_some()
}

/// Returns `true` if the given PID is still alive (`STILL_ACTIVE`).
pub fn is_process_alive(pid: u32) -> bool {
    imp::is_process_alive(pid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_precheck_detects_running_and_missing_processes() {
        assert!(!is_process_running(
            "__vrcmutehelper_nonexistent_vrserver__.exe"
        ));
        #[cfg(windows)]
        {
            if let Ok(exe) = std::env::current_exe() {
                if let Some(name) = exe.file_name().and_then(|n| n.to_str()) {
                    assert!(
                        is_process_running(name),
                        "expected process snapshot to find running test binary {name}"
                    );
                }
            }
            assert!(is_process_alive(std::process::id()));
        }
    }
}
