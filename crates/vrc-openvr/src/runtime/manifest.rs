//! Runtime `.vrmanifest` generation, SteamVR application identification, and auto-launch sync.

use super::SteamVrRuntime;
use crate::{OpenVrError, OVERLAY_APP_KEY};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use tracing::{debug, info, warn};
use vrc_platform::openvr::OpenVrApi;

/// Returns `true` when the process is being executed via `cargo run` (or `cargo test`),
/// determined from Cargo's runtime environment variables.
fn is_cargo_run() -> bool {
    is_cargo_run_env(
        std::env::var_os("CARGO").as_deref(),
        std::env::var_os("CARGO_MANIFEST_DIR").as_deref(),
    )
}

fn is_cargo_run_env(cargo: Option<&OsStr>, manifest_dir: Option<&OsStr>) -> bool {
    cargo.is_some_and(|v| !v.is_empty()) && manifest_dir.is_some_and(|v| !v.is_empty())
}

pub(super) fn register(api: &OpenVrApi, assets_openvr_dir: &Path) -> Result<(), OpenVrError> {
    // 1. Resolve actions.json first so the dynamic .vrmanifest can reference its exact path.
    let actions_path = assets_openvr_dir.join("actions.json");
    let abs_actions = std::fs::canonicalize(&actions_path).map_err(|e| {
        OpenVrError::Input(format!(
            "missing actions manifest at {}: {e}",
            actions_path.display()
        ))
    })?;
    let clean_actions = strip_verbatim_prefix(&abs_actions);

    // 2. Write & register a dynamic .vrmanifest pointing to the actual running VRCMuteHelper.exe
    // with `is_dashboard_overlay: true` so it appears in SteamVR's Startup Overlay Apps list.
    // Skip this when launched via `cargo run` so dev runs do not overwrite an installed release
    // build's SteamVR auto-launch binary path.
    if is_cargo_run() {
        info!(
            "Launched via cargo run; skipping SteamVR .vrmanifest write and registration to preserve existing auto-launch path"
        );
    } else {
        let manifest_to_register = write_runtime_vrmanifest(&clean_actions)
            .unwrap_or_else(|| assets_openvr_dir.join("vrcmutehelper.vrmanifest"));
        if let Ok(abs) = std::fs::canonicalize(&manifest_to_register) {
            let clean_manifest = strip_verbatim_prefix(&abs);
            let rc = api
                .add_application_manifest(&clean_manifest, false)
                .map_err(OpenVrError::InitFailed)?;
            if rc != 0 {
                warn!(rc, path = %clean_manifest, "AddApplicationManifest returned non-zero");
            } else {
                info!(path = %clean_manifest, "Registered SteamVR .vrmanifest");
            }
        }
    }
    {
        let pid = std::process::id();
        let rc = api
            .identify_application(pid, OVERLAY_APP_KEY)
            .map_err(OpenVrError::InitFailed)?;
        if rc != 0 {
            warn!(
                rc,
                pid,
                app_key = OVERLAY_APP_KEY,
                "IdentifyApplication returned non-zero"
            );
        } else {
            info!(
                pid,
                app_key = OVERLAY_APP_KEY,
                "Identified process to SteamVR"
            );
        }
    }

    // 3. Load actions.json manifest
    let rc = api
        .set_action_manifest_path(&clean_actions)
        .map_err(OpenVrError::Input)?;
    if rc != 0 {
        return Err(OpenVrError::Input(format!(
            "SetActionManifestPath failed with EVRInputError({rc})"
        )));
    }
    debug!(actions_path = %abs_actions.display(), "Loaded SteamVR action manifest");
    Ok(())
}

impl SteamVrRuntime {
    /// Query whether SteamVR is configured to auto-launch VRCMuteHelper on startup.
    pub fn get_auto_launch(&self) -> bool {
        self.api.get_application_auto_launch(OVERLAY_APP_KEY)
    }

    /// Enable or disable SteamVR auto-launch for VRCMuteHelper.
    pub fn set_auto_launch(&self, enabled: bool) -> Result<(), OpenVrError> {
        let rc = self
            .api
            .set_application_auto_launch(OVERLAY_APP_KEY, enabled)
            .map_err(OpenVrError::Overlay)?;
        if rc != 0 {
            return Err(OpenVrError::Overlay(format!(
                "SetApplicationAutoLaunch({enabled}) failed with EVRApplicationError({rc})"
            )));
        }
        Ok(())
    }
}

fn strip_verbatim_prefix(path: &Path) -> String {
    let s = path.to_string_lossy();
    s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
}

/// Write a runtime `.vrmanifest` into `%AppData%\VRCMuteHelper\vrcmutehelper.vrmanifest`
/// referencing the exact current executable path and `is_dashboard_overlay: true`.
fn write_runtime_vrmanifest(actions_manifest_path: &str) -> Option<PathBuf> {
    let exe_path = std::env::current_exe().ok()?;
    let exe_clean =
        strip_verbatim_prefix(&std::fs::canonicalize(&exe_path).unwrap_or(exe_path.clone()));
    let exe_dir = exe_path.parent();
    let working_dir = if exe_dir.is_some_and(|d| d.join("assets").join("openvr").exists()) {
        exe_dir.map(strip_verbatim_prefix).unwrap_or_default()
    } else {
        std::env::current_dir()
            .ok()
            .map(|d| strip_verbatim_prefix(&d))
            .or_else(|| exe_dir.map(strip_verbatim_prefix))
            .unwrap_or_default()
    };

    let appdata = std::env::var("APPDATA").ok()?;
    let dir = PathBuf::from(appdata).join("VRCMuteHelper");
    std::fs::create_dir_all(&dir).ok()?;
    let manifest_path = dir.join("vrcmutehelper.vrmanifest");

    let manifest = serde_json::json!({
        "source": "builtin",
        "applications": [
            {
                "app_key": OVERLAY_APP_KEY,
                "launch_type": "binary",
                "binary_path_windows": exe_clean,
                "working_directory": working_dir,
                "is_dashboard_overlay": true,
                "action_manifest_path": actions_manifest_path,
                "strings": {
                    "en_us": {
                        "name": "VRCMuteHelper",
                        "description": "Lightweight VRChat speech & live translation HUD overlay"
                    },
                    "zh_cn": {
                        "name": "VRCMuteHelper",
                        "description": "轻量级 VRChat 语音输入与实时翻译 HUD"
                    }
                }
            }
        ]
    });

    let json = serde_json::to_string_pretty(&manifest).ok()?;
    std::fs::write(&manifest_path, json).ok()?;
    Some(manifest_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cargo_run_detection_requires_both_non_empty_env_vars() {
        assert!(is_cargo_run_env(
            Some(OsStr::new("C:\\Users\\demo\\.cargo\\bin\\cargo.exe")),
            Some(OsStr::new("G:\\Code\\VRCMuteHelper\\crates\\vrc-app")),
        ));
        assert!(!is_cargo_run_env(None, None));
        assert!(!is_cargo_run_env(Some(OsStr::new("cargo.exe")), None));
        assert!(!is_cargo_run_env(None, Some(OsStr::new("G:\\Code"))));
        assert!(!is_cargo_run_env(Some(OsStr::new("")), Some(OsStr::new("G:\\Code"))));
        assert!(!is_cargo_run_env(Some(OsStr::new("cargo.exe")), Some(OsStr::new(""))));
    }
}
