//! Safe Windows process inspection helpers (Toolhelp32 & process exit status).

#[cfg(windows)]
mod imp {
    use std::io;
    use std::mem::size_of;

    use windows::Win32::Foundation::{CloseHandle, HANDLE, STILL_ACTIVE};
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_QUOTA,
        PROCESS_TERMINATE,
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

    /// RAII wrapper around a Win32 Job Object configured with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
    pub struct ChildJobGuard {
        handle: HANDLE,
    }

    // SAFETY: Win32 kernel job object handles are thread-safe kernel objects that can be shared
    // or moved across threads; all operations on `handle` are OS syscalls with no unsynchronized
    // Rust interior mutability, and `CloseHandle` runs exclusively in `Drop`.
    unsafe impl Send for ChildJobGuard {}
    // SAFETY: See `Send` impl above; `AssignProcessToJobObject` is thread-safe in the Win32 kernel.
    unsafe impl Sync for ChildJobGuard {}

    impl ChildJobGuard {
        pub fn new() -> io::Result<Self> {
            // SAFETY: Creating an anonymous Job Object with default security attributes (`None`,
            // `None`) returns an owned kernel handle or a Win32 error; no borrowed pointers exist.
            let handle = unsafe { CreateJobObjectW(None, None) }
                .map_err(|e| io::Error::other(format!("CreateJobObjectW failed: {e}")))?;
            let guard = Self { handle };

            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

            // SAFETY: `guard.handle` is a valid owned Job Object handle, `info` is properly
            // initialized and aligned for `JOBOBJECT_EXTENDED_LIMIT_INFORMATION`, and the byte
            // length matches `size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>()`. On error,
            // `guard` is dropped and closes `handle` automatically.
            unsafe {
                SetInformationJobObject(
                    guard.handle,
                    JobObjectExtendedLimitInformation,
                    (&raw const info).cast(),
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            }
            .map_err(|e| io::Error::other(format!("SetInformationJobObject failed: {e}")))?;

            Ok(guard)
        }

        pub fn assign_pid(&self, pid: u32) -> io::Result<()> {
            if pid == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "cannot assign PID 0 to child job object",
                ));
            }
            // SAFETY: `OpenProcess` with `PROCESS_SET_QUOTA | PROCESS_TERMINATE` (required by
            // `AssignProcessToJobObject`) returns an owned process handle wrapped immediately in
            // `HandleGuard` so it is closed on every exit path.
            let proc_handle =
                unsafe { OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, false, pid) }
                    .map_err(|e| io::Error::other(format!("OpenProcess({pid}) failed: {e}")))?;
            let _proc_guard = HandleGuard(proc_handle);

            // SAFETY: Both `self.handle` (owned Job Object) and `proc_handle` (owned process
            // handle with required access rights) are valid for the duration of this call.
            unsafe { AssignProcessToJobObject(self.handle, proc_handle) }.map_err(|e| {
                io::Error::other(format!("AssignProcessToJobObject({pid}) failed: {e}"))
            })
        }
    }

    impl Drop for ChildJobGuard {
        fn drop(&mut self) {
            if !self.handle.is_invalid() {
                // SAFETY: `self.handle` is uniquely owned by this `ChildJobGuard` and closed
                // exactly once in `Drop`, which also terminates all assigned child processes due
                // to `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
                unsafe {
                    let _ = CloseHandle(self.handle);
                }
            }
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use std::io;

    pub fn find_process_ids_by_name(_exe_name: &str) -> Vec<u32> {
        Vec::new()
    }

    pub fn find_process_id_by_name(_exe_name: &str) -> Option<u32> {
        None
    }

    pub fn is_process_alive(_pid: u32) -> bool {
        false
    }

    pub struct ChildJobGuard;

    impl ChildJobGuard {
        pub fn new() -> io::Result<Self> {
            Ok(Self)
        }

        pub fn assign_pid(&self, _pid: u32) -> io::Result<()> {
            Ok(())
        }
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

/// RAII handle to an OS child-process lifetime group.
///
/// On Windows this wraps a Job Object configured with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, so
/// every assigned child process is terminated automatically by the kernel when the guard is
/// dropped or if the parent process crashes/is force-killed.
pub struct ChildJobGuard(imp::ChildJobGuard);

impl ChildJobGuard {
    /// Create a new child-process lifetime guard.
    pub fn new() -> std::io::Result<Self> {
        imp::ChildJobGuard::new().map(Self)
    }

    /// Assign an existing child process (by PID) to this guard so it is terminated when the guard
    /// is dropped or the parent process exits unexpectedly.
    pub fn assign_pid(&self, pid: u32) -> std::io::Result<()> {
        self.0.assign_pid(pid)
    }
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

    #[test]
    fn child_job_guard_creates_and_rejects_pid_zero() {
        let guard = ChildJobGuard::new().expect("create job guard");
        #[cfg(windows)]
        {
            let err = guard.assign_pid(0).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        }
        drop(guard);
    }
}
