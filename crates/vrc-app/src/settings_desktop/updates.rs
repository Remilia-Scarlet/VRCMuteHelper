//! Settings Update banner and release-notes Markdown dialog state synchronization.

use std::cell::RefCell;
use std::rc::Rc;

use tracing::warn;
use vrc_render::{markdown::build_markdown_model, ComponentHandle, SettingsWindow};

use crate::updater::{UpdateController, UpdateSnapshot, UpdateStage, CURRENT_VERSION};
use super::{ActionQueue, SettingsAction};

/// Shared cache of the last Markdown string pushed to `update-release-note-blocks`,
/// avoiding rebuilding the Slint `VecModel` / `StyledText` tree on every download
/// progress byte tick while the release notes remain unchanged.
pub(super) type ReleaseNotesCache = Rc<RefCell<Option<String>>>;

pub(super) fn apply_update_snapshot_to_ui(
    ui: &SettingsWindow,
    snap: &UpdateSnapshot,
    rendered_notes: &ReleaseNotesCache,
) {
    ui.set_update_available(snap.has_new_version());
    ui.set_update_ready(snap.stage == UpdateStage::Ready);
    ui.set_update_failed(snap.stage == UpdateStage::Failed);
    ui.set_update_current_version(snap.current_version.as_str().into());
    ui.set_update_latest_version(snap.latest_version.as_deref().unwrap_or("").into());
    ui.set_update_progress(snap.progress_ratio());
    ui.set_update_status_text(snap.progress_text().into());
    let should_rebuild = rendered_notes.borrow().as_deref() != Some(snap.release_notes.as_str());
    if should_rebuild {
        let model = build_markdown_model(&snap.release_notes);
        *rendered_notes.borrow_mut() = Some(snap.release_notes.clone());
        ui.set_update_release_note_blocks(model);
    }
    ui.set_update_badge_text("有新版本".into());
}

/// Validate that an external URL opened via Windows `url.dll,FileProtocolHandler`
/// strictly uses `https://` and contains no whitespace or control characters.
pub(crate) fn validate_external_https_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("链接为空".to_string());
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace() || c == '"') {
        return Err("链接包含非法空白或控制字符".to_string());
    }
    let lower = trimmed.to_ascii_lowercase();
    if !lower.starts_with("https://") {
        return Err("仅允许打开 https:// 安全链接".to_string());
    }
    let after_scheme = &trimmed["https://".len()..];
    let host = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    if host.is_empty() {
        return Err("链接缺少有效主机名".to_string());
    }
    Ok(trimmed.to_string())
}

pub(super) fn bind(
    ui: &SettingsWindow,
    actions: &ActionQueue,
    recording_slot: &Rc<RefCell<Option<i32>>>,
) -> (Rc<UpdateController>, ReleaseNotesCache) {
    let updater = Rc::new(UpdateController::start());
    let rendered_notes: ReleaseNotesCache = Rc::new(RefCell::new(None));
    ui.set_update_current_version(CURRENT_VERSION.into());

    // Callback: Header "有新版本" badge clicked -> cancel any active hotkey recording first,
    // then open the info/progress dialog.
    {
        let ui_weak = ui.as_weak();
        let upd = Rc::clone(&updater);
        let rec = Rc::clone(recording_slot);
        let acts = Rc::clone(actions);
        let notes_cache = Rc::clone(&rendered_notes);
        ui.on_update_badge_clicked(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            if rec.borrow_mut().take().is_some() {
                ui.set_desktop_recording_slot(-1);
                acts.borrow_mut()
                    .push(SettingsAction::DesktopHotkeyRecordingChanged(false));
            }
            let snap = upd.snapshot();
            apply_update_snapshot_to_ui(&ui, &snap, &notes_cache);
            ui.set_show_update_dialog(true);
        });
    }

    // Callback: "立即更新" button inside update dialog (explicit user confirmation)
    {
        let ui_weak = ui.as_weak();
        let upd = Rc::clone(&updater);
        let acts = Rc::clone(actions);
        ui.on_apply_update_now(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            match upd.apply_prepared_update() {
                Ok(()) => {
                    ui.set_status_banner("正在覆盖当前程序并重启...".into());
                    ui.set_status_banner_level(1);
                    acts.borrow_mut().push(SettingsAction::QuitForUpdate);
                }
                Err(err) => {
                    warn!(%err, "Failed to apply prepared update from dialog");
                    ui.set_status_banner(format!("应用更新失败: {err}").into());
                    ui.set_status_banner_level(3);
                }
            }
        });
    }

    // Callback: Retry download button inside update dialog
    {
        let upd = Rc::clone(&updater);
        ui.on_retry_update_download(move || {
            upd.retry_download();
        });
    }

    // Callback: Open GitHub Releases page in default browser
    {
        let ui_weak = ui.as_weak();
        let upd = Rc::clone(&updater);
        ui.on_open_releases_page(move || {
            let raw_url = upd.snapshot().release_url;
            open_validated_external_url(&ui_weak, &raw_url);
        });
    }

    // Callback: Open a clicked Markdown hyperlink in default browser after HTTPS validation
    {
        let ui_weak = ui.as_weak();
        ui.on_open_external_url(move |raw_url| {
            open_validated_external_url(&ui_weak, raw_url.as_str());
        });
    }

    (updater, rendered_notes)
}

/// Validate `raw_url` against [`validate_external_https_url`] and launch it via
/// Windows `url.dll,FileProtocolHandler`, surfacing errors in the settings banner.
fn open_validated_external_url(ui_weak: &vrc_render::Weak<SettingsWindow>, raw_url: &str) {
    let url = match validate_external_https_url(raw_url) {
        Ok(u) => u,
        Err(reason) => {
            warn!(url = %raw_url, %reason, "Blocked opening non-HTTPS external URL");
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_status_banner(format!("已阻止打开不安全链接: {reason}").into());
                ui.set_status_banner_level(3);
            }
            return;
        }
    };
    if let Err(err) = std::process::Command::new("rundll32.exe")
        .args(["url.dll,FileProtocolHandler", &url])
        .spawn()
    {
        warn!(%err, url = %url, "Failed to open external HTTPS URL");
        if let Some(ui) = ui_weak.upgrade() {
            ui.set_status_banner(format!("无法打开浏览器: {err}").into());
            ui.set_status_banner_level(3);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::validate_external_https_url;

    #[test]
    fn external_url_validator_allows_only_clean_https_urls() {
        assert_eq!(
            validate_external_https_url("https://github.com/Remilia-Scarlet/VRCMuteHelper/releases")
                .as_deref(),
            Ok("https://github.com/Remilia-Scarlet/VRCMuteHelper/releases")
        );
        assert!(validate_external_https_url("http://github.com/foo").is_err());
        assert!(validate_external_https_url("file:///C:/Windows/System32/calc.exe").is_err());
        assert!(validate_external_https_url("ms-msdt:/id PCWDiagnostic").is_err());
        assert!(validate_external_https_url("\\\\server\\share\\evil.exe").is_err());
        assert!(validate_external_https_url("https://github.com/foo bar").is_err());
        assert!(validate_external_https_url("https://").is_err());
        assert!(validate_external_https_url("").is_err());
    }
}
