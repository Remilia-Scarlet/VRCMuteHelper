//! Detached PowerShell helper that waits for process exit, replaces files, and relaunches `VRCMuteHelper.exe`.

use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{anyhow, Context, Result};
use tracing::info;

use super::PreparedPayload;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub(super) fn extract_zip_archive(zip_path: &Path, dest_dir: &Path) -> Result<()> {
    let ps_cmd = format!(
        "Expand-Archive -LiteralPath {} -DestinationPath {} -Force",
        ps_single_quote(&zip_path.to_string_lossy()),
        ps_single_quote(&dest_dir.to_string_lossy()),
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
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let output = cmd.output().context("调用 PowerShell 解压更新包失败")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(anyhow!(
            "解压更新包失败 (exit {:?}): {}",
            output.status.code(),
            stderr
        ));
    }
    Ok(())
}

pub(super) fn spawn_apply_script(
    payload: &PreparedPayload,
    temp_root: Option<&Path>,
) -> Result<()> {
    let current_exe = std::env::current_exe().context("无法获取当前程序路径")?;
    let app_dir = current_exe
        .parent()
        .ok_or_else(|| anyhow!("无法获取当前程序所在目录"))?
        .to_path_buf();

    let script_dir = std::env::temp_dir().join("VRCMuteHelper-update");
    std::fs::create_dir_all(&script_dir).context("创建更新脚本目录失败")?;
    let script_path = script_dir.join("apply_update.ps1");

    let script_content = build_apply_script(
        std::process::id(),
        &current_exe,
        &app_dir,
        payload,
        temp_root,
    );

    // Write UTF-8 with BOM so Windows PowerShell 5.1 handles Chinese/Unicode paths properly.
    let mut bytes = Vec::with_capacity(3 + script_content.len());
    bytes.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
    bytes.extend_from_slice(script_content.as_bytes());
    std::fs::write(&script_path, bytes).context("写入更新脚本失败")?;

    let mut cmd = Command::new("powershell.exe");
    cmd.args([
        "-NoProfile",
        "-ExecutionPolicy",
        "Bypass",
        "-WindowStyle",
        "Hidden",
        "-File",
    ])
    .arg(&script_path)
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());

    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    cmd.spawn().context("启动更新替换脚本失败")?;
    info!(
        target = %current_exe.display(),
        script = %script_path.display(),
        "Spawned self-update helper script; exiting current process"
    );
    Ok(())
}

/// Quote a literal string safely for Windows PowerShell 5.1 and PowerShell 7+.
///
/// PowerShell 5.1 treats Unicode curly single quotes (`‘’‚‛`) as string delimiters just like
/// ASCII `'`, so we escape ASCII `'` via `''` and splice any curly quote via `[char]0x201x`.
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
    if parts.len() == 1 {
        parts.pop().unwrap()
    } else {
        format!("({})", parts.join(" + "))
    }
}

fn build_apply_script(
    target_pid: u32,
    current_exe: &Path,
    app_dir: &Path,
    payload: &PreparedPayload,
    temp_root: Option<&Path>,
) -> String {
    let exe_q = ps_single_quote(&current_exe.to_string_lossy());
    let app_dir_q = ps_single_quote(&app_dir.to_string_lossy());
    let temp_cleanup = match temp_root {
        Some(dir) => format!(
            "Remove-Item -LiteralPath {} -Recurse -Force -ErrorAction SilentlyContinue",
            ps_single_quote(&dir.to_string_lossy())
        ),
        None => String::new(),
    };

    let copy_body = match payload {
        PreparedPayload::Directory(src_dir) => {
            let src_q = ps_single_quote(&src_dir.to_string_lossy());
            format!(
                r#"        $srcDir = {src_q}
        # Resolve the canonical long path from the filesystem so DOS 8.3 short %TEMP% paths
        # always match the `FullName` returned by `Get-ChildItem`, and use .NET literal file
        # APIs so brackets like `[VR]` in install paths are never interpreted as wildcards.
        $resolvedSrc = (Get-Item -LiteralPath $srcDir).FullName.TrimEnd('\', '/') + '\'
        Get-ChildItem -LiteralPath $resolvedSrc -Recurse -File -Force | ForEach-Object {{
            $rel = $_.FullName.Substring($resolvedSrc.Length)
            $dest = [System.IO.Path]::Combine($appDir, $rel)
            $destParent = [System.IO.Path]::GetDirectoryName($dest)
            if ($destParent) {{
                [System.IO.Directory]::CreateDirectory($destParent) | Out-Null
            }}
            [System.IO.File]::Copy($_.FullName, $dest, $true)
        }}"#
            )
        }
        PreparedPayload::SingleExe(src_exe) => {
            let src_q = ps_single_quote(&src_exe.to_string_lossy());
            format!(r#"        [System.IO.File]::Copy({src_q}, $currentExe, $true)"#)
        }
    };

    format!(
        r#"$ErrorActionPreference = 'Stop'
$targetPid = {target_pid}
$currentExe = {exe_q}
$appDir = {app_dir_q}

# Wait for the running VRCMuteHelper process to exit and release file locks
for ($i = 0; $i -lt 100; $i++) {{
    if (-not (Get-Process -Id $targetPid -ErrorAction SilentlyContinue)) {{
        break
    }}
    Start-Sleep -Milliseconds 200
}}
Start-Sleep -Milliseconds 350

# Overwrite files with retries in case Windows/AV briefly holds the binary lock
$copied = $false
for ($attempt = 0; $attempt -lt 15; $attempt++) {{
    try {{
{copy_body}
        $copied = $true
        break
    }} catch {{
        Start-Sleep -Milliseconds 400
    }}
}}

if ($copied) {{
    Start-Process -FilePath $currentExe -WorkingDirectory $appDir
    {temp_cleanup}
}}
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ps_single_quote_escapes_apostrophes() {
        assert_eq!(
            ps_single_quote("C:\\Users\\O'Brien\\app"),
            "'C:\\Users\\O''Brien\\app'"
        );
        assert_eq!(
            ps_single_quote("C:\\Users\\O\u{2019}Brien\\app"),
            "('C:\\Users\\O' + [char]0x2019 + 'Brien\\app')"
        );
    }

    /// Bug #11: Directory self-update script must not break on Windows 8.3 short `%TEMP%`
    /// paths (`Substring($srcPrefix.Length)` mismatch) or bracketed install paths (`[VR]`)
    /// treated as PowerShell wildcards by `-Path`.
    #[test]
    fn directory_apply_script_avoids_short_path_substring_and_wildcard_new_item() {
        let script = build_apply_script(
            4242,
            Path::new(r"D:\Apps\[VR]\VRCMuteHelper\VRCMuteHelper.exe"),
            Path::new(r"D:\Apps\[VR]\VRCMuteHelper"),
            &PreparedPayload::Directory(
                Path::new(r"C:\Users\ADMINI~1\AppData\Local\Temp\VRCMuteHelper-update\v1.0.3\pkg")
                    .to_path_buf(),
            ),
            None,
        );

        assert!(
            !script.contains("Substring($srcPrefix.Length)"),
            "script must not slice relative paths via raw `$srcPrefix.Length` which breaks when %TEMP% uses 8.3 short names:\n{script}"
        );
        assert!(
            !script.contains("New-Item -ItemType Directory -Path $destParent"),
            "script must not pass `$destParent` to wildcard `-Path` which fails on `[` `]` directory names:\n{script}"
        );
    }
}
