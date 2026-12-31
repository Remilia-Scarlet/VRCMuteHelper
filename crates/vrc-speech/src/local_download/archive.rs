//! Archive extraction (`zip` via PowerShell, `.tar.bz2` via `tar`) and atomic staging/install
//! helpers for managed local inference runtimes and ONNX ASR models.
//!
//! All temporary staging directories and sibling `.tmp` files carry a process-unique monotonic
//! suffix so concurrent or leftover filesystem artifacts never collide.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// RAII guard that removes its dedicated temporary extraction directory on drop.
pub(super) struct TempDirGuard(PathBuf);

impl TempDirGuard {
    /// Create a clean extraction directory at `path` and own its cleanup on drop.
    pub(super) fn recreate(path: PathBuf) -> Result<Self, String> {
        if path.exists() {
            std::fs::remove_dir_all(&path)
                .map_err(|e| format!("清理旧临时解压目录失败: {e}"))?;
        }
        std::fs::create_dir_all(&path).map_err(|e| format!("创建临时解压目录失败: {e}"))?;
        Ok(Self(path))
    }

    pub(super) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if self.0.exists() {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

/// Build a unique sibling temporary extraction directory by appending
/// `.extract-tmp-<pid>-<seq>` to the full directory name so dotted version segments (e.g.
/// `1.7b-int8`) are never truncated and concurrent invocations never share a path.
pub(super) fn unique_extract_staging_dir(dest_dir: &Path) -> PathBuf {
    let seq = NEXT_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut name = dest_dir
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(format!(".extract-tmp-{}-{seq}", std::process::id()));
    dest_dir.with_file_name(name)
}

/// Copy `src` to a unique sibling `<filename>.tmp-<pid>-<seq>` and atomically move it onto `dst`
/// so readers never observe a half-written executable (e.g. `is_*_runtime_installed()` checks).
pub(super) fn copy_file_via_tmp(src: &Path, dst: &Path) -> Result<(), String> {
    let seq = NEXT_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut tmp_name = dst
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    tmp_name.push(format!(".tmp-{}-{seq}", std::process::id()));
    let tmp_path = dst.with_file_name(tmp_name);

    if let Err(err) = std::fs::copy(src, &tmp_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("写入临时文件 {} 失败: {err}", tmp_path.display()));
    }
    if let Err(err) = std::fs::rename(&tmp_path, dst) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("替换目标文件 {} 失败: {err}", dst.display()));
    }
    Ok(())
}

/// Atomically move (or recursively copy as cross-volume/AV-lock fallback) `src_dir` into
/// `dest_dir`, replacing any previous installation.
pub(super) fn install_dir_atomic(src_dir: &Path, dest_dir: &Path) -> Result<(), String> {
    if dest_dir.exists() {
        std::fs::remove_dir_all(dest_dir).map_err(|e| format!("清理旧模型目录失败: {e}"))?;
    }
    if let Some(parent) = dest_dir.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建模型目录失败: {e}"))?;
    }
    if std::fs::rename(src_dir, dest_dir).is_err() {
        copy_dir_recursive(src_dir, dest_dir)?;
        let _ = std::fs::remove_dir_all(src_dir);
    }
    Ok(())
}

/// Extract `llama-server.exe` and companion `.dll` files from a downloaded `llama.cpp` zip archive.
pub(super) fn extract_llama_runtime_zip(zip_path: &Path, dest_dir: &Path) -> Result<(), String> {
    let staging = TempDirGuard::recreate(unique_extract_staging_dir(dest_dir))?;

    let ps_cmd = format!(
        "Expand-Archive -LiteralPath {} -DestinationPath {} -Force",
        ps_single_quote(&zip_path.to_string_lossy()),
        ps_single_quote(&staging.path().to_string_lossy()),
    );

    let mut cmd = Command::new("powershell.exe");
    cmd.args([
        "-NoProfile",
        "-ExecutionPolicy",
        "Bypass",
        "-Command",
        &ps_cmd,
    ])
    .stdin(Stdio::null());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let output = cmd
        .output()
        .map_err(|e| format!("调用 PowerShell 解压运行时失败: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(format!("解压 llama.cpp 压缩包失败: {stderr}"));
    }

    let exe_name = if cfg!(windows) {
        "llama-server.exe"
    } else {
        "llama-server"
    };
    let found_dir = find_dir_containing_file(staging.path(), exe_name)
        .ok_or_else(|| format!("压缩包内未找到 {exe_name}"))?;

    std::fs::create_dir_all(dest_dir).map_err(|e| format!("创建运行时目录失败: {e}"))?;

    // Copy all companion DLLs first and install the executable last via tmp+rename so a partial
    // failure never leaves an executable that fools `is_llama_runtime_installed()`.
    let mut dlls: Vec<(String, PathBuf)> = Vec::new();
    let mut exe_src: Option<PathBuf> = None;
    let entries = std::fs::read_dir(&found_dir).map_err(|e| format!("读取解压目录失败: {e}"))?;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if lower == exe_name {
            exe_src = Some(path);
        } else if lower.ends_with(".dll") {
            dlls.push((name.to_string(), path));
        }
    }

    for (name, path) in dlls {
        let target = dest_dir.join(&name);
        std::fs::copy(&path, &target).map_err(|err| format!("安装运行时文件 {name} 失败: {err}"))?;
    }

    let exe_src = exe_src.ok_or_else(|| format!("压缩包内未找到 {exe_name}"))?;
    copy_file_via_tmp(&exe_src, &dest_dir.join(exe_name))
        .map_err(|err| format!("安装运行时文件 {exe_name} 失败: {err}"))?;

    Ok(())
}

/// Run the system `tar` binary (`bsdtar` built into Windows 10/11) to extract a `.tar.bz2` archive
/// into `staging_dir` (caller owns creating and cleaning up `staging_dir`).
fn run_tar_extract_bz2(archive_path: &Path, staging_dir: &Path) -> Result<(), String> {
    let mut cmd = Command::new("tar");
    cmd.arg("-xjf")
        .arg(archive_path)
        .arg("-C")
        .arg(staging_dir)
        .stdin(Stdio::null());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let output = cmd
        .output()
        .map_err(|e| format!("调用系统 tar 解压压缩包失败: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(format!("解压 tar.bz2 压缩包失败: {stderr}"));
    }
    Ok(())
}

/// Extract `sherpa-onnx-offline-websocket-server.exe` and all companion `.dll` libraries from
/// a downloaded `sherpa-onnx` `.tar.bz2` archive into `dest_dir`.
pub(super) fn extract_sherpa_runtime_tar_bz2(
    archive_path: &Path,
    dest_dir: &Path,
) -> Result<(), String> {
    let staging = TempDirGuard::recreate(unique_extract_staging_dir(dest_dir))?;
    run_tar_extract_bz2(archive_path, staging.path())?;

    let exe_name = if cfg!(windows) {
        "sherpa-onnx-offline-websocket-server.exe"
    } else {
        "sherpa-onnx-offline-websocket-server"
    };
    let found_dir = find_dir_containing_file(staging.path(), exe_name)
        .ok_or_else(|| format!("压缩包内未找到 {exe_name}"))?;

    std::fs::create_dir_all(dest_dir).map_err(|err| format!("创建语音引擎目录失败: {err}"))?;

    // Collect and install every companion DLL anywhere in the extracted tree (bin/ or lib/)
    // before installing the executable, so a partial failure never fools `is_sherpa_runtime_installed()`.
    let mut stack = vec![staging.path().to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.is_file() {
                if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                    if name.to_ascii_lowercase().ends_with(".dll") {
                        let target = dest_dir.join(name);
                        std::fs::copy(&p, &target)
                            .map_err(|err| format!("安装语音引擎依赖 {name} 失败: {err}"))?;
                    }
                }
            }
        }
    }

    // Install the server executable last via sibling tmp + rename.
    let src_exe = found_dir.join(exe_name);
    copy_file_via_tmp(&src_exe, &dest_dir.join(exe_name))
        .map_err(|err| format!("安装 {exe_name} 失败: {err}"))?;

    Ok(())
}

/// Extract an ONNX ASR model `.tar.bz2` archive and install the directory containing `marker_file`
/// into `dest_dir`.
pub(super) fn extract_asr_model_tar_bz2(
    archive_path: &Path,
    dest_dir: &Path,
    marker_file: &str,
) -> Result<(), String> {
    let staging = TempDirGuard::recreate(unique_extract_staging_dir(dest_dir))?;
    run_tar_extract_bz2(archive_path, staging.path())?;

    let found_dir = find_dir_containing_file(staging.path(), marker_file)
        .ok_or_else(|| format!("模型压缩包内未找到预期文件 {marker_file}"))?;

    install_dir_atomic(&found_dir, dest_dir)?;
    Ok(())
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dst).map_err(|e| format!("创建目录失败: {e}"))?;
    for entry in std::fs::read_dir(src)
        .map_err(|e| format!("读取解压目录失败: {e}"))?
        .flatten()
    {
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if from.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else if from.is_file() {
            std::fs::copy(&from, &to).map_err(|e| format!("复制模型文件失败: {e}"))?;
        }
    }
    Ok(())
}

fn find_dir_containing_file(root: &Path, filename: &str) -> Option<PathBuf> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file() {
                if p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.eq_ignore_ascii_case(filename))
                {
                    return Some(dir);
                }
            } else if p.is_dir() {
                stack.push(p);
            }
        }
    }
    None
}

/// Quote a literal string safely for Windows PowerShell 5.1 and PowerShell 7+, including
/// Unicode curly single quotes that PowerShell 5.1 treats as string delimiters.
fn ps_single_quote(s: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut cur = String::new();
    for ch in s.chars() {
        match ch {
            '\'' => cur.push_str("''"),
            '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => {
                if !cur.is_empty() {
                    parts.push(format!("'{cur}'"));
                    cur.clear();
                }
                parts.push(format!("[char]0x{:04X}", ch as u32));
            }
            _ => cur.push(ch),
        }
    }
    if !cur.is_empty() || parts.is_empty() {
        parts.push(format!("'{cur}'"));
    }
    parts.join("+")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unique_extract_staging_dir_preserves_dotted_names_and_is_distinct() {
        let dotted = PathBuf::from("D:\\local-models\\models\\sherpa-qwen3-asr-1.7b-int8");
        let a = unique_extract_staging_dir(&dotted);
        let b = unique_extract_staging_dir(&dotted);
        assert_ne!(a, b);
        assert_eq!(a.parent(), dotted.parent());
        assert!(a
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("sherpa-qwen3-asr-1.7b-int8.extract-tmp-"));

        let plain = PathBuf::from("D:\\local-models\\runtimes\\llama-server");
        let p = unique_extract_staging_dir(&plain);
        assert!(p
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("llama-server.extract-tmp-"));
    }

    #[test]
    fn copy_file_via_tmp_installs_and_replaces_without_leaving_tmp() {
        let root = std::env::temp_dir().join(format!(
            "vrc-copy-via-tmp-{}-{}",
            std::process::id(),
            NEXT_TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let src_v1 = root.join("src-v1.exe");
        let src_v2 = root.join("src-v2.exe");
        let dst = root.join("llama-server.exe");

        std::fs::write(&src_v1, b"MZ-v1").unwrap();
        std::fs::write(&src_v2, b"MZ-v2-updated").unwrap();

        copy_file_via_tmp(&src_v1, &dst).unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), b"MZ-v1");

        copy_file_via_tmp(&src_v2, &dst).unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), b"MZ-v2-updated");

        let leftover_tmps: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftover_tmps.is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn temp_dir_guard_recreates_and_cleans_up_on_drop() {
        let path = std::env::temp_dir().join(format!(
            "vrc-temp-dir-guard-{}-{}",
            std::process::id(),
            NEXT_TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(path.join("stale")).unwrap();
        std::fs::write(path.join("stale").join("old.bin"), b"old").unwrap();

        {
            let guard = TempDirGuard::recreate(path.clone()).unwrap();
            assert!(guard.path().is_dir());
            assert!(!guard.path().join("stale").exists());
            std::fs::create_dir_all(guard.path().join("nested")).unwrap();
            std::fs::write(guard.path().join("nested").join("new.bin"), b"new").unwrap();
        }
        assert!(!path.exists());

        // Dropping after manual removal must be a safe no-op.
        let guard = TempDirGuard::recreate(path.clone()).unwrap();
        std::fs::remove_dir_all(&path).unwrap();
        drop(guard);
        assert!(!path.exists());
    }
}
