#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(windows)]
mod desktop_overlay;
mod preview;
#[cfg(windows)]
mod settings_desktop;
#[cfg(windows)]
mod speak_editor;
mod speak_session;
mod translate_session;
mod updater;
#[cfg(windows)]
mod vr_ime_bridge;

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use glam::Mat4;
use tracing::{debug, info, warn};
use vrc_core::{
    format_hotkey_button_badge, format_hotkey_display, logging, AppConfig,
    DesktopEditTranslateMode, DesktopWindowRect, HudKind, SharedUsageStore, UsageStats,
    WindowAnchorMode, WindowPose,
};
use vrc_openvr::math::{
    clamp_pose, level_world_anchor, pose_to_hmd_matrix34, pose_to_world_matrix34,
};
use vrc_openvr::{
    classify_hit_zone, Hand, InteractionController, OpenVrBackend, OpenVrError,
    SteamVrBindingSnapshot, SteamVrRuntime,
};
use vrc_render::{
    ComponentHandle, ModelRc, OffscreenSurface, SharedString, SpeakHudHost, SubtitleItem,
    TranslateHudHost, VecModel, VrcSlintPlatform,
};

#[cfg(windows)]
use crate::desktop_overlay::{
    is_nav_or_edit_vk, map_vk_to_slint_key, resolve_desktop_rect, DesktopHotkeyEvent,
    GlobalHotkeyHost, LayeredHudWindow, OverlayTextEvent,
};
#[cfg(windows)]
use crate::settings_desktop::{DesktopSettingsHost, SettingsAction};
#[cfg(windows)]
use crate::speak_editor::{DraftSyncHint, SpeakDraftEditor};
use crate::speak_session::{SpeakCommand, SpeakController, SpeakTranslateTargets};
use crate::translate_session::{TranslateCommand, TranslateController};
#[cfg(windows)]
use crate::vr_ime_bridge::VrImeBridge;

const HUD_PIXELS_PER_METER: f32 = 2000.0;
const MIN_HUD_WIDTH_PX: f32 = 440.0;
const MIN_HUD_HEIGHT_PX: f32 = 240.0;
const MAX_HUD_WIDTH_PX: f32 = 1024.0;
const MAX_HUD_PIXELS: f32 = 520_000.0; // ~2.08 MB RGBA8, safely within SteamVR SetOverlayRaw IPC limits
/// Additional vertical pixel height appended below Speak HUD when the integrated VR virtual
/// keyboard drawer is expanded (`332px` drawer panel + `10px` outer VerticalLayout spacing).
const VR_KEYBOARD_DRAWER_PX: u32 = 342;
pub(crate) const LIVE_RESIZE_INTERVAL: Duration = Duration::from_millis(80);
pub(crate) const LIVE_RESIZE_MIN_DELTA_PX: u32 = 16;
pub(crate) const CONFIG_SAVE_DEBOUNCE: Duration = Duration::from_millis(500);

#[cfg(windows)]
pub(crate) enum VrKbAction {
    ToggleDrawer,
    DraftAreaPressed,
    Key { vk: u16, shift: bool },
    DirectText(String),
    Newline,
    SelectCandidate(usize),
    PageCandidates(bool),
    ToggleImeMode,
    CycleLang,
}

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

fn speak_drawer_local_up(pose: &WindowPose) -> glam::Vec3 {
    let rot = glam::Quat::from_euler(
        glam::EulerRot::YXZ,
        pose.yaw_deg.to_radians(),
        pose.pitch_deg.to_radians(),
        0.0,
    );
    rot * glam::Vec3::Y
}

/// Convert the saved collapsed Speak `base_pose` into runtime `(surface_w, surface_h)` and
/// `display_pose` when the integrated VR virtual keyboard drawer is open or closed.
///
/// Expanding appends `VR_KEYBOARD_DRAWER_PX` vertically while keeping `width_meters` fixed
/// and shifts the overlay center downward along the HUD's local `-Y` axis by `ΔH / 2`, so the
/// upper Speak panel stays locked in 3D space without jumping.
pub(crate) fn speak_display_layout(base_pose: &WindowPose, kb_open: bool) -> ((u32, u32), WindowPose) {
    let (base_w, base_h) = hud_pixel_size_for_pose(base_pose);
    if !kb_open {
        return ((base_w, base_h), *base_pose);
    }
    let exp_h = base_h + VR_KEYBOARD_DRAWER_PX;
    let delta_h_m = base_pose.width_meters * (VR_KEYBOARD_DRAWER_PX as f32 / base_w as f32);
    let shift = speak_drawer_local_up(base_pose) * (-0.5 * delta_h_m);
    let mut display = *base_pose;
    display.offset_x += shift.x;
    display.offset_y += shift.y;
    display.offset_z += shift.z;
    display.aspect_ratio = base_w as f32 / exp_h as f32;
    ((base_w, exp_h), display)
}

/// Recover the saved collapsed Speak `base_pose` from an interacted display pose (drag-move
/// or edge-resize while the VR keyboard drawer is open or closed).
pub(crate) fn recover_speak_base_pose(
    prev_base_pose: &WindowPose,
    display_pose: &WindowPose,
    kb_open: bool,
) -> WindowPose {
    if !kb_open {
        return clamp_pose(*display_pose);
    }
    let (_, prev_disp) = speak_display_layout(prev_base_pose, true);
    let moved_only = (display_pose.width_meters - prev_disp.width_meters).abs() < 1e-4
        && (display_pose.aspect_ratio - prev_disp.aspect_ratio).abs() < 1e-3;
    let base_aspect = if moved_only {
        prev_base_pose.aspect_ratio
    } else {
        let approx_base_w = (display_pose.width_meters * HUD_PIXELS_PER_METER)
            .clamp(MIN_HUD_WIDTH_PX, MAX_HUD_WIDTH_PX);
        let drawer_h_m =
            display_pose.width_meters * (VR_KEYBOARD_DRAWER_PX as f32 / approx_base_w);
        let disp_h_m = display_pose.width_meters / display_pose.aspect_ratio.max(0.5);
        let base_h_m = (disp_h_m - drawer_h_m).max(display_pose.width_meters / 3.5);
        (display_pose.width_meters / base_h_m).clamp(1.0, 3.5)
    };
    let (new_base_w, _) = hud_pixel_size_for_pose(&WindowPose {
        width_meters: display_pose.width_meters,
        aspect_ratio: base_aspect,
        ..*display_pose
    });
    let delta_h_m = display_pose.width_meters * (VR_KEYBOARD_DRAWER_PX as f32 / new_base_w as f32);
    let unshift = speak_drawer_local_up(display_pose) * (0.5 * delta_h_m);
    clamp_pose(WindowPose {
        offset_x: display_pose.offset_x + unshift.x,
        offset_y: display_pose.offset_y + unshift.y,
        offset_z: display_pose.offset_z + unshift.z,
        pitch_deg: display_pose.pitch_deg,
        yaw_deg: display_pose.yaw_deg,
        width_meters: display_pose.width_meters,
        aspect_ratio: base_aspect,
    })
}

pub(crate) fn maybe_resize_speak_surface_for_layout(
    surface: &mut OffscreenSurface,
    base_pose: &WindowPose,
    kb_open: bool,
    min_delta_px: u32,
) -> bool {
    let ((target_w, target_h), _) = speak_display_layout(base_pose, kb_open);
    let dw = surface.width().abs_diff(target_w);
    let dh = surface.height().abs_diff(target_h);
    if dw >= min_delta_px || dh >= min_delta_px {
        debug!(
            old_w = surface.width(),
            old_h = surface.height(),
            new_w = target_w,
            new_h = target_h,
            kb_open,
            "Resizing Speak HUD offscreen buffer"
        );
        surface.resize(target_w, target_h);
        true
    } else {
        false
    }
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

fn settings_pose_from_cfg(cfg: &AppConfig, aspect_ratio: f32) -> WindowPose {
    clamp_pose(WindowPose {
        offset_x: cfg.windows.settings.offset_x,
        offset_y: cfg.windows.settings.offset_y,
        offset_z: cfg.windows.settings.offset_z,
        pitch_deg: cfg.windows.settings.pitch_deg,
        yaw_deg: cfg.windows.settings.yaw_deg,
        width_meters: cfg.windows.settings.width_meters,
        aspect_ratio: aspect_ratio.clamp(1.0, 2.5),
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
        HudKind::Settings => {
            cfg.windows.settings.offset_x = pose.offset_x;
            cfg.windows.settings.offset_y = pose.offset_y;
            cfg.windows.settings.offset_z = pose.offset_z;
            cfg.windows.settings.pitch_deg = pose.pitch_deg;
            cfg.windows.settings.yaw_deg = pose.yaw_deg;
            cfg.windows.settings.width_meters = pose.width_meters;
        }
    }
}

/// Convert VR thumbstick Y axis (`-1.0..=1.0`) to smooth Slint scroll delta (px per ~60Hz frame).
fn thumbstick_scroll_delta(raw_y: f32) -> f32 {
    const DEADZONE: f32 = 0.18;
    const MAX_PX_PER_FRAME: f32 = 22.0;
    let abs = raw_y.abs();
    if abs <= DEADZONE {
        return 0.0;
    }
    let norm = ((abs - DEADZONE) / (1.0 - DEADZONE)).clamp(0.0, 1.0);
    let curved = norm * (0.35 + 0.65 * norm);
    raw_y.signum() * curved * MAX_PX_PER_FRAME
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

#[cfg(windows)]
fn upload_settings_if_dirty(
    vr: &mut SteamVrRuntime,
    desktop_settings: &mut DesktopSettingsHost,
    state: &mut HudUploadState,
) {
    if let Some(retry_at) = state.next_retry_at {
        if Instant::now() < retry_at {
            return;
        }
    }
    let Some((w, h, rgba)) = desktop_settings.render_and_take_vr_rgba() else {
        return;
    };
    let byte_len = rgba.len();
    let upload_res = vr.upload_hud_rgba(HudKind::Settings, w, h, rgba);
    match upload_res {
        Ok(()) => {
            if state.consecutive_failures > 0 {
                info!(
                    width = w,
                    height = h,
                    recovered_after = state.consecutive_failures,
                    "Settings VR overlay texture upload recovered"
                );
                state.consecutive_failures = 0;
            }
            state.next_retry_at = None;
        }
        Err(err) => {
            state.consecutive_failures = state.consecutive_failures.saturating_add(1);
            desktop_settings.mark_vr_upload_failed();
            let shift = (state.consecutive_failures - 1).min(4);
            let backoff_ms = (50u64 << shift).min(500);
            state.next_retry_at = Some(Instant::now() + Duration::from_millis(backoff_ms));
            if state.consecutive_failures <= 3 || state.consecutive_failures % 20 == 0 {
                warn!(
                    width = w,
                    height = h,
                    bytes = byte_len,
                    failures = state.consecutive_failures,
                    backoff_ms,
                    %err,
                    "Settings VR overlay upload failed; queued for retry"
                );
            }
        }
    }
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let debug_mode = args.iter().any(|a| a == "--debug");
    let preview_mode = args.iter().any(|a| a == "--preview" || a == "--desktop");
    let force_desktop_overlay = args.iter().any(|a| a == "--desktop-overlay");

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
    speak_hud
        .ui
        .set_send_translation_only(config.borrow().speak_provider.send_translation_only);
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
    let settings_btn_clicked = Rc::new(RefCell::new(false));
    let speak_drag_pressed = Rc::new(Cell::new(false));
    let translate_drag_pressed = Rc::new(Cell::new(false));
    let is_desktop_mode = Rc::new(RefCell::new(false));
    #[cfg(windows)]
    let speak_send_requested = Rc::new(Cell::new(false));
    #[cfg(windows)]
    let speak_clear_requested = Rc::new(Cell::new(false));
    #[cfg(windows)]
    let speak_draft_edited = Rc::new(Cell::new(false));
    #[cfg(windows)]
    let suppress_draft_edit = Rc::new(Cell::new(false));
    #[cfg(windows)]
    let speak_cursor_pos: Rc<Cell<Option<(i32, i32)>>> = Rc::new(Cell::new(None));
    #[cfg(windows)]
    let vr_kb_actions: Rc<RefCell<Vec<VrKbAction>>> = Rc::new(RefCell::new(Vec::new()));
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
        #[cfg(windows)]
        let send_flag = Rc::clone(&speak_send_requested);
        speak_hud.ui.on_send_clicked(move || {
            info!("Slint callback fired: SpeakHud::send_clicked");
            if let Some(ui) = ui_weak.upgrade() {
                #[cfg(windows)]
                if ui.get_editable_mode() {
                    send_flag.set(true);
                    return;
                }
                let text = ui.get_preview_text().to_string();
                if !text.trim().is_empty() {
                    let _ = cmd_tx.send(SpeakCommand::SendText(text));
                    ui.set_preview_text("".into());
                    ui.set_preview_translation_text("".into());
                    ui.set_preview_original_text("".into());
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
        let cfg = Rc::clone(&config);
        let dirty = Rc::clone(&config_dirty_since);
        speak_hud.ui.on_toggle_send_translation_only(move || {
            info!("Slint callback fired: SpeakHud::toggle_send_translation_only");
            if let Some(ui) = ui_weak.upgrade() {
                let next = !ui.get_send_translation_only();
                ui.set_send_translation_only(next);
                cfg.borrow_mut().speak_provider.send_translation_only = next;
                let _ = cmd_tx.send(SpeakCommand::SetSendTranslationOnly(next));
                *dirty.borrow_mut() = Some(Instant::now());
            }
        });
    }
    {
        let cmd_tx = speak_ctrl.command_sender();
        let ui_weak = speak_hud.ui.as_weak();
        #[cfg(windows)]
        let clear_flag = Rc::clone(&speak_clear_requested);
        speak_hud.ui.on_clear_clicked(move || {
            info!("Slint callback fired: SpeakHud::clear_clicked");
            if let Some(ui) = ui_weak.upgrade() {
                #[cfg(windows)]
                if ui.get_editable_mode() {
                    clear_flag.set(true);
                    return;
                }
                let _ = cmd_tx.send(SpeakCommand::Clear);
                ui.set_preview_text("".into());
                ui.set_preview_translation_text("".into());
                ui.set_preview_original_text("".into());
                ui.set_char_count(0);
            }
        });
    }
    #[cfg(windows)]
    {
        let q = Rc::clone(&vr_kb_actions);
        speak_hud.ui.on_toggle_vr_keyboard(move || {
            q.borrow_mut().push(VrKbAction::ToggleDrawer);
        });
        let q = Rc::clone(&vr_kb_actions);
        speak_hud.ui.on_draft_area_pressed(move || {
            q.borrow_mut().push(VrKbAction::DraftAreaPressed);
        });
        let q = Rc::clone(&vr_kb_actions);
        speak_hud.ui.on_vr_kb_key_clicked(move |vk, shift| {
            q.borrow_mut().push(VrKbAction::Key {
                vk: vk as u16,
                shift,
            });
        });
        let q = Rc::clone(&vr_kb_actions);
        speak_hud.ui.on_vr_kb_text_clicked(move |text| {
            q.borrow_mut().push(VrKbAction::DirectText(text.to_string()));
        });
        let q = Rc::clone(&vr_kb_actions);
        speak_hud.ui.on_vr_kb_newline_clicked(move || {
            q.borrow_mut().push(VrKbAction::Newline);
        });
        let q = Rc::clone(&vr_kb_actions);
        speak_hud.ui.on_vr_kb_select_candidate(move |idx| {
            if idx >= 0 {
                q.borrow_mut()
                    .push(VrKbAction::SelectCandidate(idx as usize));
            }
        });
        let q = Rc::clone(&vr_kb_actions);
        speak_hud.ui.on_vr_kb_page_candidates(move |next| {
            q.borrow_mut().push(VrKbAction::PageCandidates(next));
        });
        let q = Rc::clone(&vr_kb_actions);
        speak_hud.ui.on_vr_kb_toggle_ime_mode(move || {
            q.borrow_mut().push(VrKbAction::ToggleImeMode);
        });
        let q = Rc::clone(&vr_kb_actions);
        speak_hud.ui.on_vr_kb_cycle_lang(move || {
            q.borrow_mut().push(VrKbAction::CycleLang);
        });
    }
    #[cfg(windows)]
    {
        let edited_flag = Rc::clone(&speak_draft_edited);
        let suppress_flag = Rc::clone(&suppress_draft_edit);
        speak_hud.ui.on_draft_edited(move |_text| {
            if !suppress_flag.get() {
                edited_flag.set(true);
            }
        });
    }
    #[cfg(windows)]
    {
        let cursor_cell = Rc::clone(&speak_cursor_pos);
        speak_hud.ui.on_draft_cursor_changed(move |x, y| {
            cursor_cell.set(Some((x.round() as i32, y.round() as i32)));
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
        let desktop_flag = Rc::clone(&is_desktop_mode);
        speak_hud.ui.on_toggle_lock(move || {
            info!("Slint callback fired: SpeakHud::toggle_lock");
            if let Some(ui) = ui_weak.upgrade() {
                let next = !ui.get_locked();
                ui.set_locked(next);
                if *desktop_flag.borrow() {
                    cfg.borrow_mut().desktop.speak.locked = next;
                } else {
                    cfg.borrow_mut().windows.speak.locked = next;
                }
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
        let desktop_flag = Rc::clone(&is_desktop_mode);
        translate_hud.ui.on_toggle_lock(move || {
            info!("Slint callback fired: TranslateHud::toggle_lock");
            if let Some(ui) = ui_weak.upgrade() {
                let next = !ui.get_locked();
                ui.set_locked(next);
                if *desktop_flag.borrow() {
                    cfg.borrow_mut().desktop.translate.locked = next;
                } else {
                    cfg.borrow_mut().windows.translate.locked = next;
                }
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
    {
        let flag = Rc::clone(&settings_btn_clicked);
        speak_hud.ui.on_settings_clicked(move || {
            info!("Slint callback fired: SpeakHud::settings_clicked");
            *flag.borrow_mut() = true;
        });
    }
    {
        let flag = Rc::clone(&settings_btn_clicked);
        translate_hud.ui.on_settings_clicked(move || {
            info!("Slint callback fired: TranslateHud::settings_clicked");
            *flag.borrow_mut() = true;
        });
    }
    {
        let flag = Rc::clone(&speak_drag_pressed);
        speak_hud.ui.on_drag_surface_pressed(move || {
            flag.set(true);
        });
    }
    {
        let flag = Rc::clone(&translate_drag_pressed);
        translate_hud.ui.on_drag_surface_pressed(move || {
            flag.set(true);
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
                settings_btn_clicked,
                speak_drag_pressed,
                translate_drag_pressed,
                speak_send_requested,
                speak_clear_requested,
                speak_draft_edited,
                suppress_draft_edit,
                vr_kb_actions,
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
    let vr_opt = if force_desktop_overlay {
        info!("--desktop-overlay flag set; skipping SteamVR and starting Desktop Mode");
        None
    } else {
        match SteamVrRuntime::connect(&assets_dir) {
            Ok(rt) => Some(rt),
            Err(OpenVrError::NotRunning) => {
                info!("SteamVR is not running; entering VRChat Desktop Mode with floating overlays");
                None
            }
            Err(err) => {
                warn!(%err, "Could not attach to SteamVR; falling back to Desktop Mode");
                None
            }
        }
    };

    // If SteamVR is not running (VRChat Desktop Mode), run the full floating overlay + hotkey loop.
    let Some(mut vr) = vr_opt else {
        #[cfg(windows)]
        {
            *is_desktop_mode.borrow_mut() = true;
            desktop_settings.set_desktop_mode_active(true);

            let (speak_rect_cfg, translate_rect_cfg, desktop_opacity, desktop_topmost) = {
                let cfg = config.borrow();
                (
                    cfg.desktop.speak.clone(),
                    cfg.desktop.translate.clone(),
                    cfg.desktop.opacity,
                    cfg.desktop.always_on_top,
                )
            };

            let mut speak_overlay = LayeredHudWindow::create(
                HudKind::Speak,
                &speak_rect_cfg,
                desktop_opacity,
                desktop_topmost,
            )?;
            let mut translate_overlay = LayeredHudWindow::create(
                HudKind::Translate,
                &translate_rect_cfg,
                desktop_opacity,
                desktop_topmost,
            )?;

            let (sw, sh) = speak_overlay.size();
            speak_hud.surface.resize(sw, sh);
            speak_hud.ui.set_locked(speak_rect_cfg.locked);
            speak_hud.ui.set_editable_mode(true);
            let _ = speak_hud.surface.render_if_needed();

            let (tw, th) = translate_overlay.size();
            translate_hud.surface.resize(tw, th);
            translate_hud.ui.set_locked(translate_rect_cfg.locked);
            let _ = translate_hud.surface.render_if_needed();

            let mut hotkeys = GlobalHotkeyHost::create()?;
            let hk_warnings = hotkeys.apply_config(&config.borrow().desktop);
            {
                let cfg = config.borrow();
                speak_hud.ui.set_send_hotkey_hint(
                    format_hotkey_button_badge(&cfg.desktop.hotkey_send_chatbox).into(),
                );
                speak_hud.ui.set_clear_hotkey_hint(
                    format_hotkey_button_badge(&cfg.desktop.hotkey_clear_draft).into(),
                );
            }
            if hk_warnings.is_empty() {
                let cfg = config.borrow();
                let sk = format_hotkey_display(&cfg.desktop.hotkey_toggle_speak);
                let tk = format_hotkey_display(&cfg.desktop.hotkey_toggle_translate);
                desktop_settings.set_banner(
                    format!(
                        "桌面模式已就绪：按 {} 开关语音转文字、{} 开关翻译（可在「桌面模式设置」修改）",
                        sk, tk
                    ),
                    1,
                );
            } else {
                desktop_settings.set_banner(
                    format!("桌面模式已就绪（部分热键冲突：{}）", hk_warnings.join("；")),
                    3,
                );
            }
            desktop_settings.sync_pose_view(
                &config.borrow(),
                *speak_visible.borrow(),
                *translate_visible.borrow(),
            );

            let cmd_tx = speak_ctrl.command_sender();
            let tr_cmd_tx = translate_ctrl.command_sender();
            let max_chars = config.borrow().osc.max_chars_per_message.max(1);
            let mut speak_editor = SpeakDraftEditor::new(Rc::clone(&suppress_draft_edit));
            let _ = cmd_tx.send(SpeakCommand::SetManualEditMode {
                enabled: true,
                translate_mode: config.borrow().desktop.edit_translate_mode,
            });
            speak_overlay.set_text_edit_enabled(
                *speak_visible.borrow()
                    && !speak_rect_cfg.locked
                    && (!speak_hud.ui.get_auto_send()
                        || speak_hud.ui.get_preview_text().is_empty()),
            );
            let mut applied_speak_vis = false;
            let mut applied_translate_vis = false;
            let mut applied_speak_lock = speak_rect_cfg.locked;
            let mut applied_translate_lock = translate_rect_cfg.locked;
            let mut applied_auto_send = speak_hud.ui.get_auto_send();
            let mut speak_resize_hl = false;
            let mut translate_resize_hl = false;

            let dispatch_draft_sync = |hint: DraftSyncHint| {
                if let Some(reached) = hint.limit_reached_changed {
                    let _ = cmd_tx.send(SpeakCommand::SetManualLimitReached(reached));
                }
                if let Some(text) = hint.draft_text {
                    let _ = cmd_tx.send(SpeakCommand::SyncManualDraft {
                        text,
                        translate_now: hint.translate_now,
                        translate_debounced: hint.translate_debounced,
                    });
                }
            };

            let mut quit_for_update = false;
            while !desktop_settings.is_closed() && !quit_for_update {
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
                            desktop_settings.set_banner("当前为桌面模式，VR 世界锚定仅在 SteamVR 中生效", 0);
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
                                    HudKind::Settings => {
                                        cfg.windows.settings = def.windows.settings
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
                                "已重置所选 VR 窗口坐标并保存",
                            );
                        }
                        SettingsAction::OpenSteamVrBindings => {
                            desktop_settings.set_banner("未检测到 SteamVR，请先启动 SteamVR 再打开绑定页面", 3);
                        }
                        SettingsAction::ToggleSteamVrAutoLaunch => {
                            desktop_settings.set_banner("未检测到 SteamVR，请先启动 SteamVR 再设置自动启动", 3);
                        }
                        SettingsAction::VrKeyboardDefaultOpenChanged(enabled) => {
                            *config_dirty_since.borrow_mut() = Some(Instant::now());
                            desktop_settings.set_banner(
                                if enabled {
                                    "已设置 VR 模式打开 Speak 窗口时默认展开虚拟键盘（启动 SteamVR 后生效）"
                                } else {
                                    "已设置 VR 模式打开 Speak 窗口时默认收起虚拟键盘（启动 SteamVR 后生效）"
                                },
                                1,
                            );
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
                                "模型与翻译配置已保存并热生效",
                            );
                        }
                        SettingsAction::AudioSaved { audio } => {
                            let _ = cmd_tx.send(SpeakCommand::UpdateAudioConfig(audio.clone()));
                            let _ = tr_cmd_tx.send(TranslateCommand::UpdateAudioConfig(audio));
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
                        SettingsAction::ToggleDesktopHud(hud) => {
                            match hud {
                                HudKind::Speak => {
                                    let mut v = speak_visible.borrow_mut();
                                    *v = !*v;
                                    info!(visible = *v, "Desktop console toggled Speak overlay");
                                }
                                HudKind::Translate => {
                                    let mut v = translate_visible.borrow_mut();
                                    *v = !*v;
                                    info!(visible = *v, "Desktop console toggled Translate overlay");
                                }
                                HudKind::Settings => {
                                    desktop_settings.bring_to_front();
                                }
                            }
                        }
                        SettingsAction::ToggleDesktopClickThrough => {
                            let next_locked =
                                !(speak_hud.ui.get_locked() || translate_hud.ui.get_locked());
                            speak_hud.ui.set_locked(next_locked);
                            translate_hud.ui.set_locked(next_locked);
                            {
                                let mut cfg = config.borrow_mut();
                                cfg.desktop.speak.locked = next_locked;
                                cfg.desktop.translate.locked = next_locked;
                            }
                            *config_dirty_since.borrow_mut() = Some(Instant::now());
                            desktop_settings.set_banner(
                                if next_locked {
                                    "悬浮窗已锁定（鼠标穿透，不影响 VRChat 视角）"
                                } else {
                                    "悬浮窗已解锁（可拖拽移动、拉边缩放和点击按钮）"
                                },
                                1,
                            );
                        }
                        SettingsAction::DesktopHotkeyRecordingChanged(recording) => {
                            let warnings = hotkeys.set_suspended(recording);
                            if !recording && !warnings.is_empty() {
                                desktop_settings.set_banner(warnings.join("；"), 3);
                            }
                        }
                        SettingsAction::DesktopHotkeysChanged => {
                            let warnings = hotkeys.apply_config(&config.borrow().desktop);
                            {
                                let cfg = config.borrow();
                                speak_hud.ui.set_send_hotkey_hint(
                                    format_hotkey_button_badge(&cfg.desktop.hotkey_send_chatbox)
                                        .into(),
                                );
                                speak_hud.ui.set_clear_hotkey_hint(
                                    format_hotkey_button_badge(&cfg.desktop.hotkey_clear_draft)
                                        .into(),
                                );
                            }
                            *config_dirty_since.borrow_mut() = Some(Instant::now());
                            if !warnings.is_empty() {
                                desktop_settings.set_banner(warnings.join("；"), 3);
                            }
                        }
                        SettingsAction::DesktopOpacityChanged(opacity) => {
                            speak_overlay.set_opacity(opacity);
                            translate_overlay.set_opacity(opacity);
                            *config_dirty_since.borrow_mut() = Some(Instant::now());
                        }
                        SettingsAction::DesktopAlwaysOnTopChanged(topmost) => {
                            speak_overlay.set_always_on_top(topmost);
                            translate_overlay.set_always_on_top(topmost);
                            *config_dirty_since.borrow_mut() = Some(Instant::now());
                            desktop_settings.set_banner(
                                if topmost {
                                    "已开启桌面悬浮窗始终置顶"
                                } else {
                                    "已关闭桌面悬浮窗始终置顶"
                                },
                                1,
                            );
                        }
                        SettingsAction::DesktopEditTranslateModeChanged(mode) => {
                            let _ = cmd_tx.send(SpeakCommand::SetManualEditMode {
                                enabled: true,
                                translate_mode: mode,
                            });
                            *config_dirty_since.borrow_mut() = Some(Instant::now());
                            let msg = match mode {
                                DesktopEditTranslateMode::AutoDebounce => {
                                    "Speak 手动编辑已切换为「停手自动重译（实时预览）」"
                                }
                                DesktopEditTranslateMode::OnSendOnly => {
                                    "Speak 手动编辑已切换为「仅在发送时翻译（省 Token）」"
                                }
                            };
                            desktop_settings.set_banner(msg, 1);
                        }
                        SettingsAction::ResetDesktopWindow(hud) => {
                            let def_rect = match hud {
                                HudKind::Speak => DesktopWindowRect::speak_default(),
                                HudKind::Translate | HudKind::Settings => {
                                    DesktopWindowRect::translate_default()
                                }
                            };
                            let (rx, ry, rw, rh) = resolve_desktop_rect(hud, &def_rect);
                            {
                                let mut cfg = config.borrow_mut();
                                match hud {
                                    HudKind::Speak => {
                                        cfg.desktop.speak = def_rect;
                                        speak_hud.ui.set_locked(false);
                                        speak_overlay.set_rect(rx, ry, rw, rh, &mut speak_hud.surface);
                                    }
                                    HudKind::Translate => {
                                        cfg.desktop.translate = def_rect;
                                        translate_hud.ui.set_locked(false);
                                        translate_overlay.set_rect(
                                            rx,
                                            ry,
                                            rw,
                                            rh,
                                            &mut translate_hud.surface,
                                        );
                                    }
                                    HudKind::Settings => {}
                                }
                            }
                            *config_dirty_since.borrow_mut() = None;
                            desktop_settings.sync_pose_view(
                                &config.borrow(),
                                *speak_visible.borrow(),
                                *translate_visible.borrow(),
                            );
                            desktop_settings.persist_and_report(
                                &config.borrow(),
                                &config_path,
                                "已重置所选桌面悬浮窗位置与尺寸",
                            );
                        }
                        SettingsAction::CloseVrOverlay => {}
                        SettingsAction::QuitForUpdate => {
                            info!("Exiting desktop mode to apply downloaded update");
                            quit_for_update = true;
                            break;
                        }
                    }
                }
                if quit_for_update {
                    break;
                }

                if *settings_btn_clicked.borrow() {
                    *settings_btn_clicked.borrow_mut() = false;
                    desktop_settings.bring_to_front();
                }

                // Dynamically activate contextual Send / Clear hotkeys when VRChat or Speak HUD
                // has focus (or cursor is interacting with the unlocked Speak overlay), Speak HUD
                // is visible, auto-send is off, a draft is waiting, AND the user is NOT actively
                // editing inside the Speak text input (so Backspace/Enter work normally while typing).
                let cur_auto_send = speak_hud.ui.get_auto_send();
                let speak_editing_focused =
                    speak_overlay.has_focus() && !cur_auto_send && !speak_hud.ui.get_locked();
                let has_pending_draft = if !cur_auto_send {
                    !speak_editor.clean_draft_text(&speak_hud).trim().is_empty()
                } else {
                    !speak_hud.ui.get_preview_text().trim().is_empty()
                };
                let draft_hotkeys_active = *speak_visible.borrow()
                    && !cur_auto_send
                    && !speak_editing_focused
                    && has_pending_draft
                    && (hotkeys.is_vrchat_or_hwnd_foreground(speak_overlay.hwnd_raw())
                        || speak_overlay.is_hovered());
                hotkeys.sync_draft_hotkeys(draft_hotkeys_active);

                // Process system-wide & contextual desktop hotkeys (work even while VRChat has focus)
                for hk in hotkeys.drain_events() {
                    match hk {
                        DesktopHotkeyEvent::ToggleSpeak => {
                            let mut v = speak_visible.borrow_mut();
                            *v = !*v;
                            info!(visible = *v, "Global hotkey toggled desktop Speak overlay");
                        }
                        DesktopHotkeyEvent::ToggleTranslate => {
                            let mut v = translate_visible.borrow_mut();
                            *v = !*v;
                            info!(visible = *v, "Global hotkey toggled desktop Translate overlay");
                        }
                        DesktopHotkeyEvent::ToggleClickThrough => {
                            let next_locked =
                                !(speak_hud.ui.get_locked() || translate_hud.ui.get_locked());
                            speak_hud.ui.set_locked(next_locked);
                            translate_hud.ui.set_locked(next_locked);
                            {
                                let mut cfg = config.borrow_mut();
                                cfg.desktop.speak.locked = next_locked;
                                cfg.desktop.translate.locked = next_locked;
                            }
                            *config_dirty_since.borrow_mut() = Some(Instant::now());
                            info!(locked = next_locked, "Global hotkey toggled desktop click-through");
                            desktop_settings.set_banner(
                                if next_locked {
                                    "快捷键：悬浮窗已锁定（鼠标穿透）"
                                } else {
                                    "快捷键：悬浮窗已解锁（可拖拽与点击）"
                                },
                                1,
                            );
                        }
                        DesktopHotkeyEvent::SendChatbox => {
                            if *speak_visible.borrow() && !speak_hud.ui.get_auto_send() {
                                let text = speak_editor.clean_draft_text(&speak_hud);
                                if !text.trim().is_empty() {
                                    let _ = cmd_tx.send(SpeakCommand::SendManualDraft(text));
                                    speak_editor.clear_all(&speak_hud);
                                    hotkeys.sync_draft_hotkeys(false);
                                    info!("Contextual desktop hotkey sent Speak draft to Chatbox");
                                }
                            }
                        }
                        DesktopHotkeyEvent::ClearDraft => {
                            if *speak_visible.borrow() && !speak_hud.ui.get_auto_send() {
                                if !speak_editor.clean_draft_text(&speak_hud).trim().is_empty() {
                                    let _ = cmd_tx.send(SpeakCommand::Clear);
                                    speak_editor.clear_all(&speak_hud);
                                    hotkeys.sync_draft_hotkeys(false);
                                    info!("Contextual desktop hotkey cleared Speak draft");
                                }
                            }
                        }
                    }
                }

                let cur_speak = *speak_visible.borrow();
                let cur_translate = *translate_visible.borrow();
                let mut status_dirty = false;

                if cur_speak != applied_speak_vis {
                    if !cur_speak {
                        speak_editor.cancel_ime_preedit(&speak_hud);
                        speak_hud.ui.invoke_clear_draft_focus();
                        speak_hud.ui.set_editor_focused(false);
                    } else {
                        speak_editor.clear_all(&speak_hud);
                    }
                    speak_overlay.set_visible(cur_speak);
                    applied_speak_vis = cur_speak;
                    status_dirty = true;
                }
                if cur_translate != applied_translate_vis {
                    translate_overlay.set_visible(cur_translate);
                    applied_translate_vis = cur_translate;
                    status_dirty = true;
                }

                let cur_speak_lock = speak_hud.ui.get_locked();
                if cur_speak_lock != applied_speak_lock {
                    applied_speak_lock = cur_speak_lock;
                    if cur_speak_lock {
                        speak_editor.cancel_ime_preedit(&speak_hud);
                        speak_hud.ui.invoke_clear_draft_focus();
                        speak_hud.ui.set_editor_focused(false);
                    }
                    speak_overlay.set_click_through(cur_speak_lock, &speak_hud.surface);
                    status_dirty = true;
                    if cur_speak_lock {
                        let hk = format_hotkey_display(
                            &config.borrow().desktop.hotkey_toggle_click_through,
                        );
                        desktop_settings.set_banner(
                            format!("Speak 悬浮窗已锁定穿透（按 {} 或在控制台解锁）", hk),
                            0,
                        );
                    }
                }

                let cur_auto_send_now = speak_hud.ui.get_auto_send();
                if cur_auto_send_now != applied_auto_send {
                    applied_auto_send = cur_auto_send_now;
                    if cur_auto_send_now {
                        // Switching to auto-send ON: leave edit mode and return focus to VRChat.
                        speak_editor.cancel_ime_preedit(&speak_hud);
                        speak_hud.ui.invoke_clear_draft_focus();
                        speak_hud.ui.set_editor_focused(false);
                        if speak_overlay.has_focus() {
                            speak_overlay.exit_text_edit_and_restore_focus();
                        }
                        speak_editor.clear_all(&speak_hud);
                    } else {
                        // Switching to manual editable mode: seed draft from any visible preview.
                        speak_editor.seed_from_preview(&speak_hud);
                        let seed = speak_editor.clean_draft_text(&speak_hud);
                        if !seed.trim().is_empty() {
                            let _ = cmd_tx.send(SpeakCommand::SyncManualDraft {
                                text: seed,
                                translate_now: true,
                                translate_debounced: false,
                            });
                        }
                    }
                }

                let cur_translate_lock = translate_hud.ui.get_locked();
                if cur_translate_lock != applied_translate_lock {
                    applied_translate_lock = cur_translate_lock;
                    translate_overlay.set_click_through(cur_translate_lock, &translate_hud.surface);
                    status_dirty = true;
                    if cur_translate_lock {
                        let hk = format_hotkey_display(
                            &config.borrow().desktop.hotkey_toggle_click_through,
                        );
                        desktop_settings.set_banner(
                            format!("Translate 悬浮窗已锁定穿透（按 {} 或在控制台解锁）", hk),
                            0,
                        );
                    }
                }

                if status_dirty {
                    desktop_settings.sync_pose_view(&config.borrow(), cur_speak, cur_translate);
                }

                // Drive live audio capture + Bailian STT / LiveTranslate sessions BEFORE overlay tick
                // so any incoming auto-send speech immediately disarms an empty armed editor cursor.
                speak_ctrl.set_listening(cur_speak, &speak_hud);
                let _ = speak_ctrl.poll_ui(&speak_hud);
                if let Some(tr_text) = speak_ctrl.take_manual_translation_text() {
                    speak_editor.set_cached_translation(tr_text);
                    if !cur_auto_send_now {
                        speak_editor.sync_hud_counters(&speak_hud);
                    }
                }
                let speech_chunks = speak_ctrl.take_speech_chunks();
                if !cur_auto_send_now && !speech_chunks.is_empty() {
                    let translation_only = speak_hud.ui.get_send_translation_only()
                        && (speak_hud.ui.get_translate_en()
                            || speak_hud.ui.get_translate_ja()
                            || speak_hud.ui.get_translate_ko());
                    for (sid, text, is_final) in speech_chunks {
                        let hint = speak_editor.on_speech_chunk(
                            &speak_hud,
                            sid,
                            &text,
                            is_final,
                            max_chars,
                            translation_only,
                        );
                        dispatch_draft_sync(hint);
                    }
                }
                if let Some(snap) = speak_ctrl.take_usage_update() {
                    desktop_settings.update_usage(&snap);
                }

                // When auto-send is ON and speech transcript enters the box, immediately disable
                // the armed typing cursor so the user cannot edit text about to auto-send.
                let auto_send_speech_active =
                    cur_auto_send_now && !speak_hud.ui.get_preview_text().is_empty();
                if auto_send_speech_active
                    && (speak_overlay.has_focus()
                        || speak_hud.ui.get_editor_focused()
                        || speak_hud.ui.invoke_draft_has_focus())
                {
                    speak_editor.cancel_ime_preedit(&speak_hud);
                    speak_hud.ui.invoke_clear_draft_focus();
                    speak_hud.ui.set_editor_focused(false);
                    speak_overlay.exit_text_edit_and_restore_focus();
                    speak_draft_edited.set(false);
                    debug!("Incoming auto-send speech disarmed empty Speak input cursor");
                }

                let text_edit_allowed =
                    cur_speak && !cur_speak_lock && (!cur_auto_send_now || !auto_send_speech_active);
                speak_overlay.set_text_edit_enabled(text_edit_allowed);
                if text_edit_allowed {
                    speak_overlay.set_edit_rect(
                        speak_hud.ui.get_edit_area_x(),
                        speak_hud.ui.get_edit_area_y(),
                        speak_hud.ui.get_edit_area_width(),
                        speak_hud.ui.get_edit_area_height(),
                    );
                } else {
                    speak_overlay.set_edit_rect(0.0, 0.0, 0.0, 0.0);
                }
                if let Some((cx, cy)) = speak_cursor_pos.take() {
                    speak_overlay.set_ime_caret_pos(cx, cy);
                }

                translate_ctrl.set_listening(cur_translate);
                let _ = translate_ctrl.poll_ui(&translate_hud);
                if let Some(snap) = translate_ctrl.take_usage_update() {
                    desktop_settings.update_usage(&snap);
                }

                // Tick & render floating layered desktop overlays
                let s_res = speak_overlay.tick(&mut speak_hud.surface, &speak_drag_pressed);
                if s_res.resize_highlight != speak_resize_hl {
                    speak_resize_hl = s_res.resize_highlight;
                    speak_hud.ui.set_resize_highlight(speak_resize_hl);
                }
                if let Some((x, y, w, h)) = s_res.committed_rect {
                    let mut cfg = config.borrow_mut();
                    cfg.desktop.speak.x = Some(x);
                    cfg.desktop.speak.y = Some(y);
                    cfg.desktop.speak.width = w;
                    cfg.desktop.speak.height = h;
                    *config_dirty_since.borrow_mut() = Some(Instant::now());
                }

                // Helper: when user starts typing in an empty box while auto-send is ON,
                // seamlessly uncheck auto-send and transition into manual edit mode without
                // losing the first keystroke or IME composition.
                let cur_auto_send_eff = Cell::new(cur_auto_send_now);
                let mut auto_uncheck_for_typing = |ui: &vrc_render::SpeakHud| {
                    if cur_auto_send_eff.get() {
                        cur_auto_send_eff.set(false);
                        applied_auto_send = false;
                        ui.set_auto_send(false);
                        config.borrow_mut().osc.auto_send = false;
                        *config_dirty_since.borrow_mut() = Some(Instant::now());
                        let _ = cmd_tx.send(SpeakCommand::SetAutoSend(false));
                        info!("User started typing in empty Speak box; automatically disabled auto-send and entered edit mode");
                    }
                };

                // Process desktop Speak text-editing, keyboard, & IMM32 IME events in strict FIFO order
                let mut submit_manual_draft = speak_send_requested.replace(false);
                let clear_manual_draft = speak_clear_requested.replace(false);
                for tev in s_res.text_events {
                    match tev {
                        OverlayTextEvent::FocusChanged(active) => {
                            speak_hud.ui.set_editor_focused(active);
                            if active {
                                speak_hud.ui.invoke_focus_draft();
                            } else {
                                speak_editor.cancel_ime_preedit(&speak_hud);
                                speak_hud.ui.invoke_clear_draft_focus();
                            }
                        }
                        OverlayTextEvent::EditorPointerDown => {
                            speak_editor.detach_voice_anchor();
                            speak_hud.ui.invoke_focus_draft();
                        }
                        OverlayTextEvent::KeyDown { vk, ctrl_down } => {
                            if !auto_send_speech_active {
                                if let Some(key) = map_vk_to_slint_key(vk, ctrl_down) {
                                    speak_hud.surface.inject_key_pressed(key);
                                    if is_nav_or_edit_vk(vk, ctrl_down) {
                                        speak_editor.detach_voice_anchor();
                                    }
                                }
                            }
                        }
                        OverlayTextEvent::KeyUp { vk, ctrl_down } => {
                            if !auto_send_speech_active {
                                if let Some(key) = map_vk_to_slint_key(vk, ctrl_down) {
                                    speak_hud.surface.inject_key_released(key);
                                }
                            }
                        }
                        OverlayTextEvent::NewlineRequested => {
                            if !auto_send_speech_active {
                                speak_editor.detach_voice_anchor();
                                let nl = vrc_render::SharedString::from("\n");
                                speak_hud.surface.inject_key_pressed(nl.clone());
                                speak_hud.surface.inject_key_released(nl);
                                if !speak_hud.ui.get_draft_text().is_empty() {
                                    auto_uncheck_for_typing(&speak_hud.ui);
                                }
                            }
                        }
                        OverlayTextEvent::CharInput(ch) => {
                            if !auto_send_speech_active {
                                speak_editor.detach_voice_anchor();
                                let s = vrc_render::SharedString::from(ch.to_string());
                                speak_hud.surface.inject_key_pressed(s.clone());
                                speak_hud.surface.inject_key_released(s);
                                if !speak_hud.ui.get_draft_text().is_empty() {
                                    auto_uncheck_for_typing(&speak_hud.ui);
                                }
                            }
                        }
                        OverlayTextEvent::ImeStart => {
                            if !auto_send_speech_active {
                                auto_uncheck_for_typing(&speak_hud.ui);
                                speak_editor.on_ime_start();
                            }
                        }
                        OverlayTextEvent::ImePreedit(preedit) => {
                            if !auto_send_speech_active {
                                if !preedit.is_empty() {
                                    auto_uncheck_for_typing(&speak_hud.ui);
                                }
                                speak_editor.on_ime_preedit(&speak_hud, &preedit);
                            }
                        }
                        OverlayTextEvent::ImeCommit(committed) => {
                            if !auto_send_speech_active {
                                if !committed.is_empty() {
                                    auto_uncheck_for_typing(&speak_hud.ui);
                                }
                                let hint =
                                    speak_editor.on_ime_commit(&speak_hud, &committed, max_chars);
                                dispatch_draft_sync(hint);
                            }
                        }
                        OverlayTextEvent::ImeEnd => {
                            if !auto_send_speech_active {
                                let hint = speak_editor.on_ime_end(&speak_hud, max_chars);
                                dispatch_draft_sync(hint);
                            }
                        }
                        OverlayTextEvent::EscapeRequested => {
                            speak_editor.cancel_ime_preedit(&speak_hud);
                            speak_hud.ui.invoke_clear_draft_focus();
                            speak_hud.ui.set_editor_focused(false);
                            speak_overlay.exit_text_edit_and_restore_focus();
                        }
                        OverlayTextEvent::SubmitRequested => {
                            if !cur_auto_send_eff.get() && !speak_editor.is_ime_composing() {
                                submit_manual_draft = true;
                            }
                        }
                    }
                }

                if speak_draft_edited.replace(false) && !auto_send_speech_active {
                    if !speak_hud.ui.get_draft_text().is_empty() {
                        auto_uncheck_for_typing(&speak_hud.ui);
                    }
                    if !cur_auto_send_eff.get() {
                        let hint = speak_editor.on_user_edited(&speak_hud, max_chars);
                        dispatch_draft_sync(hint);
                    }
                }

                if submit_manual_draft {
                    if cur_auto_send_eff.get() {
                        let text = speak_hud.ui.get_preview_text().to_string();
                        if !text.trim().is_empty() {
                            let _ = cmd_tx.send(SpeakCommand::SendText(text));
                            speak_editor.clear_all(&speak_hud);
                        }
                    } else {
                        let clean = speak_editor.clean_draft_text(&speak_hud);
                        if !clean.trim().is_empty() {
                            let _ = cmd_tx.send(SpeakCommand::SendManualDraft(clean));
                            speak_editor.clear_all(&speak_hud);
                            hotkeys.sync_draft_hotkeys(false);
                            // Keep focus in editor after send for continuous typing (Option B).
                            if speak_overlay.has_focus() {
                                speak_hud.ui.invoke_focus_draft();
                                speak_hud.ui.set_editor_focused(true);
                            }
                            info!("Sent desktop manual Speak draft to Chatbox");
                        }
                    }
                } else if clear_manual_draft {
                    let _ = cmd_tx.send(SpeakCommand::Clear);
                    speak_editor.clear_all(&speak_hud);
                    hotkeys.sync_draft_hotkeys(false);
                    if !cur_auto_send_eff.get() && speak_overlay.has_focus() {
                        speak_hud.ui.invoke_focus_draft();
                        speak_hud.ui.set_editor_focused(true);
                    }
                }

                if let Some((cx, cy)) = speak_cursor_pos.take() {
                    speak_overlay.set_ime_caret_pos(cx, cy);
                }
                speak_overlay.present_if_dirty(&mut speak_hud.surface);

                let t_res =
                    translate_overlay.tick(&mut translate_hud.surface, &translate_drag_pressed);
                if t_res.resize_highlight != translate_resize_hl {
                    translate_resize_hl = t_res.resize_highlight;
                    translate_hud.ui.set_resize_highlight(translate_resize_hl);
                }
                if let Some((x, y, w, h)) = t_res.committed_rect {
                    let mut cfg = config.borrow_mut();
                    cfg.desktop.translate.x = Some(x);
                    cfg.desktop.translate.y = Some(y);
                    cfg.desktop.translate.width = w;
                    cfg.desktop.translate.height = h;
                    *config_dirty_since.borrow_mut() = Some(Instant::now());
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

    let cmd_tx = speak_ctrl.command_sender();
    let tr_cmd_tx = translate_ctrl.command_sender();

    // Enable integrated VR editable Speak HUD + collapsible virtual keyboard drawer
    speak_hud.ui.set_vr_mode(true);
    #[cfg(windows)]
    let max_chars = config.borrow().osc.max_chars_per_message.max(1);
    #[cfg(windows)]
    let mut speak_editor = SpeakDraftEditor::new(Rc::clone(&suppress_draft_edit));
    #[cfg(windows)]
    let mut vr_ime = match VrImeBridge::create() {
        Ok(bridge) => Some(bridge),
        Err(err) => {
            warn!(%err, "Failed to initialize VR Windows TSF IME bridge; VR typing disabled");
            None
        }
    };
    #[cfg(windows)]
    let vr_candidates_model: Rc<VecModel<SharedString>> = Rc::new(VecModel::default());
    #[cfg(windows)]
    {
        speak_hud.ui.set_editable_mode(true);
        speak_hud
            .ui
            .set_vr_candidates(ModelRc::from(Rc::clone(&vr_candidates_model)));
        if let Some(ime) = vr_ime.as_ref() {
            let (badge, native) = ime.ime_badge();
            speak_hud.ui.set_vr_ime_badge(badge.into());
            speak_hud.ui.set_vr_ime_native(native);
        }
        let _ = cmd_tx.send(SpeakCommand::SetManualEditMode {
            enabled: true,
            translate_mode: config.borrow().desktop.edit_translate_mode,
        });
    }

    let mut vr_keyboard_open = config.borrow().windows.vr_keyboard_default_open;
    let mut applied_vr_kb_open = vr_keyboard_open;
    speak_hud.ui.set_vr_keyboard_open(vr_keyboard_open);
    let _ = maybe_resize_speak_surface_for_layout(
        &mut speak_hud.surface,
        &cur_speak_pose,
        vr_keyboard_open,
        1,
    );

    let mut speak_upload_state = HudUploadState::default();
    let mut translate_upload_state = HudUploadState::default();
    #[cfg(windows)]
    let mut settings_upload_state = HudUploadState::default();

    let mut cur_anchor_mode = config.borrow().windows.anchor_mode;
    let initial_hmd = vr.get_hmd_world_pose().map(level_world_anchor);
    let mut speak_world_anchor: Option<Mat4> = initial_hmd;
    let mut translate_world_anchor: Option<Mat4> = initial_hmd;
    let mut settings_world_anchor: Option<Mat4> = initial_hmd;
    #[cfg(windows)]
    let mut cur_settings_pose =
        settings_pose_from_cfg(&config.borrow(), desktop_settings.aspect_ratio());
    #[cfg(not(windows))]
    let mut cur_settings_pose = settings_pose_from_cfg(&config.borrow(), 840.0 / 720.0);

    // Apply initial HUD transforms (HMD-relative or World-fixed) and upload initial frames
    let (_, init_speak_display) = speak_display_layout(&cur_speak_pose, vr_keyboard_open);
    apply_hud_transform(
        &mut vr,
        HudKind::Speak,
        cur_anchor_mode,
        speak_world_anchor,
        &init_speak_display,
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
    let mut settings_vr_visible = false;
    let mut applied_settings_vis = false;
    let mut applied_auto_send = speak_hud.ui.get_auto_send();
    let mut hovered_hud: Option<HudKind> = None;
    let mut active_resize_highlight: Option<HudKind> = None;
    let mut last_live_resize = Instant::now() - LIVE_RESIZE_INTERVAL;
    let mut last_debug_log = Instant::now();
    let mut last_bindings_poll = Instant::now() - Duration::from_secs(5);
    let mut last_bindings_snapshot: Option<SteamVrBindingSnapshot> = None;
    let mut initial_unbound_checked = false;

    #[cfg(windows)]
    let dispatch_draft_sync = |hint: DraftSyncHint| {
        if let Some(reached) = hint.limit_reached_changed {
            let _ = cmd_tx.send(SpeakCommand::SetManualLimitReached(reached));
        }
        if let Some(text) = hint.draft_text {
            let _ = cmd_tx.send(SpeakCommand::SyncManualDraft {
                text,
                translate_now: hint.translate_now,
                translate_debounced: hint.translate_debounced,
            });
        }
    };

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
            let mut quit_for_update = false;
            let actions = desktop_settings.tick(true);
            for act in actions {
                match act {
                    SettingsAction::AnchorModeChanged(mode) => {
                        cur_anchor_mode = mode;
                        if mode == WindowAnchorMode::World {
                            if let Some(hmd) = vr.get_hmd_world_pose().map(level_world_anchor) {
                                speak_world_anchor = Some(hmd);
                                translate_world_anchor = Some(hmd);
                                settings_world_anchor = Some(hmd);
                            }
                        }
                        let (s_op, t_op, cfg_op) = {
                            let cfg = config.borrow();
                            (
                                cfg.windows.speak.opacity,
                                cfg.windows.translate.opacity,
                                cfg.windows.settings.opacity,
                            )
                        };
                        let (_, speak_disp) =
                            speak_display_layout(&cur_speak_pose, vr_keyboard_open);
                        if let Err(err) = apply_hud_transform(
                            &mut vr,
                            HudKind::Speak,
                            cur_anchor_mode,
                            speak_world_anchor,
                            &speak_disp,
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
                        if settings_vr_visible {
                            let _ = apply_hud_transform(
                                &mut vr,
                                HudKind::Settings,
                                cur_anchor_mode,
                                settings_world_anchor,
                                &cur_settings_pose,
                                cfg_op,
                            );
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
                                settings_world_anchor = Some(hmd);
                                let (s_op, t_op, cfg_op) = {
                                    let cfg = config.borrow();
                                    (
                                        cfg.windows.speak.opacity,
                                        cfg.windows.translate.opacity,
                                        cfg.windows.settings.opacity,
                                    )
                                };
                                let (_, speak_disp) =
                                    speak_display_layout(&cur_speak_pose, vr_keyboard_open);
                                let _ = apply_hud_transform(
                                    &mut vr,
                                    HudKind::Speak,
                                    cur_anchor_mode,
                                    speak_world_anchor,
                                    &speak_disp,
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
                                if settings_vr_visible {
                                    let _ = apply_hud_transform(
                                        &mut vr,
                                        HudKind::Settings,
                                        cur_anchor_mode,
                                        settings_world_anchor,
                                        &cur_settings_pose,
                                        cfg_op,
                                    );
                                }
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
                                HudKind::Settings => settings_world_anchor = fresh_hmd,
                            }
                        }
                        let (pose, opacity, world_anchor) = {
                            let mut cfg = config.borrow_mut();
                            match hud {
                                HudKind::Speak => {
                                    cfg.windows.speak = def.windows.speak;
                                    cur_speak_pose = speak_pose_from_cfg(&cfg);
                                    maybe_resize_speak_surface_for_layout(
                                        &mut speak_hud.surface,
                                        &cur_speak_pose,
                                        vr_keyboard_open,
                                        1,
                                    );
                                    let (_, speak_disp) =
                                        speak_display_layout(&cur_speak_pose, vr_keyboard_open);
                                    (speak_disp, cfg.windows.speak.opacity, speak_world_anchor)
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
                                HudKind::Settings => {
                                    cfg.windows.settings = def.windows.settings;
                                    cur_settings_pose = settings_pose_from_cfg(
                                        &cfg,
                                        desktop_settings.aspect_ratio(),
                                    );
                                    (
                                        cur_settings_pose,
                                        cfg.windows.settings.opacity,
                                        settings_world_anchor,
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
                                info!("Opened SteamVR controller binding UI in VR Dashboard via OpenBindingUI");
                                desktop_settings.set_banner(
                                    "已在 VR 空间（SteamVR 仪表盘）中打开绑定设置页面",
                                    1,
                                );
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
                    SettingsAction::VrKeyboardDefaultOpenChanged(enabled) => {
                        *config_dirty_since.borrow_mut() = Some(Instant::now());
                        if *speak_visible.borrow() {
                            vr_keyboard_open = enabled;
                        }
                        desktop_settings.set_banner(
                            if enabled {
                                "已开启：打开 Speak 窗口时默认展开 VR 虚拟键盘"
                            } else {
                                "已关闭：打开 Speak 窗口时默认收起 VR 虚拟键盘"
                            },
                            1,
                        );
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
                    SettingsAction::ToggleDesktopHud(_) | SettingsAction::ToggleDesktopClickThrough => {
                        desktop_settings.set_banner(
                            "当前处于 VR 模式（未启动 SteamVR 时自动启用桌面悬浮窗）",
                            0,
                        );
                    }
                    SettingsAction::DesktopHotkeyRecordingChanged(_) => {}
                    SettingsAction::DesktopHotkeysChanged
                    | SettingsAction::DesktopOpacityChanged(_)
                    | SettingsAction::DesktopAlwaysOnTopChanged(_) => {
                        *config_dirty_since.borrow_mut() = Some(Instant::now());
                    }
                    SettingsAction::DesktopEditTranslateModeChanged(mode) => {
                        let _ = cmd_tx.send(SpeakCommand::SetManualEditMode {
                            enabled: true,
                            translate_mode: mode,
                        });
                        *config_dirty_since.borrow_mut() = Some(Instant::now());
                        let msg = match mode {
                            DesktopEditTranslateMode::AutoDebounce => {
                                "Speak 手动编辑已切换为「停手自动重译（实时预览）」"
                            }
                            DesktopEditTranslateMode::OnSendOnly => {
                                "Speak 手动编辑已切换为「仅在发送时翻译（省 Token）」"
                            }
                        };
                        desktop_settings.set_banner(msg, 1);
                    }
                    SettingsAction::ResetDesktopWindow(hud) => {
                        {
                            let mut cfg = config.borrow_mut();
                            match hud {
                                HudKind::Speak => {
                                    cfg.desktop.speak = DesktopWindowRect::speak_default();
                                }
                                HudKind::Translate => {
                                    cfg.desktop.translate = DesktopWindowRect::translate_default();
                                }
                                HudKind::Settings => {}
                            }
                        }
                        *config_dirty_since.borrow_mut() = None;
                        desktop_settings.sync_pose_view(
                            &config.borrow(),
                            *speak_visible.borrow(),
                            *translate_visible.borrow(),
                        );
                        desktop_settings.persist_and_report(
                            &config.borrow(),
                            &config_path,
                            "已重置所选桌面悬浮窗位置（下次进入桌面模式生效）",
                        );
                    }
                    SettingsAction::CloseVrOverlay => {
                        settings_vr_visible = false;
                        info!("Closed in-VR Settings overlay via Close button");
                    }
                    SettingsAction::QuitForUpdate => {
                        info!("Exiting VR mode to apply downloaded update");
                        quit_for_update = true;
                        break;
                    }
                }
            }
            if quit_for_update {
                break;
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

        if input.left.ui_click_changed {
            debug!(
                hand = "Left",
                click_active = input.left.ui_click_active,
                click = input.left.ui_click,
                "Hand button edge detected"
            );
        }
        if input.right.ui_click_changed {
            debug!(
                hand = "Right",
                click_active = input.right.ui_click_active,
                click = input.right.ui_click,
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
            if cur_speak {
                vr_keyboard_open = config.borrow().windows.vr_keyboard_default_open;
                applied_vr_kb_open = vr_keyboard_open;
                speak_hud.ui.set_vr_keyboard_open(vr_keyboard_open);
                #[cfg(windows)]
                {
                    speak_editor.clear_all(&speak_hud);
                    speak_hud.surface.inject_window_active(true);
                }
                let _ = maybe_resize_speak_surface_for_layout(
                    &mut speak_hud.surface,
                    &cur_speak_pose,
                    vr_keyboard_open,
                    1,
                );
                let (_, speak_disp) = speak_display_layout(&cur_speak_pose, vr_keyboard_open);
                if cur_anchor_mode == WindowAnchorMode::World {
                    speak_world_anchor = vr.get_hmd_world_pose().map(level_world_anchor);
                }
                let opacity = config.borrow().windows.speak.opacity;
                let _ = apply_hud_transform(
                    &mut vr,
                    HudKind::Speak,
                    cur_anchor_mode,
                    speak_world_anchor,
                    &speak_disp,
                    opacity,
                );
            } else {
                #[cfg(windows)]
                {
                    speak_editor.cancel_ime_preedit(&speak_hud);
                    speak_hud.ui.invoke_clear_draft_focus();
                    speak_hud.ui.set_editor_focused(false);
                    if let Some(ime) = vr_ime.as_mut() {
                        ime.set_active(false);
                    }
                    vr_candidates_model.set_vec(Vec::new());
                    speak_hud.ui.set_vr_candidate_selected(-1);
                    speak_hud.ui.set_vr_cand_has_prev(false);
                    speak_hud.ui.set_vr_cand_has_next(false);
                    speak_hud.ui.set_vr_ime_reading("".into());
                }
                if cur_anchor_mode == WindowAnchorMode::World {
                    speak_world_anchor = None;
                }
            }
            vr.set_hud_visible(HudKind::Speak, cur_speak)?;
            applied_speak_vis = cur_speak;
            #[cfg(windows)]
            desktop_settings.sync_pose_view(&config.borrow(), cur_speak, cur_translate);
        }

        // Handle auto-send toggle transitions in VR mode (preserving vr_keyboard_open state)
        let cur_auto_send_now = speak_hud.ui.get_auto_send();
        if cur_auto_send_now != applied_auto_send {
            applied_auto_send = cur_auto_send_now;
            #[cfg(windows)]
            {
                if cur_auto_send_now {
                    speak_editor.cancel_ime_preedit(&speak_hud);
                    speak_hud.ui.invoke_clear_draft_focus();
                    speak_hud.ui.set_editor_focused(false);
                    if let Some(ime) = vr_ime.as_mut() {
                        ime.cancel_composition();
                    }
                    speak_editor.clear_all(&speak_hud);
                } else {
                    speak_editor.seed_from_preview(&speak_hud);
                    let seeded = speak_editor.clean_draft_text(&speak_hud);
                    if !seeded.trim().is_empty() {
                        let _ = cmd_tx.send(SpeakCommand::SyncManualDraft {
                            text: seeded,
                            translate_now: true,
                            translate_debounced: false,
                        });
                    }
                    if cur_speak && vr_keyboard_open {
                        speak_hud.surface.inject_window_active(true);
                        speak_hud.ui.invoke_focus_draft();
                        speak_hud.ui.set_editor_focused(true);
                    }
                }
            }
        }

        speak_ctrl.set_listening(cur_speak, &speak_hud);
        speak_ctrl.poll_ui(&speak_hud);
        #[cfg(windows)]
        {
            if let Some(tr_text) = speak_ctrl.take_manual_translation_text() {
                speak_editor.set_cached_translation(tr_text);
                if !cur_auto_send_now {
                    speak_editor.sync_hud_counters(&speak_hud);
                }
            }
            let speech_chunks = speak_ctrl.take_speech_chunks();
            if !cur_auto_send_now && !speech_chunks.is_empty() {
                let translation_only = speak_hud.ui.get_send_translation_only()
                    && (speak_hud.ui.get_translate_en()
                        || speak_hud.ui.get_translate_ja()
                        || speak_hud.ui.get_translate_ko());
                for (sid, text, is_final) in speech_chunks {
                    let hint = speak_editor.on_speech_chunk(
                        &speak_hud,
                        sid,
                        &text,
                        is_final,
                        max_chars,
                        translation_only,
                    );
                    dispatch_draft_sync(hint);
                }
            }
            if let Some(snap) = speak_ctrl.take_usage_update() {
                desktop_settings.update_usage(&snap);
            }
        }
        let auto_send_speech_active =
            cur_auto_send_now && !speak_hud.ui.get_preview_text().is_empty();
        #[cfg(windows)]
        if auto_send_speech_active
            && (speak_hud.ui.get_editor_focused()
                || speak_hud.ui.invoke_draft_has_focus()
                || vr_ime.as_ref().is_some_and(|i| i.is_ime_composing()))
        {
            speak_editor.cancel_ime_preedit(&speak_hud);
            speak_hud.ui.invoke_clear_draft_focus();
            speak_hud.ui.set_editor_focused(false);
            if let Some(ime) = vr_ime.as_mut() {
                ime.cancel_composition();
            }
            speak_draft_edited.set(false);
            debug!("Incoming auto-send speech disarmed empty VR Speak input cursor");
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

        if *settings_btn_clicked.borrow() {
            *settings_btn_clicked.borrow_mut() = false;
            settings_vr_visible = !settings_vr_visible;
            info!(visible = settings_vr_visible, "Toggled in-VR Settings overlay");
        }

        if settings_vr_visible != applied_settings_vis {
            #[cfg(windows)]
            {
                desktop_settings.set_vr_overlay_visible(settings_vr_visible);
                cur_settings_pose.aspect_ratio = desktop_settings.aspect_ratio();
            }
            if settings_vr_visible {
                // Always spawn the in-VR Settings panel dead-center in front of the user's eyes
                // (preserving the user's chosen `width_meters` scale).
                let def_settings = vrc_core::SettingsVrWindowConfig::default();
                cur_settings_pose.offset_x = def_settings.offset_x;
                cur_settings_pose.offset_y = def_settings.offset_y;
                cur_settings_pose.offset_z = def_settings.offset_z;
                cur_settings_pose.pitch_deg = def_settings.pitch_deg;
                cur_settings_pose.yaw_deg = def_settings.yaw_deg;
                if cur_anchor_mode == WindowAnchorMode::World {
                    settings_world_anchor = vr.get_hmd_world_pose().map(level_world_anchor);
                }
                let opacity = config.borrow().windows.settings.opacity;
                let _ = apply_hud_transform(
                    &mut vr,
                    HudKind::Settings,
                    cur_anchor_mode,
                    settings_world_anchor,
                    &cur_settings_pose,
                    opacity,
                );
                #[cfg(windows)]
                upload_settings_if_dirty(&mut vr, &mut desktop_settings, &mut settings_upload_state);
            } else if cur_anchor_mode == WindowAnchorMode::World {
                settings_world_anchor = None;
            }
            vr.set_hud_visible(HudKind::Settings, settings_vr_visible)?;
            applied_settings_vis = settings_vr_visible;
        }

        let any_visible = cur_speak || cur_translate || settings_vr_visible;
        if any_visible {
            let hmd_world = vr.get_hmd_world_pose();
            let (_, mut speak_display_pose) =
                speak_display_layout(&cur_speak_pose, vr_keyboard_open);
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
                            &speak_display_pose,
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
                if settings_vr_visible && settings_world_anchor.is_none() {
                    if let Some(hmd) = hmd_world.map(level_world_anchor) {
                        settings_world_anchor = Some(hmd);
                        let opacity = config.borrow().windows.settings.opacity;
                        let _ = apply_hud_transform(
                            &mut vr,
                            HudKind::Settings,
                            cur_anchor_mode,
                            settings_world_anchor,
                            &cur_settings_pose,
                            opacity,
                        );
                    }
                }
            }
            #[cfg(windows)]
            if settings_vr_visible {
                cur_settings_pose.aspect_ratio = desktop_settings.aspect_ratio();
            }
            let (speak_anchor, translate_anchor, settings_anchor) = match cur_anchor_mode {
                WindowAnchorMode::Hmd => (hmd_world, hmd_world, hmd_world),
                WindowAnchorMode::World => (
                    speak_world_anchor,
                    translate_world_anchor,
                    settings_world_anchor,
                ),
            };
            let hit = vr.compute_closest_intersection(
                &input,
                speak_anchor,
                translate_anchor,
                settings_anchor,
                cur_speak,
                cur_translate,
                settings_vr_visible,
                &speak_display_pose,
                &cur_translate_pose,
                &cur_settings_pose,
            );

            let periodic_log = last_debug_log.elapsed() >= Duration::from_millis(250);
            if periodic_log {
                last_debug_log = Instant::now();
                if let Some(h) = hit {
                    let (sw, sh) = match h.hud {
                        HudKind::Speak => (speak_hud.surface.width(), speak_hud.surface.height()),
                        HudKind::Translate => {
                            (translate_hud.surface.width(), translate_hud.surface.height())
                        }
                        #[cfg(windows)]
                        HudKind::Settings => (
                            desktop_settings.surface().width(),
                            desktop_settings.surface().height(),
                        ),
                        #[cfg(not(windows))]
                        HudKind::Settings => (840, 720),
                    };
                    let sx = h.u * sw as f32;
                    let sy = (1.0 - h.v) * sh as f32;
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
                        surface_w = sw,
                        surface_h = sh,
                        l_click = format_args!("{}/{}", input.left.ui_click_active, input.left.ui_click),
                        r_click = format_args!("{}/{}", input.right.ui_click_active, input.right.ui_click),
                        "HUD ray hit"
                    );
                } else {
                    debug!(
                        l_pose = input.left.pose_valid,
                        r_pose = input.right.pose_valid,
                        l_click = format_args!("{}/{}", input.left.ui_click_active, input.left.ui_click),
                        r_click = format_args!("{}/{}", input.right.ui_click_active, input.right.ui_click),
                        "No HUD ray hit"
                    );
                }
            }

            let speak_locked = speak_hud.ui.get_locked();
            let translate_locked = translate_hud.ui.get_locked();

            let inter = interaction.update_with_settings(
                &input,
                hit.as_ref(),
                hmd_world,
                speak_anchor,
                translate_anchor,
                settings_anchor,
                speak_display_pose,
                cur_translate_pose,
                Some(cur_settings_pose),
                speak_locked,
                translate_locked,
            );

            // Apply live drag-move / edge-resize transform immediately
            if let Some((hud, new_pose)) = inter.pose_update {
                let (applied_pose, opacity, world_anchor) = match hud {
                    HudKind::Speak => {
                        cur_speak_pose =
                            recover_speak_base_pose(&cur_speak_pose, &new_pose, vr_keyboard_open);
                        let (_, next_disp) =
                            speak_display_layout(&cur_speak_pose, vr_keyboard_open);
                        speak_display_pose = next_disp;
                        (
                            speak_display_pose,
                            config.borrow().windows.speak.opacity,
                            speak_world_anchor,
                        )
                    }
                    HudKind::Translate => {
                        cur_translate_pose = new_pose;
                        (
                            cur_translate_pose,
                            config.borrow().windows.translate.opacity,
                            translate_world_anchor,
                        )
                    }
                    HudKind::Settings => {
                        cur_settings_pose = new_pose;
                        (
                            cur_settings_pose,
                            config.borrow().windows.settings.opacity,
                            settings_world_anchor,
                        )
                    }
                };
                if let Err(err) = apply_hud_transform(
                    &mut vr,
                    hud,
                    cur_anchor_mode,
                    world_anchor,
                    &applied_pose,
                    opacity,
                ) {
                    warn!(?hud, %err, "Failed to update live HUD transform");
                }
                // Throttled live offscreen resize while dragging edges so narrowing/widening
                // visibly reflows in real time rather than jumping only on release.
                if last_live_resize.elapsed() >= LIVE_RESIZE_INTERVAL {
                    let resized = match hud {
                        HudKind::Speak => maybe_resize_speak_surface_for_layout(
                            &mut speak_hud.surface,
                            &cur_speak_pose,
                            vr_keyboard_open,
                            LIVE_RESIZE_MIN_DELTA_PX,
                        ),
                        HudKind::Translate => maybe_resize_surface_for_pose(
                            &mut translate_hud.surface,
                            &new_pose,
                            LIVE_RESIZE_MIN_DELTA_PX,
                        ),
                        HudKind::Settings => false,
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
                #[cfg(windows)]
                desktop_settings
                    .set_vr_resize_highlight(active_resize_highlight == Some(HudKind::Settings));
            }

            // Commit final pose on drag release (snap offscreen buffer to final size + debounce save)
            if let Some((hud, committed)) = inter.committed_pose {
                let committed_base = match hud {
                    HudKind::Speak => {
                        recover_speak_base_pose(&cur_speak_pose, &committed, vr_keyboard_open)
                    }
                    _ => committed,
                };
                apply_pose_to_cfg(&mut config.borrow_mut(), hud, committed_base);
                let (w, h) = match hud {
                    HudKind::Speak => {
                        cur_speak_pose = committed_base;
                        maybe_resize_speak_surface_for_layout(
                            &mut speak_hud.surface,
                            &cur_speak_pose,
                            vr_keyboard_open,
                            1,
                        );
                        let (_, next_disp) =
                            speak_display_layout(&cur_speak_pose, vr_keyboard_open);
                        speak_display_pose = next_disp;
                        let opacity = config.borrow().windows.speak.opacity;
                        let _ = apply_hud_transform(
                            &mut vr,
                            HudKind::Speak,
                            cur_anchor_mode,
                            speak_world_anchor,
                            &speak_display_pose,
                            opacity,
                        );
                        (speak_hud.surface.width(), speak_hud.surface.height())
                    }
                    HudKind::Translate => {
                        cur_translate_pose = committed_base;
                        maybe_resize_surface_for_pose(&mut translate_hud.surface, &committed_base, 1);
                        (translate_hud.surface.width(), translate_hud.surface.height())
                    }
                    HudKind::Settings => {
                        cur_settings_pose = committed_base;
                        #[cfg(windows)]
                        {
                            (
                                desktop_settings.surface().width(),
                                desktop_settings.surface().height(),
                            )
                        }
                        #[cfg(not(windows))]
                        {
                            (840, 720)
                        }
                    }
                };
                *config_dirty_since.borrow_mut() = Some(Instant::now());
                #[cfg(windows)]
                desktop_settings.sync_pose_view(&config.borrow(), cur_speak, cur_translate);
                info!(
                    ?hud,
                    width = committed_base.width_meters,
                    aspect = committed_base.aspect_ratio,
                    tex_w = w,
                    tex_h = h,
                    "Committed HUD transform"
                );
            }

            // Update cursor overlay and forward pointer + thumbstick scroll events when not dragging
            if inter.forward_to_slint {
                vr.update_cursor(hit.as_ref())?;

                if let Some(h) = hit {
                    if hovered_hud != Some(h.hud) {
                        if let Some(prev) = hovered_hud {
                            match prev {
                                HudKind::Speak => speak_hud.surface.inject_pointer_exited(),
                                HudKind::Translate => translate_hud.surface.inject_pointer_exited(),
                                #[cfg(windows)]
                                HudKind::Settings => {
                                    desktop_settings.surface().inject_pointer_exited()
                                }
                                #[cfg(not(windows))]
                                HudKind::Settings => {}
                            }
                        }
                        hovered_hud = Some(h.hud);
                    }

                    let (hand_state, other_hand) = match h.hand {
                        Hand::Left => (input.left, input.right),
                        Hand::Right => (input.right, input.left),
                    };

                    let surface_opt: Option<&OffscreenSurface> = match h.hud {
                        HudKind::Speak => Some(&speak_hud.surface),
                        HudKind::Translate => Some(&translate_hud.surface),
                        #[cfg(windows)]
                        HudKind::Settings => Some(desktop_settings.surface()),
                        #[cfg(not(windows))]
                        HudKind::Settings => None,
                    };
                    if let Some(surface) = surface_opt {
                        let x = h.u * surface.width() as f32;
                        let y = (1.0 - h.v) * surface.height() as f32;
                        surface.inject_pointer_moved(x, y);
                        if hand_state.ui_click_changed {
                            if hand_state.ui_click {
                                debug!(hud = ?h.hud, hand = ?h.hand, x, y, "Inject Slint PointerPressed");
                                match h.hud {
                                    HudKind::Speak => {
                                        speak_drag_pressed.set(false);
                                        #[cfg(windows)]
                                        if !auto_send_speech_active {
                                            let ex = speak_hud.ui.get_edit_area_x();
                                            let ey = speak_hud.ui.get_edit_area_y();
                                            let ew = speak_hud.ui.get_edit_area_width();
                                            let eh = speak_hud.ui.get_edit_area_height();
                                            if ew > 0.0
                                                && eh > 0.0
                                                && x >= ex
                                                && x <= ex + ew
                                                && y >= ey
                                                && y <= ey + eh
                                            {
                                                speak_editor.detach_voice_anchor();
                                                speak_hud.surface.inject_window_active(true);
                                                speak_hud.ui.set_editor_focused(true);
                                            }
                                        }
                                    }
                                    HudKind::Translate => translate_drag_pressed.set(false),
                                    #[cfg(windows)]
                                    HudKind::Settings => desktop_settings.clear_drag_surface_flag(),
                                    #[cfg(not(windows))]
                                    HudKind::Settings => {}
                                }
                                surface.inject_pointer_pressed(x, y);

                                // Unified click+drag: if Slint reports the press hit empty/non-interactive
                                // background, smoothly transition to drag-move for this unlocked HUD.
                                let hit_empty_bg = match h.hud {
                                    HudKind::Speak => speak_drag_pressed.replace(false),
                                    HudKind::Translate => translate_drag_pressed.replace(false),
                                    #[cfg(windows)]
                                    HudKind::Settings => desktop_settings.take_drag_surface_pressed(),
                                    #[cfg(not(windows))]
                                    HudKind::Settings => false,
                                };
                                if hit_empty_bg {
                                    let (anchor, pose, locked) = match h.hud {
                                        HudKind::Speak => {
                                            (speak_anchor, speak_display_pose, speak_locked)
                                        }
                                        HudKind::Translate => {
                                            (translate_anchor, cur_translate_pose, translate_locked)
                                        }
                                        HudKind::Settings => {
                                            (settings_anchor, cur_settings_pose, false)
                                        }
                                    };
                                    if interaction.begin_move(&h, anchor, pose, locked) {
                                        surface.inject_pointer_exited();
                                        hovered_hud = None;
                                        vr.update_cursor(None)?;
                                    }
                                }
                            } else {
                                debug!(hud = ?h.hud, hand = ?h.hand, x, y, "Inject Slint PointerReleased");
                                surface.inject_pointer_released(x, y);
                            }
                        }
                        // Thumbstick smooth scrolling (prefer pointing hand's stick; fallback to other hand)
                        if !interaction.is_dragging() {
                            let mut scroll_dy = thumbstick_scroll_delta(hand_state.ui_scroll_y);
                            if scroll_dy == 0.0 {
                                scroll_dy = thumbstick_scroll_delta(other_hand.ui_scroll_y);
                            }
                            if scroll_dy != 0.0 {
                                surface.inject_pointer_scrolled(x, y, 0.0, scroll_dy);
                            }
                        }
                    }
                } else if let Some(prev) = hovered_hud.take() {
                    match prev {
                        HudKind::Speak => speak_hud.surface.inject_pointer_exited(),
                        HudKind::Translate => translate_hud.surface.inject_pointer_exited(),
                        #[cfg(windows)]
                        HudKind::Settings => desktop_settings.surface().inject_pointer_exited(),
                        #[cfg(not(windows))]
                        HudKind::Settings => {}
                    }
                }
            } else {
                vr.update_cursor(None)?;
                if let Some(prev) = hovered_hud.take() {
                    match prev {
                        HudKind::Speak => speak_hud.surface.inject_pointer_exited(),
                        HudKind::Translate => translate_hud.surface.inject_pointer_exited(),
                        #[cfg(windows)]
                        HudKind::Settings => desktop_settings.surface().inject_pointer_exited(),
                        #[cfg(not(windows))]
                        HudKind::Settings => {}
                    }
                }
            }

            // Process VR Speak virtual keyboard drawer actions, TSF UILess IME events, and manual draft send/clear
            #[cfg(windows)]
            {
                let queued_kb: Vec<VrKbAction> = std::mem::take(&mut *vr_kb_actions.borrow_mut());
                for act in queued_kb {
                    match act {
                        VrKbAction::ToggleDrawer => {
                            vr_keyboard_open = !vr_keyboard_open;
                            info!(vr_keyboard_open, "Toggled integrated VR Speak keyboard drawer");
                        }
                        VrKbAction::DraftAreaPressed => {
                            if !auto_send_speech_active {
                                speak_editor.detach_voice_anchor();
                                speak_hud.surface.inject_window_active(true);
                                if !speak_hud.ui.invoke_draft_has_focus() {
                                    speak_hud.ui.invoke_focus_draft();
                                }
                                speak_hud.ui.set_editor_focused(true);
                            }
                        }
                        VrKbAction::Key { vk, shift } => {
                            if !auto_send_speech_active {
                                speak_hud.surface.inject_window_active(true);
                                if !speak_hud.ui.invoke_draft_has_focus() {
                                    speak_hud.ui.invoke_focus_draft();
                                }
                                speak_hud.ui.set_editor_focused(true);
                                if let Some(ime) = vr_ime.as_mut() {
                                    ime.send_virtual_key(vk, shift);
                                }
                            }
                        }
                        VrKbAction::DirectText(text) => {
                            if !auto_send_speech_active {
                                speak_hud.surface.inject_window_active(true);
                                if !speak_hud.ui.invoke_draft_has_focus() {
                                    speak_hud.ui.invoke_focus_draft();
                                }
                                speak_hud.ui.set_editor_focused(true);
                                if let Some(ime) = vr_ime.as_mut() {
                                    ime.send_direct_text(&text);
                                }
                            }
                        }
                        VrKbAction::Newline => {
                            if !auto_send_speech_active {
                                speak_hud.surface.inject_window_active(true);
                                if !speak_hud.ui.invoke_draft_has_focus() {
                                    speak_hud.ui.invoke_focus_draft();
                                }
                                speak_hud.ui.set_editor_focused(true);
                                if let Some(ime) = vr_ime.as_mut() {
                                    ime.send_newline();
                                } else {
                                    speak_editor.detach_voice_anchor();
                                    let nl = SharedString::from("\n");
                                    speak_hud.surface.inject_key_pressed(nl.clone());
                                    speak_hud.surface.inject_key_released(nl);
                                    speak_draft_edited.set(true);
                                }
                            }
                        }
                        VrKbAction::SelectCandidate(slot) => {
                            if !auto_send_speech_active {
                                speak_hud.surface.inject_window_active(true);
                                if !speak_hud.ui.invoke_draft_has_focus() {
                                    speak_hud.ui.invoke_focus_draft();
                                }
                                speak_hud.ui.set_editor_focused(true);
                                if let Some(ime) = vr_ime.as_mut() {
                                    ime.select_candidate(slot);
                                }
                            }
                        }
                        VrKbAction::PageCandidates(next) => {
                            if !auto_send_speech_active {
                                if let Some(ime) = vr_ime.as_mut() {
                                    ime.page_candidates(next);
                                }
                            }
                        }
                        VrKbAction::ToggleImeMode => {
                            if let Some(ime) = vr_ime.as_mut() {
                                ime.toggle_ime_native_mode();
                            }
                        }
                        VrKbAction::CycleLang => {
                            if let Some(ime) = vr_ime.as_mut() {
                                ime.cycle_input_language();
                            }
                        }
                    }
                }

                // Apply VR keyboard drawer open/close layout transitions smoothly in 3D space
                if vr_keyboard_open != applied_vr_kb_open {
                    applied_vr_kb_open = vr_keyboard_open;
                    speak_hud.ui.set_vr_keyboard_open(vr_keyboard_open);
                    let _ = maybe_resize_speak_surface_for_layout(
                        &mut speak_hud.surface,
                        &cur_speak_pose,
                        vr_keyboard_open,
                        1,
                    );
                    let (_, next_disp) =
                        speak_display_layout(&cur_speak_pose, vr_keyboard_open);
                    let opacity = config.borrow().windows.speak.opacity;
                    let _ = apply_hud_transform(
                        &mut vr,
                        HudKind::Speak,
                        cur_anchor_mode,
                        speak_world_anchor,
                        &next_disp,
                        opacity,
                    );
                    if !vr_keyboard_open {
                        speak_editor.cancel_ime_preedit(&speak_hud);
                        vr_candidates_model.set_vec(Vec::new());
                        speak_hud.ui.set_vr_candidate_selected(-1);
                        speak_hud.ui.set_vr_cand_has_prev(false);
                        speak_hud.ui.set_vr_cand_has_next(false);
                        speak_hud.ui.set_vr_ime_reading("".into());
                    } else if cur_speak && !auto_send_speech_active {
                        speak_hud.surface.inject_window_active(true);
                        speak_hud.ui.invoke_focus_draft();
                        speak_hud.ui.set_editor_focused(true);
                    }
                }

                // Keep off-screen Win32 IME focus active ONLY while Speak is visible, keyboard is open,
                // and auto-send speech is not occupying the box; immediately restore focus to VRChat otherwise.
                let want_ime_active = cur_speak && vr_keyboard_open && !auto_send_speech_active;
                if let Some(ime) = vr_ime.as_mut() {
                    if ime.is_active() != want_ime_active {
                        ime.set_active(want_ime_active);
                        if want_ime_active {
                            speak_hud.surface.inject_window_active(true);
                            speak_hud.ui.invoke_focus_draft();
                            speak_hud.ui.set_editor_focused(true);
                        }
                    }
                }

                let cur_auto_send_eff = Cell::new(cur_auto_send_now);
                let mut auto_uncheck_for_typing = |ui: &vrc_render::SpeakHud| {
                    if cur_auto_send_eff.get() {
                        cur_auto_send_eff.set(false);
                        applied_auto_send = false;
                        ui.set_auto_send(false);
                        config.borrow_mut().osc.auto_send = false;
                        *config_dirty_since.borrow_mut() = Some(Instant::now());
                        let _ = cmd_tx.send(SpeakCommand::SetAutoSend(false));
                        info!("User started typing in empty VR Speak box; automatically disabled auto-send and entered edit mode");
                    }
                };

                let mut submit_manual_draft = speak_send_requested.replace(false);
                let clear_manual_draft = speak_clear_requested.replace(false);

                if let Some(ime) = vr_ime.as_mut() {
                    let ime_res = ime.tick();
                    if ime_res.ime_badge_changed {
                        let (badge, native) = ime.ime_badge();
                        speak_hud.ui.set_vr_ime_badge(badge.into());
                        speak_hud.ui.set_vr_ime_native(native);
                    }
                    if ime_res.candidates_changed {
                        let c = ime.candidates();
                        let list: Vec<SharedString> =
                            c.candidates.iter().map(|s| SharedString::from(s.as_str())).collect();
                        vr_candidates_model.set_vec(list);
                        speak_hud.ui.set_vr_candidate_selected(c.selected_in_page);
                        speak_hud.ui.set_vr_cand_has_prev(c.has_prev_page);
                        speak_hud.ui.set_vr_cand_has_next(c.has_next_page);
                        speak_hud.ui.set_vr_ime_reading(c.reading.clone().into());
                    }

                    for tev in ime_res.text_events {
                        match tev {
                            OverlayTextEvent::FocusChanged(active) => {
                                if active && !auto_send_speech_active {
                                    speak_hud.surface.inject_window_active(true);
                                    speak_hud.ui.invoke_focus_draft();
                                    speak_hud.ui.set_editor_focused(true);
                                } else if !active {
                                    speak_editor.cancel_ime_preedit(&speak_hud);
                                }
                            }
                            OverlayTextEvent::EditorPointerDown => {}
                            OverlayTextEvent::KeyDown { vk, ctrl_down } => {
                                if !auto_send_speech_active {
                                    if let Some(key) = map_vk_to_slint_key(vk, ctrl_down) {
                                        speak_hud.surface.inject_key_pressed(key);
                                        if is_nav_or_edit_vk(vk, ctrl_down) {
                                            speak_editor.detach_voice_anchor();
                                        }
                                    }
                                }
                            }
                            OverlayTextEvent::KeyUp { vk, ctrl_down } => {
                                if !auto_send_speech_active {
                                    if let Some(key) = map_vk_to_slint_key(vk, ctrl_down) {
                                        speak_hud.surface.inject_key_released(key);
                                    }
                                }
                            }
                            OverlayTextEvent::NewlineRequested => {
                                if !auto_send_speech_active {
                                    speak_editor.detach_voice_anchor();
                                    let nl = SharedString::from("\n");
                                    speak_hud.surface.inject_key_pressed(nl.clone());
                                    speak_hud.surface.inject_key_released(nl);
                                    if !speak_hud.ui.get_draft_text().is_empty() {
                                        auto_uncheck_for_typing(&speak_hud.ui);
                                    }
                                }
                            }
                            OverlayTextEvent::CharInput(ch) => {
                                if !auto_send_speech_active {
                                    speak_editor.detach_voice_anchor();
                                    let s = SharedString::from(ch.to_string());
                                    speak_hud.surface.inject_key_pressed(s.clone());
                                    speak_hud.surface.inject_key_released(s);
                                    if !speak_hud.ui.get_draft_text().is_empty() {
                                        auto_uncheck_for_typing(&speak_hud.ui);
                                    }
                                }
                            }
                            OverlayTextEvent::ImeStart => {
                                if !auto_send_speech_active {
                                    auto_uncheck_for_typing(&speak_hud.ui);
                                    speak_editor.on_ime_start();
                                }
                            }
                            OverlayTextEvent::ImePreedit(preedit) => {
                                if !auto_send_speech_active {
                                    if !preedit.is_empty() {
                                        auto_uncheck_for_typing(&speak_hud.ui);
                                    }
                                    speak_editor.on_ime_preedit(&speak_hud, &preedit);
                                }
                            }
                            OverlayTextEvent::ImeCommit(committed) => {
                                if !auto_send_speech_active {
                                    if !committed.is_empty() {
                                        auto_uncheck_for_typing(&speak_hud.ui);
                                    }
                                    let hint = speak_editor.on_ime_commit(
                                        &speak_hud,
                                        &committed,
                                        max_chars,
                                    );
                                    dispatch_draft_sync(hint);
                                }
                            }
                            OverlayTextEvent::ImeEnd => {
                                if !auto_send_speech_active {
                                    let hint = speak_editor.on_ime_end(&speak_hud, max_chars);
                                    dispatch_draft_sync(hint);
                                }
                            }
                            OverlayTextEvent::EscapeRequested => {
                                // Collapse VR keyboard and return Win32 focus to VRChat.
                                vr_keyboard_open = false;
                            }
                            OverlayTextEvent::SubmitRequested => {
                                if !cur_auto_send_eff.get() && !speak_editor.is_ime_composing() {
                                    submit_manual_draft = true;
                                }
                            }
                        }
                    }
                }

                if speak_draft_edited.replace(false) && !auto_send_speech_active {
                    if !speak_hud.ui.get_draft_text().is_empty() {
                        auto_uncheck_for_typing(&speak_hud.ui);
                    }
                    if !cur_auto_send_eff.get() {
                        let hint = speak_editor.on_user_edited(&speak_hud, max_chars);
                        dispatch_draft_sync(hint);
                    }
                }

                if submit_manual_draft {
                    if cur_auto_send_eff.get() {
                        let text = speak_hud.ui.get_preview_text().to_string();
                        if !text.trim().is_empty() {
                            let _ = cmd_tx.send(SpeakCommand::SendText(text));
                            if let Some(ime) = vr_ime.as_mut() {
                                ime.cancel_composition();
                            }
                            speak_editor.clear_all(&speak_hud);
                        }
                    } else {
                        let clean = speak_editor.clean_draft_text(&speak_hud);
                        if !clean.trim().is_empty() {
                            let _ = cmd_tx.send(SpeakCommand::SendManualDraft(clean));
                            if let Some(ime) = vr_ime.as_mut() {
                                ime.cancel_composition();
                            }
                            speak_editor.clear_all(&speak_hud);
                            // Keep VR keyboard open & caret focused for seamless follow-up chat.
                            if vr_keyboard_open {
                                speak_hud.surface.inject_window_active(true);
                                speak_hud.ui.invoke_focus_draft();
                                speak_hud.ui.set_editor_focused(true);
                            }
                            info!("Sent VR manual Speak draft to Chatbox");
                        }
                    }
                } else if clear_manual_draft {
                    let _ = cmd_tx.send(SpeakCommand::Clear);
                    if let Some(ime) = vr_ime.as_mut() {
                        ime.cancel_composition();
                    }
                    speak_editor.clear_all(&speak_hud);
                    if vr_keyboard_open && !auto_send_speech_active {
                        speak_hud.surface.inject_window_active(true);
                        speak_hud.ui.invoke_focus_draft();
                        speak_hud.ui.set_editor_focused(true);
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
            #[cfg(windows)]
            if settings_vr_visible {
                upload_settings_if_dirty(&mut vr, &mut desktop_settings, &mut settings_upload_state);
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

    #[test]
    fn thumbstick_scroll_applies_deadzone_and_smooth_curve() {
        assert_eq!(thumbstick_scroll_delta(0.0), 0.0);
        assert_eq!(thumbstick_scroll_delta(0.15), 0.0);
        assert_eq!(thumbstick_scroll_delta(-0.18), 0.0);
        let gentle = thumbstick_scroll_delta(0.5);
        let full = thumbstick_scroll_delta(1.0);
        assert!(gentle > 0.0 && full > gentle);
        assert!((thumbstick_scroll_delta(-1.0) + full).abs() < 1e-5);
    }

    #[test]
    fn vr_keyboard_drawer_keeps_upper_speak_top_edge_anchored_and_round_trips() {
        let base = WindowPose {
            offset_x: 0.05,
            offset_y: -0.18,
            offset_z: -0.85,
            pitch_deg: 8.0,
            yaw_deg: -12.0,
            width_meters: 0.42,
            aspect_ratio: 2.4,
        };
        let ((base_w, base_h), closed_disp) = speak_display_layout(&base, false);
        assert_eq!((base_w, base_h), (840, 350));
        assert_eq!(closed_disp, base);

        let ((exp_w, exp_h), open_disp) = speak_display_layout(&base, true);
        assert_eq!(exp_w, base_w);
        assert_eq!(exp_h, base_h + VR_KEYBOARD_DRAWER_PX);
        assert!((open_disp.width_meters - base.width_meters).abs() < 1e-6);

        // Verify top edge center in 3D anchor space is IDENTICAL before and after expansion
        let up = speak_drawer_local_up(&base);
        let base_h_m = base.width_meters * (base_h as f32 / base_w as f32);
        let exp_h_m = open_disp.width_meters * (exp_h as f32 / exp_w as f32);
        let top_closed = glam::Vec3::new(base.offset_x, base.offset_y, base.offset_z)
            + up * (0.5 * base_h_m);
        let top_open = glam::Vec3::new(open_disp.offset_x, open_disp.offset_y, open_disp.offset_z)
            + up * (0.5 * exp_h_m);
        assert!(
            (top_closed - top_open).length() < 1e-5,
            "top edge shifted: closed={top_closed:?}, open={top_open:?}"
        );

        // Verify recovering base pose after moving/unchanged display pose round-trips exactly
        let recovered = recover_speak_base_pose(&base, &open_disp, true);
        assert!((recovered.offset_x - base.offset_x).abs() < 1e-5);
        assert!((recovered.offset_y - base.offset_y).abs() < 1e-5);
        assert!((recovered.offset_z - base.offset_z).abs() < 1e-5);
        assert!((recovered.width_meters - base.width_meters).abs() < 1e-5);
        assert!((recovered.aspect_ratio - base.aspect_ratio).abs() < 1e-5);
    }
}
