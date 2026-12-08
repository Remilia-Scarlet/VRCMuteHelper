#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod preview;
#[cfg(windows)]
mod settings_desktop;
mod speak_session;
mod translate_session;

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use glam::Mat4;
use tracing::{debug, info, warn};
use vrc_core::{
    logging, AppConfig, HudKind, SharedUsageStore, UsageStats, WindowAnchorMode, WindowPose,
};
use vrc_openvr::math::{
    clamp_pose, level_world_anchor, pose_to_hmd_matrix34, pose_to_world_matrix34,
};
use vrc_openvr::{
    classify_hit_zone, Hand, InteractionController, OpenVrBackend, OpenVrError,
    SteamVrBindingSnapshot, SteamVrRuntime,
};
use vrc_render::{
    ComponentHandle, ModelRc, OffscreenSurface, SpeakHudHost, SubtitleItem, TranslateHudHost,
    VecModel, VrcSlintPlatform,
};

#[cfg(windows)]
use crate::settings_desktop::{DesktopSettingsHost, SettingsAction};
use crate::speak_session::{SpeakCommand, SpeakController, SpeakTranslateTargets};
use crate::translate_session::{TranslateCommand, TranslateController};

const HUD_PIXELS_PER_METER: f32 = 2000.0;
const MIN_HUD_WIDTH_PX: f32 = 440.0;
const MIN_HUD_HEIGHT_PX: f32 = 240.0;
const MAX_HUD_WIDTH_PX: f32 = 1024.0;
const MAX_HUD_PIXELS: f32 = 520_000.0; // ~2.08 MB RGBA8, safely within SteamVR SetOverlayRaw IPC limits
pub(crate) const LIVE_RESIZE_INTERVAL: Duration = Duration::from_millis(80);
pub(crate) const LIVE_RESIZE_MIN_DELTA_PX: u32 = 16;
pub(crate) const CONFIG_SAVE_DEBOUNCE: Duration = Duration::from_millis(500);

#[derive(Default)]
struct HudUploadState {
    next_retry_at: Option<Instant>,
    consecutive_failures: u32,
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

/// Compute offscreen HUD pixel dimensions using a roughly constant physical pixel density
/// (`HUD_PIXELS_PER_METER`) while respecting readable minimums and a total pixel cap (~2 MB).
fn hud_pixel_size_for_pose(pose: &WindowPose) -> (u32, u32) {
    let aspect = pose.aspect_ratio.clamp(1.0, 3.5);
    let mut w = pose.width_meters.max(0.15) * HUD_PIXELS_PER_METER;
    let mut h = w / aspect;

    if w < MIN_HUD_WIDTH_PX {
        w = MIN_HUD_WIDTH_PX;
        h = w / aspect;
    }
    if h < MIN_HUD_HEIGHT_PX {
        h = MIN_HUD_HEIGHT_PX;
        w = h * aspect;
    }

    if w > MAX_HUD_WIDTH_PX {
        w = MAX_HUD_WIDTH_PX;
        h = w / aspect;
    }
    let pixels = w * h;
    if pixels > MAX_HUD_PIXELS {
        let scale = (MAX_HUD_PIXELS / pixels).sqrt();
        w *= scale;
        h *= scale;
    }

    let w_px = ((w / 2.0).round() as u32 * 2).max(2);
    let h_px = ((h / 2.0).round() as u32 * 2).max(2).min(w_px);
    (w_px, h_px)
}

pub(crate) fn speak_pose_from_cfg(cfg: &AppConfig) -> WindowPose {
    clamp_pose(WindowPose {
        offset_x: cfg.windows.speak.offset_x,
        offset_y: cfg.windows.speak.offset_y,
        offset_z: cfg.windows.speak.offset_z,
        pitch_deg: cfg.windows.speak.pitch_deg,
        yaw_deg: cfg.windows.speak.yaw_deg,
        width_meters: cfg.windows.speak.width_meters,
        aspect_ratio: cfg.windows.speak.aspect_ratio,
    })
}

pub(crate) fn translate_pose_from_cfg(cfg: &AppConfig) -> WindowPose {
    clamp_pose(WindowPose {
        offset_x: cfg.windows.translate.offset_x,
        offset_y: cfg.windows.translate.offset_y,
        offset_z: cfg.windows.translate.offset_z,
        pitch_deg: cfg.windows.translate.pitch_deg,
        yaw_deg: cfg.windows.translate.yaw_deg,
        width_meters: cfg.windows.translate.width_meters,
        aspect_ratio: cfg.windows.translate.aspect_ratio,
    })
}

pub(crate) fn apply_pose_to_cfg(cfg: &mut AppConfig, hud: HudKind, pose: WindowPose) {
    match hud {
        HudKind::Speak => {
            cfg.windows.speak.offset_x = pose.offset_x;
            cfg.windows.speak.offset_y = pose.offset_y;
            cfg.windows.speak.offset_z = pose.offset_z;
            cfg.windows.speak.pitch_deg = pose.pitch_deg;
            cfg.windows.speak.yaw_deg = pose.yaw_deg;
            cfg.windows.speak.width_meters = pose.width_meters;
            cfg.windows.speak.aspect_ratio = pose.aspect_ratio;
        }
        HudKind::Translate => {
            cfg.windows.translate.offset_x = pose.offset_x;
            cfg.windows.translate.offset_y = pose.offset_y;
            cfg.windows.translate.offset_z = pose.offset_z;
            cfg.windows.translate.pitch_deg = pose.pitch_deg;
            cfg.windows.translate.yaw_deg = pose.yaw_deg;
            cfg.windows.translate.width_meters = pose.width_meters;
            cfg.windows.translate.aspect_ratio = pose.aspect_ratio;
        }
    }
}

pub(crate) fn maybe_resize_surface_for_pose(
    surface: &mut OffscreenSurface,
    pose: &WindowPose,
    min_delta_px: u32,
) -> bool {
    let (target_w, target_h) = hud_pixel_size_for_pose(pose);
    let dw = surface.width().abs_diff(target_w);
    let dh = surface.height().abs_diff(target_h);
    if dw >= min_delta_px || dh >= min_delta_px {
        debug!(
            old_w = surface.width(),
            old_h = surface.height(),
            new_w = target_w,
            new_h = target_h,
            aspect = pose.aspect_ratio,
            "Resizing HUD offscreen buffer"
        );
        surface.resize(target_w, target_h);
        true
    } else {
        false
    }
}

fn apply_hud_transform(
    vr: &mut SteamVrRuntime,
    hud: HudKind,
    anchor_mode: WindowAnchorMode,
    world_anchor: Option<Mat4>,
    pose: &WindowPose,
    opacity: f32,
) -> Result<(), OpenVrError> {
    match anchor_mode {
        WindowAnchorMode::Hmd => vr.set_hud_transform(
            hud,
            WindowAnchorMode::Hmd,
            &pose_to_hmd_matrix34(pose),
            pose.width_meters,
            opacity,
        ),
        WindowAnchorMode::World => {
            let anchor = world_anchor.unwrap_or(Mat4::IDENTITY);
            let mat = pose_to_world_matrix34(anchor, pose);
            vr.set_hud_transform(
                hud,
                WindowAnchorMode::World,
                &mat,
                pose.width_meters,
                opacity,
            )
        }
    }
}

fn upload_if_dirty(
    vr: &mut SteamVrRuntime,
    hud: HudKind,
    surface: &mut OffscreenSurface,
    state: &mut HudUploadState,
) {
    if let Some(retry_at) = state.next_retry_at {
        if Instant::now() < retry_at {
            return;
        }
    }

    let (w, h) = (surface.width(), surface.height());
    let (byte_len, upload_res) = {
        let Some(rgba) = surface.render_if_needed() else {
            return;
        };
        let byte_len = rgba.len();
        debug!(
            ?hud,
            width = w,
            height = h,
            bytes = byte_len,
            "Slint dirty redraw -> upload HUD texture"
        );
        (byte_len, vr.upload_hud_rgba(hud, w, h, rgba))
    };

    match upload_res {
        Ok(()) => {
            if state.consecutive_failures > 0 {
                info!(
                    ?hud,
                    width = w,
                    height = h,
                    recovered_after = state.consecutive_failures,
                    "HUD texture upload recovered"
                );
                state.consecutive_failures = 0;
            }
            state.next_retry_at = None;
        }
        Err(err) => {
            state.consecutive_failures = state.consecutive_failures.saturating_add(1);
            surface.mark_upload_failed();
            let shift = (state.consecutive_failures - 1).min(4);
            let backoff_ms = (50u64 << shift).min(500);
            state.next_retry_at = Some(Instant::now() + Duration::from_millis(backoff_ms));
            if state.consecutive_failures <= 3 || state.consecutive_failures % 20 == 0 {
                warn!(
                    ?hud,
                    width = w,
                    height = h,
                    bytes = byte_len,
                    failures = state.consecutive_failures,
                    backoff_ms,
                    %err,
                    "HUD texture upload failed; queued for retry"
                );
            }
        }
    }
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let debug_mode = args.iter().any(|a| a == "--debug");
    let preview_mode = args.iter().any(|a| a == "--preview" || a == "--desktop");

    if let Some(log_path) = logging::init_logging(debug_mode) {
        info!(path = %log_path.display(), "Debug file logging enabled");
    }

    let config_path = AppConfig::resolve_path()?;
    let config = Rc::new(RefCell::new(AppConfig::load_or_create(&config_path)?));
    info!(path = %config_path.display(), "Loaded VRCMuteHelper config");
    info!(
        host = %config.borrow().osc.host,
        port = config.borrow().osc.port,
        "Configured VRChat OSC target"
    );

    VrcSlintPlatform::install()?;

    let mut cur_speak_pose = speak_pose_from_cfg(&config.borrow());
    let mut cur_translate_pose = translate_pose_from_cfg(&config.borrow());
    let (initial_speak_w, initial_speak_h) = hud_pixel_size_for_pose(&cur_speak_pose);
    let (initial_translate_w, initial_translate_h) = hud_pixel_size_for_pose(&cur_translate_pose);

    let mut speak_hud = SpeakHudHost::new(initial_speak_w, initial_speak_h)?;
    speak_hud
        .ui
        .set_max_chars(config.borrow().osc.max_chars_per_message as i32);
    speak_hud
        .ui
        .set_auto_send(config.borrow().osc.auto_send);
    speak_hud
        .ui
        .set_translate_en(config.borrow().speak_provider.translate_en);
    speak_hud
        .ui
        .set_translate_ja(config.borrow().speak_provider.translate_ja);
    speak_hud
        .ui
        .set_translate_ko(config.borrow().speak_provider.translate_ko);
    speak_hud.ui.set_locked(config.borrow().windows.speak.locked);

    let mut translate_hud = TranslateHudHost::new(initial_translate_w, initial_translate_h)?;
    translate_hud
        .ui
        .set_show_original(config.borrow().translate_provider.show_original_text);
    translate_hud
        .ui
        .set_locked(config.borrow().windows.translate.locked);

    // Shared UI action flags driven by Slint button callbacks
    let speak_visible = Rc::new(RefCell::new(preview_mode));
    let translate_visible = Rc::new(RefCell::new(preview_mode));
    let translate_items: Rc<VecModel<SubtitleItem>> = Rc::new(VecModel::default());
    translate_hud
        .ui
        .set_items(ModelRc::from(Rc::clone(&translate_items)));

    let usage_path = UsageStats::path_beside_config(&config_path);
    let usage_store = SharedUsageStore::open(usage_path);
    let mut speak_ctrl = SpeakController::spawn(&config.borrow(), usage_store.clone())?;
    speak_ctrl.attach_hud(&speak_hud);

    let mut translate_ctrl = TranslateController::spawn(
        &config.borrow(),
        &speak_ctrl.runtime_handle(),
        usage_store,
        Rc::clone(&translate_items),
    );
    translate_ctrl.attach_hud(&translate_hud);

    if preview_mode {
        info!("Desktop --preview mode: Speak uses live mic + Bailian; Translate uses live loopback + Bailian (press Space for sample subtitles)");
    }
    let config_dirty_since: Rc<RefCell<Option<Instant>>> = Rc::new(RefCell::new(None));

    {
        let cmd_tx = speak_ctrl.command_sender();
        let ui_weak = speak_hud.ui.as_weak();
        speak_hud.ui.on_send_clicked(move || {
            info!("Slint callback fired: SpeakHud::send_clicked");
            if let Some(ui) = ui_weak.upgrade() {
                let text = ui.get_preview_text().to_string();
                if !text.trim().is_empty() {
                    let _ = cmd_tx.send(SpeakCommand::SendText(text));
                    ui.set_preview_text("".into());
                    ui.set_char_count(0);
                }
            }
        });
    }
    {
        let cmd_tx = speak_ctrl.command_sender();
        let ui_weak = speak_hud.ui.as_weak();
        let cfg = Rc::clone(&config);
        let dirty = Rc::clone(&config_dirty_since);
        speak_hud.ui.on_toggle_auto_send(move || {
            info!("Slint callback fired: SpeakHud::toggle_auto_send");
            if let Some(ui) = ui_weak.upgrade() {
                let next = !ui.get_auto_send();
                ui.set_auto_send(next);
                cfg.borrow_mut().osc.auto_send = next;
                let _ = cmd_tx.send(SpeakCommand::SetAutoSend(next));
                *dirty.borrow_mut() = Some(Instant::now());
            }
        });
    }
    {
        let cmd_tx = speak_ctrl.command_sender();
        let ui_weak = speak_hud.ui.as_weak();
        let cfg = Rc::clone(&config);
        let dirty = Rc::clone(&config_dirty_since);
        speak_hud.ui.on_toggle_translate_en(move || {
            info!("Slint callback fired: SpeakHud::toggle_translate_en");
            if let Some(ui) = ui_weak.upgrade() {
                let next = !ui.get_translate_en();
                ui.set_translate_en(next);
                let targets = {
                    let mut c = cfg.borrow_mut();
                    c.speak_provider.translate_en = next;
                    SpeakTranslateTargets::from_config(&c.speak_provider)
                };
                let _ = cmd_tx.send(SpeakCommand::SetTranslateTargets(targets));
                *dirty.borrow_mut() = Some(Instant::now());
            }
        });
    }
    {
        let cmd_tx = speak_ctrl.command_sender();
        let ui_weak = speak_hud.ui.as_weak();
        let cfg = Rc::clone(&config);
        let dirty = Rc::clone(&config_dirty_since);
        speak_hud.ui.on_toggle_translate_ja(move || {
            info!("Slint callback fired: SpeakHud::toggle_translate_ja");
            if let Some(ui) = ui_weak.upgrade() {
                let next = !ui.get_translate_ja();
                ui.set_translate_ja(next);
                let targets = {
                    let mut c = cfg.borrow_mut();
                    c.speak_provider.translate_ja = next;
                    SpeakTranslateTargets::from_config(&c.speak_provider)
                };
                let _ = cmd_tx.send(SpeakCommand::SetTranslateTargets(targets));
                *dirty.borrow_mut() = Some(Instant::now());
            }
        });
    }
    {
        let cmd_tx = speak_ctrl.command_sender();
        let ui_weak = speak_hud.ui.as_weak();
        let cfg = Rc::clone(&config);
        let dirty = Rc::clone(&config_dirty_since);
        speak_hud.ui.on_toggle_translate_ko(move || {
            info!("Slint callback fired: SpeakHud::toggle_translate_ko");
            if let Some(ui) = ui_weak.upgrade() {
                let next = !ui.get_translate_ko();
                ui.set_translate_ko(next);
                let targets = {
                    let mut c = cfg.borrow_mut();
                    c.speak_provider.translate_ko = next;
                    SpeakTranslateTargets::from_config(&c.speak_provider)
                };
                let _ = cmd_tx.send(SpeakCommand::SetTranslateTargets(targets));
                *dirty.borrow_mut() = Some(Instant::now());
            }
        });
    }
    {
        let cmd_tx = speak_ctrl.command_sender();
        let ui_weak = speak_hud.ui.as_weak();
        speak_hud.ui.on_clear_clicked(move || {
            info!("Slint callback fired: SpeakHud::clear_clicked");
            let _ = cmd_tx.send(SpeakCommand::Clear);
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_preview_text("".into());
                ui.set_char_count(0);
            }
        });
    }
    {
        let vis = Rc::clone(&speak_visible);
        speak_hud.ui.on_close_clicked(move || {
            info!("Slint callback fired: SpeakHud::close_clicked");
            *vis.borrow_mut() = false;
        });
    }
    {
        let ui_weak = speak_hud.ui.as_weak();
        let cfg = Rc::clone(&config);
        let dirty = Rc::clone(&config_dirty_since);
        speak_hud.ui.on_toggle_lock(move || {
            info!("Slint callback fired: SpeakHud::toggle_lock");
            if let Some(ui) = ui_weak.upgrade() {
                let next = !ui.get_locked();
                ui.set_locked(next);
                cfg.borrow_mut().windows.speak.locked = next;
                *dirty.borrow_mut() = Some(Instant::now());
            }
        });
    }
    {
        let vis = Rc::clone(&translate_visible);
        translate_hud.ui.on_close_clicked(move || {
            info!("Slint callback fired: TranslateHud::close_clicked");
            *vis.borrow_mut() = false;
        });
    }
    {
        let ui_weak = translate_hud.ui.as_weak();
        let cfg = Rc::clone(&config);
        let dirty = Rc::clone(&config_dirty_since);
        translate_hud.ui.on_toggle_lock(move || {
            info!("Slint callback fired: TranslateHud::toggle_lock");
            if let Some(ui) = ui_weak.upgrade() {
                let next = !ui.get_locked();
                ui.set_locked(next);
                cfg.borrow_mut().windows.translate.locked = next;
                *dirty.borrow_mut() = Some(Instant::now());
            }
        });
    }
    {
        let ui_weak = translate_hud.ui.as_weak();
        let cfg = Rc::clone(&config);
        let dirty = Rc::clone(&config_dirty_since);
        translate_hud.ui.on_toggle_show_original(move || {
            info!("Slint callback fired: TranslateHud::toggle_show_original");
            if let Some(ui) = ui_weak.upgrade() {
                let next = !ui.get_show_original();
                ui.set_show_original(next);
                cfg.borrow_mut().translate_provider.show_original_text = next;
                *dirty.borrow_mut() = Some(Instant::now());
            }
        });
    }
    {
        let tr_cmd_tx = translate_ctrl.command_sender();
        translate_hud.ui.on_clear_clicked(move || {
            info!("Slint callback fired: TranslateHud::clear_clicked");
            let _ = tr_cmd_tx.send(TranslateCommand::Clear);
        });
    }

    #[cfg(windows)]
    let mut desktop_settings = DesktopSettingsHost::open(
        Rc::clone(&config),
        &config_path,
        Rc::clone(&speak_visible),
        Rc::clone(&translate_visible),
    )?;

    if preview_mode {
        #[cfg(windows)]
        {
            desktop_settings.set_banner("桌面 3D 预览已联动：调整坐标或保存 Key 将实时生效", 0);
            let res = preview::run_desktop_preview(
                config,
                &config_path,
                config_dirty_since,
                &mut speak_hud,
                &mut translate_hud,
                speak_visible,
                translate_visible,
                &mut cur_speak_pose,
                &mut cur_translate_pose,
                &mut speak_ctrl,
                &mut translate_ctrl,
                &mut desktop_settings,
            );
            translate_ctrl.shutdown();
            speak_ctrl.shutdown();
            return res;
        }
        #[cfg(not(windows))]
        {
            anyhow::bail!("--preview mode is currently supported on Windows only");
        }
    }

    let assets_dir = resolve_openvr_assets_dir();
    let vr_opt = match SteamVrRuntime::connect(&assets_dir) {
        Ok(rt) => Some(rt),
        Err(OpenVrError::NotRunning) => {
            warn!("SteamVR is not currently running; keeping desktop settings console open");
            #[cfg(windows)]
            desktop_settings.set_banner(
                "未检测到 SteamVR：当前可先配置 Key / Base URL 与 VR 坐标（启动 SteamVR 后重启生效）",
                0,
            );
            None
        }
        Err(err) => {
            warn!(%err, "Could not attach to SteamVR; keeping desktop settings console open");
            #[cfg(windows)]
            desktop_settings.set_banner(format!("SteamVR 未连接: {err}"), 3);
            None
        }
    };

    // If SteamVR is not running, still run the non-VR desktop console loop cleanly.
    let Some(mut vr) = vr_opt else {
        #[cfg(windows)]
        {
            let cmd_tx = speak_ctrl.command_sender();
            let tr_cmd_tx = translate_ctrl.command_sender();
            while !desktop_settings.is_closed() {
                let actions = desktop_settings.tick(true);
                for act in actions {
                    match act {
                        SettingsAction::AnchorModeChanged(mode) => {
                            *config_dirty_since.borrow_mut() = Some(Instant::now());
                            let msg = match mode {
                                WindowAnchorMode::World => {
                                    "已切换为「相对VRC世界固定」（启动 SteamVR 后生效）"
                                }
                                WindowAnchorMode::Hmd => {
                                    "已切换为「相对头显画面固定」（启动 SteamVR 后生效）"
                                }
                            };
                            desktop_settings.set_banner(msg, 0);
                        }
                        SettingsAction::RecenterWorldAnchor => {
                            desktop_settings.set_banner("当前未连接 SteamVR，无需重新锚定", 0);
                        }
                        SettingsAction::ResetPose(hud) => {
                            let def = AppConfig::default();
                            {
                                let mut cfg = config.borrow_mut();
                                match hud {
                                    HudKind::Speak => cfg.windows.speak = def.windows.speak,
                                    HudKind::Translate => {
                                        cfg.windows.translate = def.windows.translate
                                    }
                                }
                            }
                            desktop_settings.sync_pose_view(
                                &config.borrow(),
                                *speak_visible.borrow(),
                                *translate_visible.borrow(),
                            );
                            desktop_settings.persist_and_report(
                                &config.borrow(),
                                &config_path,
                                "已重置所选窗口坐标并保存",
                            );
                        }
                        SettingsAction::OpenSteamVrBindings => {
                            desktop_settings.set_banner("未检测到 SteamVR，请先启动 SteamVR 再打开绑定页面", 3);
                        }
                        SettingsAction::ToggleSteamVrAutoLaunch => {
                            desktop_settings.set_banner("未检测到 SteamVR，请先启动 SteamVR 再设置自动启动", 3);
                        }
                        SettingsAction::ModelsSaved { speak, translate } => {
                            let fallback_key = speak.api_key.clone();
                            translate_hud
                                .ui
                                .set_show_original(translate.show_original_text);
                            let _ = cmd_tx.send(SpeakCommand::UpdateProviderConfig(speak));
                            let _ = tr_cmd_tx.send(TranslateCommand::UpdateProviderConfig {
                                translate,
                                fallback_speak_api_key: fallback_key,
                            });
                            desktop_settings.persist_and_report(
                                &config.borrow(),
                                &config_path,
                                "模型配置已保存到 config.json",
                            );
                        }
                        SettingsAction::AudioSaved { audio } => {
                            let _ = cmd_tx.send(SpeakCommand::UpdateAudioConfig(audio.clone()));
                            let _ = tr_cmd_tx.send(TranslateCommand::UpdateAudioConfig(audio));
                            desktop_settings.persist_and_report(
                                &config.borrow(),
                                &config_path,
                                "音频与 VAD 设置已保存",
                            );
                        }
                        SettingsAction::ResetUsage => {
                            let _ = cmd_tx.send(SpeakCommand::ResetUsage);
                            desktop_settings.set_banner("已清零本地语音消耗统计", 1);
                        }
                        SettingsAction::SaveConfigNow => {
                            *config_dirty_since.borrow_mut() = None;
                            desktop_settings.persist_and_report(
                                &config.borrow(),
                                &config_path,
                                "配置已保存到 config.json",
                            );
                        }
                    }
                }

                let _ = speak_ctrl.poll_ui(&speak_hud);
                if let Some(snap) = speak_ctrl.take_usage_update() {
                    desktop_settings.update_usage(&snap);
                }
                let _ = translate_ctrl.poll_ui(&translate_hud);
                if let Some(snap) = translate_ctrl.take_usage_update() {
                    desktop_settings.update_usage(&snap);
                }

                let should_save = config_dirty_since
                    .borrow()
                    .map_or(false, |t| t.elapsed() >= CONFIG_SAVE_DEBOUNCE);
                if should_save {
                    *config_dirty_since.borrow_mut() = None;
                    let _ = config.borrow().save(&config_path);
                }
                thread::sleep(Duration::from_millis(16));
            }
            if config_dirty_since.borrow().is_some() {
                let _ = config.borrow().save(&config_path);
            }
        }
        translate_ctrl.shutdown();
        speak_ctrl.shutdown();
        return Ok(());
    };

    #[cfg(windows)]
    {
        desktop_settings.set_banner("SteamVR 已连接：VR 窗口与桌面控制台已同步", 1);
        desktop_settings.update_auto_launch(true, vr.get_auto_launch());
    }

    let mut speak_upload_state = HudUploadState::default();
    let mut translate_upload_state = HudUploadState::default();

    let mut cur_anchor_mode = config.borrow().windows.anchor_mode;
    let initial_hmd = vr.get_hmd_world_pose().map(level_world_anchor);
    let mut speak_world_anchor: Option<Mat4> = initial_hmd;
    let mut translate_world_anchor: Option<Mat4> = initial_hmd;

    // Apply initial HUD transforms (HMD-relative or World-fixed) and upload initial frames
    apply_hud_transform(
        &mut vr,
        HudKind::Speak,
        cur_anchor_mode,
        speak_world_anchor,
        &cur_speak_pose,
        config.borrow().windows.speak.opacity,
    )?;
    upload_if_dirty(
        &mut vr,
        HudKind::Speak,
        &mut speak_hud.surface,
        &mut speak_upload_state,
    );

    apply_hud_transform(
        &mut vr,
        HudKind::Translate,
        cur_anchor_mode,
        translate_world_anchor,
        &cur_translate_pose,
        config.borrow().windows.translate.opacity,
    )?;
    upload_if_dirty(
        &mut vr,
        HudKind::Translate,
        &mut translate_hud.surface,
        &mut translate_upload_state,
    );

    let mut interaction = InteractionController::new();
    let mut applied_speak_vis = false;
    let mut applied_translate_vis = false;
    let mut hovered_hud: Option<HudKind> = None;
    let mut active_resize_highlight: Option<HudKind> = None;
    let mut last_live_resize = Instant::now() - LIVE_RESIZE_INTERVAL;
    let mut last_debug_log = Instant::now();
    let mut last_bindings_poll = Instant::now() - Duration::from_secs(5);
    let mut last_bindings_snapshot: Option<SteamVrBindingSnapshot> = None;
    let mut initial_unbound_checked = false;

    let cmd_tx = speak_ctrl.command_sender();
    let tr_cmd_tx = translate_ctrl.command_sender();

    info!("Entering OpenVR overlay loop (press SteamVR bindings to toggle Speak / Translate HUD)");

    loop {
        if vr.poll_quit_event() {
            info!("SteamVR quit requested, shutting down cleanly");
            break;
        }

        #[cfg(windows)]
        {
            if desktop_settings.is_closed() {
                info!("Desktop settings window closed, shutting down cleanly");
                break;
            }
            let actions = desktop_settings.tick(true);
            for act in actions {
                match act {
                    SettingsAction::AnchorModeChanged(mode) => {
                        cur_anchor_mode = mode;
                        if mode == WindowAnchorMode::World {
                            if let Some(hmd) = vr.get_hmd_world_pose().map(level_world_anchor) {
                                speak_world_anchor = Some(hmd);
                                translate_world_anchor = Some(hmd);
                            }
                        }
                        let (s_op, t_op) = {
                            let cfg = config.borrow();
                            (cfg.windows.speak.opacity, cfg.windows.translate.opacity)
                        };
                        if let Err(err) = apply_hud_transform(
                            &mut vr,
                            HudKind::Speak,
                            cur_anchor_mode,
                            speak_world_anchor,
                            &cur_speak_pose,
                            s_op,
                        ) {
                            warn!(?mode, %err, "Failed to switch Speak HUD anchor mode");
                        }
                        if let Err(err) = apply_hud_transform(
                            &mut vr,
                            HudKind::Translate,
                            cur_anchor_mode,
                            translate_world_anchor,
                            &cur_translate_pose,
                            t_op,
                        ) {
                            warn!(?mode, %err, "Failed to switch Translate HUD anchor mode");
                        }
                        *config_dirty_since.borrow_mut() = Some(Instant::now());
                        let msg = match mode {
                            WindowAnchorMode::World => {
                                "已切换为「相对VRC世界固定」：面板已锚定在当前世界空间"
                            }
                            WindowAnchorMode::Hmd => {
                                "已切换为「相对头显画面固定」：面板将随头显视野移动"
                            }
                        };
                        desktop_settings.set_banner(msg, 1);
                    }
                    SettingsAction::RecenterWorldAnchor => {
                        if cur_anchor_mode == WindowAnchorMode::World {
                            if let Some(hmd) = vr.get_hmd_world_pose().map(level_world_anchor) {
                                speak_world_anchor = Some(hmd);
                                translate_world_anchor = Some(hmd);
                                let (s_op, t_op) = {
                                    let cfg = config.borrow();
                                    (cfg.windows.speak.opacity, cfg.windows.translate.opacity)
                                };
                                let _ = apply_hud_transform(
                                    &mut vr,
                                    HudKind::Speak,
                                    cur_anchor_mode,
                                    speak_world_anchor,
                                    &cur_speak_pose,
                                    s_op,
                                );
                                let _ = apply_hud_transform(
                                    &mut vr,
                                    HudKind::Translate,
                                    cur_anchor_mode,
                                    translate_world_anchor,
                                    &cur_translate_pose,
                                    t_op,
                                );
                                desktop_settings.set_banner("已将世界固定窗口重新锚定到当前视野前方", 1);
                            } else {
                                desktop_settings.set_banner("未获取到头显姿态，暂无法重新锚定", 3);
                            }
                        }
                    }
                    SettingsAction::ResetPose(hud) => {
                        let def = AppConfig::default();
                        if cur_anchor_mode == WindowAnchorMode::World {
                            let fresh_hmd = vr.get_hmd_world_pose().map(level_world_anchor);
                            match hud {
                                HudKind::Speak => speak_world_anchor = fresh_hmd,
                                HudKind::Translate => translate_world_anchor = fresh_hmd,
                            }
                        }
                        let (pose, opacity, world_anchor) = {
                            let mut cfg = config.borrow_mut();
                            match hud {
                                HudKind::Speak => {
                                    cfg.windows.speak = def.windows.speak;
                                    cur_speak_pose = speak_pose_from_cfg(&cfg);
                                    maybe_resize_surface_for_pose(
                                        &mut speak_hud.surface,
                                        &cur_speak_pose,
                                        1,
                                    );
                                    (cur_speak_pose, cfg.windows.speak.opacity, speak_world_anchor)
                                }
                                HudKind::Translate => {
                                    cfg.windows.translate = def.windows.translate;
                                    cur_translate_pose = translate_pose_from_cfg(&cfg);
                                    maybe_resize_surface_for_pose(
                                        &mut translate_hud.surface,
                                        &cur_translate_pose,
                                        1,
                                    );
                                    (
                                        cur_translate_pose,
                                        cfg.windows.translate.opacity,
                                        translate_world_anchor,
                                    )
                                }
                            }
                        };
                        let _ = apply_hud_transform(
                            &mut vr,
                            hud,
                            cur_anchor_mode,
                            world_anchor,
                            &pose,
                            opacity,
                        );
                        *config_dirty_since.borrow_mut() = None;
                        desktop_settings.sync_pose_view(
                            &config.borrow(),
                            *speak_visible.borrow(),
                            *translate_visible.borrow(),
                        );
                        let msg = if cur_anchor_mode == WindowAnchorMode::World {
                            "已重置所选 VR 窗口坐标并重新锚定到眼前"
                        } else {
                            "已重置所选 VR 窗口坐标并生效"
                        };
                        desktop_settings.persist_and_report(&config.borrow(), &config_path, msg);
                    }
                    SettingsAction::OpenSteamVrBindings => {
                        match vr.open_binding_ui() {
                            Ok(()) => {
                                info!("Opened SteamVR controller binding UI via OpenBindingUI");
                                desktop_settings.set_banner("已打开 SteamVR 绑定设置页面", 1);
                            }
                            Err(err) => {
                                warn!(%err, "OpenBindingUI failed");
                                desktop_settings.set_banner(
                                    format!("打开 SteamVR 绑定页面失败: {err}"),
                                    3,
                                );
                            }
                        }
                        last_bindings_poll = Instant::now() - Duration::from_secs(5);
                    }
                    SettingsAction::ToggleSteamVrAutoLaunch => {
                        let next = !vr.get_auto_launch();
                        match vr.set_auto_launch(next) {
                            Ok(()) => {
                                desktop_settings.update_auto_launch(true, next);
                                let msg = if next {
                                    "已开启随 SteamVR 自动启动"
                                } else {
                                    "已关闭随 SteamVR 自动启动"
                                };
                                desktop_settings.set_banner(msg, 1);
                            }
                            Err(err) => {
                                warn!(%err, "Failed to toggle SteamVR auto-launch");
                                desktop_settings.set_banner(
                                    format!("设置 SteamVR 自动启动失败: {err}"),
                                    3,
                                );
                            }
                        }
                    }
                    SettingsAction::ModelsSaved { speak, translate } => {
                        let fallback_key = speak.api_key.clone();
                        translate_hud
                            .ui
                            .set_show_original(translate.show_original_text);
                        let _ = cmd_tx.send(SpeakCommand::UpdateProviderConfig(speak));
                        let _ = tr_cmd_tx.send(TranslateCommand::UpdateProviderConfig {
                            translate,
                            fallback_speak_api_key: fallback_key,
                        });
                        *config_dirty_since.borrow_mut() = None;
                        desktop_settings.persist_and_report(
                            &config.borrow(),
                            &config_path,
                            "模型与翻译配置已保存并热生效",
                        );
                    }
                    SettingsAction::AudioSaved { audio } => {
                        let _ = cmd_tx.send(SpeakCommand::UpdateAudioConfig(audio.clone()));
                        let _ = tr_cmd_tx.send(TranslateCommand::UpdateAudioConfig(audio));
                        *config_dirty_since.borrow_mut() = None;
                        desktop_settings.persist_and_report(
                            &config.borrow(),
                            &config_path,
                            "音频与 VAD 设置已保存并热切换",
                        );
                    }
                    SettingsAction::ResetUsage => {
                        let _ = cmd_tx.send(SpeakCommand::ResetUsage);
                        desktop_settings.set_banner("已清零本地语音消耗统计", 1);
                    }
                    SettingsAction::SaveConfigNow => {
                        *config_dirty_since.borrow_mut() = None;
                        desktop_settings.persist_and_report(
                            &config.borrow(),
                            &config_path,
                            "配置已保存到 config.json",
                        );
                    }
                }
            }
        }

        let input = vr.poll_input()?;

        if last_bindings_poll.elapsed() >= Duration::from_secs(2) {
            last_bindings_poll = Instant::now();
            let snap = vr.query_bindings();
            if !initial_unbound_checked {
                initial_unbound_checked = true;
                if snap.is_speak_unbound() || snap.is_translate_unbound() {
                    info!(
                        toggle_speak = %snap.toggle_speak,
                        toggle_translate = %snap.toggle_translate,
                        "Unbound Speak/Translate toggle detected on startup; opening both HUDs by default"
                    );
                    *speak_visible.borrow_mut() = true;
                    *translate_visible.borrow_mut() = true;
                }
            }
            if last_bindings_snapshot.as_ref() != Some(&snap) {
                #[cfg(windows)]
                desktop_settings.update_bindings(&snap);
                last_bindings_snapshot = Some(snap);
            }
            #[cfg(windows)]
            desktop_settings.update_auto_launch(true, vr.get_auto_launch());
        }

        if input.left.ui_click_changed || input.left.ui_drag_changed {
            debug!(
                hand = "Left",
                click_active = input.left.ui_click_active,
                click = input.left.ui_click,
                drag_active = input.left.ui_drag_active,
                drag = input.left.ui_drag,
                "Hand button edge detected"
            );
        }
        if input.right.ui_click_changed || input.right.ui_drag_changed {
            debug!(
                hand = "Right",
                click_active = input.right.ui_click_active,
                click = input.right.ui_click,
                drag_active = input.right.ui_drag_active,
                drag = input.right.ui_drag,
                "Hand button edge detected"
            );
        }
        if input.toggle_speak_rising {
            let mut v = speak_visible.borrow_mut();
            *v = !*v;
            info!(visible = *v, "Toggled Speak HUD");
        }
        if input.toggle_translate_rising {
            let mut v = translate_visible.borrow_mut();
            *v = !*v;
            info!(visible = *v, "Toggled Translate HUD");
        }

        let cur_speak = *speak_visible.borrow();
        let cur_translate = *translate_visible.borrow();

        if cur_speak != applied_speak_vis {
            if cur_anchor_mode == WindowAnchorMode::World {
                if cur_speak {
                    speak_world_anchor = vr.get_hmd_world_pose().map(level_world_anchor);
                    if speak_world_anchor.is_some() {
                        let opacity = config.borrow().windows.speak.opacity;
                        let _ = apply_hud_transform(
                            &mut vr,
                            HudKind::Speak,
                            cur_anchor_mode,
                            speak_world_anchor,
                            &cur_speak_pose,
                            opacity,
                        );
                    }
                } else {
                    speak_world_anchor = None;
                }
            }
            vr.set_hud_visible(HudKind::Speak, cur_speak)?;
            applied_speak_vis = cur_speak;
            #[cfg(windows)]
            desktop_settings.sync_pose_view(&config.borrow(), cur_speak, cur_translate);
        }
        speak_ctrl.set_listening(cur_speak, &speak_hud);
        speak_ctrl.poll_ui(&speak_hud);
        #[cfg(windows)]
        if let Some(snap) = speak_ctrl.take_usage_update() {
            desktop_settings.update_usage(&snap);
        }
        if cur_translate != applied_translate_vis {
            if cur_anchor_mode == WindowAnchorMode::World {
                if cur_translate {
                    translate_world_anchor = vr.get_hmd_world_pose().map(level_world_anchor);
                    if translate_world_anchor.is_some() {
                        let opacity = config.borrow().windows.translate.opacity;
                        let _ = apply_hud_transform(
                            &mut vr,
                            HudKind::Translate,
                            cur_anchor_mode,
                            translate_world_anchor,
                            &cur_translate_pose,
                            opacity,
                        );
                    }
                } else {
                    translate_world_anchor = None;
                }
            }
            vr.set_hud_visible(HudKind::Translate, cur_translate)?;
            applied_translate_vis = cur_translate;
            #[cfg(windows)]
            desktop_settings.sync_pose_view(&config.borrow(), cur_speak, cur_translate);
        }
        translate_ctrl.set_listening(cur_translate);
        translate_ctrl.poll_ui(&translate_hud);
        #[cfg(windows)]
        if let Some(snap) = translate_ctrl.take_usage_update() {
            desktop_settings.update_usage(&snap);
        }

        let any_visible = cur_speak || cur_translate;
        if any_visible {
            let hmd_world = vr.get_hmd_world_pose();
            if cur_anchor_mode == WindowAnchorMode::World {
                if cur_speak && speak_world_anchor.is_none() {
                    if let Some(hmd) = hmd_world.map(level_world_anchor) {
                        speak_world_anchor = Some(hmd);
                        let opacity = config.borrow().windows.speak.opacity;
                        let _ = apply_hud_transform(
                            &mut vr,
                            HudKind::Speak,
                            cur_anchor_mode,
                            speak_world_anchor,
                            &cur_speak_pose,
                            opacity,
                        );
                    }
                }
                if cur_translate && translate_world_anchor.is_none() {
                    if let Some(hmd) = hmd_world.map(level_world_anchor) {
                        translate_world_anchor = Some(hmd);
                        let opacity = config.borrow().windows.translate.opacity;
                        let _ = apply_hud_transform(
                            &mut vr,
                            HudKind::Translate,
                            cur_anchor_mode,
                            translate_world_anchor,
                            &cur_translate_pose,
                            opacity,
                        );
                    }
                }
            }
            let (speak_anchor, translate_anchor) = match cur_anchor_mode {
                WindowAnchorMode::Hmd => (hmd_world, hmd_world),
                WindowAnchorMode::World => (speak_world_anchor, translate_world_anchor),
            };
            let hit = vr.compute_closest_intersection(
                &input,
                speak_anchor,
                translate_anchor,
                cur_speak,
                cur_translate,
                &cur_speak_pose,
                &cur_translate_pose,
            );

            let periodic_log = last_debug_log.elapsed() >= Duration::from_millis(250);
            if periodic_log {
                last_debug_log = Instant::now();
                if let Some(h) = hit {
                    let surface = match h.hud {
                        HudKind::Speak => &speak_hud.surface,
                        HudKind::Translate => &translate_hud.surface,
                    };
                    let sx = h.u * surface.width() as f32;
                    let sy = (1.0 - h.v) * surface.height() as f32;
                    let zone = classify_hit_zone(h.u, h.v);
                    debug!(
                        hud = ?h.hud,
                        hand = ?h.hand,
                        u = format_args!("{:.3}", h.u),
                        v = format_args!("{:.3}", h.v),
                        dist = format_args!("{:.2}m", h.distance),
                        ?zone,
                        slint_x = format_args!("{:.1}", sx),
                        slint_y = format_args!("{:.1}", sy),
                        surface_w = surface.width(),
                        surface_h = surface.height(),
                        l_click = format_args!("{}/{}", input.left.ui_click_active, input.left.ui_click),
                        r_click = format_args!("{}/{}", input.right.ui_click_active, input.right.ui_click),
                        l_drag = format_args!("{}/{}", input.left.ui_drag_active, input.left.ui_drag),
                        r_drag = format_args!("{}/{}", input.right.ui_drag_active, input.right.ui_drag),
                        "HUD ray hit"
                    );
                } else {
                    debug!(
                        l_pose = input.left.pose_valid,
                        r_pose = input.right.pose_valid,
                        l_click = format_args!("{}/{}", input.left.ui_click_active, input.left.ui_click),
                        r_click = format_args!("{}/{}", input.right.ui_click_active, input.right.ui_click),
                        l_drag = format_args!("{}/{}", input.left.ui_drag_active, input.left.ui_drag),
                        r_drag = format_args!("{}/{}", input.right.ui_drag_active, input.right.ui_drag),
                        "No HUD ray hit"
                    );
                }
            }

            let speak_locked = speak_hud.ui.get_locked();
            let translate_locked = translate_hud.ui.get_locked();

            let inter = interaction.update(
                &input,
                hit.as_ref(),
                hmd_world,
                speak_anchor,
                translate_anchor,
                cur_speak_pose,
                cur_translate_pose,
                speak_locked,
                translate_locked,
            );

            // Apply live drag-move / edge-resize transform immediately
            if let Some((hud, new_pose)) = inter.pose_update {
                let (opacity, world_anchor) = match hud {
                    HudKind::Speak => {
                        cur_speak_pose = new_pose;
                        (config.borrow().windows.speak.opacity, speak_world_anchor)
                    }
                    HudKind::Translate => {
                        cur_translate_pose = new_pose;
                        (
                            config.borrow().windows.translate.opacity,
                            translate_world_anchor,
                        )
                    }
                };
                if let Err(err) = apply_hud_transform(
                    &mut vr,
                    hud,
                    cur_anchor_mode,
                    world_anchor,
                    &new_pose,
                    opacity,
                ) {
                    warn!(?hud, %err, "Failed to update live HUD transform");
                }
                // Throttled live offscreen resize while dragging edges so narrowing/widening
                // visibly reflows in real time rather than jumping only on release.
                if last_live_resize.elapsed() >= LIVE_RESIZE_INTERVAL {
                    let resized = match hud {
                        HudKind::Speak => maybe_resize_surface_for_pose(
                            &mut speak_hud.surface,
                            &new_pose,
                            LIVE_RESIZE_MIN_DELTA_PX,
                        ),
                        HudKind::Translate => maybe_resize_surface_for_pose(
                            &mut translate_hud.surface,
                            &new_pose,
                            LIVE_RESIZE_MIN_DELTA_PX,
                        ),
                    };
                    if resized {
                        last_live_resize = Instant::now();
                    }
                }
            }

            // Update border highlight only when state changes (avoids spurious redraws)
            if inter.resize_highlight != active_resize_highlight {
                active_resize_highlight = inter.resize_highlight;
                speak_hud
                    .ui
                    .set_resize_highlight(active_resize_highlight == Some(HudKind::Speak));
                translate_hud
                    .ui
                    .set_resize_highlight(active_resize_highlight == Some(HudKind::Translate));
            }

            // Commit final pose on drag release (snap offscreen buffer to final size + debounce save)
            if let Some((hud, committed)) = inter.committed_pose {
                apply_pose_to_cfg(&mut config.borrow_mut(), hud, committed);
                let (w, h) = match hud {
                    HudKind::Speak => {
                        cur_speak_pose = committed;
                        maybe_resize_surface_for_pose(&mut speak_hud.surface, &committed, 1);
                        (speak_hud.surface.width(), speak_hud.surface.height())
                    }
                    HudKind::Translate => {
                        cur_translate_pose = committed;
                        maybe_resize_surface_for_pose(&mut translate_hud.surface, &committed, 1);
                        (translate_hud.surface.width(), translate_hud.surface.height())
                    }
                };
                *config_dirty_since.borrow_mut() = Some(Instant::now());
                #[cfg(windows)]
                desktop_settings.sync_pose_view(&config.borrow(), cur_speak, cur_translate);
                info!(
                    ?hud,
                    width = committed.width_meters,
                    aspect = committed.aspect_ratio,
                    tex_w = w,
                    tex_h = h,
                    "Committed HUD transform"
                );
            }

            // Update cursor overlay and forward pointer events only when not dragging
            if inter.forward_to_slint {
                vr.update_cursor(hit.as_ref())?;

                if let Some(h) = hit {
                    if hovered_hud != Some(h.hud) {
                        if let Some(prev) = hovered_hud {
                            match prev {
                                HudKind::Speak => speak_hud.surface.inject_pointer_exited(),
                                HudKind::Translate => translate_hud.surface.inject_pointer_exited(),
                            }
                        }
                        hovered_hud = Some(h.hud);
                    }

                    let hand_state = match h.hand {
                        Hand::Left => input.left,
                        Hand::Right => input.right,
                    };

                    let surface = match h.hud {
                        HudKind::Speak => &speak_hud.surface,
                        HudKind::Translate => &translate_hud.surface,
                    };
                    let x = h.u * surface.width() as f32;
                    let y = (1.0 - h.v) * surface.height() as f32;
                    surface.inject_pointer_moved(x, y);
                    if hand_state.ui_click_changed {
                        if hand_state.ui_click {
                            debug!(hud = ?h.hud, hand = ?h.hand, x, y, "Inject Slint PointerPressed");
                            surface.inject_pointer_pressed(x, y);
                        } else {
                            debug!(hud = ?h.hud, hand = ?h.hand, x, y, "Inject Slint PointerReleased");
                            surface.inject_pointer_released(x, y);
                        }
                    }
                } else if let Some(prev) = hovered_hud.take() {
                    match prev {
                        HudKind::Speak => speak_hud.surface.inject_pointer_exited(),
                        HudKind::Translate => translate_hud.surface.inject_pointer_exited(),
                    }
                }
            } else {
                vr.update_cursor(None)?;
                if let Some(prev) = hovered_hud.take() {
                    match prev {
                        HudKind::Speak => speak_hud.surface.inject_pointer_exited(),
                        HudKind::Translate => translate_hud.surface.inject_pointer_exited(),
                    }
                }
            }

            if cur_speak {
                upload_if_dirty(
                    &mut vr,
                    HudKind::Speak,
                    &mut speak_hud.surface,
                    &mut speak_upload_state,
                );
            }
            if cur_translate {
                upload_if_dirty(
                    &mut vr,
                    HudKind::Translate,
                    &mut translate_hud.surface,
                    &mut translate_upload_state,
                );
            }

            // Debounced atomic config persistence
            let should_save = config_dirty_since
                .borrow()
                .map_or(false, |t| t.elapsed() >= CONFIG_SAVE_DEBOUNCE);
            if should_save {
                *config_dirty_since.borrow_mut() = None;
                if let Err(err) = config.borrow().save(&config_path) {
                    warn!(%err, "Failed to persist config.json");
                } else {
                    info!(path = %config_path.display(), "Saved updated HUD layout to config.json");
                }
            }

            thread::sleep(Duration::from_millis(16)); // ~60Hz while HUD is visible
        } else {
            vr.update_cursor(None)?;
            let should_save = config_dirty_since
                .borrow()
                .map_or(false, |t| t.elapsed() >= CONFIG_SAVE_DEBOUNCE);
            if should_save {
                *config_dirty_since.borrow_mut() = None;
                let _ = config.borrow().save(&config_path);
            }
            thread::sleep(Duration::from_millis(16)); // Keep desktop settings window responsive
        }
    }

    translate_ctrl.shutdown();
    speak_ctrl.shutdown();

    // Flush any pending debounced config save on shutdown
    if config_dirty_since.borrow().is_some() {
        if let Err(err) = config.borrow().save(&config_path) {
            warn!(%err, "Failed to flush config.json on shutdown");
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_pose(width_meters: f32, aspect_ratio: f32) -> WindowPose {
        WindowPose {
            offset_x: 0.0,
            offset_y: 0.0,
            offset_z: -0.9,
            pitch_deg: 0.0,
            yaw_deg: 0.0,
            width_meters,
            aspect_ratio,
        }
    }

    #[test]
    fn narrowing_keeps_pixel_height_stable_and_shrinks_width() {
        let wide = hud_pixel_size_for_pose(&make_pose(0.42, 2.4)); // 0.42m x 0.175m
        let narrow = hud_pixel_size_for_pose(&make_pose(0.25, 0.25 / 0.175)); // 0.25m x 0.175m
        assert_eq!(wide, (840, 350));
        assert_eq!(narrow, (500, 350));
    }

    #[test]
    fn large_hud_respects_pixel_budget_and_aspect_ratio() {
        let (w, h) = hud_pixel_size_for_pose(&make_pose(0.90, 1.0));
        assert!(w >= h);
        assert!((w as u64) * (h as u64) <= MAX_HUD_PIXELS as u64 + 2048);
        assert_eq!(w, h);
    }

    #[test]
    fn tiny_hud_respects_minimum_readable_dimensions() {
        let (w, h) = hud_pixel_size_for_pose(&make_pose(0.15, 1.0));
        assert!(w >= MIN_HUD_WIDTH_PX as u32);
        assert!(h >= MIN_HUD_HEIGHT_PX as u32);
        assert!(w >= h);
    }
}
