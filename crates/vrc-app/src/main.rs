//! `VRCMuteHelper` executable entry point and composition root.
//!
//! Initializes logging, configuration, the single-process Slint software platform, shared Tokio
//! runtime, and token usage ledger, then dispatches [`UiSession`] to one of three host loops:
//! - [`vr_mode`]: SteamVR Overlay loop (default when `vrserver.exe` is running).
//! - [`desktop_mode`]: Transparent always-on-top desktop layered overlays + global hotkeys.
//! - [`preview`]: Headless-friendly interactive 3D desktop preview (`--preview` / `--desktop`).
//!
//! Key supporting subsystems:
//! - [`desktop_overlay`] / [`hud_layout`] / [`hud_callbacks`]: Desktop layered overlay host, HUD sizing, and shared Slint callbacks.
//! - [`speak_session`] / [`translate_session`] / [`chatbox_pool`]: Async Speak/Translate pipelines and shared OSC Chatbox pool.
//! - [`debug_audio`]: `--debug` per-session recognition audio WAV dumper.
//! - [`speak_editor`] / [`speak_input`] / [`vr_keyboard`] / [`vr_ime_bridge`]: Draft editing and VR IME.
//! - [`settings_desktop`] / [`settings_actions`] / [`config_save`]: Shared Settings UI and debounced persistence.
//! - [`updater`]: Background GitHub Releases update checker, downloader, and restart applier.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod chatbox_pool;
mod config_save;
mod debug_audio;
#[cfg(windows)]
mod desktop_mode;
#[cfg(windows)]
mod desktop_overlay;
mod hud_layout;
mod local_lifecycle;
mod preview;
mod provider_audio;
mod session_common;
#[cfg(windows)]
mod settings_actions;
#[cfg(windows)]
mod settings_desktop;
#[cfg(windows)]
mod speak_editor;
#[cfg(windows)]
mod speak_input;
mod speak_session;
mod translate_session;
mod updater;
#[cfg(windows)]
mod vr_ime_bridge;
#[cfg(windows)]
mod vr_keyboard;

mod hud_callbacks;
mod vr_mode;

use anyhow::Result;
use chatbox_pool::ChatboxPoolHandle;
use config_save::ConfigSave;
use hud_callbacks::{bind_hud_callbacks, HudSignals};
use hud_layout::{hud_pixel_size_for_pose, speak_pose_from_cfg, translate_pose_from_cfg};
use local_lifecycle::LocalHudLifecycle;
#[cfg(windows)]
use settings_desktop::DesktopSettingsHost;
use speak_session::SpeakController;
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use tracing::{info, warn};
use translate_session::TranslateController;
use vrc_core::{
    history_dir_beside_config, logging, AppConfig, SharedHistoryStore, SharedUsageStore, UsageStats,
};
use vrc_openvr::{OpenVrError, SteamVrRuntime};
use vrc_render::{SpeakHudHost, TranslateHudHost, VecModel, VrcSlintPlatform};
use vrc_speech::LocalGateway;

/// Slint models, callbacks and controllers for one host loop. The runtime and
/// exit-save guard outlive this bundle, including on early return from a host.
struct UiSession<'a> {
    save: &'a ConfigSave,
    speak_hud: SpeakHudHost,
    translate_hud: TranslateHudHost,
    signals: HudSignals,
    speak_ctrl: &'a mut SpeakController,
    translate_ctrl: &'a mut TranslateController,
    chatbox_pool: &'a mut ChatboxPoolHandle,
    local_lifecycle: LocalHudLifecycle,
    #[cfg(windows)]
    desktop_settings: DesktopSettingsHost,
}

fn resolve_openvr_assets_dir() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let beside = dir.join("assets").join("openvr");
            if beside.exists() {
                return beside;
            }
        }
    }
    PathBuf::from("assets/openvr")
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let debug_mode = args.iter().any(|a| a == "--debug");
    let preview_mode = args.iter().any(|a| a == "--preview" || a == "--desktop");
    let force_desktop_overlay = args.iter().any(|a| a == "--desktop-overlay");

    let config_path_result = AppConfig::resolve_path();
    let log_dir = match &config_path_result {
        Ok(path) => logging::log_dir_beside_config(path),
        Err(_) => PathBuf::from("logs"),
    };

    let log_paths = logging::init_logging(&log_dir, debug_mode);
    if let Some(app_log) = &log_paths.app_log {
        info!(path = %app_log.display(), "File logging enabled");
    }
    if let Some(debug_log) = &log_paths.debug_log {
        info!(path = %debug_log.display(), "Debug file logging enabled");
    }
    if debug_mode {
        let debug_audio_dir = debug_audio::enable_debug_audio(&log_dir);
        info!(
            path = %debug_audio_dir.display(),
            "Debug audio capture enabled; audio sent to recognition models will be saved as WAV"
        );
    }

    let config_path = config_path_result?;
    let mut loaded_cfg = AppConfig::load_or_create(&config_path)?;
    let local_cfg_snapshot = loaded_cfg.local_models.clone();
    loaded_cfg.models.sync_local_models(&local_cfg_snapshot);
    let config = Rc::new(RefCell::new(loaded_cfg));
    info!(path = %config_path.display(), "Loaded VRCMuteHelper config");
    info!(
        host = %config.borrow().osc.host,
        port = config.borrow().osc.port,
        "Configured VRChat OSC target"
    );

    VrcSlintPlatform::install()?;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("vrc-speech-rt")
        .enable_all()
        .build()?;
    let usage = SharedUsageStore::open(UsageStats::path_beside_config(&config_path));
    let history = {
        let hist_cfg = config.borrow().history.clone();
        SharedHistoryStore::open(
            history_dir_beside_config(&config_path),
            hist_cfg.enabled,
            hist_cfg.retention_days,
        )
    };
    let local_gateway = LocalGateway::start(runtime.handle(), config.borrow().local_models.clone())?;
    config
        .borrow_mut()
        .models
        .set_local_base_url(local_gateway.base_url());
    let mut chatbox_pool = ChatboxPoolHandle::spawn(
        config.borrow().osc.clone(),
        runtime.handle(),
        Some(history.clone()),
        preview_mode,
    );
    let mut speak = SpeakController::spawn(
        &config.borrow(),
        runtime.handle(),
        usage.clone(),
        chatbox_pool.sender(),
    );
    let mut translate = TranslateController::spawn(
        &config.borrow(),
        runtime.handle(),
        usage,
        history.clone(),
        chatbox_pool.sender(),
        Rc::new(VecModel::default()),
    );
    let result = run_ui(
        config,
        config_path,
        history,
        preview_mode,
        force_desktop_overlay,
        &mut speak,
        &mut translate,
        &mut chatbox_pool,
        local_gateway.clone(),
        runtime.handle().clone(),
    );
    // Stop both pipelines first, then shut down the shared OSC pool and local gateway.
    let (speak_result, translate_result, pool_result) = runtime.block_on(async {
        let (s, t) = tokio::join!(speak.shutdown(), translate.shutdown());
        let p = chatbox_pool.shutdown().await;
        local_gateway.shutdown().await;
        (s, t, p)
    });
    local_gateway.shutdown_blocking();
    result?;
    speak_result?;
    translate_result?;
    pool_result?;
    Ok(())
}

fn run_ui(
    config: Rc<RefCell<AppConfig>>,
    config_path: PathBuf,
    history_store: SharedHistoryStore,
    preview_mode: bool,
    force_desktop_overlay: bool,
    speak_ctrl: &mut SpeakController,
    translate_ctrl: &mut TranslateController,
    chatbox_pool: &mut ChatboxPoolHandle,
    local_gateway: LocalGateway,
    tokio_handle: tokio::runtime::Handle,
) -> Result<()> {
    let cur_speak_pose = speak_pose_from_cfg(&config.borrow());
    let cur_translate_pose = translate_pose_from_cfg(&config.borrow());
    let (initial_speak_w, initial_speak_h) = hud_pixel_size_for_pose(&cur_speak_pose);
    let (initial_translate_w, initial_translate_h) = hud_pixel_size_for_pose(&cur_translate_pose);

    let speak_hud = SpeakHudHost::new(initial_speak_w, initial_speak_h)?;
    speak_hud
        .ui
        .set_max_chars(config.borrow().osc.max_chars_per_message as i32);
    speak_hud.ui.set_auto_send(config.borrow().osc.auto_send);
    speak_hud
        .ui
        .set_translate_en(config.borrow().speak_provider.translate_en);
    speak_hud
        .ui
        .set_translate_ja(config.borrow().speak_provider.translate_ja);
    speak_hud
        .ui
        .set_translate_ko(config.borrow().speak_provider.translate_ko);
    speak_hud
        .ui
        .set_send_translation_only(config.borrow().speak_provider.send_translation_only);
    speak_hud
        .ui
        .set_locked(config.borrow().windows.speak.locked);

    let translate_hud = TranslateHudHost::new(initial_translate_w, initial_translate_h)?;
    // Always start unchecked to prevent accidentally broadcasting others' speech on launch.
    translate_hud.ui.set_sync_to_osc(false);
    translate_hud
        .ui
        .set_locked(config.borrow().windows.translate.locked);

    speak_ctrl.attach_hud(&speak_hud);
    translate_ctrl.attach_hud(&translate_hud);

    if preview_mode {
        info!("Desktop --preview mode: Speak uses live mic + Bailian; Translate uses live loopback + Bailian (press Space for sample subtitles)");
    }
    let config_save = ConfigSave::new(Rc::clone(&config), config_path);
    let _flush_on_exit = config_save.flush_on_exit();

    let signals = bind_hud_callbacks(
        &speak_hud,
        &translate_hud,
        speak_ctrl,
        translate_ctrl,
        &config_save,
        preview_mode,
    );
    let local_lifecycle = LocalHudLifecycle::new(local_gateway.clone(), tokio_handle.clone());
    #[cfg(windows)]
    let desktop_settings = DesktopSettingsHost::open(
        config_save.clone(),
        history_store,
        Rc::clone(&signals.speak_visible),
        Rc::clone(&signals.translate_visible),
        local_gateway,
        tokio_handle,
    )?;

    let session = UiSession {
        save: &config_save,
        speak_hud,
        translate_hud,
        signals,
        speak_ctrl,
        translate_ctrl,
        chatbox_pool,
        local_lifecycle,
        #[cfg(windows)]
        desktop_settings,
    };
    if preview_mode {
        #[cfg(windows)]
        return preview::run(session, cur_speak_pose, cur_translate_pose);
        #[cfg(not(windows))]
        anyhow::bail!("--preview mode is currently supported on Windows only");
    }

    let assets_dir = resolve_openvr_assets_dir();
    let vr_opt = if force_desktop_overlay {
        info!("--desktop-overlay flag set; skipping SteamVR and starting Desktop Mode");
        None
    } else {
        match SteamVrRuntime::connect(&assets_dir) {
            Ok(rt) => Some(rt),
            Err(OpenVrError::NotRunning) => {
                info!(
                    "SteamVR is not running; entering VRChat Desktop Mode with floating overlays"
                );
                None
            }
            Err(err) => {
                warn!(%err, "Could not attach to SteamVR; falling back to Desktop Mode");
                None
            }
        }
    };

    // If SteamVR is not running (VRChat Desktop Mode), run the full floating overlay + hotkey loop.
    match vr_opt {
        Some(vr) => vr_mode::run(session, vr, cur_speak_pose, cur_translate_pose),
        #[cfg(windows)]
        None => desktop_mode::run(session),
        #[cfg(not(windows))]
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    #[tokio::test]
    async fn controllers_stop_on_shared_runtime_with_ui_senders_still_alive() {
        let mut cfg = AppConfig::default();
        cfg.osc.send_typing_indicator = false;
        let usage = SharedUsageStore::open(
            std::env::temp_dir().join(format!("vrc-shutdown-{}.json", std::process::id())),
        );
        let history = SharedHistoryStore::open(
            std::env::temp_dir().join(format!("vrc-shutdown-hist-{}", std::process::id())),
            false,
            30,
        );
        let runtime = tokio::runtime::Handle::current();
        let pool = ChatboxPoolHandle::spawn(cfg.osc.clone(), &runtime, None, false);
        let speak = SpeakController::spawn(&cfg, &runtime, usage.clone(), pool.sender());
        let translate =
            TranslateController::spawn(&cfg, &runtime, usage, history, pool.sender(), Rc::default());
        let speak_tx = speak.command_sender();
        let translate_tx = translate.command_sender();
        let pool_tx = pool.sender();
        let (a, b, p) = tokio::time::timeout(Duration::from_secs(3), async {
            let (a, b) = tokio::join!(speak.shutdown(), translate.shutdown());
            let p = pool.shutdown().await;
            (a, b, p)
        })
        .await
        .expect("controllers must not wait for UI senders to drop");
        a.unwrap();
        b.unwrap();
        p.unwrap();
        assert!(speak_tx.is_closed() && translate_tx.is_closed() && pool_tx.is_closed());
    }
}
