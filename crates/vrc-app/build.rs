use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=VRCMUTEHELPER_VERSION");
    println!("cargo:rerun-if-changed=app.rc");
    println!("cargo:rerun-if-changed=../../assets/icon/app.ico");

    let version = std::env::var("VRCMUTEHELPER_VERSION")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());

    let normalized = version
        .trim()
        .trim_start_matches(['v', 'V'])
        .to_string();

    println!("cargo:rustc-env=APP_VERSION={normalized}");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_windows_icon();
    }
}

fn embed_windows_icon() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let rc_file = manifest_dir.join("app.rc");
    let ico_file = manifest_dir.join("../../assets/icon/app.ico");
    if !rc_file.is_file() || !ico_file.is_file() {
        return;
    }

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let res_file = out_dir.join("app.res");

    let Some(rc_exe) = find_rc_exe() else {
        println!("cargo:warning=Could not find Windows Resource Compiler (rc.exe); exe icon not embedded");
        return;
    };

    let status = Command::new(&rc_exe)
        .args(["/nologo", "/fo"])
        .arg(&res_file)
        .arg(&rc_file)
        .current_dir(&manifest_dir)
        .status();

    match status {
        Ok(s) if s.success() && res_file.is_file() => {
            println!(
                "cargo:rustc-link-arg-bin=VRCMuteHelper={}",
                res_file.display()
            );
        }
        Ok(s) => {
            println!(
                "cargo:warning=rc.exe failed with status {} while compiling app.rc",
                s
            );
        }
        Err(err) => {
            println!("cargo:warning=Failed to execute rc.exe: {err}");
        }
    }
}

fn find_rc_exe() -> Option<PathBuf> {
    if Command::new("rc.exe")
        .arg("/?")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok()
    {
        return Some(PathBuf::from("rc.exe"));
    }

    let kits_bin = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    if let Ok(entries) = std::fs::read_dir(kits_bin) {
        let mut versions: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        versions.sort();
        versions.reverse();
        for ver_dir in versions {
            for arch in ["x64", "x86"] {
                let candidate = ver_dir.join(arch).join("rc.exe");
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}
